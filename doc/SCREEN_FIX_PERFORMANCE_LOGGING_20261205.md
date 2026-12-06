# Compact performance diagnostics — 2026-12-05

## Purpose and evidence

The supplied successful attempt 18ee42ef0ca278cc-5110-0 recorded monitor 0 for 67.385493 seconds, committed approval revision 4341 and passed package validation. It contained 236 queue-pressure and three conversion-pressure video slots. PNG maximum observed queue age was 17.406596 seconds; maximum new-image source-to-publication age was 10.494209 seconds. These observations locate consumer delays, not their unique cause. The old processing maximum excluded Pending returns and correction before selection.

r6 changes diagnostics only, plus correcting that diagnostic maximum. It retains admission/provenance checks, pacing, selection priority, cancellation, deadlines, ownership transactions, media format and final validation. It does not remove checks or enlarge queues to hide pressure. No source pixels, input text or executable names are added to the log.

## Output

Enable the existing dev-log feature. Each relevant owner emits a bounded stage summary at an available loop boundary after roughly one second, and flushes its tail at scope exit. A blocked owner cannot emit until control returns; windows may therefore exceed one second. Completed spans belong to the window in which they finish. Scope guards also record returns, errors and unwinding. Stage timing updates do not write files or take the global logging lock. Flush boundaries are outside recording-state mutexes.

The existing CPU timing tags and new `owner_timing` use:

`window_us=W format=n/total_us/max_us@monitor,epoch,item:plain,ok,error,unwind stage=N/T/MAX@M,E,I:P,O,F,U ...`

Only nonempty stages are emitted. Every measured invocation contributes to count and total; maximum identity is stored with that invocation. All four outcome counters sum to count. `ok` means a successful Rust Result, including Ok(Pending) or Ok(None), not permission to publish. Stages measured by plain guards or samples use `plain`; separate PNG and wait counters distinguish their semantic outcomes. Identity zeroes mean unspecified context for aggregate stages, not invalid monitor identity. Monitor ID zero remains valid.

Timing stages are inclusive: `video_next` includes permission work; `history_lookup` includes synchronization/ingestion/proof; `png_attempt` includes permission/hash/write; `png_write` includes sync. Do not sum parent and child totals. Thread names distinguish capture, encoder, PNG and repair owners. Stage arrays are fixed size; no history-sized event list is retained.

### Stage interpretation

| Stages | Meaning and identity |
| --- | --- |
| video_next, video_close | Owner operation; monitor/admission epoch/slot |
| video_permission | Source decision; monitor/capture epoch/frame sequence |
| video_verdict, video_register | Applying verifier result and durable transfer; item is segment number; registration epoch unspecified |
| video_late | Actual late-decision branch; values are decision lateness beyond decision_due, not execution duration; monitor/admission/slot |
| video_queue_evidence, video_conversion_evidence, video_pressure_evidence | Actual repeated-frame evidence branch, split by reason; event counts, zero duration |
| mft_input, mft_output, codec_park | Native codec calls/output processing and explicit polling sleep; unspecified identity, owner thread supplies context |
| history_lookup, history_sync, history_ingest, history_prove, history_adopt | Full request and its preparation/adoption phases |
| history_index | prepare_epoch reconciliation work; epoch/snapshot number, monitor unspecified; actual index construction is also included in history_prove |
| history_footprint, history_publish | Footprint replacement and durable root-manifest replacement |
| history_mutex | Reservation mutex acquisition only, not disk work |
| history_busy | Reservation unavailable; count only, not wait duration |
| bundle_correction, repair_park | Live video correction pass and owner sleep |
| png_correction, png_rows, png_park | Existing correction pass, journal servicing and owner sleep |
| png_attempt, png_permission, png_hash | Every attempt including Pending, permission and hashing; item is PNG job ID |
| png_write, png_sync, png_provenance | Encoding/writing, file sync and provenance persistence; item is frame sequence |
| png_pending_permission, png_pending_rate, png_saved, png_reused, png_dropped, png_failed | Attempt outcome counts and durations |
| wait_history, wait_epoch, wait_time | Returned proof dependency flags; flags can overlap, zero duration; not independent jobs |
| png_queue_age | Job age at each processing attempt; repeated observations, not disjoint queue durations |
| png_source_age | Successful source-to-publication age sampled before diagnostic output |
| png_queued, png_blocked_permission, png_blocked_rate, png_ready | Existing queue scan observations: count and current age of jobs in each state. Ready includes cancellation, Stop and deadline overrides. Totals are repeated age samples, NOT duration attributable to a reason |

