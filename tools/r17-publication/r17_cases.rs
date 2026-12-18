use crate::capture::input::{r17::Mode, PublishedHeld, HeldBoundary};
const MODES: [Mode;4] = [Mode::Current,Mode::Gate,Mode::Control,Mode::Both];

fn trial(mode: Mode) -> ControlChords {
    let mut c = ControlChords::new(KEYS);
    c.fast=mode.controls();
    c
}

#[test]
fn r17_publication_fifo() {
    // The following button down OR wheel proves ordinary use in ControlChords.
    // Move both past the prefix to measure expiry separately.
    for (case,click,wheel) in [("click",1_000i64,2_000i64),("wheel",2_000,1_000),
        ("before",119_000,120_000),("edge",120_000,121_000),("after",121_000,122_000)] {
        for mode in MODES {
            publication_fifo_case(mode,case,click,wheel);
        }
    }
}

fn publication_fifo_case(mode:Mode,case:&str,click:i64,wheel:i64) {
    let mut c=trial(mode);
    let mut physical=PhysicalHeld::default();
    let mut public=PublishedHeld::default();
    let mut fifo=VecDeque::new();
    let mut rows=Vec::new();
    let mut delays=Vec::new();
    let mut classified_up=None;
    for t in (0..=500_000i64).step_by(1000) {
        let sample=match t {
            0=>Some(hook_key(0xa2,0x1d,0)),
            10_000=>Some(hook_key(0x43,0x2e,0)),
            20_000=>Some(hook_key(0x43,0x2e,LLKHF_UP)),
            200_000=>Some(hook_key(0xa2,0x1d,LLKHF_UP)),
            now if now==200_000+click=>Some(crate::capture::input::test_support::hook_pointer(0x201,0)),
            now if now==200_000+wheel=>Some(crate::capture::input::test_support::hook_pointer(0x20a,120<<16)),
            _=>None,
        };
        if let Some(s)=sample { assert!(c.stage(observe(&mut physical,s,t,None)).is_none()); }
        c.progress(SessionTimeUs(t+1));
        if fifo.is_empty() { c.known_up(&public); }
        for item in c.release(Some(SessionTimeUs(t+1)),SessionTimeUs(t),false) {
            if item.input.receipt().0==200_000 { classified_up=Some(t-200_000); }
            fifo.push_back(item);
        }
        while let Some(head)=fifo.front() {
            let elapsed=t-head.input.receipt().0;
            if matches!(head.input.first().action,Action::Key(_)) && mode.key_wait(elapsed,false,500_000) { break; }
            let row=fifo.pop_front().unwrap();
            assert_eq!(row.disposition,Application,"{mode:?} {case}");
            let stamp=row.input.receipt().0;
            if stamp==200_000+click { assert!(matches!(row.input.first().action,Action::Button{down:true,..})); }
            if stamp==200_000+wheel { assert!(matches!(row.input.first().action,Action::Wheel{..})); }
            if let Some(edge)=row.input.edge { public.published(edge); }
            rows.push(row.input.receipt().0);
            delays.push(elapsed);
        }
    }
    let first=click.min(wheel);
    let last=click.max(wheel);
    let control_us=if mode.controls() {0} else {first.min(120_000)};
    let gate_us=if matches!(mode,Mode::Current|Mode::Control) {100_000i64} else {0};
    let up=control_us.max(gate_us);
    let expected=[gate_us.max(10_000),gate_us,gate_us,up,(up-first).max(0),(up-last).max(0)];
    eprintln!("PERF_LAST phase=publication_fifo scope=modeled mode={mode:?} case={case} classified_up_us={classified_up:?} delays_us={delays:?} expected_us={expected:?}");
    assert_eq!(rows,[0,10_000,20_000,200_000,200_000+first,200_000+last],"{mode:?} {case}");
    assert_eq!(classified_up,Some(control_us),"{mode:?} {case}");
    assert_eq!(delays,expected,"{mode:?} {case}");
    assert!(fifo.is_empty() && c.pending.is_empty());
}

