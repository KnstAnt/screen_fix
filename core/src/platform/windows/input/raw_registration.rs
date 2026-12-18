//! Compare Gate and Stills output with the retained matching baselines.
use super::*;
use crate::{capture::input::{InputMatcher, InputStep},protocol::{PhysicalPoint,SourceSequence}};

const T: i64 = 100_000;
const W: i64 = 20_000;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Path { Current, Pair, Joint }

#[derive(Clone,Default,Debug,PartialEq)]
struct Output {
    rows: Vec<(SessionTimeUs,Value)>,
    // Physical and published modifiers/buttons, plus physical repeat evidence.
    held: Vec<(u8,u8,(u8,u8),Evidence<bool>)>,
    openings: Vec<(SessionTimeUs,ProvisionalInputKind)>,
    denied: Vec<SessionTimeUs>,
    pairs_ok: bool,
}

#[derive(Default,Debug)]
struct Trace {
    output: Output,
    // Modeled time relative to T.
    raw_staged: Vec<i64>,
    decided: Vec<i64>,
    published: Vec<i64>,
}

fn simulate(path: Path, events: &[(i64,InputSample)], gate_us: i64, ban: Option<(i64,i64)>,
    periodic: bool) -> Trace {
    let mut m=if path==Path::Joint {InputMatcher::new()}else{InputMatcher::reference()};
    if path==Path::Pair {m.probe_wait=Some((W,0));}
    simulate_matcher(m,path,events,gate_us,ban,periodic)
}

fn simulate_matcher(mut m: InputMatcher, path:Path, events:&[(i64,InputSample)], gate_us:i64,
    ban:Option<(i64,i64)>, periodic:bool)->Trace {
    let proof=ForegroundAtReceipt {window:WindowId(1),focus:None,
        process:ProcessInstance {pid:NonZeroU32::MIN,creation_filetime:1}};
    let target=GeometryId {monitor:MonitorId(1),epoch:GeometryEpoch(1)};
    let route=(Evidence::Observed(target.monitor),Evidence::Observed(target));
    let (mut lanes,_journal)=still_rows::StillJournal::new(2,Default::default());
    let (tx,mut owner)=stills::Stills::new(lanes.pop().unwrap(),Default::default());
    let mut requests=ProvisionalRequests::new(BTreeMap::from([(target.monitor,tx)]),lanes.pop().unwrap());
    let mut gate=Gate::new(Vec::new());
    let mut physical=PhysicalHeld::default();
    assert!(physical.synchronize(HeldSynchronization {modifiers:0,physical_buttons:0,swapped:false,
        caps_lock:false,keys:[0;4]}).is_empty());
    let mut trace=Trace::default();
    let mut events=events.to_vec();
    events.sort_by_key(|e|e.0);
    let mut ticks: Vec<_>=events.iter().flat_map(|(t,_)| [*t,*t+W]).collect();
    ticks.push(gate_us);
    if periodic {
        let until=*ticks.iter().max().unwrap()+25_000;
        for period in [12_000,12_500] {
            let mut tick=((T+period-1)/period)*period-T;
            while tick<=until {ticks.push(tick); tick+=period;}
        }
    }
    ticks.sort_unstable();
    ticks.dedup();
    let mut seen=vec![false;events.len()];
    let mut pending=Vec::<HeldInput>::new();
    let mut next=0;
    for now in ticks {
        let before=next;
        while next<events.len() && events[next].0<=now {
            let (dt,sample)=&events[next];
            let raw=matches!(sample,InputSample::RawKey(_)|InputSample::RawPointer(_));
            let mut packet=collected((*sample).clone(),T+*dt,None);
            packet.receipt.sequence=SourceSequence(next as u64+1);
            if raw {packet.foreground_at_receipt=Some(proof);}
            if matches!(sample,InputSample::RawPointer(_)) {
                packet.position_at_receipt=Some(PhysicalPoint{x:800,y:300});
            }
            let time=RecordTime {recv_t_us:SessionTimeUs(T+*dt),source_t_us:None,
                source_uncertainty_us:None,coarse:None};
            m.push(packet,AdmissionEpoch(1),time,None,|_|None,|_|route,route,|change| {
                requests.stage(change,None,&[]);
                if raw {
                    trace.raw_staged.push(now);
                }
            }).unwrap();
            next+=1;
        }
        let bound=SessionTimeUs(T+now+1);
        for p in Producer::ALL {
            if periodic {
                let period=if matches!(p,Producer::KeyboardHook|Producer::PointerHook) {12_000} else {12_500};
                if path==Path::Joint && before!=next {m.progress(p,bound);}
                else if (T+now)%period==0 {m.progress(p,SessionTimeUs(T+now));}
            } else {m.progress(p,bound);}
        }
        while let Some(step)=m.ready(bound) {
            let InputStep::Record(row)=step else {panic!("unexpected step")};
            for slot in row.records() {
                let i=slot.packet.receipt.sequence.0 as usize-1;
                assert!(!std::mem::replace(&mut seen[i],true));
            }
            trace.decided.push(now);
            requests.resolve_records(&row.absorbed);
            pending.push(physical.observe(NormalizedInput::new(row,false,|_,_|None)));
        }
        if now<gate_us {continue;}
        for input in pending.drain(..) {
            let at=input.receipt();
            let forbidden=input.normalized.correlated.slots().any(|s| {
                let dt=s.time.recv_t_us.0-T;
                ban.is_some_and(|(lo,hi)|lo<=dt && dt<hi)
            });
            if forbidden {
                gate.suppress_input(input,SuppressionClass::NotApproved,false,at,
                    |t|trace.output.denied.push(t),&mut requests);
                assert!(owner.take_test_opening().is_none());
                continue;
            }
            emit_fixture(input, proof, T+now, &mut gate, &mut requests, &mut owner, &mut trace.output);
            trace.published.push(now);
        }
    }
    assert!(pending.is_empty() && seen.into_iter().all(|v|v));
    assert!(trace.output.rows.windows(2).all(|p|p[0].0<=p[1].0));
    trace.output.pairs_ok=crate::package::check_input_pairs(&trace.output.rows);
    trace
}

