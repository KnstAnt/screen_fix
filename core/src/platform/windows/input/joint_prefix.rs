// Identical arrival and certification schedules for all matchers.
// No native input injection. All times are synthetic microseconds.
use super::*;
use crate::capture::input::InputOrigin;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Mode { Current, Joint, Waiting, Single, Multi }
const MODES:[Mode;5]=[Mode::Current,Mode::Joint,Mode::Waiting,Mode::Single,Mode::Multi];
fn make(mode:Mode)->InputMatcher {
    match mode {
        Mode::Current => matcher(None),
        Mode::Joint => joint(),
        Mode::Waiting => InputMatcher::wheel_baseline(),
        Mode::Single => InputMatcher::wheel_single(),
        Mode::Multi => InputMatcher::new(),
    }
}

type Signature=Vec<(i64,Correlation,Vec<u64>)>;
fn signature(rows:&[CorrelatedInput],n:usize)->Signature {
    let mut seen=Vec::new();
    let result=rows.iter().map(|r|{
        let ids=r.records().map(|s|s.packet.receipt.sequence.0).collect::<Vec<_>>();
        seen.extend(ids.iter().copied());
        (r.first.time.recv_t_us.0,r.correlation,ids)
    }).collect::<Vec<_>>();
    seen.sort_unstable();
    assert_eq!(seen,(1..=n as u64).collect::<Vec<_>>());
    assert!(result.windows(2).all(|p|p[0].0<=p[1].0));
    result
}

fn wheel(raw:bool,horizontal:bool,value:i16)->InputSample {
    if !raw {return hook_pointer(if horizontal {0x20e}else{0x20a},u32::from(value as u16)<<16);}
    let mut p=raw_pointer();
    p.button_flags=if horizontal {0x800}else{0x400};
    p.button_data=value as u16;
    InputSample::RawPointer(p)
}

#[test]
fn r17_joint_prefix_decided_motion() {
    // Hook arrives first. Deciding the transition removes its Raw barrier
    // from slots while the intervening movement still precedes it.
    for kind in 0..3 {
        for raw_move in [false,true] {
            for gap in [104,193] {
                let mut reference=None;
                for mode in MODES {
                    let mut m=make(mode);
                    let (r,h)=joint_pair(kind);
                    let t=BASE+300;
                    add(&mut m,h,BASE,0,1);
                    add(&mut m,if raw_move {motion()}else{hook_pointer(0x200,0)},t-gap,1,1);
                    add(&mut m,r,t,2,1);
                    assert!(drain(&mut m,t).is_empty());
                    let mut rows=drain(&mut m,t+1);
                    let count=rows.len();
                    let cut=mode==Mode::Multi || mode==Mode::Single || (mode==Mode::Waiting && kind<2);
                    assert_eq!(m.probe_decided_motion,usize::from(cut));
                    assert_eq!(count,if cut {2}else{0});
                    let head=m.probe_wait_reason.map(|v|v.0);
                    if mode==Mode::Joint {assert_eq!(head,Some("motion_window"));}
                    rows.extend(drain(&mut m,t+W+1));
                    let sig=signature(&rows,3);
                    assert_eq!(sig.len(),2);
                    assert_eq!(sig[1].0,t);
                    assert_eq!(sig[1].1,Correlation::Matched);
                    assert_eq!(&*reference.get_or_insert_with(||sig.clone()),&sig);
                    eprintln!("PERF_LAST phase=prefix_motion kind={kind} raw_move={raw_move} gap_us={gap} mode={mode:?} early_rows={count} blocked={head:?}");
                }
            }
        }
    }
}

#[test]
fn r17_joint_prefix_six_wheel_with_key() {
    for horizontal in [false,true] {
        for reverse in [false,true] {
            let mut reference=None;
            for mode in MODES {
                let mut m=make(mode);
                // Three ticks around a key, including small deltas and direction reversal.
                for (i,(dt,value)) in [(0,30),(16_019,120),(23_936,-15)].into_iter().enumerate() {
                    add(&mut m,wheel(!reverse,horizontal,value),BASE+dt,2*i,1);
                    add(&mut m,wheel(reverse,horizontal,value),BASE+dt+18,2*i+1,1);
                }
                add(&mut m,down(true,true),BASE+16_491,6,1);
                add(&mut m,down(true,false),BASE+16_501,7,1);
                let last=BASE+23_954;
                for p in Producer::ALL {
                    m.progress(p,SessionTimeUs(if p==Producer::OptionalHid {last}else{last+1}));
                }
                assert!(m.ready(SessionTimeUs(last+1)).is_none());
                m.progress(Producer::OptionalHid,SessionTimeUs(last+1));
                assert!(m.ready(SessionTimeUs(last)).is_none());
                let mut rows=drain(&mut m,last+1);
                let early=rows.len();
                assert_eq!(m.wheel_counts[1],usize::from(mode==Mode::Multi));
                assert_eq!(early,if mode==Mode::Multi {4}else{0});
                if early==0 {assert!(drain(&mut m,last+W).is_empty());}
                let latency=if early>0 {last+1}else{last+W+1};
                rows.extend(drain(&mut m,last+W+1));
                let sig=signature(&rows,8);
                assert_eq!(sig.len(),4);
                assert_eq!(sig[2].0,BASE+16_491);
                assert!(sig.iter().all(|s|s.1==Correlation::Matched));
                assert_eq!(&*reference.get_or_insert_with(||sig.clone()),&sig);
                eprintln!("PERF_LAST phase=prefix_wheel mode={mode:?} horizontal={horizontal} reversed={reverse} modeled_key_us={} early_rows={early}",latency-BASE-16_491);
            }
        }
    }
}

