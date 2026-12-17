// Manual Windows probe. No recording session, journal, key values or coordinates in output.
// Compare all three matchers on the same validated IPC batch. No synthetic producer progress.
use super::*;
use super::super::clock;
use crate::{
    capture::input::{Action,Correlation, InputMatcher, InputStep},
    protocol::{AdmissionEpoch, AttemptId, ClockOrigin, Evidence, RecordTime, SessionId,
        SessionTimeUs, UnavailableReason, ipc::InputSample},
};

fn now(origin:ClockOrigin)->i64 {
    origin.time(clock::qpc().ok().expect("QPC")).unwrap().0
}

fn kind(s:&InputSample)->Option<&'static str> {
    match s {
        InputSample::RawKey(_) | InputSample::HookKey(_)=>Some("key"),
        InputSample::RawPointer(p) if p.button_flags & 0xc00 != 0=>Some("wheel"),
        InputSample::HookPointer(p) if matches!(p.message,0x20a|0x20e)=>Some("wheel"),
        InputSample::RawPointer(p) if p.button_flags!=0=>Some("button"),
        InputSample::HookPointer(p) if p.message!=0x200=>Some("button"),
        _=>None,
    }
}

#[derive(Default)]
struct Stats(std::collections::BTreeMap<(&'static str,&'static str),Vec<i64>>);
impl Stats {
    fn add(&mut self,phase:&'static str,k:&'static str,us:i64) {
        assert!(us>=0);
        self.0.entry((phase,k)).or_default().push(us);
    }
    fn report(&mut self,feed:&str) {
        for ((phase,k),v) in &mut self.0 {
            v.sort_unstable();
            let n=v.len();
            eprintln!("PERF_LAST phase=joint_native feed={feed} stage={phase} kind={k} n={n} p50_us={} p95_us={} p99_us={} max_us={}",
                v[(n-1)/2],v[(95*n-1)/100],v[(99*n-1)/100],v[n-1]);
        }
    }
}

