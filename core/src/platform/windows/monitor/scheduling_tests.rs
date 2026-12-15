//! E4 scheduling regressions: real policy predicates, controlled clocks.
use super::*;
use std::num::{NonZeroU32, NonZeroU64};
use crate::protocol::{ClockOrigin, QpcFrequency, WindowId, FocusGeneration,
    ipc::{ProcessInstance, elevated::VisitBinding}};
use super::super::context::identity::WindowProcess;

fn frame() -> Admitted {
    Admitted {
        receipt: Receipt { qpc: QpcTick(1_100),
            clock: ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) },
            boundary: AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) },
            tick_anchor: None },
        wgc_time_100ns: 10_000, source_time: SessionTimeUs(1_000),
        recv_time: SessionTimeUs(1_100),
    }
}
fn window() -> WindowProcess {
    WindowProcess { window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 },
        thread: NonZeroU32::MIN }
}

#[test]
fn ordinary_snapshot_cannot_admit_an_elevated_capture() {
    let policy = FramePolicy::default();
    let frame = frame();
    policy.publish(Some(window()), SessionTimeUs(500), frame.receipt.boundary, false);
    let mut updates = policy.connect_media(Default::default());
    assert!(updates.latest().elevated().is_none());
}

#[test]
fn elevated_capture_tracks_the_original_visit_cutoff() {
    let policy = FramePolicy::default();
    let mut video = policy.connect_media(Default::default());
    let mut delayed = policy.connect_media(Default::default());
    let frame = frame();
    let visit = VisitBinding { epoch: frame.receipt.boundary.epoch, source_generation: NonZeroU64::MIN,
        grant: NonZeroU64::MIN, witness_revision: 0, foreground: window().into(), focus_generation: FocusGeneration(1),
        focus_revision: 0, resync_revision: NonZeroU64::MIN };
    policy.publish_elevated(visit, QpcTick(500), QpcTick(500), SessionTimeUs(500),
        frame.receipt.boundary, frame.receipt.clock);
    let mut updates = policy.connect_media(Default::default());
    let binding = updates.latest().elevated().unwrap().clone();
    assert!(binding.capture_visit_at(frame.receipt.boundary.epoch, frame.source_time, frame.recv_time));
    let epoch = frame.receipt.boundary.epoch;
    let revision = policy.event_revision();
    policy.fixture_with_write(|| {
        let current = video.latest();
        assert_eq!(current.revision, revision);
        assert!(current.video_source(epoch, SessionTimeUs(900), SessionTimeUs(1_100)).is_some());
    });
    let issued = video.latest().clone();
    policy.restrict_elevated(visit, QpcTick(900));
    assert!(issued.video_source(epoch, SessionTimeUs(900), SessionTimeUs(1_100)).is_some(), "issued snapshots are immutable");
    for consumer in [&mut video, &mut delayed] {
        assert!(consumer.latest().video_source(epoch, SessionTimeUs(500), SessionTimeUs(800)).is_none());
    }
    assert!(updates.latest().bans.prohibited(epoch, crate::package::revocation::timeline::Bounds { earliest: frame.source_time, latest: frame.source_time }));
    assert!(updates.latest().elevated().is_none());
}

#[test]
fn e4_sleep_adjustment_precedes_conversion_timeout_once() {
    let start = Instant::now();
    let initial = SuspendMarks { sequence: 0, suspend: None, resume: None };
    let resumed = SuspendMarks { sequence: 1, suspend: Some(QpcTick(1)), resume: Some(QpcTick(2)) };
    let mut watch = SuspendWatch::new(initial);
    let mut deadline = start + CONVERSION_DEADLINE;
    let now = start + Duration::from_secs(30);
    assert!(!conversion_expired(Some(&mut deadline), &mut watch, resumed, now));
    assert_eq!(deadline, now + CONVERSION_DEADLINE);
    // Every submission route uses this same delivery gate. Same marks do not
    // renew the deadline on a subsequent delivery/approval wake.
    assert!(!conversion_expired(Some(&mut deadline), &mut watch, resumed, now + Duration::from_secs(1)));
    let expires = deadline;
    assert!(conversion_expired(Some(&mut deadline), &mut watch, resumed, expires));
    assert_eq!(deadline, expires);
}