fn pair(c: Control, down: bool, raw: i64, hook: i64) -> [(i64,InputSample);2] {
    let (r,h)=packets(c,down);
    [(raw,r),(hook,h)]
}

#[test]
fn r17_joint_gate_repeat_and_scope() {
    for c in [Control::Mouse,Control::Key,Control::Shift,Control::Ctrl] {
        for reverse in [false,true] {
            let mut events=Vec::new();
            for (i,d) in [true,true,false,true,false].into_iter().enumerate() {
                let t=i as i64*40_000;
                let (r,h)=if reverse {(t+100,t)} else {(t,t+100)};
                events.extend(pair(c,d,r,h));
            }
            for ready in [0,5_000,200_000] {
                let a=simulate(Path::Current,&events,ready,None,true);
                let b=simulate(Path::Pair,&events,ready,None,true);
                let j=simulate(Path::Joint,&events,ready,None,true);
                assert_eq!(a.output,b.output);
                assert_eq!(a.output,j.output);
                assert!(j.output.pairs_ok);
                assert_eq!(j.output.rows.len(),5);
                assert_eq!(j.published[0],ready.max(100));
                eprintln!("PERF_LAST phase=joint_gate modeled=true control={c:?} reverse={reverse} gate_us={ready} baseline_us={} early_us={} joint_us={} equivalent=true",a.published[0],b.published[0],j.published[0]);
            }
        }
        let mut events=pair(c,true,0,100).to_vec();
        events.extend(pair(c,false,40_100,40_000));
        for ban in [(0,101),(100,101),(101,102)] {
            let a=simulate(Path::Current,&events,0,Some(ban),true);
            let j=simulate(Path::Joint,&events,0,Some(ban),true);
            assert_eq!(a.output,j.output);
            if ban.0<=100 {assert!(j.output.openings.iter().all(|o|o.1!=ProvisionalInputKind::PreAction));}
        }
    }
}

