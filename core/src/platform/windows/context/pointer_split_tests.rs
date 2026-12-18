//! CTX-10. Exercise the shipping owner and worker gate with synthetic provider results.
use super::*;
use super::super::tests::visit;
use crate::protocol::{AdmissionEpoch, GeometryEpoch, MonitorId, QpcFrequency};
use screen_fix_protocol::ipc::elevated::{VisitBinding, TextClassification};
use std::num::NonZeroU64;

fn clock() -> ClockOrigin {
    ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) }
}

fn owner(worker: Worker) -> Queries {
    Queries {
        worker, scope: None, generation: FocusGeneration(0), revision: 0, next_id: 0, focus: None,
        focus_sent: false, focus_retried: false, remote_focus: None, remote_edit: None, remote: false,
        classification: Classification::Pending, pointer: None, pointer_sent: false, pointer_blocked: None,
        pointer_backend: PointerBackend::Unavailable, remote_pointer: None, cached_pointer: None,
        deferred_reads: Default::default(), denied_target: false,
    }
}

fn geometry() -> GeometryId { GeometryId { monitor: MonitorId(0), epoch: GeometryEpoch(1) } }

fn open(q: &mut Queries, v: Visit, point: PhysicalPoint, t: i64, remote: bool) -> PointerLink {
    let backend = if remote { PointerBackend::Elevated(None) } else { PointerBackend::Ordinary };
    q.pointer(point, geometry(), v, v.foreground, v.foreground, backend, None, clock(),
        QpcTick(t), Some(QpcTick(t))).ok().flatten().expect("point admitted")
}

fn element(password: Option<bool>) -> uia::Element {
    uia::Element { control_type: Some(50000), bounds: None, name: Some("fixture".into()),
        class: Some("fixture".into()), automation_id: Some("fixture".into()), framework: None,
        editable: Some(false), password, ancestor_names: vec!["fixture".into()] }
}

fn remote_result(r: Request, password: Option<bool>, end: i64) -> Option<Read> {
    remote_span(r,password,r.requested.0+1,end)
}

fn remote_span(r: Request, password: Option<bool>, start: i64, end: i64) -> Option<Read> {
    let Query::Pointer { window, .. } = r.query else { unreachable!() };
    let visit = VisitBinding { epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN,
        grant: NonZeroU64::MIN, witness_revision: 1, foreground: window.into(),
        focus_generation: r.generation, focus_revision: 1, resync_revision: NonZeroU64::MIN };
    let binding = ReadBinding { visit, request: r.id, requested_qpc: r.requested,
        deadline_qpc: QpcTick(r.requested.0+500_000), target: window.into() };
    let evidence = UiaEvidence { target: TextClassification::NonText,
        element: element(password).try_into().ok().unwrap(), dpi: None, dpi_awareness: None };
    remote_read(r, &ReadEvidence { binding, started_qpc: Some(QpcTick(start)),
        completed_qpc: Some(QpcTick(end)), outcome: ReadOutcome::Observed(evidence) }, QpcTick(end))
}

