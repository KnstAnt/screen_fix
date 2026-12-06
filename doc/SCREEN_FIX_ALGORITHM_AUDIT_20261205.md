# Current algorithm audit: redundant work, filters and obsolete descriptions

Date: 2026-12-05. Baseline: full r8, SHA-256 `0a22d411b7f0eff249cabdb9af28d62e07ff779e4f0d0e70d14f47705b58944b`.

## Result and limits

The main verified unnecessary mechanism is durable rewriting of a private intermediate epoch Head for every accepted record, even when thousands of records belong to one unchanged grant. The raw evidence must remain; the repeated intermediate file operation is not itself a requirement. Further opportunities exist in repeated metadata lookup, repeated positive interval queries and per-segment scans during final repair. Their performance contribution is not established by the current aggregate log.

No production or test source was changed. No build, formatter, test, application or benchmark was run for this audit. Evidence consists of current r8 source, governing requirements, the supplied r7/r8 Windows logs and independent Critic review. This is a targeted algorithm/ownership audit of recording and finalization paths, not a claim that every line or all hardware conditions have been verified.

The r8 user run `event-pipeline-20261205-092008.log` passed 32 stages with no failures, skipped stages or compiler warnings. Regular core suites passed 277/287 tests without/with dev-log; ignored native/stress fixtures subsequently ran separately. The new cancellation, acknowledgement-order and interrupted-buffer tests passed in both modes. All 54 PNG workload rows balance scheduled/generated/missed and saved/dropped counts; 27 peaks saved 20/20 and all nine 6-FPS runs saved 60/60. Passing checks establish their tested properties, not the absence of all performance or concurrency defects.

## Governing requirements

Read `doc/target.txt`, the original Windows technical-specification PDF and current amendments together. The original PDF is not sufficient by itself: M1 explicitly changes automatic pause to foreground suppression, receipt timing, bounded still retention and several finalization rules.

Relevant authority:

- `SCREEN_FIX_M1_SPEC_ADDENDUM.md`: A6.2 suppression, A7.1 frame time, A7.2 software pacing, A7.8 process-instance approval and non-expiring ordinary media admission, A7.10 M1 scope, C6 temporal repair.
- `SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md`: §8 selectors/publication, §9 slots/rotation, §10 ownership/finalization, §13.14 ordinary admission, §14 incremental live correction and complete sealed reference.
- `SCREEN_FIX_M1_STILL_BURST_ADDENDUM.md`: later §7 shared GPU4/RAM20 contract, confirmation-first eviction and healthy accepted-work draining. Earlier queue/expiry wording is subordinate.
- `SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md`: separate visit-bound certificate and lifecycle rules for collector-backed capture.
- PDF IMG-3/IMG-7, PRIV-1/PRIV-2, VID/CLK and package consistency requirements, as amended above.

## Current execution flow

1. Foreground/desktop/source evidence controls new admission. Native notices invalidate promptly. Ordinary approval belongs to a process incarnation and admission epoch; same-process window changes and observation silence alone do not revoke it. Input focus/text classification remains stricter than media admission. Elevated capture has separate visit/certificate constraints.
2. WGC supplies frames with original source time, receipt, geometry and source identity. Temporal selectors retain the exact before/seen/next/settled candidates in bounded GPU/RAM ownership. Classification can arrive later; unavailable historical payload is not replaced with a convenient later frame.
3. Video selects/encodes slots under bounded conversion/input resources. Source authorization and authorization of the whole displayed interval are different checks. Closed segments undergo verification and atomic ownership transfer into live-correction bundles.
4. PNG jobs share retained frames/readbacks, cache the pixel digest, reuse an existing exact image where permitted, defer non-exempt new images under six-per-second pacing and publish only after provenance, successful write and renewed authorization checks.
5. Live correction consumes accepted raw evidence incrementally, derives epoch Heads and immutable interval indexes, tracks affected bundle/PNG dependencies and applies exclusions. r8 buffers normalization and reuses successfully acknowledged durable evidence prefixes. It still rewrites intermediate Heads per record.
6. Stop closes admission and settles evidence/owners. Provisional repair may overlap accepted-tail collection; sealing then establishes the complete reference. Changed final decisions require final correction. Inventory/journal/media consistency and publication checks determine the actual terminal result.

