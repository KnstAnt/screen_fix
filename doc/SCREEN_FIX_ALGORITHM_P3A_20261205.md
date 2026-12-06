# P3a — resident history metadata

Status: implemented and statically accepted by the point and plan owners. Compilation and
execution are explicitly prohibited for this work; no build, check, formatter,
test, application or benchmark has been run. Runtime performance is unmeasured.
Base: accepted P2 full archive, SHA-256
`85ae81fcccc38a9fffd38d165e2714e828b1e714cc20fd0583688f9a553209c5`.
The earlier P3a recovery WIP is incorporated; do not apply it after this delivery.

## Result and cost

`Control::history_inner` first selects a Head plus its validated index from the
existing 32-entry resident deque when ROOT transaction/raw revision/registration/
clock and epoch match. This eliminates the `incremental::epoch_state` filesystem
lookup for that path. Current ROOT and failed-state checks remain; a changed ROOT
returns RefreshSnapshot, and the caller reacquires an acknowledged raw prefix.
`proof_identity` uses the same immutable Head selection with its existing pinned
ROOT semantics. Misses retain the prior disk lookup and builder/reopen path.

`Handle::read_epoch` can reuse the exact registered Epoch attached to that resident
entry. The first file read after an index becomes resident attaches its descriptor;
subsequent unchanged reads bypass `read_json`. This is not a second authority cache:
metadata is lost with resident eviction, invalidated by a different ROOT key and
bounded together with the existing index. Before and after selection, registration
must have the same generation, no transfer in flight and no closure. Failure and
cancellation still error. An epoch closure with `Some(i64::MAX)` remains closed.

The statically determined warm-path change is zero Head-file reads and zero
Epoch-file reads after metadata attachment for the unchanged resident request.
That is a control-flow result, not a measured runtime result. Required interval
access, withdrawal marker checks, snapshot setup, registration mutex observations,
health checks and durable-prefix selection remain. P3a still creates its snapshot
directory; P3b is a separate review gate. No numerical latency improvement is claimed.

## Race and lifetime reasoning

- Head metadata is inseparable from the selected immutable index, ROOT key and
  artifact revision. Rebinding after a ROOT change clears the cached Epoch.
- `remember_head` preserves the old current-ROOT recheck before constructing the
  returned History; publication during selection causes a whole-snapshot refresh.
- Epoch content cannot change without a registration transfer. A same-generation
  raw/ROOT advance therefore cannot change the Epoch returned between the two
  registration observations. The only production consumers are image readiness
  and `Snapshot::history`; neither treats Epoch metadata alone as permission.
  The latter always checks the durable prefix/current ROOT through Control.
- A transfer may replace the epoch file before committing generation. Both
  metadata observations exclude in-flight transfer; a race falls back to the
  original complete-file read. The old observed registration generation remains
  dirty until later processing, as before.
- Registration and history locks are never nested; all disk IO remains outside
  them. Resident removal collects entries before dropping their final leases.
  Pinned History readers retain their immutable index across eviction/replacement.
- All accepted raw events, late-event reconciliation, withdrawal, current failure,
  Stop behavior, source/display predicates, ROOT durability and final sealed
  reconstruction are retained.

## Authored verification, not executed

Five regression tests exercise actual Handle/Control paths:

1. Warm Head/Epoch read counters remain unchanged; late raw evidence still requests
   a new durable prefix and withdraws the affected source, with no resurrection.
2. Registration commit between metadata selection and return rejects the old
   Epoch and preserves a closed `Some(MAX)` after subsequent cache reuse. With no
   new raw evidence, registration-only adoption must perform the Head lookup;
   subsequent warm queries reuse the new ROOT without metadata file reads.
3. In-flight transfer and closure force file reads; registration failure and
   cancellation between selection/return remain errors.
4. Wrong generation, clock, admission epoch or source/start cannot reuse/replace
   the descriptor; resident eviction removes metadata while a pinned history lives.
5. A late-event ROOT publication between Head selection and current-ROOT recheck
   refreshes the old snapshot and denies the affected source.

The existing tests for old snapshots, future private Head preparation, >32-epoch
reopening, pinned replacement, original failure, registration-only updates and
sealed reference equality remain unchanged. The 10/100/1000/5000 performance
fixture now records `warm_head_reads`, `warm_head_reuses`, `warm_epoch_reads` and
`warm_epoch_reuses` separately and asserts zero warm metadata file reads after
attachment. `history_head_reuse` and `history_epoch_reuse` are bounded diagnostic
count stages; their zero durations mean reuse events, not zero total lookup cost.
The r8 PASS32 result is historical and does not qualify P1/P2/P3a source.
