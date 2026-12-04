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
        dequeued_time: SessionTimeUs(1_100), recv_time: SessionTimeUs(1_100),
    }
}
fn window() -> WindowProcess {
    WindowProcess { window: WindowId(1), process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 5 },
        thread: NonZeroU32::MIN }
}

#[test]
fn e4_approval_original_bound_survives_repeated_service() {
    let policy = FramePolicy::default();
    let frame = frame();
    policy.publish(Some(window()), SessionTimeUs(500), frame.receipt.boundary, false);
    let until = SessionTimeUs(21_000);
    let mut log = AdmissionLog::default();
    // Ordinary admission does not wait for a later observation to cover the
    // frame, and silence beyond the old TTL does not expire its authority.
    for now in [1_100, 21_000, 10_000_000] {
        assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(now), &mut log), ApprovalDecision::Ready(_)));
    }
    // Only an actual transient read failure waits. Repeated service cannot
    // extend the original contention bound, even with a valid stored policy.
    policy.fixture_with_write(|| {
        for now in [1_100, 8_000, 20_999] {
            assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(now), &mut log), ApprovalDecision::Waiting));
        }
        assert!(matches!(approval_decision(&policy, &frame, until, until, &mut log), ApprovalDecision::Rejected));
    });
    // A readable policy at the bound is valid without a refreshing publish.
    assert!(matches!(approval_decision(&policy, &frame, until, until, &mut log), ApprovalDecision::Ready(_)));
}

#[test]
fn e4_approval_publication_revocation_and_epoch_are_rechecked() {
    let policy = FramePolicy::default();
    let mut frame = frame();
    let until = SessionTimeUs(21_000);
    let mut log = AdmissionLog::default();
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_100), &mut log), ApprovalDecision::Rejected));
    policy.publish(Some(window()), SessionTimeUs(500), frame.receipt.boundary, false);
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_100), &mut log), ApprovalDecision::Ready(_)));
    // A policy observed after the caller's receipt still needs a fresh read.
    policy.publish(Some(window()), SessionTimeUs(1_100), frame.receipt.boundary, false);
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_000), &mut log), ApprovalDecision::Waiting));
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_100), &mut log), ApprovalDecision::Ready(_)));
    frame.receipt.boundary.epoch = AdmissionEpoch(2);
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_100), &mut log), ApprovalDecision::Rejected));
    frame.receipt.boundary.epoch = AdmissionEpoch(1);
    policy.clear();
    assert!(matches!(approval_decision(&policy, &frame, until, SessionTimeUs(1_100), &mut log), ApprovalDecision::Rejected));
}

#[test]
fn e4_elevated_private_staging_predicate_is_preserved() {
    let policy = FramePolicy::default();
    let frame = frame();
    let visit = VisitBinding { epoch: frame.receipt.boundary.epoch, source_generation: NonZeroU64::MIN,
        grant: NonZeroU64::MIN, witness_revision: 0, foreground: window().into(), focus_generation: FocusGeneration(1),
        focus_revision: 0, resync_revision: NonZeroU64::MIN };
    policy.publish_elevated(visit, SessionTimeUs(500), SessionTimeUs(500), SessionTimeUs(500),
        frame.receipt.boundary, frame.receipt.clock);
    let result = approval_decision(&policy, &frame, SessionTimeUs(21_000), SessionTimeUs(1_100), &mut AdmissionLog::default());
    let ApprovalDecision::Ready(approval) = result else { panic!("private staging should remain eligible") };
    assert!(!approval.contains_source(frame.source_time), "not yet certified for publication");
    assert!(approval.can_stage(frame.source_time, SessionTimeUs(1_100)));
    policy.restrict_elevated(visit, QpcTick(900));
    assert!(matches!(approval_decision(&policy, &frame, SessionTimeUs(21_000), SessionTimeUs(1_100),
        &mut AdmissionLog::default()), ApprovalDecision::Rejected));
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
