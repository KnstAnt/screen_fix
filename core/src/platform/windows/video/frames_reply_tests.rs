// Production Frames intake, publication and journal. The fixture supplies
// a released part instead of an MF writer and controls the peer's mark.
use super::*;
use crate::platform::windows::{live_repair::tests::{frame, handoff_summary}, mp4};
use crate::protocol::SegmentId;
use std::path::PathBuf;

use crate::platform::windows::video::{FinishMessage, FinishReply};

fn gap(slot: u64) -> Packet {
    packet(1, slot, 200 + slot as i64 * 100).unwrap_or_else(|e| panic!("{e}"))
}

fn segment(dir: &Directory, slot: u64) -> (Packet, mp4::SegmentToVerify, PathBuf) {
    let source = frame(slot + 1, 100 + slot as i64 * 100);
    let id = SegmentId(2 * slot as u32 + 1);
    let mut summary = handoff_summary(&source, id);
    summary.common_start_us = source.source_t_us;
    let at = slots::Slot { index: slot, start: source.source_t_us, end: SessionTimeUs(source.source_t_us.0 + 100) };
    let mut row = slots::Row::pending(MonitorId(1), AdmissionEpoch(1), at, at.end, at.end,
        Some(slots::Source { metadata: &source, change: Some(1.0), repeated: false }), Some(false));
    row.verified(id, 0, 0, 1000);
    row.published_t_us = Some(at.end);
    row.decision_grace_us = Some(0);
    row.flush_after = true;
    let original = dir.0.join("released.bin");
    let path = dir.0.join(format!("slot-{slot}.mp4"));
    std::fs::write(&original, b"released").unwrap();
    let verified = mp4::released_copy(&original, path.clone(), id, vec![(0, 1000)], [320, 240]);
    let media = Verifying { summary, index: Vec::new(), verified: None };
    (Packet { rows: vec![row], media: vec![media], live: None, reply: None, progress: None }, verified, path)
}

struct Trial {
    merge: Merge,
    dir: Directory,
}

type Ready = (channel::Sender<FinishMessage>, mp4::SegmentToVerify, PathBuf);

fn submit(t: &Trial, tx: &channel::Sender<Packet>, slot: u64) -> Ready {
    let (mut packet, part, path) = segment(&t.dir, slot);
    let (reply, answer) = channel::channel_with_capacity(t.merge.wake.clone(), 1);
    packet.reply = Some(answer);
    tx.send(packet);
    (reply, part, path)
}

fn complete((destination, part, path): Ready) -> PathBuf {
    let (probes, _rx) = channel::channel(Default::default());
    FinishReply { destination, reports: None, probes }.deliver(Ok(Some(part)));
    path
}

impl Trial {
    fn new() -> (Self, channel::Sender<Packet>) {
        let (dir, merge, mut send) = fixture("reply", 2).unwrap_or_else(|e| panic!("{e}"));
        (Self { merge, dir }, send.remove(0))
    }

    fn step(&mut self, peer: i64) {
        let m = &mut self.merge;
        m.lanes[1].mark = (MarkTag::Open(1), SessionTimeUs(peer), 0);
        let finishing = m.lanes.iter().all(|lane| lane.rows.is_closed());
        m.receive_admission();
        m.receive_packets(finishing).unwrap_or_else(|e| panic!("{e}"));
        // Keep the synthetic peer stalled independently of the test sender's lifetime.
        let bounds = [Constraint::Free, m.constraint(&m.lanes[1], false)];
        m.release(&bounds).unwrap_or_else(|e| panic!("{e}"));
    }

    fn drained(&self) -> bool {
        self.merge.lanes[0].rows.is_drained() && self.merge.lanes[0].current.is_empty()
    }
}

#[test]
fn r17_frames_reply_pause_and_reverse_completion() {
    let (mut t, tx) = Trial::new();
    let first = submit(&t, &tx, 0);
    tx.send(gap(1));
    let last = submit(&t, &tx, 2);
    let boundary = t.merge.opened.unwrap();
    t.merge.lanes[0].mark.0 = MarkTag::Closed(1, Some(boundary));
    let path_b = complete(last);
    t.step(1000);
    assert!(!first.2.exists() && path_b.exists());
    assert_eq!(t.merge.published[0].slots, 0);
    assert!(matches!(t.merge.lanes[0].mark.0, MarkTag::Closed(1, Some(_))));
    t.merge.wake.take();
    let path_a = complete(first);
    assert!(t.merge.wake.take());
    t.step(1000);
    assert!(path_a.exists());
    assert!(matches!(t.merge.lanes[0].mark.0, MarkTag::Closed(1, None)));
    assert_eq!(t.merge.published[0].slots, 3);
    assert_eq!(t.merge.published[0].encoded, 2);
    assert_eq!(std::fs::read(path_b).unwrap(), b"released");
}

#[test]
fn r17_frames_reply_stop_late_and_closed() {
    for cancel in [false, true] {
        let (mut t, tx) = Trial::new();
        let job = submit(&t, &tx, 0);
        tx.send(gap(1));
        drop(tx);
        t.step(1000);
        assert!(t.merge.lanes[0].rows.is_drained() && !t.drained());
        t.merge.wake.take();
        if cancel { drop(job); } else { complete(job); }
        assert!(t.merge.wake.take());
        t.step(1000);
        assert!(t.drained());
        assert_eq!(t.dir.0.join("slot-0.mp4").exists(), !cancel);
        assert_eq!(t.merge.published[0].slots, if cancel { 1 } else { 2 });
    }
}

