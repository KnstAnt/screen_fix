# Zero-based monitor identity correction — 2026-12-05

## Observed failure

User reports `screen-fix-report-31124-1796427659693318400-0.json` and `screen-fix-report-31124-1796427659855145100-1.json` describe failed attempt `18ee316efcada57c-7994-0`. Capture started, then live ownership failed around 1.17 seconds on monitor 0. The final report records zero verified video frames and `Inconsistent live correction ownership or provenance`. The later Interrupted cause follows failure/Stop; it is not the initiating defect.

## Confirmed cause and correction

UI display assignment in `ui/src/app.rs` starts MonitorId at zero. The new bundle parser in `core/src/platform/windows/live_repair/bundles.rs` incorrectly required a nonzero monitor number. Registering the first ordinary video segment follows `register_video -> publish_dependencies -> dirty("0-1", false) -> parse_identity -> failure`. The file has already moved into its private bundle, but READY and registration commit have not occurred; the failed attempt must not be presented as complete.

Remove only the monitor-zero rejection. Retain canonical numeric-name validation, u32 range checking, nonzero segment numbering, transfer reservation/commit, provenance validation, revocation routing, and full final verification. No recovery of the already failed attempt is claimed.

The regression reuses `handoff_fixture` and real registration for monitors 0 and 1, checks the committed generation, READY and file transfer, exercises claim return, epoch invalidation and frame-withdrawal routing, and retains malformed-name/segment-zero rejection. Its media placeholder exercises ownership transfer only, not the native codec. No existing test is removed or weakened.

## Validation and limitation

Before this fix, user log `event-pipeline-20261205-021611.log` passed all 31 current matrix stages, with zero failures and zero skips. Core passed 272/279 tests; recorder build succeeded. All nine stress peaks saved 20/20 frames and sustained 6 FPS saved 60/60. Sustained 20/60 FPS had accounted drops under the existing bounded queue contract. Those results qualify r3 scenarios only: they missed monitor zero because the relevant fixtures used monitor 1.

Author and independent Critic traced the zero-ID defect statically. No local build, typecheck, formatter, test, application or benchmark was run. r4 compilation and execution remain pending. Repeat the Windows matrix and a real UI recording with display 0, including Stop and final verification. Passing the prior matrix did not establish absence of production regressions.

## Delivery

`screen_fix_audit_remediation_full_r4_20261205.zip` is a standalone complete archive. `screen_fix_monitor_zero_fix_delta_20261205.zip` contains only changes relative to r3. Both include source, regression and current documentation. Archive member bytes and SHA-256 inventory are verified against the workspace; no other production source change is included.