#[test]
fn r17_ctx10_click_232_603() {
    // Only the click, point, request id and first generation change are observed.
    // The provider stages and further changes are synthetic.
    for (seq, id, t, dt, generation, x, y) in [
        (232,27,22_107_631,1029,30,2463,685), (603,49,47_339_877,3634,98,1238,844)
    ] {
        for remote in [false,true] {
            for split in [false,true] {
                let mut saved = 0;
                for stage in 0..5 {
                    let (worker, mut queue, reply) = Worker::synthetic_pair();
                    let mut q = owner(worker);
                    let v = visit(generation,0,20740,1);
                    q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
                    q.next_id = id-1;
                    let p = PhysicalPoint { x,y };
                    let link = open(&mut q,v,p,t,remote);
                    assert_eq!(link.request_id,Some(RequestId(id)));
                    let r = q.pointer.unwrap();
                    let old_focus = q.focus.unwrap();
                    let mut rows = Vec::new();
                    let mut result = None;
                    for phase in 0..5 {
                        if phase == stage {
                            let target = &mut q;
                            if !split {
                                // Previous owner dropped the point on every focus change.
                                target.pointer = None;
                                target.remote_pointer = None;
                                target.cached_pointer = None;
                            }
                            for n in 1..=3 {
                                let next = visit(generation+n,0,20740,t+dt+n as i64-1);
                                target.focus(next.generation,Some(next),Instant::now()).ok().unwrap();
                                assert!(!target.worker.synthetic_current(old_focus));
                            }
                        }
                        match phase {
                            0 if !remote => q.poll_local_pointer(Instant::now(),QpcTick(t),clock(),&mut rows),
                            1 => {
                                let sent = if remote { q.pointer } else { queue.try_recv().ok() };
                                if let Some(sent) = sent.filter(|s| q.worker.synthetic_current(*s)) {
                                    let start = if stage<2 {t+dt+3} else {t+1};
                                    let end = if stage>=3 {t+dt-1} else {t+dt+100};
                                    result = if remote { remote_span(sent,Some(false),start,end) } else {
                                        Some(Read { request: sent, started: Some(QpcTick(start)), completed: Some(QpcTick(end)),
                                            status: Ok(()), target: TextTarget::NonText, element: Some(element(Some(false))), scoped_dpi: None })
                                    };
                                }
                            }
                            2 if !remote => if let Some(read) = result.take() { reply.send(read); },
                            3 => if remote {
                                if let Some(read) = result.take() { q.finish(read,clock(),None,&mut rows); }
                            } else {
                                q.poll_local_results(QpcTick(if stage==4 {t+dt-1} else {t+dt+101}),clock(),None,|_| true,&mut rows);
                            },
                            _ => {}
                        }
                    }
                    assert_eq!(rows.len(),usize::from(split || stage==4));
                    if let Some(row) = rows.first() {
                        assert_eq!(row["request_id"],id);
                        assert_eq!(row["action_t_us"],t);
                        assert_eq!(row["generation"],generation);
                        assert_eq!(row["post_action"],true);
                        assert_eq!(row["uia"]["name"],"fixture");
                        saved+=1;
                    }
                    assert_eq!(r.requested,QpcTick(t));
                }
                eprintln!("PERF_LAST phase=ctx10_replay scope=synthetic seq={seq} remote_payload={remote} split={split} saved={saved} cases=5");
            }
        }
    }
}

#[test]
fn r17_ctx10_point_cache_and_deadline() {
    let v = visit(30,0,20740,1);
    let point = PhysicalPoint { x:2463,y:685 };
    for age in [0,499_999,500_000,500_001] {
        let (worker,_rx,_tx) = Worker::synthetic_pair();
        let mut q = owner(worker);
        q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
        let first = open(&mut q,v,point,100,true);
        let r = q.pointer.unwrap();
        assert_eq!(open(&mut q,v,point,101,true).request_id,first.request_id);
        assert_eq!(open(&mut q,v,PhysicalPoint {x:2464,..point},101,true).reason,Some("pointer_query_busy"));
        let mut rows = vec![];
        q.finish(remote_result(r,Some(false),110).unwrap(),clock(),None,&mut rows);
        let second = open(&mut q,v,point,110+age,true);
        assert_eq!(second.request_id==first.request_id,age<500_000);
        assert_eq!(second.age_us,(age<500_000).then_some(age));
        assert!(remote_result(r,Some(false),500_099).is_some());
        assert!(remote_result(r,Some(false),500_100).is_none());
    }
}

