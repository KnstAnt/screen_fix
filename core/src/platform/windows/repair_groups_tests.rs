use super::*;
use serde_json::{json, Value};
use std::{cell::Cell, sync::atomic::{AtomicU64, Ordering}};
struct Fixture { directory: PathBuf, root: PathBuf, stage: PathBuf }
impl Fixture {
    fn new(rows: &[Value]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("screen-fix-frame-groups-{}-{nonce}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let root = directory.join("source"); let stage = directory.join("stage");
        fs::create_dir_all(root.join("raw")).unwrap(); fs::create_dir_all(stage.join("work")).unwrap();
        let mut file = File::create(path(&root, ArtifactKind::Journal(StreamId::Frames))).unwrap();
        for row in rows { serde_json::to_writer(&mut file, row).unwrap(); file.write_all(b"\n").unwrap(); }
        Self { directory, root, stage }
    }
    fn groups(&self) -> PathBuf { self.stage.join("work/frame-groups") }
}
impl Drop for Fixture { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.directory); } }
fn row(seq: u64, monitor: u32, segment: u32, position: u64) -> Value {
    json!({"seq":seq,"monitor":monitor,"encoded":true,"segment":segment,"frame_in_segment":position,
        "pts_100ns":position*10000,"duration_100ns":10000,"admission_epoch":1,
        "frame_id":{"monitor":monitor,"epoch":1,"sequence":1},"geometry_version":1,
        "capture_source":"ordinary","approval_generation":1,"source_t_us":0,"capture_recv_t_us":0})
}
fn segment(monitor: u32, id: u32, count: u64, capacity: u64) -> SegmentSummary {
    serde_json::from_value(json!({"monitor":monitor,"segment":id,"frame_count":count,
        "common_start_us":0,"local_end_100ns":count*10000,
        "geometry":{"display_id":"test","desktop_rect":[0,0,320,240],"source_size":[320,240],"video_size":[320,240]},
        "encoding":{"admission_epoch":1,"first_frame":{"monitor":monitor,"epoch":1,"sequence":1},"first_geometry":1,
            "fps":30,"software":true,"configured_peak_bitrate":100000,"configured_mean_bitrate":100000,
            "capacity":{"segment_pictures":capacity,"staged_slots":capacity*2}}})).unwrap()
}
#[test]
fn one_raw_pass_routes_interleaved_monitors_preserving_requested_segment_order() {
    let mut rows = Vec::new();
    for position in 0..600 {
        for (monitor, segment) in [(0,9),(1,2),(0,2),(1,9)] {
            rows.push(row(rows.len() as u64 + 1, monitor, segment, position));
        }
    }
    let mut missing = row(2401,0,2,0); missing["encoded"] = false.into();
    for field in ["segment","frame_in_segment","pts_100ns","duration_100ns"] { missing.as_object_mut().unwrap().remove(field); }
    rows.push(missing);
    // Raw journal limit stays unchanged: unknown context larger than the private
    // sorter's record size is validated by Rows and absent from the projection.
    rows[0]["extra_context"] = "x".repeat(8192).into();
    let fixture = Fixture::new(&rows);
    let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
    for (monitor,id) in [(1,9),(0,2),(1,2),(0,9)] {
        let actual = groups.segment(MonitorId(monitor), &segment(monitor,id,600,600), &|| Ok(())).unwrap();
        let expected = rows.iter().filter(|value| value["encoded"] == true && value["monitor"] == monitor && value["segment"] == id)
            .map(|value| serde_json::from_value::<Frame>(value.clone()).unwrap()).collect::<Vec<_>>();
        assert_eq!(serde_json::to_value(actual).unwrap(),serde_json::to_value(expected).unwrap());
    }
    assert!(groups.segment(MonitorId(2), &segment(2,7,0,600), &|| Ok(())).unwrap().is_empty());
    groups.finish(&|| Ok(())).unwrap();
    assert_eq!(groups.diagnostic.counts.raw,2401);
    assert_eq!(groups.diagnostic.counts.parsed,2401);
    assert_eq!(groups.diagnostic.counts.encoded,2400);
    assert_eq!(groups.diagnostic.counts.ordered_reads,4800); // 2400 initial + one merge pass
    assert_eq!(groups.diagnostic.counts.index_reads,2400);
    assert_eq!(groups.diagnostic.counts.groups,4);
    assert_eq!(groups.diagnostic.counts.consumed,2400);
    drop(groups); assert!(!fixture.groups().exists());
}
#[test]
fn mismatched_unrouted_duplicate_and_out_of_order_groups_cannot_finish() {
    for mode in 0..6 {
        let mut rows = vec![row(1,0,1,0),row(2,0,1,1)];
        if mode == 4 { rows[1]["frame_in_segment"] = 0.into(); }
        if mode == 5 { rows[1]["admission_epoch"] = 2.into(); }
        let fixture = Fixture::new(&rows);
        let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
        match mode {
            0 => { assert!(groups.finish(&|| Ok(())).is_err()); } // no manifest route
            1 => { assert!(groups.segment(MonitorId(0),&segment(0,1,1,2),&|| Ok(())).is_err()); }
            2 => { assert!(groups.segment(MonitorId(0),&segment(0,1,2,1),&|| Ok(())).is_err()); }
            3 => {
                groups.segment(MonitorId(0),&segment(0,1,2,2),&|| Ok(())).unwrap();
                assert!(groups.segment(MonitorId(0),&segment(0,1,2,2),&|| Ok(())).is_err());
            }
            _ => { assert!(groups.segment(MonitorId(0),&segment(0,1,2,2),&|| Ok(())).is_err()); }
        }
        drop(groups); assert!(!fixture.groups().exists());
    }
}
#[test]
fn malformed_sequence_mapping_and_shape_fail_with_cleanup() {
    for mode in 0..3 {
        let mut value = row(1,0,1,0);
        match mode {
            0 => value["seq"] = 2.into(),
            1 => { value.as_object_mut().unwrap().remove("segment"); }
            _ => value["encoded"] = "bad".into(),
        }
        let fixture = Fixture::new(&[value]);
        assert!(FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).is_err());
        assert!(!fixture.groups().exists());
    }
}
#[test]
fn cancellation_closes_private_files_and_never_removes_foreign_work() {
    let fixture = Fixture::new(&[row(1,0,1,0)]);
    let cancel = || {
        if fixture.groups().join("source.jsonl").metadata().is_ok_and(|metadata| metadata.len() > 0) {
            Err(io::Error::new(io::ErrorKind::Interrupted,"cancel after spool"))
        } else { Ok(()) }
    };
    assert!(FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&cancel).is_err());
    assert!(!fixture.groups().exists());
    let cancelled = Cell::new(false);
    let check = || if cancelled.get() { Err(io::Error::new(io::ErrorKind::Interrupted,"cancel group")) } else { Ok(()) };
    let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&check).unwrap();
    cancelled.set(true);
    assert!(groups.segment(MonitorId(0),&segment(0,1,1,1),&check).is_err());
    drop(groups); assert!(!fixture.groups().exists());
    fs::create_dir(fixture.groups()).unwrap(); fs::write(fixture.groups().join("foreign"),b"keep").unwrap();
    assert!(FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).is_err());
    assert_eq!(fs::read(fixture.groups().join("foreign")).unwrap(),b"keep");
}

