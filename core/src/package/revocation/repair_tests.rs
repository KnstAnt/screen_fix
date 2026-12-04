//! Regression fixtures for post-capture disk state. No Windows codec required.
use super::{domains::Domains, mapping::Mapping};
use crate::{package::metadata::{AttemptClock, MediaFragment}, protocol::{SegmentId, SessionTimeUs}};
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
    let mut domains = Domains::build(&context, &clock(2,20), &dir.0.join("domains"), &|| Ok(())).unwrap();
    assert_eq!(domains.count(), 1);
    assert_eq!(domains.find(2).unwrap().span.start, SessionTimeUs(10));
    assert!(domains.find(1).is_err());
    assert!(Domains::build(&context, &clock(2,21), &dir.0.join("bad"), &|| Ok(())).is_err());
    assert!(!dir.0.join("bad").exists());
    assert!(Domains::build(&context, &clock(2,20), &dir.0.join("cancelled"), &|| Err(std::io::Error::other("shutdown"))).is_err());
}
#[test]
fn split_slot_keeps_two_physical_samples_and_one_logical_descriptor() {
    let dir = Directory::new();
    let mut mapping = Mapping::create(&dir.0).unwrap();
    assert!(mapping.get(2).unwrap().is_none());
    mapping.withdraw(2).unwrap();
    mapping.withdraw(3).unwrap();
    for (segment, duration) in [(7,20), (8,30)] {
        mapping.append(2, MediaFragment { segment: SegmentId(segment), frame_in_segment: 0, pts_100ns: 0, duration_100ns: duration }).unwrap();
    }
    let fragments = mapping.get(2).unwrap().unwrap();
    assert_eq!(fragments.iter().map(|fragment| fragment.segment.0).collect::<Vec<_>>(), [7,8]);
    assert!(mapping.get(3).unwrap().unwrap().is_empty());
    assert!(mapping.get(4).unwrap().is_none());
    assert!(mapping.withdraw(2).is_err());
    assert!(mapping.get(0).is_err());
}

#[test]
fn accepted_history_equivalence_uses_domains_and_runs_not_revision() {
    use super::{history::History, journal::Owner, reconcile::{Observation, ObservationKind},
        timeline::{Bounds, Eligibility, Evidence, Scope}};
    fn history(dir: &Directory, name: &str, end: i64, events: &[(i64, bool)]) -> History {
        let root = dir.0.join(name);
        fs::create_dir(&root).unwrap();
        let context = root.join("context.jsonl");
        fs::write(&context, json!({"kind":"recorder_control","command":"stop_boundary",
            "admission_epoch":1,"recv_t_us":end+10,"cutoff_t_us":end,"capture_source":"ordinary"}).to_string()+"\n").unwrap();
        let domains = Domains::build(&context, &clock(1,end), &root.join("domains"), &|| Ok(())).unwrap();
        let owner = Owner::<Observation>::start(root.join("evidence.jsonl"), |_| {}).unwrap();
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
        let sources = owner.seal().unwrap().sources(&root.join("sources")).unwrap();
        History::build(domains, sources, &root.join("index"), &|| Ok(())).unwrap()
    }
    let dir = Directory::new();
    let mut before = history(&dir, "before", 100, &[(0,true), (30,false), (50,true)]);
    let mut after = history(&dir, "after", 100, &[(0,true), (30,false), (50,true), (120,false), (130,false)]);
    assert!(before.same_decisions(&mut after, &|| Ok(())).unwrap(), "after-domain events change revision, not capture decisions");
    let mut reordered = history(&dir, "reordered", 100, &[(0,true), (50,true), (30,false)]);
    assert!(before.same_decisions(&mut reordered, &|| Ok(())).unwrap(), "accepted order does not replace source order");
    let mut no_notice = history(&dir, "no-notice", 100, &[(0,true)]);
    assert!(!no_notice.same_decisions(&mut before, &|| Ok(())).unwrap(), "late receipt cannot hide an old source-time gap");
    let mut shifted = history(&dir, "shifted", 100, &[(0,true), (31,false), (50,true)]);
    assert!(!before.same_decisions(&mut shifted, &|| Ok(())).unwrap());
    let mut interior = history(&dir, "interior", 100, &[(0,true), (30,false), (50,true), (70,false), (80,true)]);
    assert!(!before.same_decisions(&mut interior, &|| Ok(())).unwrap());
    let mut longer = history(&dir, "longer", 101, &[(0,true), (30,false), (50,true)]);
    assert!(!before.same_decisions(&mut longer, &|| Ok(())).unwrap());
    assert!(before.same_decisions(&mut after, &|| Err(std::io::Error::other("shutdown"))).is_err());
    // Force a new index open: corruption must be an error, never a cache hit
    // interpreted as equivalence of evidence revisions.
    let mut broken = history(&dir, "broken", 100, &[(0,true), (30,false), (50,true)]);
    fs::write(dir.0.join("broken/index/1.idx"), b"truncated").unwrap();
    assert!(before.same_decisions(&mut broken, &|| Ok(())).is_err());
}
