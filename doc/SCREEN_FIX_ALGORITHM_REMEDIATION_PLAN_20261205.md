# Algorithm audit remediation plan

Date: 2026-12-05. Current status: P0–P7 implementation and integration
independently statically accepted. This document retains the approved implementation
plan below. Final dispositions and execution limits are recorded in
SCREEN_FIX_ALGORITHM_RESULT_20261205.md.
Baseline: r8 full archive, SHA-256 `0a22d411b7f0eff249cabdb9af28d62e07ff779e4f0d0e70d14f47705b58944b`.
Audit: `SCREEN_FIX_ALGORITHM_AUDIT_20261205.md`, findings F01–F07.

## Goal and scope

Remove unnecessary recording/finalization work while preserving every currently accepted event, authorization rule, terminal disposition and durability/publication guarantee. Reuse existing owners, journals, interval indexes, grouping utilities and tests. Do not introduce a replacement architecture, background service, new dependency or unbounded cache merely to hide latency.

F01–F04 and obsolete documentation have concrete remediation stages. F05–F07 require a measured and reviewed disposition: a bounded correction where justified, or a specific documented deferral identifying cost, architectural obstacle and reopening criterion. They cannot silently disappear from the result or be marked fixed without implementation. A necessary design or contract change must be raised before implementation of that dependent change.

## Invariants for every stage

- Retain all accepted raw reads/events, original source/receipt times and input order. Stable observations may share derived work; they are not discarded.
- Preserve independent whole-source and whole-display authorization, late-event reconciliation, withdrawal/no-resurrection, source/epoch/geometry identity and elevated coverage.
- Preserve GPU4/shared RAM20, six-new-non-exempt-PNG pacing, exemptions/dedup, overflow priorities and explicit outcomes. No arbitrary time-based drops or broader frame acceptance.
- Keep one existing owner for mutable IO/state. No disk IO or long waits under the common state mutex. Bound memory, descriptors, buffered records and merge fan-in independently of recording duration.
- The accepted raw prefix remains authoritative. Never acknowledge a newer revision using an older flush. Flush and sync all required final data, rollback records, authority and post-commit dispatch dependencies before publishing ROOT/READY. Commit only complete staged state; preserve original errors and interruption behavior.
- Preserve cancellation checks, pinned immutable artifacts, late concurrent invalidations and lifecycle wakeups. Pending is not a permanent rejection.
- Preserve complete sealed-reference reconstruction, repaired-package validation and all required decoding/timing checks. Reuse only results whose exact authority and query are proven identical.

## P0 — establish baseline, reconcile documentation and prepare measurements

Findings: documentation, measurement prerequisites for F01–F07.

1. Verify work starts from r8 and retain the r7/r8 logs as the comparison baseline. Record the active source/archive fingerprint and dev-log mode for each future result.
2. Mark the 50-ms ordinary-approval review as historical. Cross-reference current SPEC A7.8/ALG §13.14; retain elevated freshness rules.
3. Mark the old 12-job narrowing as superseded by the later shared-buffer amendment. Correct the obsolete rate-limit-drop wording to admitted-job deferral, without changing overflow/failure behavior or conflating physical images and logical consumers.
4. Scope execution-status notes by version: r8 user matrix passed 32 stages; real-recording qualification and untested PDF scenarios remain distinct.
5. Extend existing diagnostics only where the current aggregate metric cannot distinguish causes. For Head preparation expose changes processed, loads, mutations, private spills, final durable writes, and duration of preparation versus final publication. For permission expose metadata reads, temporary-directory creation and actual interval queries. For final repair expose total frame rows parsed and rows consumed per segment. Keep counters bounded and avoid per-row log output.
6. Record log-sink wait/write cost during subsequent measurements so later F07 decisions are not based on test duration alone. Do not require an extra standalone benchmark framework.

Acceptance: current policy has one unambiguous reading; diagnostics distinguish unavailable measurements from zero and inclusive timings from exclusive work. Source behavior remains unchanged by diagnostics. Critic checks the baseline, document precedence and measurement meaning.

