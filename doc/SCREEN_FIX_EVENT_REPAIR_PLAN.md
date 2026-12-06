# Event-driven live correction plan — 2026-12-04

Baseline: live_repair_full_20261204 plus cumulative startup_fix_20261204.
Authority: the user approved event-driven scheduling and implementation, with independent Critic review of every item. Existing owners, algorithms and bounded pools must be reused. No unrelated refactoring. Compilation and execution remain unperformed unless separately authorized.

## Invariants

Known prohibitions suppress capture, queued sources and repeats immediately. Late accepted events trigger correction during recording. PNG publication/deletion has one owner; video uses one serial bounded repair chain and current verified bundle versions. Stop keeps observation through ordinary postprocessing and at least one second from the original Stop, then closes/drains all accepted events. No unconditional re-encode. No new dependencies, threads or buffer pools.

Notifications are hints; authoritative revisions/queues remain state. Clear the persistent wake latch before reading state, never after the final readiness check. Record only the revisions observed before processing. A later mutation publishes state before waking its consumer. Unrelated wakes do not rebuild histories.

Pending proof must name its dependency: missing epoch registration or future evidence fence. PNG requires fence > latest capture bound; video requires fence >= required fence. A closed epoch can satisfy the fence sooner. For multiple pending rows retain only a pending flag, observed registry revision and earliest time threshold. Convert the remaining QPC session interval to a monotonic wait with conservative rounding; recheck after waking and after Resume. Cancellation and lifecycle deadlines bypass permission waits for terminal handling, never for authorization.

## E1 — Deliver durable notifications

Scope: pipeline.rs, live_repair.rs, controller/worker.rs and focused routing tests. Reuse pipeline::Wake for the existing live owner; connect Control/Policy delivery, initial wake, epoch changes to PNG, and disk state notification. Retain old polling until readiness conversion is complete. Registry and capture state must be committed before notification; no source/codec algorithm changes. Critic checks startup, event-before-bind, native park-token consumption, finish/cancel and notification scope.

## E2 — Represent proof readiness

Scope: live_repair.rs, live_repair/images.rs, live_repair/bundles.rs, affected PNG consumers, video.rs permission-result adapter and existing tests. Replace ambiguous bool/Option results with typed decision/progress and bounded wait conditions, preserve authorization predicates and correction transactions. Add shared revision/time readiness representation used by both existing owners. Deadline computation must use the current attempt clock, preserve strict PNG/non-strict video bounds, checked arithmetic and early epoch closure. Critic checks equivalence of allow/deny paths and every return/caller.

## E3 — Replace periodic retries with event/deadline scheduling

Scope: live_repair.rs, still_png.rs and a read-only pending-repair deadline accessor in controller/worker.rs. Remove all three 5ms retries. Distinguish epoch changes from video bundle registration so PNG does not rescan for unrelated video handoffs. Separate PNG rate admission from proof readiness; exempt bypasses only rate admission. Blocked high-priority jobs must not prevent selection of other ready jobs. Exclude stale rate deadlines from proof-blocked jobs to avoid zero-duration spinning. Recheck relevant revisions before sleeping, retain lifecycle/journal/rate deadlines and Stop/cancel queue drainage. Before admission do not create repair snapshots. Critic checks all wake producers/consumers and unchanged publication/Stop semantics.

## E4 — Regression coverage

Scope: existing pipeline, PNG and live-repair tests. Cover pending epoch registration/closure, exact time boundaries without a new event, unrelated notification without repeated proof, exempt pending job and another ready job, cancellation/Stop, events during processing and wake races. Prefer deterministic readiness and existing real owner fixtures over timing-sensitive sleeps. Tests must assert observable scheduling/publication consequences, not just mirror helper implementation. Critic reviews coverage and assertions; do not claim unrun tests pass.

## E5 — Documentation and integrated review

Update C6.5 scheduling details and implementation status without changing accepted contracts. Compare every changed file with the baseline, verify no new dependencies or pool/thread changes, no periodic repair retries, preserved current-version repair/atomic publication. Critic reviews the complete linked result including each item's scope and remaining runtime uncertainty. Deliver a cumulative delta relative to the previously supplied full archive, with exact manifest and Windows validation instructions.

## Historical scheduling-only limitation (superseded by audit P4)

Each necessary correction may still scan provenance/history. This work removes unnecessary polling/reproof; it does not introduce incremental indexing or split correction transactions across PNG publication. That separate consistency analysis and incremental implementation are now recorded in `SCREEN_FIX_AUDIT_P4_DESIGN_20261204.md` and ALG §14; the statement above describes the earlier scheduling-only slice.

## Status

- E1: implemented; Critic statically accepted.
- E2: implemented; Critic statically accepted after preserving closed-epoch handling at the maximum timestamp.
- E3: implemented; Critic statically accepted after retaining fast source proof at Stop and handling stable-read readiness in both queue and deadline selection.
- E4: implemented; Critic statically accepted. User-run regressions passed in both feature modes on 2026-12-04 (02:41 matrix).
- E5: documentation and integrated source review accepted by the Critic; final packaging verifies manifests and byte-for-byte reconstruction.


## Final review record

All five items were independently reviewed for correctness, exact scope, preservation of
functionality and the user's existing-code requirement. E2 retained closed-epoch handling
at the maximum timestamp. E3 retained fast source permission at Stop and added shared
queue/deadline readiness for a stable second read without a repair-revision increment.
E4 covers those cases using real PNG proof/publication paths. No mandatory static findings
remain. There are no new dependencies, threads, pools or deleted source files.

Changed Rust files: pipeline.rs; controller/worker.rs; live_repair.rs; live_repair/images.rs;
live_repair/bundles.rs; still_png.rs; video.rs (typed-result adapter only); live_repair/tests.rs.
Existing codec/capture-selection implementations and final package closure are reused.

User-run execution is now confirmed by the 02:41 Windows matrix (31 stages, no failures
or skips) and the latest supplied Complete/Recorded session. The assistant did not execute
builds or tests. Exact coverage and limits are in SCREEN_FIX_VALIDATION_20261204.md.
C1.1 records the accepted older-permitted-seen behavior; no selector code changes are needed.
