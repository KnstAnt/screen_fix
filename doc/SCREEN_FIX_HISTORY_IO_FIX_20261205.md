# History IO correction — r8, 2026-12-05

## Evidence and scope

User log `event-pipeline-20261205-085252.log` qualifies the r7 Windows matrix: 32 stages, zero failures/skips, no compiler warnings, 54 GPU/PNG workload rows across three repeats. Core regular suites passed 273 tests without dev-log and 283 with it; ignored hardware/stress fixtures were subsequently run separately. Deliberate unwind panics belong to passing failure-injection tests.

The history stress measured cold preparation at 0.243/1.010/8.712/42.000 seconds for 10/100/1000/5000 records. Warm calls cost about 4 ms each. Appending one record and querying cost 73–85 ms. Unchanged-history operation counts and full sealed-reference comparisons passed. PNG peaks all saved 20/20; sustained 6 FPS all saved 60/60. Sustained higher input rates exceed the existing six-new-PNG-per-second pacing limit. This log does not establish the full cause of real video losses.

Source inspection identified per-record partition reopen and unbuffered JSON serialization into three files during normalization. It also found that every accepted-prefix snapshot requested an OS flush even when that exact evidence revision was already durably acknowledged. The attribution of individual elapsed costs remains a hypothesis until the same workload is rerun; these changes remove the demonstrated redundant operations.

## Bounded buffered normalization

Reuse the existing ingestion/replay/publication algorithm. Wrap normalized history and change output in standard BufWriter buffers; retain only the last partition's buffered delta writer. Consecutive records in one partition share one open file. Switching partitions explicitly flushes the old buffer before opening the next. Memory and retained handles remain constant with history/epoch count. Alternating partitions may still reopen files; there is no unbounded per-epoch writer cache.

After the loop, explicitly flush the last delta writer, normalized history and change output. Read normalized length only after its flush and original sync_all. Keep the existing per-partition delta sync before reading/sorting. Changes are fully flushed and synced before authority preparation. Keep all existing version/rollback/ROOT syncs and publication ordering. Every explicit flush propagates errors.

All buffers are local to advance_inner and are dropped before its error reaches the existing completion/rollback handling. Interrupted work keeps the prior ROOT authoritative; the next advance truncates the normalized tail to that ROOT's committed offset before replaying. No writer survives to append after rollback. Non-interruption IO failures still poison the store as before.

## Reuse acknowledged durable prefixes

Ingress retains an optional durable revision under its existing mutex, initially None, even for revision zero. A snapshot only reuses it when the ingress is still open and its current revision is already covered. The original cancellation/failure checks remain, including a final check before returning. Snapshot remains provisional; final sealing and validation are unchanged.

When a new prefix needs durability, enqueue the same OS flush under the same ingress ordering lock, then wait outside it as before. Advance the watermark only after receiving successful completion, and only to the revision captured when that request was enqueued. Concurrent completions combine by maximum: an old completion neither claims a newer append nor regresses a newer acknowledgement. A cancelled wait or flush error cannot advance the watermark. Concurrent in-flight requests are deliberately not coalesced; the change avoids repeated completed work without introducing another coordination mechanism.

## Tests and diagnostics

- Journal regression tests cover initial empty flush, repeated prefix reuse, new-append flush, closed/invalidated ingress, cancellation before observing acknowledgement, and older completion after a newer acknowledged prefix. The race uses channels and bounded waits, not timing sleeps.
- Incremental regression alternates admission and attempt partitions, interrupts after buffered output reaches disk, checks that ROOT has not advanced, retries and compares both epoch indexes against the complete reference.
- The existing Windows history stress asserts one delta-file open for a same-partition batch, zero additional OS-flush requests during unchanged warm queries, and one new request after appending evidence.
- Test-only operation snapshots add `delta_file_opens` and `normalization_us`. The latter accumulates successful normalization sections from change-output creation through the buffered loop, final delta flush, normalized flush/sync/length and changes flush. It excludes later partition sort/replay/authority publication. Interrupted attempts can increment open counts without contributing a completed duration; this is not a transactional accounting record.
- `warm_os_flushes` counts explicitly queued snapshot flush requests, not unrelated writer periodic syncs. `warm_durable_reuses` counts cached-prefix selections. Counts are test-only and do not alter normal recording logs.
- PNG stress emits `NA` for `publication_age_max_us`: this fixture has no session clock. Its independent `save_latency_max_ms` remains measured. Do not treat older zero values as real zero latency.

## Verification and next run

r8 has static author/independent Critic review and archive integrity checks only. No local build, formatter, test or benchmark was run. r7 passing results do not prove r8 correctness or speed. No claimed numerical speedup is included.

Repeat the same Windows command used for r7:

```powershell
$env:SCREEN_FIX_STRESS_SECONDS = '10'
$env:SCREEN_FIX_STRESS_REPEATS = '3'
powershell -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1 -Stress -StageTimeoutSeconds 1800
```

Compare cold preparation and warm lookup distributions, normalization time and open/flush counts. All final-reference, cancellation, ownership, native codec and PNG acceptance checks must continue to pass. Retain the full log and stage directory. A real recording with diagnostics is still needed to qualify capture/MFT/correction contention.

The focused delta applies to r7. The full r8 archive includes all prior fixes and diagnostics. Production changes are confined to the existing journal-prefix and incremental-normalization implementations; recording limits and final publication guarantees are retained.