#[test]
fn scalar_projection_preserves_prior_handling_of_additional_fragment_metadata() {
    let mut value = row(1,0,1,0);
    value["media_fragments"] = json!([{"segment":1,"frame_in_segment":0,"pts_100ns":0,"duration_100ns":10000}]);
    let fixture = Fixture::new(&[value.clone()]);
    let before = fs::read(path(&fixture.root,ArtifactKind::Journal(StreamId::Frames))).unwrap();
    let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
    let actual = groups.segment(MonitorId(0),&segment(0,1,1,1),&|| Ok(())).unwrap();
    let prior: Frame = serde_json::from_value(value).unwrap();
    assert_eq!(serde_json::to_value(&actual[0]).unwrap(),serde_json::to_value(prior).unwrap());
    groups.finish(&|| Ok(())).unwrap();
    assert_eq!(fs::read(path(&fixture.root,ArtifactKind::Journal(StreamId::Frames))).unwrap(),before);
}
#[test]
fn multiple_merge_passes_are_counted_and_independent_of_requested_group_order() {
    let mut rows = Vec::new();
    for position in 0..1024 {
        for id in 1..=17 { rows.push(row(rows.len() as u64 + 1,0,id,position)); }
    }
    let fixture = Fixture::new(&rows);
    let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
    assert_eq!(groups.diagnostic.counts.raw,17408);
    assert_eq!(groups.diagnostic.counts.ordered_reads,17408 * 3); // input + two bounded merge passes
    for id in (1..=17).rev() {
        let actual = groups.segment(MonitorId(0),&segment(0,id,1024,1024),&|| Ok(())).unwrap();
        assert_eq!(actual.len(),1024);
        assert_eq!(actual[0].seq,u64::from(id));
        assert_eq!(actual[1023].seq,1023 * 17 + u64::from(id));
    }
    groups.finish(&|| Ok(())).unwrap();
    assert_eq!(groups.diagnostic.counts.consumed,17408);
}
#[test]
fn corrupt_private_index_or_projection_cannot_complete() {
    for corrupt_index in [true,false] {
        let fixture = Fixture::new(&[row(1,0,1,0)]);
        let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
        if corrupt_index { groups.index.set_len(1).unwrap(); }
        else {
            // This one-run fixture has exactly this private sorted projection.
            File::options().write(true).open(fixture.groups().join("frames-0-0.jsonl")).unwrap().set_len(0).unwrap();
        }
        assert!(groups.segment(MonitorId(0),&segment(0,1,1,1),&|| Ok(())).is_err());
        assert!(groups.finish(&|| Ok(())).is_err());
        drop(groups); assert!(!fixture.groups().exists());
    }
}
#[test]
fn cancellation_during_index_and_after_consumption_does_not_finish() {
    let fixture = Fixture::new(&[row(1,0,1,0)]);
    let cancel_index = || if fixture.groups().join("groups.idx").exists() {
        Err(io::Error::new(io::ErrorKind::Interrupted,"cancel index"))
    } else { Ok(()) };
    assert!(FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&cancel_index).is_err());
    assert!(!fixture.groups().exists());
    let mut groups = FrameGroups::build(&fixture.root,&fixture.stage,"final_global",&|| Ok(())).unwrap();
    groups.segment(MonitorId(0),&segment(0,1,1,1),&|| Ok(())).unwrap();
    assert!(groups.finish(&|| Err(io::Error::new(io::ErrorKind::Interrupted,"cancel finish"))).is_err());
    drop(groups); assert!(!fixture.groups().exists());
}