#[test]
fn r17_joint_prefix_wheel_fallback() {
    for case in ["missing_raw","missing_hook","value","order","device","unknown","flag","admission","wide"] {
        let mut reference=None;
        for mode in MODES {
            let mut m=make(mode);
            let mut n=0;
            for i in 0..4 {
                if (case=="missing_raw" && i==2) || (case=="missing_hook" && i==3) {continue;}
                let raw=i%2==0;
                let mut value=if i<2 {30}else{60};
                if case=="value" && i==3 {value=-60;}
                if case=="order" && !raw {value=90-value;}
                let mut p=wheel(raw,false,value);
                if let InputSample::RawPointer(r)=&mut p {
                    if case=="device" && i==2 {r.device=Some(DeviceId(2));}
                    if case=="unknown" {r.device=None;}
                }
                if case=="flag" && i==3 && let InputSample::HookPointer(h)=&mut p {h.flags=1;}
                let dt=i as i64*100;
                // For wide, order the two Raw records ahead of both hooks.
                let at=if case=="wide" {[0,21_000,11_000,22_000][i]}else{dt};
                add(&mut m,p,BASE+at,n,if case=="admission" && !raw {2}else{1});
                n+=1;
            }
            let mut rows=drain(&mut m,BASE+if case=="wide" {22_001}else{401});
            assert!(rows.is_empty(),"{case} {mode:?}");
            rows.extend(drain(&mut m,900_000));
            let sig=signature(&rows,n);
            assert_eq!(&*reference.get_or_insert_with(||sig.clone()),&sig);
            if mode==Mode::Multi {
                assert_eq!(&m.wheel_counts[..2], &[0,0]);
                assert!(m.wheel_counts[2]>0);
                eprintln!("PERF_LAST phase=prefix_fallback case={case} rows={} at_expiry={:?}",sig.len(),sig[0].1);
            }
        }
    }
}

#[test]
fn r17_joint_prefix_late_wheel_loss() {
    // The same early balanced prefix has two possible continuations.
    // Report the semantic difference explicitly even when no part is lost.
    for pairs in [1usize,2] {
        let n=2*pairs;
        for tail in ["both","raw","hook"] {
            let mut reference=None;
            for mode in MODES {
                let mut m=make(mode);
                for i in 0..n {add(&mut m,wheel(i%2==0,false,30),BASE+i as i64*100,i,1);}
                let mut rows=drain(&mut m,BASE+301);
                let fast=mode==Mode::Multi || (pairs==1 && matches!(mode,Mode::Single|Mode::Joint));
                assert_eq!(rows.len(),if fast {pairs}else{0});
                if tail!="hook" {add(&mut m,wheel(true,false,30),BASE+4000,n,1);}
                if tail!="raw" {add(&mut m,wheel(false,false,30),BASE+4100,n+usize::from(tail=="both"),1);}
                rows.extend(drain(&mut m,900_000));
                let sig=signature(&rows,n+1+usize::from(tail=="both"));
                let eq=*reference.get_or_insert_with(||sig.clone())==sig;
                assert_eq!(eq,tail=="both" || !fast);
                if tail!="both" {
                    assert_eq!(sig[0].1,if fast {Correlation::Matched}else{Correlation::Ambiguous});
                }
                eprintln!("PERF_LAST phase=prefix_late_wheel mode={mode:?} pairs={pairs} tail={tail} equivalent={eq} rows={} first={:?}",sig.len(),sig[0].1);
            }
        }
    }
}