`png_job` emits one terminal line per processed job, never one per retry: unique attempt-local job number, frame identity, outcome/reason, age, attempt count, permission/rate Pending counts, total processing time, source and capture receipt times. This maps job IDs back to frame IDs. Queue evictions/rejections before processing remain in the existing queue counters and still outcome rows; they are not falsely labelled processed jobs. No per-video-frame timing line is added.

`gpu_detail` batches the previous stage/kind/count/total/max records into one semicolon-separated line per window. `gpu_detail_sample` batches the previous worst-sample records into one line, preserving criterion, source session timestamp, actual GPU interval, observation delay, poll count and maximum poll gap. Observation delay is still only a completion upper bound. External parsers must split semicolon records; the in-project acceptance parser has been updated.

`log_io` reports call count, aggregate/max time acquiring the sink mutex and writing the message, window duration and failed-line count. It emits at most once per second plus the closing tail. Its own summary write is not included in its write-time totals. A failed summary retains accumulated counters for the next successful summary. File-open/write/final-flush failures are also reported best-effort to stderr without propagating an error into recording.

## Measurement correction

`PngCounters.processing_max_us` now updates immediately after every encode attempt, before the Option is unwrapped. Pending attempts are included; terminal new/reused/dropped/failed counts remain unchanged. The source-to-publication timestamp is sampled before diagnostic writes, so slow logging cannot inflate that measurement. No new fields are added to the package manifest.

## Boundaries

Compact aggregation preserves all measured counts/totals/maxima and existing worst GPU samples, not a full event trace. Queue-state ages are observations, not a reconstructed continuous attribution of waiting time. The logger cannot guarantee durable output after forced termination, process abort or unavailable storage; failures are made visible rather than silently treated as a complete log. Pending scopes on a hung thread are reported only after it returns/unwinds. Existing functional journals remain authoritative for individual slot outcomes.

## Verification

Reused existing timing classes, scope guards, PNG worker fixtures and diagnostic sink fixtures. Added tests for Result error propagation and tail emission, unwind accounting/max identity, and a real PNG rate-Pending attempt producing neither a published image nor a dropped result. Updated existing CPU-format assertions and GPU record parser without weakening their count/interval assertions.

Author and independent Critic reviewed the complete source delta, feature gates, identifier widths, early-return/Drop behavior and lock order. No local build, typecheck, formatter, test, application or benchmark was run. Windows compilation with/without dev-log and the existing full matrix must be repeated. Then record the same workflow: steady approved window, A→B→A switches, and a PNG burst. The next log should separate slow history/registration, codec work, admission waits, pacing and logging overhead without changing authorization policy.

## Delivery

Full: screen_fix_audit_remediation_full_r6_20261205.zip.
Delta against r5: screen_fix_performance_logging_delta_20261205.zip.
Both carry the same modified source bytes and this guide. CRC and SHA-256 inventories are verified against the workspace. These are diagnostic changes, not a claimed performance fix.


## Registration/correction measurement extension (2026-12-06)

See [SCREEN_FIX_STALL_MEASUREMENTS_20261206.md](SCREEN_FIX_STALL_MEASUREMENTS_20261206.md) for phase intervals, queue correlation and the real live-owner workload. The extension adds instrumentation and authored manual tests, not an algorithm fix or an executed performance result.
