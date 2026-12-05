# Audit remediation plan

Date: 2026-12-04. Status: accepted plan; current tree execution status below.
Baseline: `screen_fix_full_20261204.zip`.
Inputs: `SCREEN_FIX_CODE_AUDIT_20261204.md` and its qualifying `SCREEN_FIX_AUDIT_CONTRACT_RECONCILIATION_20261204.md`.

## Current operating status

P0/P1/A07 and P3/A02 were accepted in preceding work. The current independent Critic statically accepted P2/A05, all five P4/A01 substeps after stage13, and P6/A09 plus the narrow A10 improvements. P4 also implements A11. A03/A06/A08 have concrete reviewed conditional deferrals; A10's remaining pause traversal is explicitly retained. A04 remains excluded. P8 cumulative source review is statically accepted; P8 source and documentation are statically accepted; archive integrity is checked separately. No build, typecheck, formatter, test, application or benchmark has run for this remediation.

Current execution uses the author and exactly one independent Critic requested for this chat. The previous tree is historical; it is not running here. See `SCREEN_FIX_AUDIT_REMEDIATION_RESULT_20261204.md` and the continuation for current dispositions, artifacts and pending Windows validation.

## Accepted scope

The user requires elimination of A01's redundant history scans and agrees to correct A02, A05 and A07. A03/A06 and A08–A11 must be analysed and improved where a simple, maintainable change is available. A04 full PNG decoding is not required unless a concrete functional dependency is established. Implementation is authorized by the continuation request; the item statuses distinguish actual work from pending execution.

Mandatory outcomes cannot be replaced by documentation or instrumentation alone. Conditional optimizations may be left unchanged only with a concrete explanation of complexity, ownership risk or lack of benefit; do not silently omit them. A01 has no simplicity-based opt-out: use staged reuse-first implementation, and expose any real contract conflict before changing behavior.

## Invariants

- Reuse existing code, owners, codecs and bounded pools. No generic scheduler, new async runtime, global bus, second PNG publisher or concurrent second repair chain.
- Known prohibitions immediately affect admission, queued sources and repeats. Late accepted events initiate actual correction during recording after safe file handoff.
- Preserve C6.4 whole-frame decisions, original capture provenance, gaps, current-version repair, atomic publication and shared permitted PNG digests.
- Preserve C1.1: an older permitted ordinary seen image remains eligible under the existing selector. Do not equate its age with queue latency.
- Stop retains the fixed capture cutoff; observe until postprocessing completes AND at least one second from Stop, then close/drain/seal all accepted evidence. Final verification remains mandatory; no unconditional second video rewrite.
- Preserve GPU4/RAM20 and the approved joint capture/repair peak. Bound new metadata caches explicitly; disk-backed history must not become an attempt-sized RAM map. Define cache eviction and temporary-file lifetime.
- REL-2 overflow remains an accounted gap, not a new fatal condition. Existing independent transport/progress failure rules remain separate.
- Keep error classification, privacy and bounded diagnostics. No captured content in newly preserved errors or metrics.
- No changes to PDF or target.txt. Keep project documentation in English. Do not change wire/package formats unless demonstrated necessary and versioned under the existing rules.
- Build, typecheck, formatter, test, application and benchmark execution still require separate authorization under the project context. Prepare relevant regression changes and instructions; do not report unrun checks as passed.

## Work items and dependencies

### P0 — Freeze baseline and define focused checks

Scope: plan/evidence files only. Record source/archive hashes, accepted contracts, relevant ownership/call chains and the A01–A11 coverage matrix. Use existing diagnostics and fixtures before adding anything.

Define the finite acceptance scenarios below and the counters needed to distinguish history rebuilds, rows scanned, cache misses and mutex wait from encoding time. Add metrics later only where existing evidence cannot answer the question; use the existing bounded, optional dev-log mechanism, not per-frame/event log floods.

Exit: Critic accepts scope and acceptance definitions. Inventory and implementation status remain distinct.

### P1 — Preserve diagnostic causes (A07, mandatory)

Scope: existing ProbeError/I/O conversion and its diagnostic serialization consumers.

Retain ErrorKind and useful technical cause for errors without raw OS codes; retain native codes when present. Keep the existing component attribution, first-substantive-failure behavior and UI recovery classification. Bound and sanitize diagnostic representation rather than retaining arbitrary nested journal payloads.

Checks: distinct non-native failures remain distinguishable; native failure retains code; cancellation is not reclassified; report creation failure preserves the original error. Critic checks all conversion and reporting consumers, not only a new field/helper.

### P2 — Bound elevated loss accounting (A05, mandatory)

Scope: existing elevated outbox, loss accounting and directly dependent receiver/protocol fixtures.

First design the bounded representation against the real producer/cause vocabulary and ordering rules. Prefer existing per-producer accumulators; do not assume arbitrary disjoint ranges or alternating causes can be collapsed into one same-cause gap. Demonstrate conservation of counts, sequence coverage, time bounds, cause accounting and gap-before-later-data ordering under a stalled consumer and alternating causes.