#[test]
fn r17_frames_reply_stop_empty_fifo_pending_result() {
    let (mut t, tx) = Trial::new();
    let job = submit(&t, &tx, 0);
    let deadline = Instant::now() + Duration::from_secs(30);
    budget::stop(&mut t.merge, deadline);
    drop(tx);
    t.step(1000);
    assert_eq!(t.merge.limits.segment, Some(deadline));
    assert!(t.merge.lanes[0].rows.is_drained() && !t.drained());
    let path = complete(job);
    t.step(1000);
    assert!(t.drained() && path.exists());
    assert_eq!(t.merge.published[0].slots, 1);
}

#[test]
fn r17_frames_reply_frames_overflow_keeps_active() {
    let (mut t, tx) = Trial::new();
    let job = submit(&t, &tx, 0);
    t.step(0);
    let (late, abandoned, other) = submit(&t, &tx, 1);
    let capacity = channel::CAPACITY as u64;
    for slot in 2..=capacity { tx.send(gap(slot)); }
    assert!(!late.is_closed());
    tx.send(gap(capacity + 1));
    assert!(late.is_closed());
    complete((late, abandoned, other.clone()));
    let path = complete(job);
    t.step(0);
    assert!(path.exists() && !other.exists());
    assert_eq!(t.merge.lanes[0].head().unwrap().slot, 0);
    assert_eq!(t.merge.lanes[0].current[1].rows.as_slice()[0].slot, 2);
    drop(tx);
    t.step(i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, capacity + 1);
    assert_eq!(t.merge.published[0].encoded, 1);
}

#[test]
fn r17_frames_reply_finish_overflow_wakes_owner() {
    let (mut t, tx) = Trial::new();
    let (reply, _file, path) = submit(&t, &tx, 0);
    let (finish, mut png) = channel::channel(Default::default());
    finish.send(reply);
    t.step(1000);
    for _ in 1..channel::CAPACITY {
        finish.send(channel::channel_with_capacity(Default::default(), 1).0);
    }
    let (next, good, other) = submit(&t, &tx, 1);
    drop(tx);
    t.merge.wake.take();
    finish.send(next);
    assert!(t.merge.wake.take());
    t.step(1000);
    assert_eq!(t.merge.lanes[0].head().unwrap().slot, 1);
    assert!(!path.exists() && !t.drained());
    for _ in 1..channel::CAPACITY { assert!(png.try_recv().is_ok()); }
    let path = complete((png.try_recv().unwrap(), good, other));
    t.step(1000);
    assert!(t.drained() && path.exists());
    assert_eq!(t.merge.published[0].segments.len(), 1);
    assert_eq!(t.merge.published[0].segments[0].segment, SegmentId(3));
}

#[test]
fn r17_frames_reply_ready_behind_unfinished_head() {
    let (mut t, tx) = Trial::new();
    let a = submit(&t, &tx, 0);
    let b = complete(submit(&t, &tx, 1));
    t.step(0);
    assert!(b.exists() && !a.2.exists());
    assert_eq!(t.merge.published[0].slots, 0);
    complete(a);
    t.step(i64::MAX);
    assert_eq!(t.merge.published[0].encoded, 2);
}

#[test]
fn r17_frames_reply_stop_expired_before_publication() {
    let (mut t, tx) = Trial::new();
    let job = submit(&t, &tx, 0);
    t.step(1000);
    drop(tx);
    budget::stop(&mut t.merge, Instant::now());
    let path = complete(job);
    t.step(1000);
    assert!(t.merge.worker.attempt_failed());
    assert!(!path.exists() && path.with_extension("mp4.part").exists());
    assert_eq!(t.merge.published[0].counters.missing_by_reason.get(&slots::Missing::SegmentUnverified), Some(&1));
    assert!(t.drained());
}

#[test]
fn r17_frames_reply_partial_packet_overflow() {
    let (mut t, tx) = Trial::new();
    let mut batch = gap(0);
    batch.rows.extend(gap(1).rows);
    tx.send(batch);
    t.step(250);
    assert_eq!(t.merge.published[0].slots, 1);
    let last = channel::CAPACITY as u64 + 2;
    for slot in 2..=last { tx.send(gap(slot)); }
    drop(tx);
    t.step(250);
    assert_eq!(t.merge.lanes[0].head().unwrap().slot, 1);
    assert_eq!(t.merge.lanes[0].current[1].rows.as_slice()[0].slot, 3);
    t.step(i64::MAX);
    assert!(t.drained());
    assert_eq!(t.merge.published[0].slots, last);
}

#[test]
fn r17_frames_reply_revocation_preserves_slot() {
    let (mut t, tx) = Trial::new();
    let (reply, _part, path) = submit(&t, &tx, 0);
    let (probes, _rx) = channel::channel(Default::default());
    reply.send((Ok(None), None, probes));
    t.step(1000);
    assert!(!path.exists());
    assert_eq!(t.merge.published[0].approval_suppressed, 1);
    assert_eq!(t.merge.published[0].slots, 1);
    assert!(!t.merge.worker.attempt_failed());
}

mod budget { include!("frames_budget_tests.rs"); }