## Findings

### F01 — high priority: per-record durable intermediate Head writes

**Confirmed redundant implementation work; exact duration split remains unmeasured.**

Location: `core/src/platform/windows/live_repair/cache.rs:277` (`staged_head`), `:368` (`Builder::ingest`), `:292` (`finish_heads`).

Every admission change, including a stable read, calls `staged_head`. That function loads the latest staged/committed Head, mutates it, creates/truncates the private file, serializes JSON directly into File and calls `sync_all`. A 5000-record one-epoch batch therefore performs 5000 intermediate state saves. `finish_heads` subsequently writes the final durable epoch state/catalog before the enclosing ROOT transaction is published.

The required result is that every raw record is accepted and processed in order and all final authority is durable before ROOT adoption. ALG §14 does not require each unpublished intermediate mutation to be independently durable. Removing raw reads, suppressing late events or delaying required visibility across transaction boundaries would be incorrect.

Recommended direction, not implemented: combine consecutive updates in a bounded working Head, spill when changing domains as necessary, and retain the established final sync/publication barrier. Preserve stable/dirty transitions, minimum affected boundary, evidence revision, global invalidation ordering, interruption rollback and dispatch-after-commit. An unbounded map of every epoch is not an acceptable shortcut.

Evidence: cold 5000-record lookup remains 40.054 seconds in r8, versus 42.000 in r7. The measured normalization section is now only 20.345 milliseconds and opens its partition once. Thus normalization is no longer the explanation for most of the delay. Per-record Head IO is the leading remaining source-level candidate; the log does not allocate all 40 seconds to `sync_all` specifically.

### F02 — medium/high priority: warm history queries still perform filesystem work

**Confirmed repeated IO; redundancy removal requires a version/lifetime proof.**

Locations: `live_repair.rs:342` (`Handle::snapshot`), `live_repair/images.rs:50`, `live_repair/cache.rs:480`, `package/revocation/incremental.rs` (`epoch_state`).

A historical permission request still creates a snapshot directory, reads registration/epoch metadata and resolves the disk-backed Head before taking an already resident interval index. r8 removes redundant completed-prefix OS flushes, not all IO. Warm lookup remains about 1.8 ms per call; 2000 cached durable-prefix selections and zero new snapshot flush requests are confirmed for every stress size.

A bounded immutable descriptor associated with the exact published ROOT transaction and registration generation could avoid repeated metadata resolution. It must retain the current refresh check, failed-state checks, source-domain identity, pinned artifact lifetime and concurrent publication semantics. A cache indexed only by epoch or frame identity would be insufficient.

Do not infer that the whole 1.8 ms is disk latency; snapshot setup, metadata resolution, interval opening/query and synchronization are not separately measured here.

### F03 — medium priority: repeated positive interval proof on one returned history

**Source-confirmed repeated predicate on the PositiveOnly path; likely local simplification, benefit unmeasured.**

Locations: `live_repair/cache.rs:495` (`Control::history_inner`), `live_repair/images.rs:68`, `live_repair/images/occurrences.rs:140`.

For a PositiveOnly Head, the cache resolver can query `permits_capture` for the supplied bounds to establish that the retained positive interval is usable and return that History. The image permission/correction caller then asks the returned History about the same capture bounds again. Exact/dirty/Pending paths are not identical and cannot all skip the caller check.

A narrowly scoped return of the already established decision, bound to the returned immutable history and exact query, can avoid duplicate work. It must preserve cancellation checks and prevent a decision for one source/domain/bounds from authorizing another. This is distinct from authorization checks separated by PNG writing or a lifecycle transition; those checks are required.

### F04 — medium priority: repeated full frame-journal scans during final media repair

**Confirmed algorithmic repeated work; relevant mainly to finalization, not demonstrated as the live capture stall.**

Locations: `core/src/platform/windows/repair.rs:72` (`stage_video`), `:91` (open frames journal inside each segment), `:412` (`stage_revision` call).

