//! Regression fixtures for post-capture disk state. No Windows codec required.
use super::domains::Domains;
use crate::{package::metadata::AttemptClock, protocol::SessionTimeUs};
use std::{fs, path::PathBuf};
use serde_json::json;
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("screen-fix-repair-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap(); Self(path)
    }
}
impl Drop for Directory { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
fn clock(epoch: u64, end: i64) -> AttemptClock {
    serde_json::from_value(json!({
        "origin": {"origin_qpc":0,"qpc_frequency":1000000},
        "utc_anchors":[{"admission_epoch":1,"sample":{"qpc":0,"utc_filetime_100ns":1,"qpc_bracket_ticks":0}}],
        "stop":{"epoch":epoch,"qpc":end+10,"time":end+10},
        "last_admitted_boundary":{"epoch":epoch,"qpc":end,"time":end}
    })).unwrap()
}
#[test]
fn empty_admission_preserves_lifecycle_without_an_empty_media_domain() {
    let dir = Directory::new();
    let rows = [
        json!({"kind":"pause","admission_epoch":1,"recv_t_us":0,"cutoff_t_us":0,"capture_source":"ordinary"}),
        json!({"kind":"discontinuity","admission_epoch":2,"previous_admission_epoch":1,"recv_t_us":10,"start_t_us":0,"end_t_us":10}),
        json!({"kind":"resume","admission_epoch":2,"recv_t_us":10,"paused_start_t_us":0,"capture_source":"elevated"}),
        json!({"kind":"pause","admission_epoch":2,"recv_t_us":20,"cutoff_t_us":20,"capture_source":"elevated"}),
        json!({"kind":"recorder_control","command":"stop_boundary","admission_epoch":2,"recv_t_us":30,"cutoff_t_us":20,"capture_source":"elevated"}),
    ];
    let context = dir.0.join("context.jsonl");
    fs::write(&context, rows.iter().map(|row| row.to_string()+"\n").collect::<String>()).unwrap();
    let domains = Domains::build(&context, &clock(2,20), &|| Ok(())).unwrap();
    assert_eq!(domains.count(), 1);
    assert_eq!(domains.find(2).unwrap().span.start, SessionTimeUs(10));
    assert!(domains.find(1).is_err());
    assert!(Domains::build(&context, &clock(2,21), &|| Ok(())).is_err());
    assert!(Domains::build(&context, &clock(2,20), &|| Err(std::io::Error::other("shutdown"))).is_err());
    let mut two = rows;
    two[0]["cutoff_t_us"] = json!(5);
    two[0]["recv_t_us"] = json!(5);
    two[1]["start_t_us"] = json!(5);
    two[2]["paused_start_t_us"] = json!(5);
    fs::write(&context, two.iter().map(|row| row.to_string()+"\n").collect::<String>()).unwrap();
    let domains = Domains::build(&context, &clock(2,20), &|| Ok(())).unwrap();
    assert_eq!(domains.count(), 2);
    assert_eq!(domains.find(2).unwrap().span.start, SessionTimeUs(10));
    assert_eq!(domains.find(1).unwrap().span.end, SessionTimeUs(5));
}
#[test]
fn accepted_history_equivalence_uses_domains_and_runs_not_revision() {
    use super::{history::History, journal::Owner, reconcile::{Observation, ObservationKind},
        timeline::{Bounds, Eligibility, Evidence, Scope}};
    fn history(dir: &Directory, name: &str, end: i64, events: &[(i64, bool)]) -> History {
        history_and_source(dir, name, end, events).0
    }
    fn history_and_source(dir: &Directory, name: &str, end: i64, events: &[(i64, bool)])
        -> (History, super::journal::SourceOrder) {
        let root = dir.0.join(name);
        fs::create_dir(&root).unwrap();
        let context = root.join("context.jsonl");
        fs::write(&context, json!({"kind":"recorder_control","command":"stop_boundary",
            "admission_epoch":1,"recv_t_us":end+10,"cutoff_t_us":end,"capture_source":"ordinary"}).to_string()+"\n").unwrap();
        let domains = Domains::build(&context, &clock(1,end), &|| Ok(())).unwrap();
        let owner = Owner::<Observation>::start(root.join("evidence.jsonl"), |_| {}).unwrap();
        let empty = owner.snapshot(crate::package::journal::Flush::Buffered, &|| Ok(())).unwrap();
        for &(at, allowed) in events {
            let bounds = Bounds::new(SessionTimeUs(at), SessionTimeUs(at)).unwrap();
            assert!(owner.recorder().append(Observation { evidence: Evidence {
                revision: 0, scope: if allowed { Scope::Admission(1) } else { Scope::Attempt },
                // Foreground notices arrive after the recorded domain even
                // when their source occurrence is inside it.
                bounds, received: SessionTimeUs(if allowed { at } else { at + 1_000 }),
                eligibility: if allowed { Eligibility::Allowed } else { Eligibility::Unknown },
                settled_by: None }, approval_generation: allowed.then_some(1),
                observation: if allowed { ObservationKind::Snapshot { ordinary_permission: Some(bounds) } }
                    else { ObservationKind::Foreground } }));
        }
        let prefix = owner.snapshot(crate::package::journal::Flush::Buffered, &|| Ok(())).unwrap();
        let seal = owner.seal().unwrap();
        assert_eq!(seal.matches_prefix(&empty).unwrap(), events.is_empty());
        assert!(seal.matches_prefix(&prefix).unwrap());
        let sources = seal.sources(&root.join("sources")).unwrap();
        (History::closed(domains, &sources, &root.join("index"), &|| Ok(())).unwrap(), sources)
    }
    let dir = Directory::new();
    let (_, source) = history_and_source(&dir, "one-partial", 100, &[(0,true), (30,false)]);
    let ordinary = super::domains::Domain { epoch: 1, source: crate::package::metadata::SelectedSourceKind::Ordinary,
        span: super::timeline::Span { start: SessionTimeUs(0), end: SessionTimeUs(100) } };
    let elevated = super::domains::Domain { epoch: 2, source: crate::package::metadata::SelectedSourceKind::Elevated,
        span: super::timeline::Span { start: SessionTimeUs(101), end: SessionTimeUs(200) } };
    let directory = dir.0.join("two-period-index");
    let mut mixed = History::closed(Domains::Closed(vec![ordinary, elevated]), &source, &directory, &|| Ok(())).unwrap();
    assert!(!directory.join("1.idx").exists());
    let later = Bounds::new(SessionTimeUs(105), SessionTimeUs(105)).unwrap();
    assert!(!mixed.permits_capture(2, elevated.source, later, &|| Ok(())).unwrap());
    for (time, expected) in [(0, true), (29, true), (30, false)] {
        let at = SessionTimeUs(time);
        assert_eq!(mixed.permits_capture(1, ordinary.source, Bounds::new(at, at).unwrap(), &|| Ok(())).unwrap(), expected);
    }
    let mut before = history(&dir, "before", 100, &[(0,true), (30,false), (50,true)]);
    // Only the confirmed finite prefix can supply source controls. The input
    // foreground notice itself was Unknown. Its source time, not its receipt,
    // determines the gap in the sealed capture decision.
    let mut decisions = Vec::new();
    let source = crate::package::metadata::SelectedSourceKind::Ordinary;
    before.capture_decisions(1, source, super::timeline::Span::new(SessionTimeUs(25), SessionTimeUs(105)).unwrap(),
        |span, allowed| { decisions.push((span.start.0, span.end.0, allowed)); Ok(()) }, &|| Ok(())).unwrap();
    assert_eq!(decisions, [(25, 30, true), (30, 50, false), (50, 100, true)]);
    for (lo, hi) in [(25, 29), (29, 30), (30, 49), (49, 50), (50, 99), (99, 100)] {
        let bounds = Bounds::new(SessionTimeUs(lo), SessionTimeUs(hi)).unwrap();
        let covered = decisions.iter().any(|&(start, end, allowed)| allowed && start <= lo && hi < end);
        assert_eq!(before.permits_capture(1, source, bounds, &|| Ok(())).unwrap(), covered);
    }
    let mut after = history(&dir, "after", 100, &[(0,true), (30,false), (50,true), (120,false), (130,false)]);
    assert_ne!(before.revision(), after.revision());
    assert!(before.same_decisions(&mut after, &|| Ok(())).unwrap(), "after-domain events change revision, not capture decisions");
    let mut reordered = history(&dir, "reordered", 100, &[(0,true), (50,true), (30,false)]);
    assert!(before.same_decisions(&mut reordered, &|| Ok(())).unwrap(), "accepted order does not replace source order");
    let mut no_notice = history(&dir, "no-notice", 100, &[(0,true)]);
    assert!(!no_notice.same_decisions(&mut before, &|| Ok(())).unwrap(), "late receipt cannot hide an old source-time gap");
    let mut shifted = history(&dir, "shifted", 100, &[(0,true), (31,false), (50,true)]);
    assert!(!before.same_decisions(&mut shifted, &|| Ok(())).unwrap());
    let (mut staged, original) = history_and_source(&dir, "staged", 100, &[(0,true)]);
    let (_, equivalent) = history_and_source(&dir, "late-outside", 100, &[(0,true), (120,false)]);
    let stage = dir.0.join("staged");
    let apply = |staged: &mut History, source: &super::journal::SourceOrder, expected: bool| {
        let began = std::time::Instant::now();
        let decision = staged.apply_sealed(&original, source, &stage.join("resolved"),
            &stage.join("context.jsonl"), &clock(1,100), &|| Ok(()));
        let actual = match decision { Ok(true) => "true", Ok(false) => "false", Err(_) => "error" };
        println!("PERF_STOP comparison provisional={} sealed={} expected={expected} actual={actual} elapsed_us={}",
            original.revision(), source.revision(), began.elapsed().as_micros());
        decision.unwrap()
    };
    assert!(!stage.join("index/1.idx").exists());
    assert!(!apply(&mut staged, &original, false));
    assert!(!apply(&mut staged, &equivalent, false));
    assert!(!stage.join("final-index").exists());
    let (mut reference, changed) = history_and_source(&dir, "late-inside", 100, &[(0,true), (30,false), (50,true)]);
    assert!(apply(&mut staged, &changed, true));
    assert!(!stage.join("final-index/1.idx").exists());
    assert!(!stage.join("index/1.idx").exists());
    assert!(staged.same_decisions(&mut reference, &|| Ok(())).unwrap());
    let (mut original_gap, gap_source) = history_and_source(&dir, "original-gap", 100, &[(0,true), (30,false), (50,true)]);
    let (_, interior) = history_and_source(&dir, "interior", 100, &[(0,true), (30,false), (50,true), (70,false), (80,true)]);
    assert!(original_gap.apply_sealed(&gap_source, &interior, &stage.join("verify-interior"),
        &stage.join("context.jsonl"), &clock(1,100), &|| Ok(())).unwrap());
    let (_, fragmented) = history_and_source(&dir, "fragmented-prefix", 100,
        &[(0,true), (20,false), (40,true), (60,false), (80,true)]);
    let (_, outside) = history_and_source(&dir, "fragmented-outside", 100,
        &[(0,true), (20,false), (40,true), (60,false), (80,true), (120,false)]);
    let (_, inside) = history_and_source(&dir, "fragmented-inside", 100,
        &[(0,true), (20,false), (40,true), (60,false), (80,true), (90,false)]);
    let context = stage.join("context.jsonl");
    let domains = Domains::build(&context, &clock(1,100), &|| Ok(())).unwrap();
    let mut closed = History::closed(domains, &fragmented, &stage.join("fragmented"), &|| Ok(())).unwrap();
    assert!(!stage.join("fragmented/1.idx").exists());
    for (final_source, expected) in [(&outside, false), (&inside, true)] {
        assert_eq!(closed.apply_sealed(&fragmented, final_source, &stage.join("verify"),
            &context, &clock(1,100), &|| Ok(())).unwrap(), expected);
    }
    let mut longer = history(&dir, "longer", 101, &[(0,true), (30,false), (50,true)]);
    assert!(!before.same_decisions(&mut longer, &|| Ok(())).unwrap());
    assert!(before.same_decisions(&mut after, &|| Err(std::io::Error::other("shutdown"))).is_err());
    // Loss of the sealed source order must fail the final comparison.
    let (mut check_history, prior) = history_and_source(&dir, "damaged-prior", 100, &[(0,true)]);
    fs::remove_dir_all(dir.0.join("fragmented-inside/sources")).unwrap();
    let began = std::time::Instant::now();
    let damaged = check_history.apply_sealed(&prior, &inside, &stage.join("verify-damaged"),
        &context, &clock(1,100), &|| Ok(()));
    println!("PERF_STOP damaged provisional={} sealed={} expected=error actual={} elapsed_us={}",
        prior.revision(), inside.revision(), if damaged.is_err() { "error" } else { "success" }, began.elapsed().as_micros());
    assert!(damaged.is_err());
}

#[test]
fn r17_stop_seal_reuse_requires_the_same_complete_prefix() {
    use super::{journal::Owner, reconcile::Observation};
    let dir = Directory::new();
    let path = dir.0.join("prefix.jsonl");
    let owner = Owner::<Observation>::start(path.clone(), |_| {}).unwrap();
    let other = Owner::<Observation>::start(dir.0.join("other.jsonl"), |_| {}).unwrap();
    let prefix = owner.snapshot(crate::package::journal::Flush::Buffered, &|| Ok(())).unwrap();
    let seal = owner.seal().unwrap();
    assert!(seal.matches_prefix(&prefix).unwrap());
    assert!(!other.seal().unwrap().matches_prefix(&prefix).unwrap());
    fs::write(&path, b"x").unwrap();
    assert!(!seal.matches_prefix(&prefix).unwrap());
    fs::remove_file(path).unwrap();
    assert!(seal.matches_prefix(&prefix).is_err());
}
