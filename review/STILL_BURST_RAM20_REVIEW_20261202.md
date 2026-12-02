# Still burst RAM20 — implementation and static review

Date: 2026-12-02. Baseline: M1_test fbb7168 plus delivered encoder negotiation and still-burst documentation.

## Result

The main queue has twenty uncompressed native-resolution CPU images per selected
monitor. The existing native history/copy pool remains; extra pending GPU leases
are capped at three. Selected private/quiet frames transfer early, before causal
permission, but publication remains approval-gated. Shared work retains original
metadata and one encode; late before promotes a waiting job. PNG rate exhaustion
waits instead of dropping; healthy selected rows and normal still drain survive
delay. Video/input deadlines, forced OS bounds and original temporal/privacy
selection remain in force.

## Independent review

The independent critic reviewed immutable v1–v4 task diffs against the pre-task
working tree. Resolved findings: shared-job promotion/eviction synchronization;
pause extension must not bypass input/video or unrelated capture watchdogs;
input-only/empty drain must not extend Stop; memory peaks must include old/new
pool coexistence. A final author check found test unwraps requiring Debug on the
Display-only ProbeError; v4 changed only those test error extractions. The critic
accepted v4 statically, including those corrections, and found no remaining
confirmed blocker or unrelated scope change. This is not compiler/runtime proof.

## Verification

- Static `git diff --check`: passed.
- Original specification PDF and earlier encoder/encode/video/README/package-test
  work match the pre-task baseline byte for byte.
- New tests cover raw pool capacity, private publication gating, actual PNG burst
  pacing/reuse, late-before promotion, selected row lifetime/stall, and independent
  finalization deadlines. An ignored Windows D3D fixture supplies twenty known
  3000x2000 raw patterns through the actual native/readback/shared RAM path.
- No project build, tests or hardware runs were executed. Run the commands and
  full WGC/input/Pause/Stop/multi-monitor/software-video/hardware-video matrix in
  `doc/SCREEN_FIX_M1_STILL_BURST_ADDENDUM.md`. Readback throughput remains to be
  measured; a native-pressure loss in isolated T22 is a failed acceptance.

## Applying this delta

Extract the `screen_fix/` tree over the current branch with the earlier encoder
negotiation changes applied. This archive contains only this task's changed files;
it contains no original PDF, recording data, build products or git state. Existing
functionality was extended in place; no unrelated refactoring is included.