// Shared downstream fixture, executed outside the native timing window.
fn emit_fixture(input:HeldInput, proof:ForegroundAtReceipt, tick:i64, gate:&mut Gate,
    requests:&mut ProvisionalRequests, owner:&mut stills::Stills, out:&mut Output) {
    let first=input.first();
    let at=input.receipt();
    let edge=input.edge;
    let mut draft=match first.action {
        Action::Button{logical,down,..}=>gate.button_draft(&input,logical,down,false,None),
        Action::Key(key)=>gate.key_draft(&input,key,proof,
            VisitKey{proof,generation:Some(FocusGeneration(1))},TextTarget::NonText,ImeState::Unknown,
            |_|panic!("unexpected IME")).ok().flatten().expect("non-text key"),
        Action::Wheel{axis,value}=>{
            let pointer=input.normalized.pointer;
            RowDraft::new(json!({"kind":"scroll","axis":axis,"wheel":value,
                "raw_wheel":pointer.as_ref().map(|p|p.raw_wheel),
                "hook_wheel":pointer.as_ref().map(|p|p.hook_wheel)}),first)
        }
        _=>unreachable!(),
    };
    for closed in gate.held.finish_suppression() {
        out.rows.push((at,held_row(closed,receipt(tick))));
    }
    let stamped=gate.decorate(&mut draft.row,&input,draft.source_time,draft.publish_edge,
        proof,None,None,None,receipt(tick)).unwrap_or_else(|_|panic!("decorate"));
    assert_eq!(stamped.recv_t_us,at);
    let pointer=input.normalized.pointer;
    let geometry=pointer.map_or(first.geometry,|p|p.points.geometry);
    let monitor=pointer.map_or(first.monitor,|p|p.points.monitor).observed();
    let kind=match first.action {
        Action::Wheel{axis,..}=>ProvisionalInputKind::Scroll{axis},
        _ if edge.is_some_and(|e|e.down)=>ProvisionalInputKind::PreAction,
        _=>ProvisionalInputKind::Next,
    };
    let chosen=if draft.permit_observation {requests.choose(&input,geometry,proof,kind)} else {None};
    requests.retire_except(&input,chosen);
    if draft.permit_observation {
        let device=input.normalized.origin.device.observed();
        let _links=requests.complete_action(chosen,geometry,monitor,proof,device,stamped,kind,
            first.admission,matched_hardware_down(&input,proof));
    }
    if let Some(open)=owner.take_test_opening() {
        assert!(open.time.recv_t_us==at && open.kind==kind);
        out.openings.push((at,kind));
    }
    assert!(owner.take_test_opening().is_none());
    if let Some(k)=draft.modifier_knowledge {gate.modifier_knowledge=k;}
    if draft.publish_edge && let Some(e)=edge {gate.held.published(e);}
    out.held.push((input.held.modifiers,input.held.buttons,
        gate.held.modifiers_and_buttons(),input.repeat));
    out.rows.push((at,draft.row));
}

#[cfg(feature="dev-log")]
fn replay_native(steps:Vec<InputStep>,end:i64)->Output {
    let proof=ForegroundAtReceipt {window:WindowId(1),focus:None,
        process:ProcessInstance {pid:NonZeroU32::MIN,creation_filetime:1}};
    let target=GeometryId {monitor:MonitorId(1),epoch:GeometryEpoch(1)};
    let (mut lanes,_journal)=still_rows::StillJournal::new(2,Default::default());
    let (tx,mut owner)=stills::Stills::new(lanes.pop().unwrap(),Default::default());
    let mut requests=ProvisionalRequests::new(BTreeMap::from([(target.monitor,tx)]),lanes.pop().unwrap());
    let mut gate=Gate::new(Vec::new());
    let mut physical=PhysicalHeld::default();
    let _=physical.synchronize(HeldSynchronization {modifiers:0,physical_buttons:0,swapped:false,
        caps_lock:false,keys:[0;4]});
    let mut out=Output::default();
    for step in steps {
        let mut row=match step {
            InputStep::DeviceRemoved{id,at}=>{
                physical.remove(id);
                for e in gate.held.close(HeldBoundary::DeviceRemoved,|h|h.device==Some(id)) {
                    out.rows.push((at,held_row(e,receipt(at.0))));
                }
                continue;
            }
            InputStep::Record(row)=>row,
            _=>unreachable!(),
        };
        // Keep the exact decision, provider, IDs and receipt times. Supply one
        // approved non-text visit and display, as in the synthetic tests.
        for slot in std::iter::once(&mut row.first).chain(row.partners.iter_mut()) {
            slot.geometry=Evidence::Observed(target);
            slot.monitor=Evidence::Observed(target.monitor);
            let raw=slot.packet.sample.producer().raw_input();
            let packet=std::sync::Arc::make_mut(&mut slot.packet);
            packet.foreground_at_receipt=raw.then_some(proof);
            let device=match packet.sample {
                InputSample::RawKey(k)=>k.device,
                InputSample::RawPointer(p)=>p.device,
                _=>None,
            };
            let kind=match slot.action {
                Action::Wheel{axis,..}=>ProvisionalInputKind::Scroll{axis},
                Action::Key(Key{down:true,..})|Action::Button{down:true,..}=>ProvisionalInputKind::PreAction,
                _=>ProvisionalInputKind::Next,
            };
            if let Some(id)=slot.observation {
                requests.stage(ProvisionalInputChange::Opened(ProvisionalInputObservation {
                    id,admission:slot.admission,time:slot.time,kind,geometry:slot.geometry,device,
                    foreground_at_receipt:packet.foreground_at_receipt,
                }),None,&[]);
            }
        }
        let tick=row.first.time.recv_t_us.0;
        let input=physical.observe(NormalizedInput::new(row,false,|_,_|None));
        emit_fixture(input,proof,tick,&mut gate,&mut requests,&mut owner,&mut out);
    }
    for e in gate.held.close(HeldBoundary::Stop,|_|true) {
        out.rows.push((SessionTimeUs(end),held_row(e,receipt(end))));
    }
    out.pairs_ok=crate::package::check_input_pairs(&out.rows);
    out
}