#[test]
fn r17_ctx10_late_reply_geometry_and_password() {
    let v = visit(30,0,20740,1);
    let point = PhysicalPoint { x:2463,y:685 };
    for reason in [ReadUnavailable::Stale,ReadUnavailable::Hung,ReadUnavailable::TimedOut,
                   ReadUnavailable::OutsideApproval] {
        let (worker,_rx,tx) = Worker::synthetic_pair();
        let mut q = owner(worker);
        q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
        open(&mut q,v,point,100,false);
        let r = q.pointer.unwrap();
        let mut rows = vec![];
        if reason == ReadUnavailable::Stale {
            // Simulate a changed geometry/window at the real route validation seam.
            tx.send(remote_result(r,Some(false),110).unwrap());
            q.poll_local_results(QpcTick(111),clock(),None,|_| false,&mut rows);
        } else if reason == ReadUnavailable::TimedOut {
            q.poll_local_pointer(r.expires,QpcTick(500_100),clock(),&mut rows);
        } else {
            q.finish_unavailable(r,reason,clock(),None,&mut rows);
        }
        assert_eq!(rows.len(),1);
        assert!(!rows[0].to_string().contains("fixture"));
        if reason==ReadUnavailable::OutsideApproval {
            assert_eq!(rows[0],json!({"kind":"element","approved":false}));
        } else {
            assert_eq!(rows[0]["uia"],json!(UiaOutcome::of(reason)));
        }
        assert!(q.cached_pointer.is_none());
        let next = open(&mut q,v,point,500_101,true);
        q.finish(remote_result(r,Some(false),110).unwrap(),clock(),None,&mut rows);
        assert_eq!(rows.len(),1);
        assert_eq!(Some(q.pointer.unwrap().id),next.request_id);
        for password in [None,Some(true)] {
            let read = remote_result(q.pointer.unwrap(),password,500_110).unwrap();
            let e = read.element.unwrap();
            assert!(e.name.is_none() && e.class.is_none() && e.automation_id.is_none());
            assert!(e.ancestor_names.is_empty() && e.editable.is_none());
        }
    }
}

#[test]
fn r17_ctx10_pending_click_cost() {
    let v = visit(1,0,20740,1);
    for remote in [false,true] {
        let (worker,_rx,_tx) = Worker::synthetic_pair();
        let mut q = owner(worker);
        q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
        let p = PhysicalPoint { x:100,y:100 };
        let first = open(&mut q,v,p,100,remote);
        let expires = q.pointer.unwrap().expires;
        let mut samples = Vec::with_capacity(4096);
        for j in 1..=4096 {
            let point = PhysicalPoint { x:100+(j%2) as i32,..p };
            let now = Instant::now();
            let link = open(&mut q,v,point,100+j,remote);
            samples.push(now.elapsed().as_nanos());
            assert_eq!(link.request_id.is_some(), j%2==0);
            if j%2==0 { assert_eq!(link.request_id,first.request_id); }
        }
        assert_eq!(q.pointer.unwrap().expires,expires);
        samples.sort_unstable();
        eprintln!("PERF_LAST phase=ctx10_pending scope=local_pointer_link remote={remote} n=4096 p50_ns={} p95_ns={} max_ns={}",samples[2047],samples[3891],samples[4095]);
    }
}

#[test]
fn r17_ctx10_pause_resume_late_result_and_stop() {
    let (worker,_rx,tx) = Worker::synthetic_pair();
    let mut q = owner(worker);
    let point = PhysicalPoint { x:100,y:100 };
    let a = visit(30,0,20740,1);
    q.focus(a.generation,Some(a),Instant::now()).ok().unwrap();
    open(&mut q,a,point,100,false);
    let old = q.pointer.unwrap();
    q.focus(FocusGeneration(31),None,Instant::now()).ok().unwrap();
    assert!(!q.worker.synthetic_current(old));
    let b = visit(32,0,20740,130);
    q.focus(b.generation,Some(b),Instant::now()).ok().unwrap();
    open(&mut q,b,point,131,false);
    let new = q.pointer.unwrap();
    assert_ne!(old.id,new.id);
    tx.send(remote_result(old,Some(false),110).unwrap());
    let mut rows = vec![];
    q.poll_local_results(QpcTick(132),clock(),None,|_| true,&mut rows);
    assert!(rows.is_empty() && q.cached_pointer.is_none());
    assert_eq!(q.pointer.unwrap().id,new.id);
    assert!(q.worker.synthetic_current(new));
    q.stop_reads();
    assert!(!q.worker.synthetic_current(new));
}

