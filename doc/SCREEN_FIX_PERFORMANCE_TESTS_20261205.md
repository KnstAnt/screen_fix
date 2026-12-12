> Versioned status: the supplied r8 Windows matrix passed 32 stages with zero failures/skips/warnings (core 277/287 without/with dev-log). This qualifies r8 only. P0–P7 algorithm changes and authored checks remain unexecuted under the user prohibition. See `SCREEN_FIX_ALGORITHM_RESULT_20261205.md`.

# Performance localization tests — r7, 2026-12-05

## Scope and status

This change extends the existing Windows fixtures. It does not change the production recording algorithm. Tests are authored and statically reviewed; no build, test, formatter or benchmark was run locally. Actual results require execution on the recording machine. Earlier r3 matrix results do not qualify r6 diagnostics or these r7 additions.

## Workloads and evidence

| Workload | Measurements | Required correctness |
| --- | --- | --- |
| `history_performance_stress_matrix` (ignored) | 10/100/1000/5000 actual evidence reads, cold adoption, 1000 Video capture decisions, 1000 unchanged snapshot adoptions, one appended read, late prohibition, full reference comparison | Unchanged adoption performs no new normalization. One appended read adds one normalized record. Video observes the dated ban and preserves the earlier source. The complete ordered prefix agrees with the sealed reference across the closed admission. The live owner creates no history-cache directory. |
| Existing `new_bundle_skips_old_pending_rows_for_increasing_histories` | 10/100/1000 registrations, initial pending pass and one appended registration/pass; actual pending-row counters | Existing assertion that registering a new bundle does not reread old time-pending candidates remains |
| Existing `large_frame_stress_matrix` (ignored) | 1920x1080, 3000x2000 and 3840x2160; one-second 20-FPS peaks and sustained 6/20/60 FPS; optional repeats | Scheduled = generated + missed; generated = saved + dropped; every generated identity completes; actual file count equals saved; zero encoding/IO failures; existing peak requirement of all 20 files within 1+5 seconds remains |

History outputs `PERF` records with phase, history size, sample count, total, p50, nearest-rank p95 and maximum microseconds. The cold and single-tail phases each have one sample. The Video loop uses new frame identities. The adoption loop takes a fresh buffered evidence snapshot and calls the same preparation entry point as live correction. The reference phase streams all allowed intervals from the independently normalized sealed journal and compares them with the complete accepted prefix. Both cursors reach the end of their input. Compare adoption timings with runs from this version. Earlier explicit proof timings exercised a different operation.

The bundle fixture uses the existing released-media placeholder and forced future fence. Its registration samples include creation of each segment at its final path and transfer of its Frames row. The append phase also takes a snapshot and processes the pending suffix. It measures metadata handoff and pending scanning, not MP4 encoding/decoding. Existing real native codec fixtures remain in the full matrix.

The PNG stress reuses the actual concurrent GPU source/readback and PNG worker, with normal pacing and unique noisy images. CSV now also contains repeat number, maximum observed queue age, processing-attempt duration (including Pending), publication source age availability (`NA` in this fixture because no session clock is configured), processing drops/failures, worker step count/total/max and source generation/service total/max. Idle worker polls are counted; the explicit one-millisecond sleep is excluded from step duration. Service includes feed and drain. Generation includes fixture texture/image creation, so a slow synthetic producer is distinguishable from writer pressure but is not evidence that OS capture is slow.

`queue_wait_max_us` is observed job age, not exclusive queue residence; `publication_age_max_us` is source age. Maximums may belong to different jobs. Worker step and processing are nested measurements, and source/worker run concurrently: do not sum them into recording duration. End-to-end throughput includes pacing and drain; `write_mib_s` is not isolated disk bandwidth. Sustained overload may legitimately drop jobs; source misses and pipeline drops remain separate. Existing peak timing limits are acceptance requirements, not newly invented performance thresholds.

## Existing complementary checks retained

The regular matrix still covers rate-Pending without publication, permission-Pending released only by actual readiness changes, deduplication, delayed epoch dispatch that withdraws accepted PNGs, and full late-history reference equality. The new bundle timings preserve the prior correctness checks; the accepted-PNG late-dispatch test guards against skipping invalidation work. No existing test is removed or weakened.

These tests isolate history, metadata handoff and concurrent GPU/PNG cost. They do not simulate the complete WGC + MFT video + PNG + live correction workload or prove the cause of the reported recording losses. For contention and MFT stalls, make another real recording with r6/r7 diagnostics and correlate owner timings, terminal PNG records and video slot reasons as described in `SCREEN_FIX_PERFORMANCE_LOGGING_20261205.md`.

## Run on Windows

From the project directory, on an interactive desktop with D3D11 and Media Foundation:

```powershell
$env:SCREEN_FIX_STRESS_SECONDS = '10'
$env:SCREEN_FIX_STRESS_REPEATS = '3'
powershell -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1 -Stress -StageTimeoutSeconds 1800
```

The runner discovers the ignored tests. Five workloads require `-Stress`: large-frame PNG, history, registration, live PNG correction and joint capture/registration. The history workload also runs without dev-log. Repeats apply to the GPU/PNG matrix only; history samples are repeated within each history size. Defaults remain 10 seconds per sustained case and one matrix repeat. Allowed duration is 1..120 seconds and repeats 1..5. For longer runs raise the stage timeout deliberately: each repeat has nine sustained cases, nine peaks and possible drain time. Keep all repeats, including failures; do not rerun until green and discard the earlier samples.

For a focused history measurement only:

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log history_performance_stress_matrix -- --ignored --nocapture --test-threads=1
```

The full runner retains a summary `event-pipeline-*.log` and per-stage native logs in its matching directory. PNG CSV is retained under the temporary path printed as `Stress CSV:`; its header and each row are also copied into native output before the file is synced. Send the summary and matching native log directory, plus the CSV if available. A failure before a row completes still leaves the stage's parameters and panic; it is not a successful measurement.

## Reading results

P5 adds regular reader tests for pause membership against the original linear
predicate, including arbitrary order/open/overlapping ranges and actual cross-stream
gate entry points. The 4096-pause fixture counts comparisons in the actual lookup
and asserts at most 14 per query; this is an authored assertion, not an executed
measurement. The external verifier timing-map memory optimization remains deferred;
its required measurements and read-only scratch obstacle are documented in
SCREEN_FIX_ALGORITHM_P5_20261205.md. No new standalone benchmark runner is added.

- Growth in cold/tail history time accompanied by source-read/replay/merge counts identifies history work; a failed unchanged-work assertion is a regression, not acceptable hardware variance.
- Rising bundle registration time with stable pending-row counts points to handoff/IO rather than repeated pending scanning. Confirm precise IO phases with real-recording owner diagnostics.
- Rising generation/service time and missed source slots identifies the fixture producer/readback side. Rising processing/worker-step time with relatively stable source cost identifies PNG work. High queue/source age with modest processing can reflect pacing or readiness; use the existing readiness fixtures and real-recording wait diagnostics to distinguish them.
- If isolated tests are healthy but real recording is slow, investigate shared IO, ownership waits, correction and codec stages in the recording log. Do not infer the final bottleneck from one maximum or from a clean synthetic run.


## Registration/correction measurement extension (2026-12-06)

See [SCREEN_FIX_STALL_MEASUREMENTS_20261206.md](SCREEN_FIX_STALL_MEASUREMENTS_20261206.md) for phase intervals, queue correlation and the real live-owner workload. The extension adds instrumentation and authored manual tests, not an algorithm fix or an executed performance result.