#[cfg(feature="dev-log")]
pub(in crate::platform::windows) fn compare_native_gate(feed:&str,left:Vec<InputStep>,right:Vec<InputStep>,third:Vec<InputStep>,end:i64,wheel:bool,sequence:bool) {
    let a=replay_native(left,end);
    let b=replay_native(right,end);
    let c=replay_native(third,end);
    if sequence {
        compare_outputs(feed,"multi_separate",a.clone(),b.clone());
        compare_outputs(feed,"multi_sequence",a,c.clone());
        compare_outputs(feed,"separate_sequence",b,c);
        return;
    }
    if wheel {
        let equal=a==b && a==c;
        let paired=a.pairs_ok && b.pairs_ok && c.pairs_ok;
        if feed=="wheel_synthetic" {assert!(equal && paired);}
        eprintln!("PERF_LAST phase=wheel_gate feed={feed} equivalent={equal} all_gate3={paired}");
        compare_outputs(feed,"waiting_single",a.clone(),b.clone());
        compare_outputs(feed,"waiting_multi",a,c.clone());
        compare_outputs(feed,"single_multi",b,c);
        return;
    }
    if feed=="synthetic" {
        assert!(a.pairs_ok && b.pairs_ok && c.pairs_ok);
        assert!(a.held==b.held && a.openings==b.openings && b==c);
    }
    compare_outputs(feed,"legacy_shipping",a,c.clone());
    compare_outputs(feed,"joint_shipping",b,c);
}

#[cfg(feature="dev-log")]
fn compare_outputs(feed:&str,comparison:&str,mut a:Output,mut b:Output) {
    let pre=|o:&Output|o.openings.iter().filter(|x|x.1==ProvisionalInputKind::PreAction).map(|x|x.0).collect::<Vec<_>>();
    let (pa,pb)=(pre(&a),pre(&b));
    let full=a.rows==b.rows;
    let origins_eq=a.rows.iter().map(|(at,v)|(at,&v["origin"]))
        .eq(b.rows.iter().map(|(at,v)|(at,&v["origin"])));
    let wheels=|o:&Output| o.rows.iter().filter(|(_,r)|r["kind"]=="scroll").count();
    let (wa,wb)=(wheels(&a),wheels(&b));
    if pa!=pb {
        let index=(0..pa.len().max(pb.len())).find(|&i|pa.get(i)!=pb.get(i)).unwrap();
        eprintln!("PERF_LAST phase=joint_pre_diff feed={feed} comparison={comparison} first={index} reference_us={:?} candidate_us={:?}",pa.get(index).map(|t|t.0),pb.get(index).map(|t|t.0));
    }
    for o in [&mut a,&mut b] {
        for (_,v) in &mut o.rows {
            if let Some(obj)=v.as_object_mut() {
                for key in ["correlation","cluster_raw","cluster_hooks"] {obj.remove(key);}
            }
        }
    }
    eprintln!("PERF_LAST phase=joint_gate_native feed={feed} comparison={comparison} scope=nontext_fixture reference_rows={} candidate_rows={} full_eq={full} origins_eq={origins_eq} reference_scroll={wa} candidate_scroll={wb} stripped_eq={} held_repeat_eq={} openings_eq={} pre_eq={} reference_pre={} candidate_pre={} reference_gate3={} candidate_gate3={}",
        a.rows.len(),b.rows.len(),a.rows==b.rows,a.held==b.held,a.openings==b.openings,pa==pb,pa.len(),pb.len(),a.pairs_ok,b.pairs_ok);
    let mut count=0;
    for i in 0..a.rows.len().max(b.rows.len()) {
        let (x,y)=(a.rows.get(i),b.rows.get(i));
        if x==y {continue;}
        count+=1;
        if count<=8 {
            let at=|row:Option<&(SessionTimeUs,Value)>|row.map(|r|r.0.0);
            let fields:Vec<_>=["kind","repeat","held","mods","origin","device","press_unavailable","pos","pos_recv","wheel","raw_wheel","hook_wheel","axis"]
                .into_iter().filter(|&key|x.map(|r|&r.1[key])!=y.map(|r|&r.1[key])).collect();
            eprintln!("PERF_LAST phase=joint_gate_diff feed={feed} comparison={comparison} row={i} reference_us={:?} candidate_us={:?} changed_fields={fields:?}",at(x),at(y));
        }
    }
    eprintln!("PERF_LAST phase=joint_gate_diff_count feed={feed} comparison={comparison} stripped_positional={count}");
}