## P1 — eliminate repeated intermediate Head persistence (F01)

Priority: first production correction. Main file: `core/src/platform/windows/live_repair/cache.rs`; use the existing incremental transaction and publication functions.

Algorithm:

1. Process changes in the original sequence. Keep one current working Head for a consecutive run of updates to the same epoch. Load the latest private or committed Head when first needed, then apply the existing stable/dirty mutations in memory.
2. Before another operation needs a different epoch or a disk-visible view of that Head, explicitly serialize the dirty working state to the existing private staging area. Reopening an epoch must observe its latest spill, never its pre-transaction Head.
3. Before global/attempt evidence, make the current working state visible to that processing path or route every resulting mutation through the same owner. No direct file mutation may bypass a retained working Head and later be overwritten by its stale spill. Dirty state cannot be downgraded to PositiveOnly. Global/attempt evidence still executes the existing affected-domain/footprint selection. Apply every resulting mutation in order through the same bounded working-state path; do not aggregate away minimum impact, dirty transitions or evidence revision.
4. Finish the last pending state before `finish_heads`. Persist and sync each required final staged Head, final epoch state/catalog and any file consumed by post-commit dirty dispatch before the same ROOT publication barrier. Intermediate uncommitted changes need not each perform OS sync; the final dependency set does. Confirm this dependency set from actual consumers before moving a sync.
5. On cancellation/failure, no working object may flush into a path after rollback starts. Private work must be dropped/closed before cleanup, and a failed final flush cannot advance authority. Keep the existing previous-ROOT recovery behavior.

Scope boundary: one working Head removes repeated saves for consecutive same-epoch records. It does not promise one serialization per epoch for arbitrarily interleaved/global workloads. If stronger grouping requires sorting, assess it separately; do not reorder semantic mutations or retain an unbounded epoch map.

Acceptance:

- A single-epoch batch of N stable reads still retains/processes N records, but intermediate Head file writes no longer scale with N. Diagnostics distinguish final epoch durability from staging writes.
- Alternating epochs, stable→dirty→stable, global loss/unknown events and late events produce the same Heads/allowed intervals as the complete reference.
- Cancellation before spill, during/after final flush and around ROOT commit preserves the previous or complete new state; no partial authority or missed post-commit dispatch.
- Re-run the existing 10/100/1000/5000 matrix. Record cold time and Head-stage cost; no claimed numerical speedup before execution.

Critic reviews the state transitions, spill visibility, exact durable dependency graph and tests before the stage is accepted.

## P2 — reuse the already established positive interval decision (F03)

Depends on P1 acceptance. Files: `live_repair/cache.rs`, `live_repair/images.rs`, `live_repair/images/occurrences.rs`, existing History interfaces only where necessary.

Carry an already proven positive result with the returned immutable history for the exact epoch, selected source and capture bounds used by the PositiveOnly lookup. Callers may consume that proof instead of repeating the same interval query. Keep existing checks where no proof was produced: Exact/dirty/Pending/reopened paths must have explicitly defined behavior rather than default success.

Do not reuse this decision across changed bounds, a later history authority or publication operations. Cancellation and the caller's current failure/lifecycle checks remain. Withdrawal checks and authorization checks around hashing/writing/rename are outside this simplification.

Acceptance: instrumented PositiveOnly lookup executes one interval query for the identical request; altered bounds/source/epoch cannot consume that proof. Positive, negative, Pending and cancellation outcomes remain unchanged; full reference equality passes. Critic verifies the proof cannot escape its immutable authority/query identity.

## P3 — reduce filesystem work on resident history hits (F02)

Depends on P1/P2 acceptance. Files: `live_repair.rs`, `live_repair/cache.rs`, image permission callers, existing immutable descriptor/lease code.

Substeps P3a (metadata reuse) and P3b (lazy directory creation) require separate Critic acceptance and independent regression evidence. P3b must not obscure whether P3a achieved its operation-count result.