#[cfg(feature = "dev-log")]
#[test]
fn repair_scan_diagnostics_distinguish_complete_and_partial_input() {
    let complete = Fixture::new(&[row(1,2,7,0)]);
    let mut malformed = row(1,2,8,0); malformed["encoded"] = "bad".into();
    let incomplete = Fixture::new(&[malformed]);
    let log = crate::devlog::capture_fixture(|| {
        let mut groups = FrameGroups::build(&complete.root,&complete.stage,"final_global",&|| Ok(())).unwrap();
        groups.segment(MonitorId(2),&segment(2,7,1,1),&|| Ok(())).unwrap();
        groups.finish(&|| Ok(())).unwrap();
        drop(groups);
        assert!(FrameGroups::build(&incomplete.root,&incomplete.stage,"live_bundle",&|| Ok(())).is_err());
    });
    assert!(log.contains("scope=final_global raw_rows=1 parsed_rows=1 encoded_frames=1 sort_reads=1 index_reads=1 groups=1 segment_consumed=1"));
    assert!(log.contains("outcome=complete"));
    assert!(log.contains("monitor=2 segment=7 consumed=1"));
    assert!(log.contains("scope=live_bundle raw_rows=1 parsed_rows=0 encoded_frames=0 sort_reads=0 index_reads=0 groups=0 segment_consumed=0"));
    assert!(log.contains("outcome=incomplete"));
}