#[test]
fn r17_ctx10_pointer_visit_scope() {
    let (worker, _rx, _tx) = Worker::synthetic_pair();
    let mut q = owner(worker);
    let a = visit(1,1,20740,1);
    q.focus(a.generation,Some(a),Instant::now()).ok().unwrap();
    let point = PhysicalPoint { x:10,y:15 };
    let link = open(&mut q,a,point,100,false);
    let b = visit(2,1,20740,101);
    let at_down = super::super::ReceiptFocus::Historical(a).visit();
    assert!(Visit::same_pointer_target(at_down, Some(b)));
    assert!(!Visit::same_pointer_target(at_down, None));
    assert!(!Visit::same_pointer_target(None, Some(b)));
    q.focus(b.generation,Some(b),Instant::now()).ok().unwrap();
    assert_eq!(open(&mut q,b,point,102,false).request_id,link.request_id);
    let other = visit(3,2,20740,103);
    assert!(!Visit::same_pointer_target(at_down, Some(other)));
    q.focus(other.generation,Some(other),Instant::now()).ok().unwrap();
    assert!(q.pointer.is_none());
    assert_ne!(open(&mut q,other,point,104,false).request_id,link.request_id);
}

#[test]
fn r17_ctx10_elevated_reply_after_focus_refresh() {
    use screen_fix_protocol::ipc::{FocusAtReceipt, elevated::runtime::ContextProducer};
    let (worker, _rx, _tx) = Worker::synthetic_pair();
    let mut q = owner(worker);
    let mut v = visit(30,1,20740,1);
    let original = VisitBinding { epoch: AdmissionEpoch(1), source_generation: NonZeroU64::MIN,
        grant: NonZeroU64::MIN, witness_revision: 1, foreground: v.foreground.into(),
        focus_generation: v.generation, focus_revision: 1, resync_revision: NonZeroU64::MIN };
    let focus = FocusAtReceipt { window: v.foreground.window, thread: v.foreground.thread,
        keyboard_layout: 1, password_style: Some(false) };
    v.elevated = Some((original, focus));
    q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
    let point = PhysicalPoint { x:10,y:15 };
    let link = open(&mut q,v,point,100,true);
    let binding = ReadBinding { visit: original, request: RequestId(77), requested_qpc: QpcTick(101),
        deadline_qpc: QpcTick(500_100), target: original.foreground };
    q.remote_pointer = Some(binding);
    q.pointer_sent = true;
    q.set_focus(FocusGeneration(31),None,Instant::now(),true).ok().unwrap();
    let next = VisitBinding { focus_revision: 2, focus_generation: FocusGeneration(32), ..original };
    v.generation = next.focus_generation;
    v.elevated = Some((next,focus));
    q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
    let read = ReadEvidence { binding, started_qpc: Some(QpcTick(104)), completed_qpc: Some(QpcTick(109)),
        outcome: ReadOutcome::Observed(UiaEvidence { target: TextClassification::NonText,
            element: element(Some(false)).try_into().ok().unwrap(), dpi: None, dpi_awareness: None }) };
    let delivery = ContextDelivery::Observation(Observation::Item {
        producer: ContextProducer::Automation, position: NonZeroU64::MIN,
        evidence: ContextEvidence::PointerUia { read, point: PointBinding { point, root: original.foreground,
            geometry: geometry(), action_qpc: Some(QpcTick(100)) } }
    });
    let mut rows = vec![];
    q.remote_pointer_result(&delivery,QpcTick(110),clock(),|_| true,&mut rows);
    assert_eq!(rows.len(),1);
    assert_eq!(rows[0]["request_id"],json!(link.request_id));
    assert_eq!(rows[0]["generation"],30);
    assert_eq!(rows[0]["uia"]["name"],"fixture");
    let other = VisitBinding { resync_revision: NonZeroU64::new(2).unwrap(), ..next };
    v.elevated = Some((other,focus));
    q.focus(v.generation,Some(v),Instant::now()).ok().unwrap();
    assert!(q.cached_pointer.is_none());
}