#[test]
fn r17_publication_hotkeys() {
    for mode in MODES {
        for lag in [0,1,16_000,69_999,70_000,70_001] {
            let mut c=trial(mode);
            let mut h=PhysicalHeld::default();
            assert!(c.stage(observe(&mut h,hook_key(F12.into(),0x58,0),0,Some(TICK))).is_none());
            c.progress(SessionTimeUs(lag));
            let mut out=release(&mut c,Some(lag),lag);
            confirm(&mut c,0,lag);
            c.progress(SessionTimeUs(lag+1));
            out.extend(release(&mut c,Some(lag+1),lag));
            let early=!out.is_empty();
            out.extend(release(&mut c,Some(200_001),200_001));
            assert_eq!(out,if lag<=70_000 {vec![Recorder]} else {vec![Application]});
            eprintln!("PERF_LAST phase=publication_hotkey mode={mode:?} lag_us={lag} immediate_at_notice={early} result={out:?}");
        }
        // A late second compatible down with the same tick changes the verdict.
        let mut c=trial(mode);
        let mut h=PhysicalHeld::default();
        let mut out=Vec::new();
        for t in [0,10_000] {
            assert!(c.stage(observe(&mut h,hook_key(F12.into(),0x58,0),t,Some(TICK))).is_none());
            if t==0 { confirm(&mut c,0,0); }
            c.progress(SessionTimeUs(t+1));
            out.extend(release(&mut c,Some(t+1),t));
        }
        c.progress(SessionTimeUs(250_000));
        out.extend(release(&mut c,Some(250_000),250_000));
        assert_eq!(out,if mode.controls() {vec![Recorder,Recorder]} else {vec![Uncertain,Uncertain]});
        eprintln!("PERF_LAST phase=publication_competitor mode={mode:?} outcome={out:?} equivalent={}",!mode.controls());
        let mut lost=staged(&[(F12,0x58,false,0)]);
        lost.fast=mode.controls();
        lost.note_loss(SessionTimeUs(0));
        assert!(release(&mut lost,None,199_999).is_empty());
        assert_eq!(release(&mut lost,None,200_000),[Uncertain]);
    }
}

#[test]
fn r17_publication_long_ctrl_and_altgr() {
    for mode in MODES {
        let mut c=trial(mode);
        let mut h=PhysicalHeld::default();
        let mut out=Vec::new();
        for (vk,scan,flags,t) in [(0xa2,0x1d,0,0),(0xa4,0x38,0,900_000),
            (0x7b,0x58,0,910_000),(0x7b,0x58,LLKHF_UP,920_000),
            (0xa4,0x38,LLKHF_UP,930_000),(0xa2,0x1d,LLKHF_UP,940_000)] {
            c.progress(SessionTimeUs(t));
            out.extend(release(&mut c,Some(t),t));
            assert!(c.stage(observe(&mut h,hook_key(vk,scan,flags),t,Some(TICK+(t/1000) as u32))).is_none());
            if vk==0x7b && flags==0 { confirm(&mut c,t,t); }
        }
        c.progress(SessionTimeUs(1_200_000));
        out.extend(release(&mut c,Some(1_200_000),1_200_000));
        assert_eq!(out,[Application,Recorder,Recorder,Recorder,Recorder,Recorder]);
        eprintln!("PERF_LAST phase=publication_long_ctrl mode={mode:?} prefix_already_released=true result={out:?}");
        let mut c=trial(mode);
        let mut h=PhysicalHeld::default();
        for (vk,scan,flags,t) in [(0xa2,0x21d,0,0),(0xa5,0x38,1,1000),(0x43,0x2e,0,2000),
            (0x43,0x2e,LLKHF_UP,3000),(0xa5,0x38,1|LLKHF_UP,4000),(0xa2,0x21d,LLKHF_UP,5000)] {
            let input=observe(&mut h,hook_key(vk,scan,flags),t,None);
            if vk==0x43 { assert!(input.held.alt_gr); }
            assert!(c.stage(input).is_none());
        }
        c.progress(SessionTimeUs(150_000));
        assert_eq!(release(&mut c,Some(150_000),150_000),[Application;6]);
    }
}

#[test]
fn r17_publication_pause_resume_stop() {
    for mode in MODES {
        let mut c=trial(mode);
        let mut public=PublishedHeld::default();
        let mut h=PhysicalHeld::default();
        for (at,kind) in [(0,HeldBoundary::Pause),(300_000,HeldBoundary::Stop)] {
            let key=observe(&mut h,hook_key(0x43,0x2e,0),at,None);
            let edge=key.edge.unwrap();
            assert!(c.stage(key).is_none());
            assert_eq!(release(&mut c,Some(at+1),at),[Application]);
            public.published(edge);
            let cut=SessionTimeUs(at+150_000);
            assert!(c.stage(observe(&mut h,hook_key(0x7b,0x58,0),cut.0-1,None)).is_none());
            assert_eq!(c.release(Some(cut),cut,true).map(|s|s.disposition).collect::<Vec<_>>(),[Uncertain]);
            c.close_interval(cut);
            h.invalidate();
            let closed=public.close(kind,|_|true);
            assert_eq!(closed.len(),1);
            assert_eq!(closed[0].edge.identity,edge.identity);
            assert!(!closed[0].edge.down);
            assert!(c.pending.is_empty() && c.consumed.is_empty());
            if kind==HeldBoundary::Pause {
                c.reopen(true);
                let state=HeldSynchronization { modifiers:chord_modifiers(),physical_buttons:0,swapped:false,caps_lock:false,keys:[0;4] };
                let _ = h.synchronize(state);
                assert_eq!(c.omitted_from_sync(state),chord_modifiers());
            }
        }
    }
}
