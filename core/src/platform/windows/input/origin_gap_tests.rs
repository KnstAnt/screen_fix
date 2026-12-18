//! Test only. Real native backlog and IPC codec, simulated queue results,
//! session QPC = microseconds, no clipping. No system input is generated.
use super::{native_count, InputGap, InputMatcher, InputStep, LossRange};
use crate::{
    capture::input::{Correlation, test_support::{collected, hook_key, hook_pointer,
        pair_tick_delta, raw_key, raw_pointer}},
    protocol::{AdmissionEpoch, Evidence, QpcTick, RecordTime, SessionTimeUs,
        SourceSequence, UnavailableReason, ipc::{GapCause, HelperToCore, InputSample,
        MAX_PACKET_BYTES, Producer, ProducerProgress}},
};
use screen_fix_native_observation::input::loss::{Backlog,Sent};

const A:i64 = 100_000;
const B:i64 = A+18_750;

fn packet(key:bool, raw:bool, at:i64, seq:u64, tick:Option<u32>) -> HelperToCore {
    let sample = match (key,raw) {
        (true,true) => raw_key(0x41,0x1e,0),
        (true,false) => hook_key(0x41,0x1e,0),
        (false,true) => {
            let mut p=raw_pointer();
            p.button_flags=1;
            InputSample::RawPointer(p)
        }
        (false,false) => hook_pointer(0x201,0),
    };
    let mut p=collected(sample,at,tick);
    p.receipt.sequence=SourceSequence(seq);
    HelperToCore::Input(p)
}

fn wire(record:HelperToCore) -> HelperToCore {
    let mut buf=[0;MAX_PACKET_BYTES];
    let len=record.encode(&mut buf).expect("encode");
    let out=HelperToCore::decode(&buf[..len]).expect("decode");
    assert_eq!(record,out);
    out
}

// The rejected record must enter the loss ledger before the next record
// or progress from its own producer, even after another failed flush.
fn loss(key:bool, lost_raw:bool, cause:GapCause, at:i64) -> Vec<HelperToCore> {
    let mut pending=Backlog::default();
    let lost=packet(key,lost_raw,at,1,Some(100));
    let HelperToCore::Input(p)=&lost else { unreachable!() };
    let producer=p.sample.producer();
    pending.offer::<()>(lost, |r| Ok(match cause {
        GapCause::Overflow=>Sent::Full(r), GapCause::Malformed=>Sent::Malformed(r),
    })).unwrap();
    let progress=HelperToCore::Progress(ProducerProgress{producer,before_qpc:QpcTick(B)});
    let mut refused=0;
    pending.offer::<()>(progress, |r| {
        assert!(matches!(r,HelperToCore::Gap(_)));
        refused+=1;
        Ok(Sent::Full(r))
    }).unwrap();
    assert_eq!(refused,1);
    let mut sent=Vec::new();
    pending.offer::<()>(packet(key,lost_raw,B,2,Some(119)),|r| {
        sent.push(wire(r));
        Ok(Sent::Accepted)
    }).unwrap();
    let [HelperToCore::Gap(g),HelperToCore::Input(_)] = sent.as_slice() else {
        panic!("gap must precede the next sample")
    };
    assert_eq!((g.producer,g.cause,g.first_qpc,g.last_qpc),(producer,cause,QpcTick(at),QpcTick(at)));
    assert_eq!((g.first_sequence.0,g.last_sequence.0),(1,1));
    sent
}

fn accept(m:&mut InputMatcher, r:HelperToCore) {
    match r {
        HelperToCore::Gap(g) => m.gap(InputGap{
            producer:g.producer,reason:g.cause.into(),count:native_count(g,false),
            range:LossRange{first_t_us:SessionTimeUs(g.first_qpc.0),last_t_us:SessionTimeUs(g.last_qpc.0),
                source_seq:Some([g.first_sequence.0,g.last_sequence.0]),qpc:Some([g.first_qpc,g.last_qpc])},
        }),
        HelperToCore::Input(p) => {
            let time=RecordTime{recv_t_us:SessionTimeUs(p.receipt.qpc.0),source_t_us:None,
                source_uncertainty_us:None,coarse:None};
            let empty=(Evidence::Unavailable(UnavailableReason::NotObserved),
                Evidence::Unavailable(UnavailableReason::NotObserved));
            m.push(p,AdmissionEpoch(1),time,None,|_|None,|_|empty,empty,|_|{}).unwrap();
        }
        _=>unreachable!(),
    }
}

#[derive(Default)]
struct ResultRows {
    gaps:usize,
    ids:Vec<i64>,
    issued:Vec<i64>,
    wrong:usize,
    matched:Vec<Option<u32>>,
}