The final repair path iterates original segments and opens/scans its input frames journal for each segment. With F frame rows and S segments, selection can approach O(S × F), aside from decode/re-encode costs. Live bundle repair feeds a bounded bundle-local source; it would be misleading to describe that local scan as rescanning the entire recording every time.

The eligibility and timing checks are mandatory. Their repeated data access can instead use bounded sequential grouping/spooling or existing indexed routing, if ownership and cleanup remain straightforward. Do not retain all decoded frames in RAM and do not replace full final checks with live-cache trust. Measure this phase on a long multi-segment recording before widening the implementation.

### F05 — conditional: verifier retains timing for all samples

**Confirmed memory scaling; external verification path, not identified as a recording bottleneck.**

Location: `core/src/package/verify.rs:58–84`, especially the BTreeMap of timing vectors at line 64. `verify_attempt` is exposed as an API and invoked by `core/examples/verify_attempt.rs`; this audit found no recorder hot-path call to that standalone function.

All expected sample timing, including fragments, is accumulated before segment decoding. Storage is O(total samples). Comparing every expected sample is required; retaining all segments' timing simultaneously is an implementation choice. A bounded timing spool/segment grouping could address long-recording memory, but it introduces format, lifetime, cleanup and error-handling work. This remains a justified conditional follow-up, not a reason to remove decode validation or claim it explains capture losses.

### F06 — low priority: pause lookup remains linear

Location: `core/src/package/reader.rs:708`, `Gates::paused_at`.

Each relevant row can scan the pause vector. The possible cost is O(rows × pauses). Pause membership is required, but a lookup index/cursor could reduce work if query ordering and overlapping/open intervals are handled correctly. The same vector serves other consumers; destructively replacing its contents with prefix maxima would break those uses. No measurement currently makes this more urgent than F01/F02.

### F07 — diagnostic overhead is real but not established as the cause

Location: `core/src/devlog.rs` (shared sink mutex and LineWriter), context approval-refresh diagnostics, `video_diagnostics.rs`, terminal `png_job` output.

Developer logging performs synchronous serialized file writes from owners. r6 made stage summaries compact and exposes sink wait/write cost, but logging remains work on the measured paths. Slow context polls can produce repeated detailed records, and each processed PNG gets a terminal record. Do not call this asynchronous or zero-overhead diagnostics.

Compare equivalent dev-log on/off runs and inspect `log_io` before redesigning the sink. Preserve first technical causes, terminal outcomes and accounting. Removing necessary evidence to make a benchmark faster, or adding an unbounded async log queue, would violate the task's diagnostic/resource goals. Current stress fixtures do not establish full real-recording sink contention.

## Filters and checks: keep, distinguish or simplify