type Id=(usize,u64,u8);
type Group=Vec<Id>;
type Deliveries=std::collections::BTreeMap<(usize,u64),i64>;
struct Sample {
    at:i64,
    head:Option<(Id,&'static str)>,
    wait:Option<(&'static str,usize,i64)>,
    floor:i64,
    slow_mask:u8,
}
struct ResultRow {
    kind:&'static str,
    base:i64,
    ready:i64,
    last:i64,
    snapshot:usize,
}

struct Lane {
    m:InputMatcher,
    name:&'static str,
    rows:Vec<(Correlation,Group)>,
    detail:Vec<ResultRow>,
    samples:Vec<Sample>,
    bounds:[i64;5],
    replay:Vec<InputStep>,
    matched:std::collections::BTreeMap<Group,(&'static str,i64)>,
}
impl Lane {
    fn new(early:bool)->Self {
        let mut m=InputMatcher::reference();
        if early {m.probe_joint=true; m.probe_wait=Some((20_000,0));}
        Self{m,detail:vec![],samples:vec![],bounds:[-1;5],replay:vec![],name:if early {"joint_ready"} else {"legacy_ready"},rows:vec![],matched:Default::default()}
    }
    fn shipping()->Self {
        let mut lane=Self::new(false);
        lane.m=InputMatcher::new();
        lane.name="shipping_ready";
        lane
    }
    fn wheel_variant(single:bool)->Self {
        let mut lane=Self::shipping();
        lane.m=if single {InputMatcher::wheel_single()} else {InputMatcher::wheel_baseline()};
        lane.name=if single {"single_ready"}else{"waiting_ready"};
        lane
    }
    fn wheel_control()->Self {
        let mut lane=Self::wheel_variant(false);
        lane.m.probe_skip_wheel_wait=true;
        lane.name="wheel_control";
        lane
    }
    fn accept(&mut self,record:&HelperToCore,origin:ClockOrigin) {
        match record {
            HelperToCore::Input(p)=>{
                let t=RecordTime{recv_t_us:origin.time(p.receipt.qpc).unwrap(),source_t_us:None,
                    source_uncertainty_us:None,coarse:None};
                let missing=UnavailableReason::NotObserved;
                let empty=(Evidence::Unavailable(missing),Evidence::Unavailable(missing));
                self.m.push(p.clone(),AdmissionEpoch(1),t,None,|_|None,|_|empty,empty,|_|{}).unwrap();
            }
            HelperToCore::Progress(p)=>{
                let t=origin.time(p.before_qpc).unwrap();
                self.m.progress(p.producer,t);
                self.bounds[p.producer.index()]=t.0;
            }
            HelperToCore::DeviceRemoved{id,receipt}=>self.m.remove_device(*id,*receipt,origin.time(receipt.qpc).unwrap()),
            HelperToCore::Gap(_)=>panic!("IPC gap invalidates the run"),
            _=>{}
        }
    }
    fn drain(&mut self,tick:impl Fn()->i64,stats:&mut Stats,start:i64,end:i64) {
        while let Some(step)=self.m.ready(SessionTimeUs(i64::MAX)) {
            let row=match step {
                InputStep::Record(row)=>row,
                InputStep::DeviceRemoved{id,at}=>{
                    if (start..end).contains(&at.0) {self.replay.push(InputStep::DeviceRemoved{id,at});}
                    continue;
                }
                _=>panic!("unexpected boundary or matcher loss in native comparison"),
            };
            // A RAWMOUSE packet can contribute motion AND a transition.
            let k=match row.first.action {
                Action::Key(_)=>"key",
                Action::Button{..}=>"button",
                Action::Wheel{..}=>"wheel",
                _=>continue,
            };
            let ready=tick();
            let raw=row.slots().find(|r|r.packet.sample.producer().raw_input());
            let t=row.first.time.recv_t_us.0;
            if !(start..end).contains(&t) {continue;}
            let ids:Group=row.records().map(|s|
                (s.packet.sample.producer().index(),s.packet.receipt.sequence.0,s.part)).collect();
            let last=row.records().map(|r|r.time.recv_t_us.0).max().unwrap();
            if raw.is_some() && row.correlation==Correlation::Matched {
                stats.add(self.name,k,ready-t);
                assert!(self.matched.insert(ids.clone(),(k,ready-t)).is_none());
            }
            self.rows.push((row.correlation,ids));
            self.detail.push(ResultRow{kind:k,base:t,ready,last,snapshot:self.samples.len()});
            self.replay.push(InputStep::Record(row));
        }
        let floor=*self.bounds.iter().min().unwrap();
        let mut slow_mask=0u8;
        for (i,&v) in self.bounds.iter().enumerate() {if v==floor {slow_mask|=1<<i;}}
        self.samples.push(Sample{at:tick(),head:self.m.probe_head(),wait:self.m.probe_wait_reason,floor,slow_mask});
    }
}

// One interval per completed drain. These are sampled blockers, not CPU times.
// Bit 0 Raw, 1 devices, 2 keyboard Hook, 3 pointer Hook, 4 optional HID.
fn explain(feed:&str,lane:&Lane,i:usize,received:&Deliveries,different:bool) {
    let (corr,ids)=&lane.rows[i];
    let row=&lane.detail[i];
    let ipc_offsets:Vec<_>=ids.iter().take(12).map(|&(p,n,_)|received[&(p,n)]-row.base).collect();
    let arrival=ids.iter().map(|&(p,n,_)|received[&(p,n)]).max().unwrap();
    let mut previous=0;
    let mut own=0;
    let mut window=0;
    let mut longest=0;
    let mut blocker=None;
    let mut mask=0;
    let mut min_floor=None;
    let samples=&lane.samples[..row.snapshot];
    let first=samples.partition_point(|s|s.at<arrival);
    for (j,s) in samples.iter().enumerate().skip(first) {
        let until=samples.get(j+1).map_or(row.ready,|n|n.at);
        let dt=(until-s.at).max(0);
        let Some((id,label))=s.head else {continue};
        let (reason,count,target)=s.wait.unwrap_or(("progress_or_boundary",0,row.last));
        if !ids.contains(&id) {previous+=dt;}
        else if reason=="pair_floor" || s.wait.is_none() {own+=dt;}
        else {window+=dt;}
        if dt>longest {
            longest=dt;
            blocker=Some((id,label,reason,count,target));
            mask=s.slow_mask;
            min_floor=Some(s.floor);
        }
    }
    let covered=lane.samples[..=row.snapshot].partition_point(|s|s.floor<=row.last);
    let coverage=lane.samples.get(covered).filter(|_|covered<=row.snapshot).map(|s|s.at-row.base);
    eprintln!("PERF_LAST phase=joint_detail feed={feed} lane={} kind={} different={different} corr={corr:?} ids={ids:?} ipc_offsets_us={ipc_offsets:?} raw_or_first_us={} total_us={} all_ipc_us={} certified_sample_us={coverage:?} previous_sample_us={previous} pair_floor_sample_us={own} window_sample_us={window} longest_us={longest} head={blocker:?} floor_us={min_floor:?} slow_mask={mask}",
        lane.name,row.kind,row.base,row.ready-row.base,arrival-row.base);
}

fn diagnose(feed:&str,a:&Lane,b:&Lane,received:&Deliveries) {
    use std::collections::BTreeMap;
    let index=|lane:&Lane| {
        let mut map=BTreeMap::new();
        for (i,(_,ids)) in lane.rows.iter().enumerate() {
            for id in ids {assert!(map.insert(*id,i).is_none(),"duplicate source part");}
        }
        map
    };
    let (left,right)=(index(a),index(b));
    let lost=left.keys().filter(|id|!right.contains_key(*id)).count();
    let extra=right.keys().filter(|id|!left.contains_key(*id)).count();
    let mut changed=0;
    let mut slow=0;
    let mut slow_key=0;
    let mut changed_key=0;
    let mut overlap_key=0;
    let mut slow_matched_key=0;
    let mut changed_slow_matched_key=0;
    let mut overlap=0;
    let mut baseline=std::collections::BTreeSet::new();
    for (i,row) in b.detail.iter().enumerate() {
        let group=&b.rows[i];
        let peer=left.get(&group.1[0]).copied();
        let diff=peer.is_none_or(|j|a.rows[j]!=*group);
        let late=row.ready-row.base>=20_000;
        changed+=usize::from(diff);
        slow+=usize::from(late);
        overlap+=usize::from(diff && late);
        if row.kind=="key" {
            changed_key+=usize::from(diff);
            slow_key+=usize::from(late);
            overlap_key+=usize::from(diff && late);
            if late && group.0==Correlation::Matched {
                slow_matched_key+=1;
                changed_slow_matched_key+=usize::from(diff);
            }
        }
        if (diff && changed<=16) || (late && slow<=16) || (row.kind=="key" && ((diff && changed_key<=8) || (late && slow_key<=8))) {
            explain(feed,b,i,received,diff);
            for id in &group.1 {
                if let Some(&j)=left.get(id) && baseline.insert(j) {
                    explain(feed,a,j,received,a.rows[j]!=*group);
                }
            }
        }
    }
    for (i,(_,ids)) in a.rows.iter().enumerate() {
        if ids.iter().any(|id|!right.contains_key(id)) && baseline.len()<40 && baseline.insert(i) {
            explain(feed,a,i,received,true);
        }
    }
    eprintln!("PERF_LAST phase=joint_differences feed={feed} reference={} candidate={} changed_joint_rows={changed} joint_ge_20ms={slow} changed_and_slow={overlap} changed_key={changed_key} slow_key={slow_key} changed_and_slow_key={overlap_key} slow_matched_key={slow_matched_key} changed_slow_matched_key={changed_slow_matched_key} missing_parts={lost} extra_parts={extra} detail_limit_per_class=16 key_min_limit=8",a.name,b.name);
}

#[test]
#[ignore="Windows manual probe, run tools/test-r17-joint.ps1 -Native"]
fn r17_joint_native_ipc() { run_native(false,false,false); }

#[test]
#[ignore="Windows manual probe, run tools/test-r17-joint.ps1 -Native -Wheel"]
fn r17_joint_wheel_native_ipc() { run_native(true,false,false); }

#[test]
#[ignore="Windows manual probe, run tools/test-r17-joint.ps1 -Native -Sequence"]
fn r17_joint_sequence_native_ipc() { run_native(false,true,false); }

#[test]
#[ignore="Windows manual probe, run tools/test-r17-joint.ps1 -Native -SequenceMulti"]
fn r17_joint_sequence_multi_native_ipc() { run_native(false,true,true); }

// Compare all surviving Raw transition IDs, including ambiguous/unpaired rows.
// Also report the matched-only intersection so coverage cannot bias speed.
fn sequence_report(feed:&str, lanes:[&Lane;3], stats:&mut Stats) {
    use std::collections::BTreeMap;
    let times = lanes.map(|lane| {
        let mut raw = BTreeMap::new();
        let mut hook_only = 0usize;
        let mut ambiguous = 0usize;
        let mut unmatched = 0usize;
        for ((corr,ids),row) in lane.rows.iter().zip(&lane.detail) {
            if !matches!(row.kind,"button" | "key") {continue;}
            let id = ids[0];
            if id.0 != Producer::RawInput.index() {
                hook_only += 1;
                continue;
            }
            ambiguous += usize::from(*corr == Correlation::Ambiguous);
            unmatched += usize::from(*corr == Correlation::Unmatched);
            assert!(raw.insert(id,(row.kind,row.ready-row.base)).is_none());
        }
        eprintln!("PERF_LAST phase=sequence_native feed={feed} mode={} raw={} hook_only={hook_only} ambiguous={ambiguous} unmatched={unmatched} sequence_runs={}",
            lane.name,raw.len(),lane.m.sequence_runs);
        raw
    });
    let mut common = 0;
    for (id,&(kind,base)) in &times[0] {
        let (Some(&(b,s)),Some(&(c,q))) = (times[1].get(id),times[2].get(id)) else {continue};
        assert_eq!((b,c),(kind,kind));
        common += 1;
        for (stage,us) in [("raw_multi",base),("raw_separate",s),("raw_sequence",q)] {
            stats.add(stage,kind,us);
        }
    }
    for (group,&(kind,base)) in &lanes[0].matched {
        let (Some(&(b,s)),Some(&(c,q))) = (lanes[1].matched.get(group),lanes[2].matched.get(group)) else {continue};
        assert_eq!((b,c),(kind,kind));
        for (stage,us) in [("same_multi",base),("same_separate",s),("same_sequence",q)] {
            stats.add(stage,kind,us);
        }
    }
    eprintln!("PERF_LAST phase=sequence_coverage feed={feed} common_raw={common} all_raw_equal={}",
        times.iter().all(|m|m.len()==common));
    assert!(common>0 && lanes[2].m.sequence_runs>0,"repeat with button and Shift transitions");
}

// Aggregate after the timed pass. Matched rows are observations, not
// physical ground truth. Never print real message ticks or key values.
fn tick_report(feed:&str, lane:&Lane) {
    for key in [true,false] {
        let mut n=0usize;
        let mut missing=0usize;
        let mut unequal=0usize;
        let mut gt16=0usize;
        let mut max_ms=0u32;
        for step in &lane.replay {
            let InputStep::Record(row)=step else {continue};
            if row.correlation!=Correlation::Matched {continue;}
            match row.first.action {
                Action::Key(_) if key=>{},
                Action::Button{..} if !key=>{},
                _=>continue,
            }
            n+=1;
            if let Some(d)=crate::capture::input::test_support::pair_tick_delta(row) {
                unequal+=usize::from(d!=0);
                gt16+=usize::from(d>16);
                max_ms=max_ms.max(d);
            } else { missing+=1; }
        }
        let kind=if key {"key"} else {"button"};
        eprintln!("PERF_LAST phase=gap_native_ticks feed={feed} kind={kind} matched={n} missing={missing} unequal={unequal} gt16={gt16} max_delta_ms={max_ms} shadow=true");
    }
}

fn run_native(wheel:bool,sequence:bool,sequence_multi:bool) {
    let Some(root)=std::env::var_os("SCREEN_FIX_R17_PROBE_ROOT") else {
        eprintln!("Manual probe disabled. Use tools/test-r17-joint.ps1 -Native");
        return;
    };
    let compare_wake = std::env::var_os("SCREEN_FIX_R17_COMPARE_WAKE").is_some();
    let compare_collector = std::env::var_os("SCREEN_FIX_R17_COLLECTOR").is_some();
    let feeds: &[&str] = if compare_collector {
        assert!(!compare_wake && sequence_multi);
        &["current", "raw", "hooks", "both"]
    } else if compare_wake { &["idle5", "event"] } else { &["periodic", "event"] };
    for &feed in feeds {
        let binary = if compare_wake { "event" } else { feed };
        let exe=std::path::PathBuf::from(&root).join(binary).join(HELPER_NAME);
        assert!(exe.is_absolute() && exe.is_file());
        let origin=ClockOrigin{origin_qpc:clock::qpc().ok().expect("QPC"),
            qpc_frequency:clock::frequency().ok().expect("QPF")};
        let buffer=std::sync::Arc::new(WakeEvent::new(false).unwrap());
        let (_exit,mut h)=InputHelper::start_at(ConfigureInput{
            session:SessionId::new("joint-input").unwrap(),attempt:AttemptId::new("joint-input").unwrap(),
            qpc_frequency:origin.qpc_frequency,pen_hid:false},exe,&buffer).unwrap();
        let launch=Instant::now();
        loop {
            if let Some(reg)=h.poll_status().unwrap() {assert!(reg.required_ready());break;}
            assert!(launch.elapsed()<READY_WAIT,"native startup timeout");
            buffer.wait_messages(250).unwrap();
        }
        let mut lanes=if sequence {
            let mut multi=Lane::shipping();
            multi.m=InputMatcher::multi_baseline();
            multi.name="multi_ready";
            let mut separate=Lane::shipping();
            separate.m=InputMatcher::multi_baseline();
            separate.name="separate_ready";
            let mut seq=Lane::shipping();
            if !sequence_multi {
                seq.name="sequence_ready";
                seq.m.probe_split_singletons=true;
            }
            eprintln!("PERF_LAST phase=sequence_config feed={feed} sequence_multi={sequence_multi} candidate={}",seq.name);
            [multi,separate,seq]
        } else if wheel {
            [Lane::wheel_variant(false),Lane::wheel_variant(true),Lane::shipping()]
        } else {[Lane::new(false),Lane::new(true),Lane::shipping()]};
        let mut stats=Stats::default();
        let mut control=Lane::wheel_control();
        let mut control_stats=Stats::default();
        let mut received_at=Deliveries::new();
        let mut batches=0usize;
        let mut packets=0usize;
        let mut progress=[0usize;Producer::ALL.len()];
        eprintln!("LIVE {feed} 12 seconds. First click and tap Shift without scrolling, then repeat while scrolling in bursts. No sensitive input.");
        let start=now(origin);
        let end=start+12_000_000;
        while now(origin)<end+250_000 {
            let mut batch=Vec::new();
            h.poll(||true,|r|batch.push((now(origin),r))).unwrap();
            if batch.is_empty() {
                if feed == "idle5" {
                    // Reproduce the old idle service interval with no media wakeups.
                    assert_eq!(unsafe { WaitForSingleObject(h.process.as_raw_handle(), 5) }, WAIT_TIMEOUT);
                } else {
                    buffer.wait_messages(250).unwrap();
                }
                continue;
            }
            batches+=1;
            for (received,r) in &batch {
                match r {
                    HelperToCore::Gap(_) if compare_collector => {
                        eprintln!("PERF_LAST phase=collector_gap feed={feed} packets={packets} batches={batches}");
                    }
                    HelperToCore::Progress(p)=>progress[p.producer.index()]+=1,
                    HelperToCore::Input(p)=>{
                        let at=origin.time(p.receipt.qpc).unwrap().0;
                        if kind(&p.sample).is_some() {
                            received_at.insert((p.sample.producer().index(),p.receipt.sequence.0),*received);
                        }
                        if (start..end).contains(&at) {
                            packets+=1;
                            if let Some(k)=kind(&p.sample) {
                                let stage=if matches!(p.sample,InputSample::RawPointer(_)|InputSample::RawKey(_)) {"raw_ipc"} else {"hook_ipc"};
                                stats.add(stage,k,*received-at);
                            }
                        }
                    }
                    _=>{}
                }
            }
            // Rotate first position to distribute the observer cost fairly.
            for offset in 0..3 {
                let i=(batches+offset)%3;
                let lane=&mut lanes[i];
                for (_,r) in &batch {
                    if sequence && i==1 && matches!(r,HelperToCore::Progress(_)) {
                        let previous=lane.m.certified_before();
                        lane.accept(r,origin);
                        if lane.m.certified_before()>previous {
                            lane.drain(||now(origin),&mut stats,start,end);
                            lane.m.probe_origin_pairs(SessionTimeUs(i64::MAX));
                        }
                    } else {lane.accept(r,origin);}
                }
                lane.drain(||now(origin),&mut stats,start,end);
            }
            // Same batch index, after all timed lanes. No second IPC poll.
            for (_,r) in &batch {control.accept(r,origin);}
            control.drain(||now(origin),&mut control_stats,start,end);
        }
        let stop=h.begin_shutdown(None).unwrap();
        while !h.poll_shutdown(&stop,|_|{}).unwrap() {buffer.wait_messages(2).unwrap();}
        if compare_collector {
            eprintln!("PERF_LAST phase=collector_ipc feed={feed} packets={packets} batches={batches} progress={progress:?}");
        }
        let [a,b,c]=lanes;
        let mut comparable=true;
        let stages=if sequence {["separate_saved","sequence_saved","sequence_vs_separate_saved"]}
            else if wheel {["single_saved","multi_saved","multi_vs_single_saved"]}
            else {["paired_saved","shipping_saved","incremental_saved"]};
        for (reference,candidate,stage) in [(&a,&b,stages[0]),(&a,&c,stages[1]),(&b,&c,stages[2])] {
            let mut common=0;
            for (ids,&(k,baseline)) in &reference.matched {
                if let Some(&(other,joint))=candidate.matched.get(ids) {
                    if k!=other {continue;}
                    common+=1;
                    stats.0.entry((stage,k)).or_default().push(baseline-joint);
                }
            }
            comparable &= common>0;
            eprintln!("PERF_LAST phase=joint_native_summary feed={feed} reference={} candidate={} packets={packets} batches={batches} progress={progress:?} ref_rows={} candidate_rows={} ref_matched={} candidate_matched={} common={common} same_transition_groups={}",
                reference.name,candidate.name,reference.rows.len(),candidate.rows.len(),reference.matched.len(),candidate.matched.len(),reference.rows==candidate.rows);
        }
        if sequence {
            sequence_report(feed,[&a,&b,&c],&mut stats);
            if sequence_multi { tick_report(feed,&c); }
            diagnose(feed,&a,&b,&received_at);
        } else if wheel {
            wheel_comparison(feed,[&a,&b,&c],&mut stats,&control);
            diagnose(feed,&a,&b,&received_at);
        } else {
            eprintln!("PERF_LAST phase=shipping_hits feed={feed} decided_motion={} early_single_wheel={} early_multi_wheel={} expired_wheel={} closing_wheel={}",
                c.m.probe_decided_motion,c.m.wheel_counts[0],c.m.wheel_counts[1],c.m.wheel_counts[2],c.m.wheel_counts[3]);
            report_wheel(feed,&c,&control);
        }
        stats.report(feed);
        diagnose(feed,&a,&c,&received_at);
        diagnose(feed,&b,&c,&received_at);
        assert!(progress.iter().all(|n|*n>0));
        for lane in [&a,&b,&c,&control] {
            assert!(lane.m.unresolved_before().is_some_and(|t|t.0>=end),"incomplete tail");
        }
        super::super::input::compare_native_gate(feed,a.replay,b.replay,c.replay,end,wheel,sequence);
        assert!(comparable,"no matched transitions");
    }
}

#[test]
fn r17_joint_diagnostics_repeat_and_multiaction() {
    use crate::{capture::input::test_support::{collected,hook_key,hook_pointer,raw_key,raw_pointer},
        protocol::{QpcFrequency,ipc::ProducerProgress}};
    let origin=ClockOrigin{origin_qpc:QpcTick(0),
        qpc_frequency:QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap())};
    let mut lanes=[Lane::new(false),Lane::new(true),Lane::shipping()];
    let mut stats=Stats::default();
    let mut deliveries=Deliveries::new();
    let mut press=raw_pointer();
    press.button_flags=1;
    press.x=1;
    let mut up=raw_pointer();
    up.button_flags=2;
    let events=[
        (100_000,raw_key(65,30,0)),(100_100,hook_key(65,30,0)),
        (103_000,raw_key(65,30,0)),(103_100,hook_key(65,30,0)),
        (140_000,raw_key(65,30,1)),(140_100,hook_key(65,30,0x80)),
        (180_000,InputSample::RawPointer(press)),(180_100,hook_pointer(0x201,0)),
        (220_000,InputSample::RawPointer(up)),(220_100,hook_pointer(0x202,0)),
    ];
    let end=300_000;
    for (i,(at,sample)) in events.into_iter().enumerate() {
        let mut p=collected(sample,at,None);
        p.receipt.sequence=SourceSequence(i as u64+1);
        deliveries.insert((p.sample.producer().index(),p.receipt.sequence.0),at+1);
        let event=HelperToCore::Input(p);
        for lane in &mut lanes {
            lane.accept(&event,origin);
            for producer in Producer::ALL {
                lane.accept(&HelperToCore::Progress(ProducerProgress{producer,before_qpc:QpcTick(at+1)}),origin);
            }
            lane.drain(||at+2,&mut stats,0,end);
        }
    }
    for lane in &mut lanes {
        for producer in Producer::ALL {
            lane.accept(&HelperToCore::Progress(ProducerProgress{producer,before_qpc:QpcTick(end)}),origin);
        }
        lane.drain(||end,&mut stats,0,end);
        assert_eq!(lane.rows.len(),5);
        assert_eq!(lane.detail.iter().filter(|d|d.kind=="button").count(),2);
    }
    let [a,b,c]=lanes;
    assert_eq!(b.rows,c.rows);
    assert_eq!(a.rows[0].0,Correlation::Ambiguous);
    assert_eq!(b.rows[0].0,Correlation::Matched);
    assert!(b.samples.iter().any(|s|matches!(s.wait,Some(("single_window",1,_)))));
    diagnose("synthetic",&a,&b,&deliveries);
    super::super::input::compare_native_gate("synthetic",a.replay,b.replay,c.replay,end,false,false);
}

// Use only shipping QPC timestamps. The control supplies a batch index,
// never elapsed time. A delayed poll is part of the observed interval.
#[derive(Default)]
struct WheelWait {
    total:usize,
    comparable:usize,
    earlier:usize,
    reversed:usize,
    blocked:Vec<i64>,
}

fn wheel_waits(live:&Lane,control:&Lane,k:&str)->WheelWait {
    assert_eq!(live.samples.len(),control.samples.len());
    let mut index=std::collections::BTreeMap::new();
    for ((corr,ids),row) in control.rows.iter().zip(&control.detail) {
        if row.kind==k {assert!(index.insert(ids,(*corr,row.snapshot)).is_none());}
    }
    let mut out=WheelWait::default();
    for ((corr,ids),row) in live.rows.iter().zip(&live.detail) {
        if row.kind!=k {continue;}
        out.total+=1;
        let Some(&(other,first))=index.get(ids) else {continue};
        if *corr!=other {continue;}
        out.comparable+=1;
        if first>=row.snapshot {
            out.reversed+=usize::from(first>row.snapshot);
            continue;
        }
        out.earlier+=1;
        let mut us=0;
        for i in first..row.snapshot {
            let sample=&live.samples[i];
            if sample.floor<=row.last || !matches!(sample.head,Some((_,"wheel")))
                || !matches!(sample.wait,Some(("wheel_window",_,_))) {continue;}
            let end=if i+1==row.snapshot {row.ready}else{live.samples[i+1].at};
            assert!(end>=sample.at);
            us+=end-sample.at;
        }
        if us>0 {out.blocked.push(us);}
    }
    out.blocked.sort_unstable();
    out
}

fn report_wheel(feed:&str,live:&Lane,control:&Lane) {
    let wheels=live.detail.iter().filter(|r|r.kind=="wheel").count();
    for k in ["key","button"] {
        let w=wheel_waits(live,control,k);
        let n=w.blocked.len();
        let pct=if w.comparable==0 {"NA".to_string()}
            else {format!("{:.2}",100.0*n as f64/w.comparable as f64)};
        let q=|p:usize| if n==0 {"NA".to_string()}else{w.blocked[(p*n-1)/100].to_string()};
        eprintln!("PERF_LAST phase=wheel_block feed={feed} lane={} kind={k} wheel_rows={wheels} total={} comparable={} excluded={} control_earlier={} control_later={} blocked={n} blocked_pct={pct} p50_us={} p95_us={} p99_us={} max_us={} ge_20ms={} sum_event_us={}",
            live.name,w.total,w.comparable,w.total-w.comparable,w.earlier,w.reversed,q(50),q(95),q(99),q(100),
            w.blocked.iter().filter(|&&v|v>=20_000).count(),w.blocked.iter().sum::<i64>());
    }
}

#[test]
fn r17_joint_wheel_block_accounting() {
    use crate::{capture::input::test_support::{collected,hook_key,hook_pointer,raw_key,raw_pointer},
        protocol::{QpcFrequency,ipc::ProducerProgress}};
    let origin=ClockOrigin{origin_qpc:QpcTick(0),
        qpc_frequency:QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap())};
    for (wheel,floor,expected) in [(false,104_000,0),(true,104_000,17_000),
        (true,102_100,11_000),(true,100_000,0)] {
        let mut live=Lane::wheel_variant(false);
        let mut control=Lane::wheel_control();
        let mut stats=Stats::default();
        let mut scroll=raw_pointer();
        scroll.button_flags=0x400;
        scroll.button_data=30;
        let mut button=raw_pointer();
        button.button_flags=1;
        let events=[
            (100_000,InputSample::RawPointer(scroll)),(100_100,hook_pointer(0x20a,30<<16)),
            (102_000,raw_key(65,30,0)),(102_100,hook_key(65,30,0)),
            (103_000,InputSample::RawPointer(button)),(103_100,hook_pointer(0x201,0)),
        ];
        for (i,(t,s)) in events.into_iter().enumerate() {
            if !wheel && i<2 {continue;}
            let mut p=collected(s,t,None);
            p.receipt.sequence=SourceSequence(i as u64+1);
            let record=HelperToCore::Input(p);
            live.accept(&record,origin);
            control.accept(&record,origin);
        }
        for (at,bound) in [(104_000,floor),(110_000,if floor==100_000 {floor}else{110_000}),
            (121_000,121_000),(150_000,150_000)] {
            for lane in [&mut live,&mut control] {
                for producer in Producer::ALL {
                    lane.accept(&HelperToCore::Progress(ProducerProgress{
                        producer,before_qpc:QpcTick(bound)}),origin);
                }
                lane.drain(||at,&mut stats,0,200_000);
            }
        }
        for k in ["key","button"] {
            let w=wheel_waits(&live,&control,k);
            assert_eq!((w.total,w.comparable),(1,1));
            assert_eq!(w.blocked.len(),usize::from(expected>0));
            assert_eq!(w.blocked.iter().sum::<i64>(),expected);
        }
        // A regrouped transition cannot justify a latency comparison.
        let i=control.detail.iter().position(|r|r.kind=="key").unwrap();
        control.rows[i].0=Correlation::Ambiguous;
        assert_eq!(wheel_waits(&live,&control,"key").comparable,0);
    }
}

// Comparable latency distributions use the same source parts in all three lanes.
// No packet content or key identity is logged.
fn wheel_comparison(feed:&str,lanes:[&Lane;3],stats:&mut Stats,control:&Lane) {
    let [base,single,multi]=lanes;
    let mut groups_equal=true;
    for lane in lanes {
        groups_equal &= lane.rows==base.rows;
        assert!(lane.detail.windows(2).all(|p|p[0].base<=p[1].base),"transition order");
        let motion=lane.m.probe_decided_motion;
        let [one,large,expired,closing]=lane.m.wheel_counts;
        eprintln!("PERF_LAST phase=wheel_hits feed={feed} lane={} decided_motion={motion} single_runs={one} multi_runs={large} expired_runs={expired} closing_runs={closing}",lane.name);
        report_wheel(feed,lane,control);
    }
    let mut common=[0usize;3];
    for (ids,&(kind,x)) in &base.matched {
        let (Some(&(k1,y)),Some(&(k2,z)))=(single.matched.get(ids),multi.matched.get(ids)) else {continue};
        assert_eq!((kind,kind),(k1,k2));
        common[match kind {"key"=>0,"button"=>1,"wheel"=>2,_=>unreachable!()}]+=1;
        for (stage,us) in [("common_waiting",x),("common_single",y),("common_multi",z)] {
            stats.add(stage,kind,us);
        }
    }
    let [keys,buttons,wheels]=common;
    eprintln!("PERF_LAST phase=wheel_comparison feed={feed} common_key={keys} common_button={buttons} common_wheel={wheels} groups_eq={groups_equal} single_exercised={} multi_exercised={} all_kinds={}",
        single.m.wheel_counts[0]>0,multi.m.wheel_counts[1]>0,common.iter().all(|&n|n>0));
}

#[test]
fn r17_joint_wheel_batch_comparison() {
    use crate::{capture::input::test_support::{collected,hook_key,hook_pointer,raw_key,raw_pointer},
        protocol::{QpcFrequency,ipc::ProducerProgress}};
    let origin=ClockOrigin{origin_qpc:QpcTick(0),
        qpc_frequency:QpcFrequency(std::num::NonZeroU64::new(1_000_000).unwrap())};
    for pairs in [1usize,2] {
        let mut lanes=[Lane::wheel_variant(false),Lane::wheel_variant(true),Lane::shipping(),Lane::wheel_control()];
        let mut stats=Stats::default();
        let mut events=Vec::new();
        for i in 0..pairs {
            let at=100_000+i as i64*1000;
            let mut r=raw_pointer();
            r.button_flags=0x400;
            r.button_data=30;
            events.extend([(at,InputSample::RawPointer(r)),(at+100,hook_pointer(0x20a,30<<16))]);
        }
        let mut press=raw_pointer();
        press.button_flags=1;
        let mut release=raw_pointer();
        release.button_flags=2;
        events.extend([
            (102_000,raw_key(65,30,0)),(102_100,hook_key(65,30,0)),
            (103_000,InputSample::RawPointer(press)),(103_100,hook_pointer(0x201,0)),
            (140_000,raw_key(65,30,1)),(140_100,hook_key(65,30,0x80)),
            (141_000,InputSample::RawPointer(release)),(141_100,hook_pointer(0x202,0)),
        ]);
        let mut next=0;
        for at in [104_000,122_000,142_000,170_000] {
            while next<events.len() && events[next].0<at {
                let (t,s)=events[next].clone();
                let mut p=collected(s,t,None);
                p.receipt.sequence=SourceSequence(next as u64+1);
                let record=HelperToCore::Input(p);
                for lane in &mut lanes {lane.accept(&record,origin);}
                next+=1;
            }
            for lane in &mut lanes {
                for producer in Producer::ALL {
                    lane.accept(&HelperToCore::Progress(ProducerProgress{
                        producer,before_qpc:QpcTick(at)}),origin);
                }
                lane.drain(||at,&mut stats,0,200_000);
            }
        }
        let [a,b,c,control]=lanes;
        assert_eq!(a.rows.len(),pairs+4);
        assert_eq!(a.rows,b.rows);
        assert_eq!(a.rows,c.rows);
        assert_eq!(b.m.wheel_counts[0],usize::from(pairs==1));
        assert_eq!(a.m.wheel_counts,[0,0,1,0]);
        assert_eq!(c.m.wheel_counts,[usize::from(pairs==1),usize::from(pairs==2),0,0]);
        for kind in ["key","button"] {
            assert_eq!(wheel_waits(&a,&control,kind).blocked,vec![18_000]);
            assert_eq!(wheel_waits(&b,&control,kind).blocked.len(),usize::from(pairs==2));
            assert!(wheel_waits(&c,&control,kind).blocked.is_empty());
        }
        wheel_comparison("wheel_synthetic",[&a,&b,&c],&mut stats,&control);
        super::super::input::compare_native_gate("wheel_synthetic",a.replay,b.replay,c.replay,200_000,true,false);
    }
}
