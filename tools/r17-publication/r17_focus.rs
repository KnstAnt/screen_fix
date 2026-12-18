// Use the same visit fixture and ReceiptFocus::target as Gate. Synthetic UIA responses.
#[test]
fn r17_publication_focus() {
    use crate::{capture::{context::TextTarget as T,input::r17::Mode},protocol::SessionTimeUs};
    let v = visit(1,10,7,0);
    for mode in [Mode::Current,Mode::Gate,Mode::Control,Mode::Both] {
        let early = matches!(mode,Mode::Gate|Mode::Both);
        for ready in [0,1,99_999,100_000,100_001,499_999,500_000,500_001] {
            for target in [T::Password,T::Editable,T::NonText,T::PossiblySensitive] {
                let t = [0,ready,100_000,500_000].into_iter()
                    .filter(|&t| !mode.key_wait(t,t<ready,500_000)).min().unwrap();
                let focus = if t < ready { ReceiptFocus::Pending(v) }
                    else { ReceiptFocus::Classified(v,target,Some(QpcTick(ready))) };
                let actual = focus.target(CLOCK,SessionTimeUs(500_000));
                assert_eq!(actual, if ready > 500_000 {T::PossiblySensitive} else {target});
                assert_eq!(t,ready.clamp(if early {0}else{100_000},500_000));
                if target == T::Editable {
                    eprintln!("PERF_LAST phase=publication_focus mode={mode:?} ready_us={ready} decision_us={t} target={actual:?}");
                }
            }
        }
        // Counterexample under a late invalidation of an apparently settled field.
        // This is a scripted observation sequence, not a measured UIA notification.
        let mut timeline=VisitTimeline::new();
        timeline.replace(Some(v),v.started_at);
        timeline.mark_swept(QpcTick(20_000));
        let old=ReceiptFocus::Classified(v,T::NonText,Some(QpcTick(5_000)));
        let released = !mode.key_wait(0,false,500_000);
        timeline.replace(Some(visit(2,11,7,60_000)),QpcTick(60_000));
        let stale=timeline.current().unwrap().generation != v.generation;
        assert!(stale);
        let target=if released {old} else {timeline.historical(v.receipt_proof(),QpcTick(20_000),QpcTick(20_000))}.target(CLOCK,SessionTimeUs(520_000));
        assert_eq!(target, if early {T::NonText} else {T::PossiblySensitive});
        eprintln!("PERF_LAST phase=publication_late_focus mode={mode:?} scope=model before_invalidation={released} target={target:?} equivalent={}",!released);
        for t in [0,99_999,100_000,499_999] {
            assert!(mode.text_wait(t,false));
            assert_eq!(mode.text_wait(t,true),!early && t<100_000);
        }
    }
}