| Mechanism | Assessment |
| --- | --- |
| Approved executable/process incarnation; desktop and selected source/visit | Required admission/security boundary. Parent/launcher approval does not automatically approve a child executable. |
| Password, unknown focus, hook uncertainty, elevated certificate/coverage | Required input/privacy rules. Media process-level approval does not authorize text publication. |
| Ordinary 50-ms media approval expiry | Not a current filter: `FrameApproval::fresh` at `context/frame_policy.rs:470` applies the age bound only to elevated coverage. Do not remove the remaining elevated bound as supposedly stale ordinary logic. |
| New-generation mismatch for all previously admitted ordinary frames | Current ownership distinguishes ordinary and elevated; ordinary payload is reconciled temporally. A blanket generation filter would contradict current requirements. No such blanket fix is recommended. |
| Whole capture uncertainty versus whole displayed slot interval | Independent mandatory predicates. An allowed old image cannot be repeated through an excluded display interval. |
| Withdrawal-marker checks | Required exclusion authority. The video fallback can check the marker and then call `image_permission`, which checks it again; deleting the latter without addressing a concurrent withdrawal window is unsafe. Treat as conditional integration work, not an unconditional duplicate. |
| Authorization before/after PNG hashing, IO and rename | Required race closure: elapsed work can cross revision/cancellation/certificate changes. Keep despite similar-looking predicates. |
| Six new non-exempt PNGs per monitor per rolling second | Accepted pacing policy. Dedup is free, exempt before-images have their own rule, admitted rate-blocked work waits. Sustained 20/60-FPS synthetic drops do not authorize removing the cap. |
| GPU4/RAM20 and confirmation/role-based eviction | Accepted bounded retention policy. Overflow outcomes must remain explicit; neither arbitrary enlargement nor an age-only drop rule is authorized. |
| Video software pacing and single in-flight conversion | Accepted bounded scheduling. Skipped conversions have a distinct cause; they are not all encoder failures. |
| WGC present lead >42 ms rejection | Explicit timing amendment; not an unexplained heuristic to delete. |
| Frame receipt ordering and selecting only available frames | Required timeline contract. Relaxation could publish a false sequence, even if it increases frame count. |
| Pending readiness, history revision and epoch/fence checks | Necessary to prevent premature rejection or repeated unproductive work. Current PNG correction already has revision/provenance/dirty/deadline guards; it does not unconditionally rebuild history each loop. |
| Full sealed reference and repaired-package validation | Required. Provisional and final passes observe different evidence boundaries; successful live checks do not replace final checks. Existing `same_decisions` reuse already avoids some redundant final media work. |
| Arc clones and decoder-to-encoder copies | Arc cloning is shared ownership, not pixel duplication. Native buffer copies may enforce decoder/async-encoder lifetime separation. No new proof of a safely removable byte copy was found. |

## Obsolete or contradictory documentation

1. `SCREEN_FIX_APPROVAL_REFRESH_REVIEW_20261203.md` describes ordinary 50-ms expiry as active policy. Current SPEC A7.8, ALG §13.14 and `FrameApproval::fresh` supersede it. Keep it only as clearly historical incident analysis; it is unsafe as a current implementation guide.
2. SPEC A7.10 still describes a 12-job PNG queue. Later STILL_BURST §7 and ALG §13.12 describe GPU4/shared RAM20 and shared physical jobs. The old narrowing needs an explicit superseded marker; it must not be used to reduce current accepted capacity.
3. ALG §8.5 says both defer at step 7 and, later, “report a drop” when the rate cap prevents a higher-priority job. The later burst amendment requires deferred handling for admitted work. Current code defers; this is stale wording, not a new code defect or authorization to change pacing.
4. Older scope/execution-status paragraphs say code has not compiled or hardware fixtures remain pending. The supplied r7/r8 Windows matrix now qualifies the tested cases; it does not qualify every PDF hardware/product scenario. Status should be scoped by version rather than globally replacing all pending acceptance with PASS.

No production method is classified as removable merely because an earlier compiler warning named it. Prior cleanup wrappers and obsolete counters are already absent; active ingestion, index ownership and footprint invalidation remain connected. This review found no basis for deleting those mechanisms or introducing a replacement architecture.

## Recommended order, without implementation

1. F01: bound and combine intermediate Head updates, preserve final authority durability; instrument mutation/load/spill/final-publish separately and assert the resulting operation count.
2. F02/F03: reduce redundant permission metadata/proof work only with exact authority/query identity and race tests. Do not weaken privacy or publication revalidation.
3. Re-run the same 10/100/1000/5000 history matrix and a real recording with stage diagnostics. Require reference equality, late-event exclusion, no resurrection, cancellation/rollback and complete terminal accounting. Claim speedup only from measurements.
4. F04 after a long-session finalization measurement; F05/F06 only where memory/time justify their additional machinery.
5. Correct the obsolete documentation listed above separately. No document defining policy was edited in this audit.

Before accepting any future optimization, check normal and late events, stable and dirty transitions, epoch boundaries, multiple monitors, independent source/display bounds, repeated captures, Stop/Pause, cancellation before/after durable publication and failure provenance. Preserve all raw evidence and the full final check.

## Review and unchanged-source check

The independent Critic accepted F01–F07 and their stated limits, including the distinction between mandatory predicates and redundant implementation work. The F03 function reference was corrected to `Control::history_inner`. Byte comparison against all 382 project files in the delivered r8 archive found no changed or missing file. Only this separate report was created.