#[test]
fn r17_joint_prefix_repeat_origin() {
    for dt in [18_079,19_476,20_000,20_001] {
        for late in [false,true] {
            // Waiting, Single and Multi differ in wheel policy only. They
            // all use SequenceMulti for keys. Keep the old Multi as a control.
            let variants = MODES.into_iter().map(|mode| {
                let ordered = matches!(mode, Mode::Waiting | Mode::Single | Mode::Multi);
                (mode, make(mode), ordered)
            }).chain([(Mode::Multi, InputMatcher::multi_baseline(), false)]);
            for (mode, mut m, ordered) in variants {
                let mut rows=Vec::new();
                for i in 0..2 {
                    let t=BASE+i as i64*dt;
                    add(&mut m,down(true,true),t,2*i,1);
                    add(&mut m,down(true,false),t,2*i+1,1);
                    if late {rows.extend(drain(&mut m,t+1));}
                }
                rows.extend(drain(&mut m,900_000));
                let sig=signature(&rows,4);
                assert_eq!(sig.len(),2);
                let unique=ordered || dt>W || (late && mode!=Mode::Current);
                if ordered {
                    assert_eq!(sig[0].2, [1,2]);
                    assert_eq!(sig[1].2, [3,4]);
                    assert!(sig.iter().all(|row| row.1==Correlation::Matched));
                }
                let expected=if unique {InputOrigin::Hardware}else{InputOrigin::Unknown};
                for r in rows {
                    let normal=NormalizedInput::new(r,false,|_,_|None);
                    assert_eq!(normal.origin.origin,expected);
                }
                eprintln!("PERF_LAST phase=prefix_origin mode={mode:?} ordered={ordered} dt_us={dt} progressive={late} origin={expected:?}");
            }
        }
    }
}

#[test]
fn r17_joint_wheel_window_and_cap() {
    // All consecutive gaps fit. Only the ordinal Raw/Hook distance changes.
    for dt in [W,W+1] {
        let mut m=InputMatcher::new();
        for (i,t) in [0,100,dt,dt+100].into_iter().enumerate() {
            add(&mut m,wheel(i<2,false,30),BASE+t,i,1);
        }
        let last=BASE+dt+100;
        let mut rows=drain(&mut m,last+1);
        if dt==W {
            assert_eq!(rows.len(),2);
            assert_eq!(m.wheel_counts,[0,1,0,0]);
        } else {
            assert!(rows.is_empty());
            assert!(drain(&mut m,last+W).is_empty());
            rows=drain(&mut m,last+W+1);
            assert_eq!(m.wheel_counts,[0,0,1,0]);
        }
        assert_eq!(signature(&rows,4).len(),2);
        assert!(rows.iter().all(|r|r.correlation==Correlation::Matched));
    }
    // A full 32-record run and a subsequent pair must each be decided once.
    let mut m=InputMatcher::new();
    for i in 0..34 {
        add(&mut m,wheel(i%2==0,false,30),BASE+i as i64*100,i,1);
    }
    let rows=drain(&mut m,BASE+3301);
    assert_eq!(signature(&rows,34).len(),17);
    assert_eq!(m.wheel_counts,[1,1,0,0]);
    let log=crate::devlog::capture_fixture(|| {
        let _=m.discard();
        let _=m.discard();
    });
    assert_eq!(log.matches("wheel_runs ").count(),1);
    assert!(log.contains("wheel_runs single=1 multi=1 expired=0 closing=0"));
}

#[test]
fn r17_joint_wheel_closing_coverage() {
    // At finish, passing the final pair alone cannot certify the closing prefix.
    for closed in [false,true] {
        let mut m=InputMatcher::new();
        for i in 0..4 {
            add(&mut m,wheel(i%2==0,false,30),BASE+i as i64*100,i,1);
        }
        let limit=SessionTimeUs(BASE+W+300);
        for p in Producer::ALL {m.progress(p,SessionTimeUs(BASE+301));}
        if closed {
            m.close_producers();
            let mut rows=Vec::new();
            while let Some(step)=m.finish(limit) {
                let InputStep::Record(row)=step else {panic!("expected a closed wheel pair")};
                assert_eq!(row.correlation,Correlation::Matched);
                rows.push(row);
            }
            assert_eq!(signature(&rows,4).len(),2);
            assert_eq!(m.wheel_counts,[0,0,0,1]);
        } else {
            let Some(InputStep::Undecidable{records,..})=m.finish(limit)
                else {panic!("insufficient closing coverage")};
            assert_eq!(records.len(),4);
            assert!(m.finish(limit).is_none());
            assert_eq!(m.wheel_counts,[0;4]);
        }
        let _=m.discard();
        assert_eq!(m.wheel_counts,[0;4]);
        m.reopen();
        for i in 0..4 {
            add(&mut m,wheel(i%2==0,true,30),BASE+W+1000+i as i64*100,i,2);
        }
        assert!(m.ready(SessionTimeUs(BASE+W+1301)).is_none());
        assert_eq!(signature(&drain(&mut m,BASE+W+1301),4).len(),2);
        assert_eq!(m.wheel_counts,[0,1,0,0]);
    }
}