Implement only after that representation passes Critic review. Overflow alone must continue as a gap with resynchronization. Do not obtain boundedness by silently dropping loss evidence, blocking a native callback, changing reasons, or ending the attempt. If exact current wire semantics cannot express the bounded representation, present the specific conflict; any necessary wire change must be narrow, documented and versioned. Do not preapprove a wire redesign.

Checks: arbitrarily long synthetic producer sequences stay within a fixed storage bound; repeated/alternating causes, all producers, drain/re-fill, grant replacement, Stop and existing progress timeout retain their separate meanings.

### P3 — Remove disk work from the shared registration lock (A02, mandatory)

Scope: live repair registration/epoch/bundle handoff and existing lifecycle consumers.

Use existing owners to prepare durable media/sidecars outside the shared control lock. Before editing, define a small reservation/commit/closure protocol: who owns an in-flight handoff, how closure waits for or accounts for it, when generation becomes visible, and how preparation failure terminates that transfer. Preserve ordering for competing updates to the same epoch.

The lock protects short state transitions only; revision observers do not wait on another owner's fsync/rename. This does not authorize exposing partially durable READY/CURRENT or replacing one I/O-spanning lock with another lock that has the same observers.

Checks: delayed storage versus PNG observation; closure before/during/after reservation; failed preparation; concurrent monitors; epoch close/open; cancellation; no lost generation or partial bundle; bounded in-flight reservations. Critic reviews durable publication and failure paths before dependent A01 work.

### P4 — Eliminate redundant history work (A01, mandatory)

Scope: existing revocation journal/order/index/history and live bundle/PNG consumers. Preserve authorization predicates and correction transactions.

Implement in independently reviewed substeps:

1. **Reuse within one accepted snapshot.** Share immutable normalized evidence/index results for equivalent epoch/fence queries instead of reconstructing them for each bundle or recurring PNG epoch. Define exact keys, bounded resident cache and disk artifact lifetime before coding.
2. **Track what actually changed.** Retain accepted evidence progress and checked versions of media/provenance. New bundle registration examines the new bundle, not every earlier unchanged bundle. New PNG provenance examines new occurrences and necessary digest dependencies. A registry notification is not automatically a change to every authorization interval.
3. **Update history and invalidate affected decisions.** Process newly accepted evidence incrementally using the existing ordering/reconciliation code, preserving boundary context. Arrival order is not source order: late events can alter earlier brackets, entire affected epochs and already-corrected versions. Derive a conservative impacted domain from actual dependencies, not receipt time or guessed window IDs. Avoid full-prefix normalization/sorting on every routine update; caching only within a pass is insufficient completion of A01.
4. **Revisit only affected current data.** Find impacted bundles/PNG occurrences through bounded or disk-backed metadata, and run the existing selector/repair for them. Shared digests retain every still-valid occurrence. Repeated notifications with unchanged relevant state do not redo proofs. New events during a pass remain pending for the next pass.
5. **Seal and verify.** Retain a complete final authorization/package check over accepted sealed evidence; reuse verified media only when decisions match. A full rebuild/rescan remains allowed for genuinely indeterminate/global invalidation or explicit verification, not as the ordinary per-event path. Make fallback reasons observable and test that normal fixtures do not always take it.

If the impact of a late event cannot be narrowed safely, conservatively invalidate its complete affected domain. Never invent a precision guarantee or skip checks merely to meet an operation-count target.

Checks: compare decisions against the existing full-scan algorithm in test fixtures, including out-of-order events, A→B→A, uncertainty boundaries, epoch close, missing epoch/future fence, event loss, same-grant reads, events during correction, shared PNG digest, second repair of current files, post-cutoff events and accepted Stop tail. The old algorithm is a test/reference path, not a second production algorithm maintained indefinitely.

Structural acceptance: adding one unaffected bundle does not rescan all previous bundles; ordinary local evidence changes do not rebuild unrelated closed domains; the same proof is reused across consumers with equivalent keys; repeated unchanged wakeups do no history work. Count processed records/index builds for increasing histories (e.g. 10/100/1000 bundles), distinguish conservative fallback and final validation. Preserve existing fail-closed decisions exactly.

Update ALG §14, architecture and the previous event-plan limitation to describe the actual new algorithm without rewriting historical status as if it had existed earlier. Final spec consistency checking must confirm no privacy/lifecycle/resource requirement was weakened.

### P5 — Simplify proof cost on the video path (A03, conditional; after P3/P4)

Re-evaluate source_permission after shared history/revision reuse. Prefer bounded reuse of withdrawn-source and permission decisions under exact revisions, using existing owners. Verify publication order and invalidation before removing any filesystem lookup.

Do not introduce a new proof-service thread/request framework merely to move latency. If safe reuse removes the expensive fallback cheaply, implement it. If native ownership or invalidation would need a substantial redesign, document the remaining path and retain it. A fast positive decision must never override a withdrawal or unknown proof.

