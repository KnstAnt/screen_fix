# C6.5 live correction — implementation and verification

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](../doc/SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

Date: 2026-12-03 (Europe/Moscow)
Baseline: current source after `screen_fix_live_repair_contract_docs_delta_20261203.zip`.
Status: implementation and regression source completed; independent connected static review accepted (v8, 2026-12-03).
No build, typecheck, formatter, test or application was run by the assistant.
The user's earlier successful `event-pipeline-20261203-164900.log` predates this change.

## Result and scope

- L1: current display approval governs repeats; native/withdrawal revisions close the
  affected open prefix. Old queued/previous sources use temporal history or a bounded
  current proof cache. The fast frontier requires strictly separated normalized reads.
- L2: verified ordinary segments move to private immutable bundles, READY last. One
  correction thread snapshots an acknowledged evidence prefix and registration generation.
  Changes are physically repaired during recording; callbacks perform no codec/file work.
- L3: existing whole-frame selector, source decoder, software encoder scheduler and MP4
  verification remain authoritative. CURRENT commits before predecessor deletion. Bundle
  IDs are local; final exclusive installation remaps them above all capture IDs. PNG
  correction runs on the sole PNG writer with shared-digest protection. Persistent source
  withdrawals prevent forbidden occurrences from returning through either media path.
- L4: capture stops within existing bounds; long PNG work yields to the final owner.
  Post-capture repair joins the live chain. Subscription closure follows completed
  postprocessing AND at least one second from fixed Stop. Accepted close/drain evidence
  is sealed. Equivalent histories reuse staged media; changed histories repair current
  versions. Cleanup, reference checks and final revision validation precede Complete.
- L5: regression source added and static review performed separately from execution.
  Windows runtime acceptance is outstanding, not an omitted implementation step.

The approved combined memory peak keeps GPU4/RAM20 capture limits plus one serial repair
codec chain. No whole-attempt pixel storage or extra per-monitor repair chain is added.
Metadata proofs can overlap across bounded monitor owners and the PNG owner. Active repair
leases enforce suspend bounds independently of capture Stop; idle scopes retain no stale
suspend deadline. Session-end, disk freshness/space and codec progress checks still apply.
C6.2's accepted-event limitation and original PDF remain unchanged.

## Reused paths and new ownership

`repair.rs`, `repair_video.rs`, existing revocation history/index/mapping and the existing
PNG worker retain selection, codec, timing, digest and package validation algorithms.
`live_repair.rs` with `bundles.rs` and `images.rs` adds the ownership boundary required to
use them during recording. Capture journals keep their sole writers. Final frames mapping
replacement occurs only after producer closure; failed transactions remain Incomplete.

Semantic repair revisions retain every raw read but avoid rescanning for unchanged,
sequential same-grant observations. Such reads may expand permission, so the optimization
is monotonic conservative retention, not a claim of identical histories. A finite snapshot
fence defers newer media. Unproved sources may be omitted at Stop under C6.4 without a
persistent withdrawal solely due to interrupted proof.

## Regression coverage and limits

- Real raw journal, normalization and interval History: old allowed vs old forbidden
  queued sources, no prior bundle, source withdrawal after reopen, stable/Unknown reads,
  overlapping/touching brackets and retained evidence for delayed events.
- Production Video::next_frame fixture: display-gap prefix drain, no forbidden repeats,
  and restart with an IDR while retaining an old permitted picture.
- PNG owner: physical deletion, shared digest retained, immutable occurrence withdrawal,
  Stop interruption of snapshot/history work and cleanup transfer without attempt failure.
- Controller: active lease reference count, actual fixture power marks propagated to the
  repair deadline, unchanged capture Stop deadline and no stale guard after lease release.
- Actual live Owner thread: explicit registration closure/join and empty final installation.
  This is distinct from the direct transaction/native media test below.
- Existing isolated ignored native qualification now checks two successive CURRENT
  corrections at 10/30 FPS, physical predecessor removal before Stop, no version change
  on identical evidence, decoded picture identity/timing and final canonical journal mapping.
  It invokes bundle processing directly; it does not simulate the UI or WinEvent thread.
- Fixed Stop minimum arithmetic, changed/equivalent accepted histories, after-domain events,
  changed endpoints/interior gaps, interrupted/corrupt indices.

All these fixtures are source-reviewed, not executed. Real-window switching, long recording,
UI responsiveness, resource peaks and Stop timing still require the user's Windows run.
No numerical completion-latency guarantee is inferred: metadata/index/container validation
still scans history, and actual late exclusions can require bounded segment re-encoding.

## User verification entry points

The existing `tools/test-event-pipeline.ps1` includes non-ignored core tests with/without
`dev-log` and the isolated ignored native qualification; its command names are unchanged.
For targeted native qualification:

```powershell
cargo test -p screen-fix-core --release --lib platform::windows::repair_video::tests::repair_non_idr_chain_and_whole_frame_exclusion -- --exact --ignored --nocapture --test-threads=1
```

The delta replaces changed files in place and contains no build output or full source archive.

## Independent final review

The critic accepted the immutable v8 source/documentation snapshot against the stated
baseline. No proven blockers remained. Review specifically closed source reuse, semantic
Snapshot scheduling, touching-bracket fast proof, cooperative PNG Stop handoff, active
suspend budgeting and fixture correctness. Changes were judged necessary for C6.5 and
predominantly reuse existing algorithms. The review did not execute builds or tests.

Windows acceptance remains open: both feature configurations, full test matrix, native
codec qualification, actual window switching, long recordings, responsiveness, combined
resource peak and Stop/OS timing. Static acceptance does not substitute for these results.

## Windows build feedback and correction — 2026-12-04

`event-pipeline-20261204-011228.log` reports recorder build success, but
workspace tests in both feature configurations and core ignored-test discovery
failed to compile (eight E0277 errors). The errors are in
`retained_ordinary_picture_drains_at_gap_and_restarts_with_idr`: Result::unwrap
requires Debug, which ProbeError does not implement. The earlier static review
missed this defect; its acceptance of this fixture's compilation is withdrawn.
The isolated native foreground-owner test passed; this does not qualify live repair.

All eight affected expressions now convert ProbeError using the existing
`to_error(FailureComponent::Video)` before unwrap. Assertions, expected results
and production behavior are unchanged. The two deprecated atomic fetch_update
calls use try_update per the user's instruction and compiler recommendation;
orderings, checked increments and error propagation are unchanged.
No build, tests or application were run for this correction. A fresh Windows
run is still required; the supplied failed matrix is not runtime acceptance.

## Windows execution follow-up — 2026-12-04 01:23 MSK

`event-pipeline-20261204-012333.log`: recorder/test compilation succeeded with
no compiler warnings. Core tests: 197 passed / 1 failed without dev-log;
204 passed / 1 failed with dev-log. All 26 separately invoked native tests,
including whole-frame codec repair and the large-frame stress matrix, passed.
The script reports 31 stages, 2 failed, 0 skipped.

Both failed stages contain the same failing test:
`stop_transfers_png_work_without_marking_an_unexamined_source`. Its boundary
fixture sets Stopping and cutoff fields but does not latch the separate Stop
request read by live PNG cancellation. Thus History returned Ok before the
assertion attempted to unwrap an absent error. The test now invokes the existing
request_stop() and asserts the request is visible before setting the boundary.
All original Interrupted, omission, no-withdrawal, no-fault and cleanup-transfer
assertions remain unchanged. Production code and the shared boundary fixture
are unchanged. Earlier static acceptance missed this fixture setup defect.

This corrected fixture has not been run. The matrix remains failed until a new
execution confirms it; passing codec/stress fixtures do not establish full
interactive window-switching behavior, actual Stop latency or live joint peak.

## Startup regression correction — 2026-12-04

The user's `event-pipeline-20261204-015439.log` confirms the preceding test-fix
revision passed all 31 script stages (198 core tests without dev-log, 205 with it,
26 isolated native tests including codec repair and stress; no failed/skipped
stages). This evidence does not qualify subsequent changes or interactive startup.

Two real startup reports (`screen-fix-report-21528-1796339136283254500-0.json`
and `screen-fix-report-21528-1796339154032796300-1.json`) show a pre-admission
failure: video / Maintain live correction ownership, secondary stills failure,
no session time and zero captured frames or journal data rows. The real PNG
worker starts before foreground admission. Its first drain iteration entered live
correction, whose active-session guard correctly rejected Starting. Previous
fixtures did not cover that connected startup path; its prior acceptance is withdrawn.

Correction: the PNG owner skips live correction until the existing started()
predicate confirms an admitted clock. Stop handoff remains first; correction
revisions are not consumed while waiting. The normal Control notification wakes
the owner after admission; disk, lifecycle and cancellation checks remain unchanged.
No capture, permission, codec, file-publication or resource-limit rule is relaxed.

Regression source now exercises the actual PNG run/drain with a real dispatcher
and journal, including Starting without a repair fault, correction and physical
removal after admission, and cancellation before admission. Channel barriers
synchronize the checks and release on unwind. This new regression has not been
compiled or executed. Actual startup and recording still need Windows confirmation.

Separate observation: normal PNG idle waiting is event/deadline driven, but
pending live correction retries at 5 ms and rescans provenance; the video live
owner also wakes every 5 ms while idle. These scheduling paths are unchanged by
this startup fix. Their runtime cost has not been measured; no performance fix
or new event-only scheduling design is claimed here.


## Event-driven scheduling follow-up (2026-12-04)

Reuses the existing PNG owner, live-video owner, bounded queues and pipeline Wake latch.
The video-owner tick, grouped PNG retry and per-PNG permission retry no longer use 5 ms
polling. Explicit epoch/fence dependencies and observed revisions drive retries; ordinary
pacing remains separate. Both selection and deadline calculation account for fast source
permission becoming available on a second stable observation without a repair revision.
Stop still uses the withdrawal-first existing permission path. Current-version bundle
transactions and shared-digest image correction are unchanged.

Added regression coverage: durable correction routing, unchanged capture mailboxes,
strict PNG/non-strict video time boundaries and closed epochs, exempt pending jobs,
ready-job progress, no stale pacing wake, cancellation/finalization, real pending PNG
proof without repeated snapshots, real epoch-triggered image removal, and real fast-proof
publication with/without Stop. Existing tests retain their assertions after typed-result
adaptation. Exact time readiness is covered through predicate/queue tests; a timed native
owner run is not claimed. Source/manifest comparisons are static integrity checks only.

Compilation, test execution and interactive Windows qualification remain pending for this
revision. See SCREEN_FIX_EVENT_REPAIR_PLAN.md for item-level Critic decisions and scope.
