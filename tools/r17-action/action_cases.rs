mod action_matrix {
use super::*;
use crate::capture::input::{ControlChords,ControlNotice};
use crate::platform::windows::context::tests::visit;
use ControlDisposition::{Application as App, Recorder as Rec};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Mode { Current, FastGate, FastControl, Both }
use Mode::*;
const MODES:[Mode;4]=[Current,FastGate,FastControl,Both];
impl Mode {
    fn fast(self)->bool { matches!(self,FastGate|Both) }
    fn action(self)->bool { matches!(self,FastControl|Both) }
    fn setup(self)->(ControlChords,Gate) {
        let mut c=ControlChords::new([0x78,0x79,0x7a,0x7b]);
        c.by_action=self.action();
        let mut g=Gate::new(vec![]);
        g.by_evidence=self.fast();
        (c,g)
    }
}
struct Focus { v:Visit, result:ReceiptFocus, native_ok:bool, ime_ready:bool }
impl Focus {
    fn stable()->Self {
        let v=visit(1,10,7,0);
        Self{v,result:ReceiptFocus::Classified(v,TextTarget::NonText,Some(QpcTick(0))),native_ok:true,ime_ready:true}
    }
}
impl ActionFocus for Focus {
    fn hook_receipt(&self,_:QpcTick,_:ActionClock)->HookReceipt { HookReceipt::Covered(self.v) }
    fn approve_receipt(&mut self,p:ForegroundAtReceipt,_:QpcTick,_:QpcTick)->Option<ReceiptFocus> {
        (p==self.v.receipt_proof()).then_some(self.result)
    }
    fn ime_for_key(&mut self,_:Visit,_:ActionRequest,_:QpcTick,_:ActionDuration,_:ActionDuration)->Option<ImeState>{
        self.ime_ready.then_some(ImeState::Composing)
    }
    fn confirm_focus(&self,_:Visit)->bool { self.native_ok }
}
fn sync()->HeldSynchronization { HeldSynchronization { modifiers:0,physical_buttons:0,swapped:false,caps_lock:false,keys:[0;4] } }
fn physical()->PhysicalHeld {
    let mut h=PhysicalHeld::default();
    assert!(h.synchronize(sync()).is_empty());
    h
}
fn sample(ch:char)->InputSample {
    let up=ch.is_uppercase() as u16;
    match ch.to_ascii_lowercase() {
        'c'=>raw_key(0xa2,0x1d,up), 'a'=>raw_key(0xa4,0x38,up),
        's'=>raw_key(0xa0,0x2a,up), 'k'=>raw_key(0x43,0x2e,up),
        'f'=>raw_key(0x7b,0x58,up),
        'x'..='z'=>{let n=ch.to_ascii_lowercase() as u16 - 'x' as u16;raw_key(0x78+n,[0x43,0x44,0x57][n as usize],up)},
        'g'=>hook_key(0xa2,0x21d,128*u32::from(up)),
        'r'=>hook_key(0xa5,0x38,1+128*u32::from(up)),
        x=>{
            let mut p=raw_pointer();
            match x {
                'b'=>p.button_flags=1+up,
                'w'=>{p.button_flags=0x400;p.button_data=120;}
                'm'=>p.x=1,
                _=>panic!("input {ch}"),
            }
            InputSample::RawPointer(p)
        }
    }
}
#[derive(Default,Debug)]
struct Trace {
    classified:Vec<ControlDisposition>, control_us:Vec<i64>, gate_us:Vec<i64>,
    rows:Vec<(SessionTimeUs,Value)>, openings:Vec<i64>, boundary:Vec<i64>,
}
fn drive(mode:Mode,case:&str,seq:&[(i64,char)],notice:Option<(i64,i64)>)->Trace {
    let (mut c,mut gate)=mode.setup();
    let mut h=physical();
    let mut ctx=Focus::stable();
    let proof=ctx.v.receipt_proof();
    let geo=GeometryId{monitor:MonitorId(1),epoch:GeometryEpoch(1)};
    let (mut lanes,_journal)=still_rows::StillJournal::new(2,Default::default());
    let (tx,mut owner)=stills::Stills::new(lanes.pop().unwrap(),Default::default());
    let mut requests=ProvisionalRequests::new(BTreeMap::from([(geo.monitor,tx)]),lanes.pop().unwrap());
    let mut out=Trace::default();
    let mut ticks=BTreeSet::new();
    for &(at,_) in seq {
        for d in [0,70_000,100_000,120_000,200_000,500_000] { ticks.insert(at+d); }
    }
    if let Some((_,at))=notice { ticks.extend([at,at+70_000]); }
    let mut issued=0;
    for t in ticks {
        let now=SessionTimeUs(t);
        let before=Some(SessionTimeUs(t+1));
        for (i,&(at,ch)) in seq.iter().enumerate().filter(|(_,pair)|pair.0==t) {
            let mut packet=collected(sample(ch),at,Some((at/1000) as u32));
            packet.foreground_at_receipt=Some(proof);
            let mut first=pending(packet);
            first.geometry=Evidence::Observed(geo);
            first.monitor=Evidence::Observed(geo.monitor);
            if let Action::Button{down,..}|Action::Key(Key{down,..})=first.action {
                let id=ObservationId((i+1) as _);
                first.observation=Some(id);
                requests.stage(ProvisionalInputChange::Opened(ProvisionalInputObservation {
                    id, admission:first.admission,time:first.time,
                    kind:if down {ProvisionalInputKind::PreAction}else{ProvisionalInputKind::Next},
                    geometry:first.geometry,device:Some(DeviceId(1)),foreground_at_receipt:Some(proof)
                }),None,&[]);
            }
            let hook=match ch {
                'm'=>Some(hook_pointer(0x200,0)),
                'b'=>Some(hook_pointer(0x201,0)),
                'B'=>Some(hook_pointer(0x202,0)),
                'w'=>Some(hook_pointer(0x20a,120<<16)),
                _=>None,
            };
            let partners=hook.into_iter().map(|s|{
                let mut witness=pending(collected(s,at,None));
                witness.geometry=first.geometry;
                witness.monitor=first.monitor;
                witness
            }).collect::<Vec<_>>();
            let correlation=if partners.is_empty(){Correlation::Unmatched}else{Correlation::Matched};
            let input=h.observe(NormalizedInput::new(CorrelatedInput { first,partners,correlation,
                promotion:None,cluster:None,absorbed:vec![] },false,|_,_|None));
            if case=="altgr" && ch=='k' {assert!(input.held.alt_gr);}
            assert!(c.stage(input).is_none());
        }
        if let Some((key,delivery))=notice && delivery==t {
            let trigger=seq.iter().find(|e|e.0==key).unwrap().1;
            let vk=match trigger {'x'=>0x78,'y'=>0x79,'z'=>0x7a,_=>0x7b};
            c.confirm(ControlNotice{virtual_key:vk,message_tick:crate::protocol::MessageTickMs((key/1000) as u32)},SessionTimeUs(delivery));
        }
        c.progress(before.unwrap());
        for item in c.release(before,now,false) {
            let stamp=item.input.receipt().0;
            assert_eq!(stamp,seq[out.classified.len()].0);
            out.control_us.push(t-stamp);
            out.classified.push(item.disposition);
            if let Some(b)=item.boundary {
                gate.boundary(item.input.receipt(),HeldBoundary::RecorderControl,Selection::Modifiers(b.modifiers),&mut requests);
            }
            gate.push(item,&mut requests);
        }
        while let Some(at)=gate.first_slot() {
            let Front::Publish{approval,ime,..}=gate.decide_front(&mut ctx,receipt(t),now,at,false) else {break};
            let item=match gate.slots.pop_front().unwrap() {
                Slot::Input(x)=>x,
                Slot::Boundary{kind,selection,at}=>{
                    if let Selection::Modifiers(bits)=selection {gate.modifier_knowledge.conceal(bits);}
                    for edge in gate.held.close(kind,|id|selection.contains(id)) {
                        out.rows.push((at,held_row(edge,receipt(t))));
                        out.boundary.push(at.0);
                    }
                    continue;
                }
                _=>unreachable!()
            };
            assert_eq!(at.0,seq[issued].0);
            issued+=1;
            out.gate_us.push(t-at.0);
            let input=item.input;
            let Ok((p,focus))=approval else {
                assert_ne!(item.disposition,App);
                requests.retire_except(&input,None);
                continue;
            };
            assert_eq!(item.disposition,App);
            let mut draft=match input.first().action {
                Action::Key(k)=>{
                    let target=action_target(focus,receipt(t),SessionTimeUs(at.0+MAX_WAIT_US),&ctx);
                    assert_eq!(target,TextTarget::NonText);
                    gate.key_draft(&input,k,p,VisitKey{proof:p,generation:focus.generation()},target,ime,
                        |_|panic!("unexpected composition")).ok().flatten().expect("key")
                }
                Action::Button{logical,down,..}=>gate.button_draft(&input,logical,down,false,None),
                Action::Motion(_)=>gate.motion_row(&input,p,VisitKey{proof:p,generation:focus.generation()},&mut requests).expect("matched move"),
                Action::Wheel{axis,value}=>RowDraft::new(json!({"kind":"scroll","axis":axis,"wheel":value,
                    "raw_wheel":input.normalized.pointer.as_ref().map(|p|p.raw_wheel),
                    "hook_wheel":input.normalized.pointer.as_ref().map(|p|p.hook_wheel)}),input.first()),
                Action::AltGrCompanion=>continue,
                _=>unreachable!()
            };
            assert!(gate.decorate(&mut draft.row,&input,None,draft.publish_edge,p,None,None,None,receipt(t)).is_ok());
            if let Some(m)=draft.modifier_knowledge {gate.modifier_knowledge=m;}
            if let Some(edge)=input.edge {
                let first=input.first();
                if draft.permit_observation {
                    let kind=if edge.down {ProvisionalInputKind::PreAction}else{ProvisionalInputKind::Next};
                    let chosen=requests.choose(&input,first.geometry,p,kind);
                    assert!(chosen.is_some() && chosen==first.observation);
                    requests.retire_except(&input,chosen);
                    let linked=requests.complete_action(chosen,first.geometry,Some(geo.monitor),p,Some(DeviceId(1)),
                        first.time,kind,first.admission,matched_hardware_down(&input,p)).is_some();
                    let opening=owner.take_test_opening();
                    assert_eq!(linked,opening.is_some());
                    if let Some(item)=opening {assert_eq!(item.time,first.time);out.openings.push(at.0);}
                } else {requests.retire_except(&input,None);}
                if draft.publish_edge {gate.held.published(edge);}
            }
            out.rows.push((at,draft.row));
        }
    }
    eprintln!("PERF_LAST phase=action scope=synthetic case={case} mode={mode:?} notice={notice:?} classes={:?} control_us={:?} receipt_to_gate_us={:?} openings={:?} closed={:?}",out.classified,out.control_us,out.gate_us,out.openings,out.boundary);
    assert_eq!(issued,seq.len());
    assert!(gate.slots.is_empty());
    assert!(out.rows.windows(2).all(|p|p[0].0<=p[1].0));
    assert_eq!(gate.held.modifiers_and_buttons(),(0,0));
    assert!(crate::package::check_input_pairs(&out.rows),"{case} {mode:?} {:?}",out.rows);
    out
}

fn sequence(s:&str)->Vec<(i64,char)> {
    s.chars().enumerate().map(|(i,ch)|(i as i64*1000,ch)).collect()
}
fn compare(case:&str,seq:&[(i64,char)],notice:Option<(i64,i64)>,same:bool)->[Trace;4] {
    let traces=MODES.map(|mode|drive(mode,case,seq,notice));
    for (i,x) in traces.iter().enumerate() {
        let equal=|b:&Trace|x.classified==b.classified && x.rows==b.rows && x.openings==b.openings && x.boundary==b.boundary;
        eprintln!("PERF_LAST phase=action_eq case={case} mode={:?} equivalent={} notice={notice:?}",MODES[i],equal(&traces[0]));
        assert!(equal(&traces[i&2]),"Gate alone changed stable output {case}");
        if same {assert!(equal(&traces[0]),"{case} {:?}",MODES[i]);}
        assert!(x.control_us.iter().zip(&x.gate_us).all(|(&c,&g)|0<=c && c<=g));
    }
    traces
}
#[test]
fn r17_action_ordinary() {
    for (case,s) in [("key","kK"),("ctrl_c","ckKC"),("repeat","ckkkKC"),("click","cbBC"),
        ("wheel","cwC"),("motion","cmC"),("tap","cC"),("alt","aA"),("fn","fF"),
        ("ctrl_fn","cfFC"),("shift","csafFASC"),("altgr","grkKRG"),("fifo","ckKCwbB")] {
        let seq=sequence(s);
        let x=compare(case,&seq,None,true);
        assert!(x[3].classified.iter().all(|&d|d==App));
        assert_eq!(*x[3].gate_us.last().unwrap(),0);
        if matches!(case,"ctrl_c"|"click"|"wheel"|"motion") {
            assert_eq!(x[3].gate_us[1],0);
            assert_eq!(x[3].gate_us[0],1000);
        }
        if case=="repeat" {assert!(!x[3].openings.contains(&2000) && !x[3].openings.contains(&3000));}
        if matches!(case,"ctrl_c"|"click") {assert!(x[3].openings.contains(&1000));}
        if case=="key" {
            assert_eq!(x[0].gate_us,[100_000,100_000]);
            assert_eq!(x[1].gate_us,[0,0]);
        }
    }
}
#[test]
fn r17_action_commands() {
    for (case,s,key) in [("start","caxXAC",2000),("pause","cayYAC",2000),("checkpoint","cazZAC",2000),("chord","cafFAC",2000),("reverse","acfFCA",2000),
        ("used","ckKafFAC",4000),("held_repeat","cafffFAC",2000)] {
        let seq=sequence(s);
        for lag in [Some(0),Some(1),Some(16_000),Some(69_999),Some(70_000),Some(70_001),Some(200_000),None] {
            let notice=lag.map(|l|(key,key+l));
            let x=compare(case,&seq,notice,lag==Some(0) && case!="held_repeat");
            let start=if case=="used"{3}else{0};
            assert!(x[3].classified[..start].iter().all(|&d|d==App));
            assert!(x[3].classified[start..].iter().all(|&d|d==Rec));
            assert_eq!(x[3].gate_us[(key/1000) as usize],0);
            assert_eq!(x[3].boundary.len(),usize::from(case=="used"));
            assert!(x[3].openings.iter().all(|&t|t<key));
            if start==0 {assert!(x[3].rows.is_empty());}
        }
    }
}
#[test]
fn r17_action_hold_motion() {
    for hold in [119_999,120_000,120_001,900_000,5_000_000] {
        let tap=compare("held_tap",&[(0,'c'),(hold,'C')],None,true);
        assert_eq!(tap[3].gate_us,[hold,0]);
        for motion in [false,true] {
            let mut s=vec![(0,'c')];
            if motion {s.extend([(500,'m'),(hold-1,'m')]);}
            s.extend([(hold,'a'),(hold+1000,'f'),(hold+2000,'F'),(hold+3000,'A'),(hold+4000,'C')]);
            let x=compare(if motion {"motion_chord"} else {"long_chord"},&s,Some((hold+1000,hold+1000)),false);
            if motion {
                assert_eq!(&x[3].gate_us[..3],&[500,0,0]);
                assert_eq!(x[3].boundary,[hold+1000]);
            } else {
                assert!(x[3].rows.is_empty());
                assert_eq!(x[3].gate_us[0],hold+1000);
            }
        }
    }
}
fn focus_front(mode:Mode,ctx:&Focus)->Gate {
    let (mut c,mut gate)=mode.setup();
    let mut packet=collected(sample('k'),1000,None);
    packet.foreground_at_receipt=Some(ctx.v.receipt_proof());
    assert!(c.stage(observe_packet(&mut physical(),packet)).is_none());
    let item=c.release(Some(SessionTimeUs(1001)),SessionTimeUs(1000),false).next().unwrap();
    gate.slots.push_back(Slot::Input(item));
    gate
}
fn decide(g:&Gate,f:&mut Focus,t:i64,closing:bool)->Option<(TextTarget,ImeState)> {
    let now=1000+t;
    match g.decide_front(f,receipt(now),SessionTimeUs(now),SessionTimeUs(1000),closing) {
        Front::Wait=>None,
        Front::Publish{approval,ime,..}=>{
            let (_,focus)=approval.ok().expect("approved visit");
            Some((action_target(focus,receipt(now),SessionTimeUs(501_000),f),ime))
        }
    }
}
#[test]
fn r17_action_focus_and_ime() {
    for mode in MODES {
        let mut f=Focus::stable();
        let g=focus_front(mode,&f);
        let floor=if mode.fast(){0}else{100_000};
        for ready in [0,1,99_999,100_000,100_001,499_999,500_000,500_001] {
            for target in [TextTarget::NonText,TextTarget::Password,TextTarget::Editable,TextTarget::TypingUnknown,TextTarget::PossiblySensitive] {
                let mut times=[0,ready,100_000,500_000];times.sort();
                let (t,out)=times.into_iter().find_map(|t|{
                    f.result=if t<ready{ReceiptFocus::Pending(f.v)}else{ReceiptFocus::Classified(f.v,target,Some(QpcTick(1000+ready)))};
                    decide(&g,&mut f,t,false).map(|p|(t,p.0))
                }).unwrap();
                assert_eq!(t,ready.clamp(floor,500_000));
                assert_eq!(out,if ready>500_000{TextTarget::PossiblySensitive}else{target});
            }
            f.result=ReceiptFocus::Classified(f.v,TextTarget::Editable,Some(QpcTick(0)));
            let mut times=[0,ready,100_000,500_000];times.sort();
            let (t,state)=times.into_iter().find_map(|t|{
                f.ime_ready=t>=ready;
                decide(&g,&mut f,t,false).map(|p|(t,p.1))
            }).unwrap();
            assert_eq!(t,ready.clamp(floor,500_000));
            assert_eq!(state,if t==500_000{ImeState::Unknown}else{ImeState::Composing});
            f.ime_ready=true;
            let at=SessionTimeUs(1000);
            for prefix in [None,Some(at),Some(SessionTimeUs(1001))] {
                let certified=prefix.is_some_and(|p|p>at);
                assert_eq!(g.wait_commit(ready,prefix,at,false),ready<500_000 && (!certified || ready<floor));
                assert!(!g.wait_commit(ready,prefix,at,true));
            }
            eprintln!("PERF_LAST phase=action_ime scope=model mode={mode:?} ready_us={ready} key_gate_us={t} certified_commit_wait={}",g.wait_commit(ready,Some(SessionTimeUs(1001)),at,false));
        }
    }
}
#[test]
fn r17_action_focus_switch() {
    for mode in MODES {
        for change in [-1,0,1,99_999,100_001] {
            for same_hwnd in [false,true] {
                for lag in [0,1,50_000,100_000,100_002] {
                    let mut f=Focus::stable();
                    let g=focus_front(mode,&f);
                    let t=if mode.fast(){0}else{100_000};
                    let notified=change+lag<=t;
                    f.native_ok=same_hwnd || change>t;
                    if notified {
                        f.result=if change<=0 {ReceiptFocus::Classified(f.v,TextTarget::Password,Some(QpcTick(1000+change+lag)))}
                            else {ReceiptFocus::Historical(f.v)};
                    }
                    let out=decide(&g,&mut f,t,false).unwrap().0;
                    let public=out==TextTarget::NonText;
                    let stale=public && change<=0;
                    assert_eq!(stale,change<=0 && same_hwnd && !notified);
                    assert_eq!(public,!notified && f.native_ok);
                    eprintln!("PERF_LAST phase=action_switch scope=scripted mode={mode:?} change_us={change} notification_lag_us={lag} same_hwnd={same_hwnd} decision_us={t} public={public} stale={stale}");
                }
            }
        }
    }
}
#[test]
fn r17_action_pause_resume_stop() {
    for mode in MODES {
        let (mut c,mut gate)=mode.setup();
        let mut h=physical();
        for (start,kind) in [(0,HeldBoundary::Pause),(300_000,HeldBoundary::Stop)] {
            let mut p=collected(sample('k'),start,None);
            p.foreground_at_receipt=Some(Focus::stable().v.receipt_proof());
            assert!(c.stage(observe_packet(&mut h,p)).is_none());
            let cut=SessionTimeUs(start+150_000);
            c.progress(cut);
            let item=c.release(Some(cut),cut,false).next().unwrap();
            assert_eq!(item.disposition,App);
            gate.held.published(item.input.edge.unwrap());
            assert!(c.stage(observe_packet(&mut h,collected(sample('c'),cut.0-1,None))).is_none());
            let end=c.release(Some(cut),cut,true).map(|x|x.disposition).collect::<Vec<_>>();
            assert_eq!(end,[ControlDisposition::Uncertain]);
            c.close_interval(cut);
            h.invalidate();
            let closed=gate.held.close(kind,|_|true);
            assert_eq!(closed.len(),1);
            assert!(!closed[0].edge.down);
            let mut f=Focus::stable();
            f.result=ReceiptFocus::Pending(f.v);
            let g=focus_front(mode,&f);
            assert_eq!(decide(&g,&mut f,0,true).unwrap().0,TextTarget::PossiblySensitive);
            if kind==HeldBoundary::Pause {
                c.reopen(true);
                let mut state=sync();
                state.modifiers=modifier_bit(crate::capture::input::Modifier::LeftCtrl)|modifier_bit(crate::capture::input::Modifier::LeftAlt);
                assert_eq!(c.omitted_from_sync(state),state.modifiers);
                let _=h.synchronize(sync());
                c.close_interval(SessionTimeUs(200_000));
                c.reopen(false);
            }
        }
    }
}
}