// Only fabricated packets reach the editable fixture. Live replay stays non-text.
#[cfg(feature="dev-log")]
#[test]
fn r17_joint_prefix_editable_and_injected() {
    use crate::protocol::ipc::FocusAtReceipt;
    let proof=ForegroundAtReceipt {window:WindowId(1),
        focus:Some(FocusAtReceipt {window:WindowId(2),thread:NonZeroU32::MIN,
            keyboard_layout:0x409,password_style:Some(false)}),
        process:ProcessInstance {pid:NonZeroU32::MIN,creation_filetime:1}};
    let target=GeometryId {monitor:MonitorId(1),epoch:GeometryEpoch(1)};
    let route=(Evidence::Observed(target.monitor),Evidence::Observed(target));
    for case in ["hardware","injected","packet","wrong_unit","no_flag","real_handle"] {
        let packet=matches!(case,"packet"|"wrong_unit"|"no_flag"|"real_handle");
        let vk=if packet {VK_PACKET}else{65};
        let unit=if packet {0x3a9}else{30};
        let mut r=raw_key(vk,unit,0);
        if !matches!(case,"hardware"|"real_handle") && let InputSample::RawKey(k)=&mut r {k.device=None;}
        let h=hook_key(u32::from(vk),u32::from(unit)+u32::from(case=="wrong_unit"),
            if matches!(case,"hardware"|"no_flag") {0}else{0x10});
        let valid=matches!(case,"packet"|"hardware"|"injected");
        for reverse in [false,true] {
            let mut reference=None;
            for mode in ["current","joint","shipping"] {
                let mut m=if mode=="shipping" {InputMatcher::new()}else{InputMatcher::reference()};
                if mode=="joint" {m.probe_joint=true; m.probe_wait=Some((W,0));}
                let mut physical=PhysicalHeld::default();
                let _=physical.synchronize(HeldSynchronization {modifiers:0,physical_buttons:0,swapped:false,
                    caps_lock:false,keys:[0;4]});
                let mut gate=Gate::new(Vec::new());
                let mut rows=Vec::new();
                let pair=if reverse {[h.clone(),r.clone()]}else{[r.clone(),h.clone()]};
                for (i,sample) in pair.into_iter().enumerate() {
                    let at=T+i as i64*100;
                    let mut p=collected(sample,at,None);
                    p.receipt.sequence=SourceSequence(i as u64+1);
                    if p.sample.producer().raw_input() {p.foreground_at_receipt=Some(proof);}
                    let time=RecordTime{recv_t_us:SessionTimeUs(at),source_t_us:None,source_uncertainty_us:None,coarse:None};
                    m.push(p,AdmissionEpoch(1),time,None,|_|None,|_|route,route,|_|{}).unwrap();
                }
                for at in [T+101,T+W+101] {
                    let bound=SessionTimeUs(at);
                    for p in Producer::ALL {m.progress(p,bound);}
                    while let Some(InputStep::Record(row))=m.ready(bound) {
                        let input=physical.observe(NormalizedInput::new(row,false,|_,_|None));
                        let Action::Key(key)=input.first().action else {panic!("expected key")};
                        let draft=gate.key_draft(&input,key,proof,
                            VisitKey{proof,generation:Some(FocusGeneration(1))},TextTarget::Editable,ImeState::Unknown,
                            |_|panic!("unexpected IME")).ok().flatten().expect("editable key");
                        let origin=input.normalized.origin.origin;
                        let corr=input.normalized.correlated.correlation;
                        let text=draft.commits.iter().filter_map(|c|c.text.as_deref()).collect::<String>();
                        if packet {
                            assert!(draft.row["raw_input"]["make_code"].is_null());
                            assert!(draft.row["keyboard_hook"]["scan_code"].is_null());
                        }
                        if valid {
                            assert_eq!(corr,Correlation::Matched);
                            assert_eq!(origin,if case=="hardware" {InputOrigin::Hardware}else{InputOrigin::Injected});
                        } else {
                            assert_ne!(corr,Correlation::Matched);
                            assert_ne!(origin,InputOrigin::Hardware);
                        }
                        if case=="packet" {assert_eq!(text,"Ω");} else {assert!(text.is_empty());}
                        rows.push((input.receipt(),origin,corr,draft.permit_observation,draft.row,
                            serde_json::to_value(&draft.commits).unwrap()));
                    }
                    if at==T+101 {assert_eq!(rows.len(),usize::from(mode!="current" && valid));}
                }
                assert_eq!(rows.len(),if valid {1}else{2});
                assert!(&*reference.get_or_insert_with(||rows.clone())==&rows);
            }
            eprintln!("PERF_LAST phase=prefix_editable case={case} reverse={reverse} equivalent=true");
        }
    }
}