Checks: real next_frame path, cache hit/miss, source withdrawal, changed revision during proof, Stop fast-proof behavior and pending proof readiness. Separate number/cost of fallback operations from measured frame misses.

### P6 — Bound verifier working memory and remove simple repeated work (A06/A09/A10, conditional)

First assess a segment-at-a-time timing source using existing disk-backed grouping/index mechanisms. Keep every expected sample and every decode comparison. Avoid replacing a full-memory map with one full-journal scan per segment. State a concrete resident-memory bound and metadata cleanup lifecycle.

Assess pass-local reuse of PNG header/inventory checks, an interval lookup respecting actual query order, and a single inventory filter for batches of revoked PNGs. Reuse existing structures; new cache storage must have an explicit bound. Cache eviction may cause additional I/O but never skip validation.

Implement each simple independent improvement in a separate reviewed delta. If bounded external grouping or a new indexing subsystem would disproportionately complicate this verifier, record that subitem as analysed/deferred with the specific reason, rather than weakening checks or claiming it fixed.

Checks: many segments, overlapping/excluded intervals, nonmonotonic query times, duplicate PNG references with differing row dimensions/type, missing artifacts, fragment mappings, and late errors during cleanup. Full PNG decode is not added here.

### P7 — Reduce proven copies and duplicated parsing (A08/A11, conditional)

For A08, distinguish a new decoded-source allocation/copy from repeated Arc clones and per-encoder-input copies. Inspect whether an existing MF buffer lease or bounded reusable allocation can remove a copy with unchanged layout, retention and native release rules. Implement only a local proven ownership-preserving change; do not rewrite codecs, add a GPU allocator or force unsafe thread transfer. If no such simple solution exists, preserve the current path with the exact reason.

For A11, introduce only a small shared provenance parser/value type where it genuinely removes repeated structural validation. Keep live pending-state handling distinct from final sealed validation, and preserve the on-disk schema. Do not make generic serde_json::Value removal a goal.

Checks: current repair fixtures, repeated source picture versus distinct sources, cancellation/lease cleanup and pixel equality when a buffer path changes; legacy/current provenance, malformed fields, permitted shared digest and pending epoch/fence for parser changes. No tests merely mirroring the new helper.

### P8 — Integrated review, documentation and delivery

Review the cumulative diff against the frozen baseline. Reconcile all eleven audit IDs, implementation status and unresolved conditional items; a conditional defer is not reported as fixed. Confirm no unrelated source edits, dependencies, threads, pools or selectors changed. Confirm A04 stays out unless a documented functional need arose.

Update current architecture/algorithms, diagnostics and validation instructions only as required by implemented behavior. Correct the stale v6 summary to current v7 publication/v6 compatibility when touching the relevant summary. Do not rewrite the PDF or unrelated historical reports.

Prepare focused Windows regressions and the applicable existing event-pipeline matrix. Static review and authored tests do not establish execution success. If execution remains unauthorized, deliver exact commands and pending status without blocking the source/document deliverable on a redundant permission request.

Deliver per-item deltas with manifests and one complete code/documentation archive at completion, plus a concise handoff identifying verified and unverified outcomes. Persist files in the project folders.

## Critic and completion rules

Exactly one existing independent Critic reviews each completed design decision before dependent implementation, each item's actual diff, and the final integrated result. For each review check: (1) the item actually achieves its named result; (2) existing requirements are preserved; (3) no unrelated code changes; (4) no new unbounded resource or hidden blocking; (5) tests exercise actual behavior; (6) claims match executed evidence. Author resolves substantive comments and submits the corrected slice to the same Critic.

Order: P0 → P1 → P2 → P3 → P4 → P5 → P6 → P7 → P8. P1/P2 are logically independent of history optimization; execute sequentially for reviewable deltas. A11 may be applied narrowly during P4 if it removes duplication in code that P4 must already touch; record its acceptance once and do not refactor it again in P7. P6 inventory filtering may similarly accompany the actual PNG change, without expanding that delta to unrelated verifier work.

| ID | Required disposition |
|---|---|
| A01 | Fixed through P4; within-pass caching alone is not enough |
| A02 | Fixed through P3 |
| A03 | Analysed after P4; simple fix or explicit justified defer in P5 |
| A04 | No change unless concrete functional necessity is established |
| A05 | Fixed through P2 without fatal-overflow behavior |
| A06 | Simple bounded verifier improvement or explicit justified defer in P6 |
| A07 | Fixed through P1 |
| A08 | Proven local copy reduction or explicit justified defer in P7 |
| A09 | Simple pass-local artifact reuse or explicit justified defer in P6 |
| A10 | Simple bounded traversal/filter improvement or explicit justified defer in P6 |
| A11 | Narrow parser reuse or explicit justified defer in P7/P4 |

Current state: see the current operating status and continuation above. P2 is implemented and statically accepted without a wire change; its old aggregate decision gate is withdrawn. Execution remains pending.

Plan review: independently accepted by the existing Critic on 2026-12-04, with no outstanding substantive comments. Acceptance covers the plan and its design gates, not unimplemented algorithms or unrun tests.
