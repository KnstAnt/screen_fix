# Event-driven live correction — 2026-12-04

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](doc/SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

## Apply the previously issued delta (historical delivery instructions)

Extract this cumulative delta over `screen_fix_live_repair_full_20261204.zip`, replacing
matching files under `screen_fix/`. It includes the earlier test-build, try_update,
Stop-fixture and PNG-startup fixes, so no intermediate delta is required. No file removal
is required. FULL_ARCHIVE_SHA256.txt describes the resulting complete tree, not only the delta.

## Change

Existing PNG/video owners now wait for meaningful notifications and concrete deadlines.
Three 5 ms retry paths are removed. Permission waits are distinct from PNG pacing;
exempt jobs cannot spin on unavailable proof. Existing fast proof, queue priorities,
current-version repair, bounded memory, whole-frame exclusion and Stop closure remain.
No codec, capture-selection, UI or dependency replacement is included. Video's only new
selection-site change adapts the typed permission result to its existing Option<bool> path.

The detailed plan and review record are in doc/SCREEN_FIX_EVENT_REPAIR_PLAN.md.
Specification, architecture and algorithms addenda describe the scheduling refinement.
Necessary full provenance/history scans remain and can still delay the sole PNG owner.

## Validation

No build, typecheck, formatter, test or application was run for this revision, in accordance
with the project restriction. Independent static review and archive integrity checks are
not Windows execution evidence. Use the existing complete Windows test runner, including
both dev-log modes and isolated native probes, then check interactive Start/window selection,
allowed/denied window changes, PNG bursts, pause/resume and Stop with late events.

New focused regressions cover notification routing, proof/time boundaries, pending exempt
jobs, other ready jobs, cancellation/Stop/deadline drainage, no repeated PNG snapshots on
unchanged notifications, epoch-triggered deletion, and fast-proof publication without a
repair-revision change. Existing native current-version repair/codec tests are retained.