fn drain(m:&mut InputMatcher,now:i64,out:&mut ResultRows) {
    for producer in Producer::ALL { m.progress(producer,SessionTimeUs(now)); }
    while let Some(step)=m.ready(SessionTimeUs(now)) {
        match step {
            InputStep::Gap(_)=>out.gaps+=1,
            InputStep::Record(row)=>{
                out.issued.push(now-row.first.time.recv_t_us.0);
                out.ids.extend(row.records().map(|s|s.time.recv_t_us.0));
                if row.correlation==Correlation::Matched {
                    out.matched.push(pair_tick_delta(&row));
                    out.wrong+=usize::from(row.records().any(|s|s.time.recv_t_us.0==A)
                        && row.records().any(|s|s.time.recv_t_us.0>=B));
                }
            }
            _=>panic!("unexpected input boundary"),
        }
    }
}

#[test]
fn r17_joint_origin_gap_backlog_and_silent() {
    for hybrid in [false,true] {
        for cause in [None,Some(GapCause::Overflow),Some(GapCause::Malformed)] {
            let mut wrong=0;
            let mut gaps=0;
            let mut cases=0;
            for key in [false,true] {
                for lost_raw in [false,true] {
                    for &offset in if cause.is_some() { &[-50i64,0,50][..] } else { &[0i64][..] } {
                        let mut m=if hybrid {InputMatcher::new()} else {InputMatcher::multi_baseline()};
                        let mut out=ResultRows::default();
                        accept(&mut m,wire(packet(key,!lost_raw,A,1,Some(100))));
                        // A pending gap pins its producer floor. Never certify past it.
                        if let Some(reason)=cause {
                            drain(&mut m,A+offset,&mut out);
                            assert!(out.ids.is_empty());
                            for r in loss(key,lost_raw,reason,A+offset) { accept(&mut m,r); }
                        } else {
                            drain(&mut m,A+1,&mut out);
                            accept(&mut m,wire(packet(key,lost_raw,B,1,Some(119))));
                        }
                        drain(&mut m,B+1,&mut out);
                        accept(&mut m,wire(packet(key,!lost_raw,B+100,2,Some(119))));
                        for t in [B+101,A+20_001,B+20_001,B+20_101,A+90_000] {
                            drain(&mut m,t,&mut out);
                        }
                        out.ids.sort_unstable();
                        assert_eq!(out.ids,[A,B,B+100]);
                        assert_eq!(out.gaps,usize::from(cause.is_some()));
                        assert_eq!(out.wrong,usize::from(cause.is_none()));
                        if cause.is_none() {
                            assert_eq!(out.matched,[Some(19)]);
                        }
                        cases+=1;
                        gaps+=out.gaps;
                        wrong+=out.wrong;
                        eprintln!("PERF_LAST phase=gap_case hybrid={hybrid} cause={cause:?} key={key} lost_raw={lost_raw} offset_us={offset} wrong={} pair_delta_ms={:?} modeled_issue_us={:?}",out.wrong,out.matched,out.issued);
                    }
                }
            }
            eprintln!("PERF_LAST phase=gap_summary hybrid={hybrid} cause={cause:?} cases={cases} gaps={gaps} wrong={wrong}");
        }
    }
}

// Counterfactual tick vetoes only. The same observations are compatible
// with one delayed action and with complementary losses of two actions.
#[test]
fn r17_joint_origin_gap_tick_identity() {
    for (name,raw_tick,hook_tick,expected) in [
        ("same",Some(100),100,Some(0)),
        ("adjacent",Some(100),101,Some(1)),
        ("different",Some(100),119,Some(19)),
        ("buffered",None,119,None),
        ("wrap",Some(u32::MAX-1),1,Some(3)),
    ] {
        for key in [false,true] {
            for raw_first in [false,true] {
                for delay in [175i64,B-A] {
                    let mut m=InputMatcher::new();
                    let mut out=ResultRows::default();
                    for (at,raw) in [(A,raw_first),(A+delay,!raw_first)] {
                        accept(&mut m,wire(packet(key,raw,at,1,if raw {raw_tick} else {Some(hook_tick)})));
                        drain(&mut m,at+1,&mut out);
                    }
                    assert_eq!(out.matched,[expected]);
                    assert_eq!(out.issued,[if raw_first {delay+1} else {1}]);
                    let delta=out.matched[0];
                    let veto=delta.is_some_and(|d| d!=0);
                    let wide=delta.is_some_and(|d| d>16);
                    eprintln!("PERF_LAST phase=gap_ticks case={name} key={key} raw_first={raw_first} delay_us={delay} delta_ms={delta:?} modeled_issue_us={} strict_would_reject={veto} gt16_would_reject={wide} shadow=true",out.issued[0]);
                }
            }
        }
    }
}