#[test]
fn r17_joint_wheel_ctrl_and_approval() {
    for horizontal in [false,true] {
        for reverse in [false,true] {
            let mut events=pair(Control::Ctrl,true,0,100).to_vec();
            let mut r=raw_pointer();
            r.button_flags=if horizontal {0x800}else{0x400};
            r.button_data=(-30i16) as u16;
            let h=hook_pointer(if horizontal {0x20e}else{0x20a},u32::from(r.button_data)<<16);
            let (rt,ht)=if reverse {(2100,2000)}else{(2000,2100)};
            events.extend([(rt,InputSample::RawPointer(r)),(ht,h)]);
            events.extend(pair(Control::Mouse,true,3000,3100));
            events.extend(pair(Control::Mouse,false,26_000,26_100));
            events.extend(pair(Control::Ctrl,false,35_000,35_100));
            for ban in [None,Some((1999,2000)),Some((2000,2001)),Some((2100,2101)),Some((2101,2102))] {
                let run=|m|simulate_matcher(m,Path::Joint,&events,0,ban,false);
                let base=run(InputMatcher::wheel_baseline());
                let denied=matches!(ban,Some((2000,2001))|Some((2100,2101)));
                assert!(base.output.pairs_ok);
                assert_eq!(base.output.denied.len(),usize::from(denied));
                let scroll=base.output.rows.iter().find(|(_,v)|v["kind"]=="scroll");
                assert_eq!(scroll.is_some(),!denied);
                if let Some((at,row))=scroll {
                    assert_eq!(at.0,T+rt);
                    assert_eq!(row["mods"],json!(["ctrl_l"]));
                    assert_eq!(row["wheel"],json!(-30));
                    assert_eq!(row["raw_wheel"],row["hook_wheel"]);
                }
                for m in [InputMatcher::wheel_single(),InputMatcher::new()] {
                    let fast=run(m);
                    assert_eq!(base.output,fast.output,"reverse={reverse} horizontal={horizontal} ban={ban:?}");
                    assert_eq!(base.raw_staged,fast.raw_staged);
                    assert_eq!(base.decided[2],22_100);
                    assert_eq!(fast.decided[2],3100);
                    assert_eq!(fast.published[if denied {1}else{2}],3100);
                }
            }
        }
    }
}

#[cfg(feature = "dev-log")]
#[path = "origin_comparison.rs"]
mod origin_comparison;