1. Measure the separate residual costs: snapshot setup, registration/epoch metadata, Head lookup and interval access. Do not attribute all warm-query time to one operation without evidence.
2. Reuse bounded immutable metadata together with the existing resident index. Bind it to the published ROOT transaction/raw revision, registration generation, clock/domain/epoch identity and artifact revision. Do not create a second independently mutable authority cache.
3. Retain the current recheck that the observed ROOT is still current before returning a result. Closure, domain changes, failures and registration-only changes must refresh or reject; eviction alone is not an authority change.
4. If a read-only resident lookup requires no temporary files, delay creation of its private snapshot directory until an operation actually needs it. Preserve its unique ownership, cleanup and cancellation semantics. Snapshot-directory removal is conditional on tracing all consumers; avoid a broad lazy-filesystem abstraction.
5. Continue using r8's acknowledged durable-prefix rule. A new accepted raw revision must still acquire durable evidence before derivation. Never infer durability from a metadata cache hit.

Acceptance: an unchanged resident request performs no repeated Head-file read and creates no unused private directory on the optimized path; misses retain correct fallbacks. Separately report operations still needed for withdrawal and lifecycle authority. Tests cover stale snapshots, registration-only updates, late evidence, withdrawal during lookup, eviction/pinned views, concurrent publication and failure. Warm timings are compared with r8 (~1.8 ms), while correctness and operation counts are the gates. Critic verifies each skipped IO operation has an equivalent authoritative check.

## P4 — avoid per-segment full frame-journal scans in final repair (F04)

Depends on P1–P3 acceptance; final verification remains intact. Main file: `platform/windows/repair.rs`, with existing bounded row/group utilities reused where applicable.

1. Use a multi-monitor, multi-segment fixture and count rows parsed by final `stage_revision`/`stage_video`. Separate final global-journal input from live bundle-local input.
2. Build segment routing in one sequential input pass using bounded grouping/spooling or an existing compatible index. Preserve original rows, per-segment order, monitor identity, admission/source identity, segment indexes, timing and mapping needed by the existing repair algorithm.
3. Process each segment from its own bounded stream/group. Do not replace O(S×F) scanning with O(F) resident memory or an unbounded set of open files. Spill/merge ownership and cleanup belong to the existing repair owner.
4. Retain capture/display exclusion checks, withdrawal handling, decode/re-encode when required, media-fragment mapping and inventory validation. Preserve the final sealed pass even if the preliminary pass was already processed.

Acceptance: for one fixed final input revision, full-journal ingestion is one pass; any extra bounded sort/merge passes are counted and independent of segment count, rather than a full scan per segment. Compare exact disposition/timing/provenance and decoded output against the previous algorithm/reference, including mixed monitors, repeated frames, changed final evidence, fragments, empty segments, frame-index ordering, manifest/journal mismatch, cancellation and corrupt input. Every input row is validated or accounted for; grouping must not silently discard malformed or unroutable rows. Measure long-session finalization separately from live capture. Critic reviews grouping completeness and cleanup on every exit.

## P5 — close conditional verifier-memory and pause-lookup findings (F05/F06)

These are not established causes of live capture loss. Do not delay P1–P4 for them.

F05: measure the external `verify_attempt` timing-storage size/peak for long recordings with ordinary samples and fragment mappings. First assess reuse of P4's grouping machinery without forcing unrelated record formats or writable attempt directories into a read-only reader. If a bounded stream/spool can preserve every sample comparison with contained lifecycle/error handling, implement it and measure memory. Otherwise document the exact additional format/temporary-storage design needed and retain the current full validator; no timing checks may be removed.

F06: measure `paused_at` comparison count on many pauses and nonmonotonic query order. Prefer an existing compatible interval index; a monotonic cursor is allowed only after proving query ordering for every caller. Preserve the original pause data for synthetic-release/open-pause consumers. Implement a bounded local improvement if justified, otherwise record measured cost and why another index is not worthwhile yet.

