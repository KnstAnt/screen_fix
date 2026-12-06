# Whole-frame test import correction — 2026-12-03

The complete user log event-pipeline-20261203-164207.log ends with RESULT FAIL
and FINISH. Both workspace configurations and core ignored-test discovery fail
with the same E0603: the new Windows repair history fixture imported Observation
and ObservationKind through the private reconcile module. This author error was
missed by the prior static review. No core test results can be inferred from this run.
The recorder release build succeeds, and the isolated native foreground-owner test passes.

Expose only these two crate-private types through a test-only Windows re-export;
update the fixture import. The reconcile module remains private and the production
revocation algorithm is unchanged. Check the other new test imports against their
module/type visibility and both dev-log configurations.

The same log reports unused Event and Diagnostics::note in a non-dev-log library
build. All production call sites are dev-log-gated; the no-log unit test deliberately
uses the no-op note method. Gate the enum and method with any(dev-log,test), retaining
both test configurations and all enabled diagnostic behavior. No allow(dead_code),
fake references or changes to capture/repair decisions are introduced.

Independent static review: accepted; the critic rechecked the other newly added test imports and feature guards. No build, test, formatter or application was run here.
Apply this delta after screen_fix_whole_frame_repair_delta_20261203.zip.