Acceptance: each finding ends as implemented with preservation tests or explicitly deferred with measured evidence, a concrete obstacle and a reopening criterion. Deferral is not recorded as elimination. Critic checks that external verification is not mislabeled as recorder work and that overlapping/open pause intervals remain correct.

## P6 — resolve diagnostic overhead without losing evidence (F07)

Use measurements collected since P0. Compare equivalent workloads with/without dev-log and a real recording with `log_io`; synthetic tests without an active sink are not sufficient evidence about file-sink contention.

If material overhead is demonstrated, first consolidate repeated formatting/emission at existing owner summary boundaries. Preserve all counter totals, technical causes, terminal outcomes, maxima with their actual identities, unmeasured/unknown states and observable logging failures. Never sum overlapping stage times as independent CPU cost. Repeated distinct events are not interchangeable merely because their strings match.

Do not introduce a new async logging service or lossy queue by default. If lossless bounded decoupling cannot be achieved locally under the current ownership policy, describe the required design decision rather than silently discarding diagnostic data. If measured sink overhead is negligible, retain it and close the finding as measured/no change needed, not as an unimplemented mandatory fix.

Acceptance: expected terminal records/accounting remain complete under load and logging errors remain visible; measured sink cost improves if changed. Critic checks compactness did not remove information required to explain dropped frames or PNG delays.

## P7 — integration, documentation and delivery

1. Critic reviews every stage for achieved result, preserved requirements/functionality and absence of unrelated edits. Address findings before dependent stages proceed. Static acceptance and successful runtime verification are separate statuses.
2. Run only the authorized verification mode. Under the current project rules, author tests and perform static review here; the user runs the Windows matrix unless separately authorizing execution. Do not infer success from authored tests.
3. Repeat both feature modes, recorder build, all native fixtures and existing three-repeat GPU/PNG stress matrix. Preserve zero-loss isolated bursts and explicit overload accounting. Include the new Head/permission/segment-scan regression counters.
4. Compare a real recording with the original symptom: same capture pace/resolution and comparable application activity. Correlate source drops, video slot causes, history preparation, bundle registration, PNG correction/processing/queue age, MFT and log sink. Passing isolated tests is not a claim that the real recording problem is solved.
5. Update algorithm/status documents for the final implementation and measured outcome. Preserve versioned historical evidence and distinguish fixed, measured/not causal, deferred and unverified findings.
6. Inspect the complete diff, verify archives byte-for-byte, and deliver a full source/documentation archive plus a focused delta against the named baseline. Include checksums, changed/deleted paths and archive timestamp/timezone policy; dates alone are not a change list. Do not accidentally omit files or mark unchanged content as code changes.

Suggested Windows comparison command (executed by the user under the current workflow):

```powershell
$env:SCREEN_FIX_STRESS_SECONDS = '10'
$env:SCREEN_FIX_STRESS_REPEATS = '3'
powershell -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1 -Stress -StageTimeoutSeconds 1800
```

## Completion definition

F01–F04 have preserved semantics and quantified operation-count improvements; the functional matrix and real-recording scope are reported honestly. Obsolete policy descriptions are reconciled. F05–F07 each have an explicit evidence-backed disposition. No accepted raw data, required privacy check, durability barrier, full final verification or declared workload is removed to obtain a faster result.

Historical plan approval: independent Critic review accepted the stage order and
required explicit safeguards for shared Head mutations, separately reviewed
metadata/directory substeps and complete spool input accounting; those safeguards
are incorporated above. Current disposition is in SCREEN_FIX_ALGORITHM_RESULT_20261205.md
and the single fixes/SCREEN_FIX_ALGORITHM_STATE_20261205.md continuation file.
The later explicit user prohibition on compilation/test execution governs P7: only
static review and authored checks are performed here; runtime comparison remains
unperformed, and conditional F05/F07 are documented deferrals, not measured fixes.
