# Still pipeline logging and diagnostics

## R17 Stop and PNG correction

The dev-log writer compares thread IDs and roles from actual `media_owner_started` and `media_owner_released` events in `stop_summary`. A mismatch or an empty owner set on Complete produces `media_owners` in `gaps`. Eviction, disconnect, residual depth or unequal submitted and received counts produce `transport`. Failed log lines produce `io`. These gaps can coexist. They describe the completeness of diagnostics. The controller owns the recording outcome.

In `approval_repair action=png_passes`, `provenance_opens` and `evidence_opens` count successful opens by the two persistent PNG readers over their lifetime. Full ordering and sealed verification are outside those counters. Use `prefix_hits`, `prefix_captures`, `prefix_fallbacks` and `prefix_us` with [the measurement definitions](SCREEN_FIX_PERFORMANCE_TESTS_20261205.md#r17-live-png-prefix-verification). A fallback group uses full ordering. A read error propagates.

## Monitor pressure

The dev-log monitor records conversion busy and missing encoder input. The still_buffer series are promote, evict_unconfirmed and evict_selected. The physical allocation count includes the two arrival places. No video queue-full series is maintained. Ordinary FIFO eviction does not generate an extra journal row. The controller’s dedicated hotkey result path retains its own terminal outcome and loss evidence.

## Controller lifetime · R17 v7

The controller has a fresh thread-local diagnostic producer per attempt. Release it after the last attempt log line on success, failed setup, cancellation, timeout, controller error and shutdown, including unwinding. Release is local and nonblocking. Clear the clock with the producer. Do not retain it until another Start or thread exit. The writer drains after all actual producers leave and emits devlog_end once. Delayed owners retain only their original sender. Neither UI nor the controller joins the writer or waits for closure. A stalled producer can still delay the end of its own file.

Remove diagnostics for the deleted native hotkey FIFO and its claim/return. Required control loss evidence belongs to Context with or without dev-log. Transport diagnostics cannot govern admission, prove delivery or substitute for recorder_control_gap.

## Input, Done and Append, 14 December 2026

These FIFO routes silently discard the oldest packet under pressure. No per-operation displacement report, gap, receipt, retry or inferred loss is produced. Existing generic transport instrumentation stays isolated behind its build flag and has no bearing on delivery. Evidence diagnostics describe records read by the writer, prefix processing and the actual seal. A successful seal describes the surviving records only. Closing the Prefix reply terminates that request.

## Diagnostics through P6/08, 13 December 2026

The [M1 decisions of 13 December 2026](SCREEN_FIX_M1_SPEC_ADDENDUM.md#m1-decisions-of-13-december-2026) preserve mandatory output accounting. The dev-log build alone adds transport measurements, loss detail and diagnostic clock work in production. Existing native unit tests can observe their own test counters. The producer preserves the original QPC, UTC and thread details. The writer derives session time from the typed accepted Start marker in its FIFO. Show a dash before the marker, without a tick or for a pre-origin tick. A lost marker is never replayed. A direct session_us request uses its local binding or returns None. Never use disk-write time as the observed time.

At an actual reason or power eviction log channel, recipient, kind, source QPC if available, detection QPC and loss count. Reasons include direction and count by kind. Power includes the cycle, monitor where applicable and count for that FIFO. For the four correction queues detect returned losses after dispatching direct deadlines. Detection can be later than eviction. A weak sender keeps callbacks independent of thread-local producer setup. When available the loss path samples QPC twice, UTC and current thread, formats the record and submits it to the bounded log. That record can itself be lost. Logging never executes evicted work.

For measurement separate exit status from output completeness, startup from steady service and unavailable stages from measured zero. Check the final log drain and required signal rows. Preserve redaction. Attribute FIFO operations separately to history, direct withdrawals and publication. Keep the PNG stress matrix of nine cases at prefixes 1, 20 and 80 with three repetitions each. Separate per-epoch readiness, link changes, comparison and cleanup. Nested durations cannot be added to their parent measurement. The FIFO pressure checks inspect surviving messages, sealed revision, installed rows and files. Windows execution and performance qualification remain outstanding.

Date: 2026-12-02. Implementation prepared; static review recorded separately.
No assistant build or test run.

## Build switch

Logging is off by default. The existing Cargo feature enables it explicitly:

```powershell
cargo build --release -p screen-fix --features dev-log
```

Without the feature, no development log is opened; new log state, sink calls and
log-only argument evaluation are compiled out. Mandatory package counters and
ownership accounting remain active. `elevated-release` and `dev-log` remain
incompatible at compile time. No runtime configuration switch was added.

## Coverage and rate limits

- The `still_buffer` configuration record reports the native extent, four GPU
  slots, 22 allocated CPU buffers (`ram_slots`), one staging slot and allocated
  bytes per resource epoch. The working burst limit (`ram_limit`) is 20.
  The two remaining buffers support incoming copies. A resize can leave older
  buffers in use while the new allocation is active.
- `still_buffer` emits `promote`, `evict_selected` and `evict_unconfirmed`.
  Each RunLog writes the first occurrence and summarizes repetitions at
  one-second intervals and on flush. Spill and rejection counts are separate
  numeric metrics.
- Readback refusal/expiry/cancellation logs its stage and typed reason through
  one bounded path. Failed preparation is never labelled successful submission.
  Map errors include component, stage and the existing full error/native message.
- Completion logs submit-to-RAM time, Map/copy duration and packed byte count,
  using the same rate limit. Pause and final monitor summaries include aggregate
  buffer counters. Readback/native/still pending summaries are explicitly flushed.
- Existing approved still loss messages, PNG errors and lifecycle diagnostics
  remain in place. No per-input payload, frame ID, trigger ID or private source
  timestamp is added to the new series. General log-line session time remains
  the existing A7.5 clock; a category event is not a public input observation.

## Timing and occupancy

Manifest fields and endpoints are defined in JOURNAL_SCHEMA. Separate early
receipt-to-dispatch, queue, retained-work-to-readback, submission-to-RAM and
Map/copy measurements avoid confusing write time with source time. Receipt-to-
dispatch includes helper and pre-dispatch costs together; it does not claim an
independent timer for every helper/context sub-stage. Private candidate timing
is aggregate-only. Unknown optional timing is null, not a fabricated zero.

The shared raw pool tracks occupancy at actual allocation and release boundaries.
Category changes use allocation tokens and a single batched snapshot per pool;
PNG/readback owners retain their permit through cancellation. This instrumentation
does not change victim selection, frame data, image capacity or publication rules.

## Tests (Windows; not executed here)

```powershell
cargo test -p screen-fix-core --lib --no-default-features
cargo test -p screen-fix-core --lib --features dev-log
cargo test -p screen-fix-core --release --lib --features dev-log burst_acceptance -- --ignored --nocapture --test-threads=1
```

Added checks cover the disabled zero-state diagnostic object; real enabled log
sink/first-message/repeat-summary/boundary flush; fixed aggregate vocabulary;
readback stage/reason formatting; short-lived actual occupancy peaks; category
swap without fictitious peaks; stale allocation tokens; and independent pools.
The existing burst fixtures remain the data-path regression with logging enabled.
Static review is not evidence that these tests passed or that hardware timing
meets T22. The logging sink is optional: write failure still cannot fail recording.

## E2 pipeline readiness diagnostics

Compiled only with `dev-log`; emitter `pipeline` runs on the capture owner, never
on the dispatcher/callback. First serviced batch, at most one summary per second,
and a final pending summary on owner destruction. Fields: `monitor`, `serviced`,
`reasons` (Control=1, Policy=2, Input=4, Topology=8, Video=16, Deadline=32, Wgc=64),
`publish_route_max_us` (first publication of a coalesced batch to dispatcher routing)
and `route_service_max_us` (first outstanding owner mailbox offer to service).
These are separate maxima, not necessarily the same event. They are CPU scheduling
intervals, not GPU execution time. No frame pixels, input text or window titles.
Timestamps, metric state and accounting are excluded when dev-log is disabled.
E2 retains old waits for paths awaiting E3/E4 migration; log presence does not
claim the complete capture pipeline is event-only.

## E3 WGC execution and return timing

With dev-log enabled, the capture thread records native Close and final COM
interface release separately. `wgc_return` reports the number of returns and
the maximum duration of each operation in microseconds since the previous
report. The first return and each failure emit immediately. Subsequent
successful returns emit at most once per second. The monitor and generation
identify the frame that triggered the report. These CPU timings do not
measure GPU completion.

### Capture processing

With dev-log enabled, `capture_take` measures native copy and publication.
`capture_publication_approval` measures the elevated source binding check
immediately before publication. Both measurements use CPU wall time.

## Destination event service (2026-12-03)

Only `dev-log` enables the new diagnostics. `gpu_completion` is bounded to three
stage buckets (conversion/thumbnail/still), flushed at most once per second plus
final cleanup. Each bucket reports count, event_without_callback,
submit_to_callback_max_us, callback_to_service_max_us and submit_to_service_max_us.
Absent callback observation is `None`, never a fabricated zero: the executor can
observe the event and cancel a not-yet-started callback. The first interval includes
submission/driver scheduling and notification delivery; it is NOT GPU execution.
Existing GPU timestamp intervals remain the GPU execution evidence.

`gpu_detail` CPU stages completion_prepare, completion_signal,
completion_register, completion_flush and completion_retire measure preparation,
Signal, event registration, Flush and callback disarm/drain separately. Existing
Map/row-copy/Unmap, BGRA/NV12, thumbnail, PNG and WGC timing stages remain. Router
reason bits additionally identify GPU and PNG readiness. No pixel payload, title,
input text, document path or private candidate identity is added to diagnostics.

## Algorithm-remediation measurements (P0, 2026-12-05)

P0 extends the existing fixed-size owner timing table; it adds no recorder queue,
worker or source read. These measurements exist only with `dev-log`. An absent
stage means no recorded operation in that window, not a measured zero-duration
operation; absence of the feature, active sink, complete owner tail or this source
version makes the measurement unavailable. A failed/incomplete scan is partial
evidence, never a successful zero-row scan.

Owner stages use the existing `n/total_us/max_us@monitor,epoch,item:plain,ok,error,unwind`
format. `n` counts invocations, including failures; `ok` counts completed successful
operations. Times are inclusive wall-clock intervals, not additive CPU costs.
`history_change` is a zero-duration event counter for each revision-validated
normalized change entering the unchanged scope handler. Head metrics are:

| Stage | Meaning |
| --- | --- |
| `head_prepare` | One requested Head update; since P1 a same-epoch hit mutates the working value without load/spill. A switch includes the preceding Head spill and new resolution. |
| `head_load` | One resolution attempt on working-epoch change: latest private Head if present, otherwise committed epoch state or an empty initial Head. This is not a count of physical filesystem reads. |
| `head_mutation` | Existing mutation closure; successful completion only increments `ok`. |
| `head_spill` | Since P1: private create/truncate, buffered serialization, newline and explicit flush/close, without OS sync. `ok` means bytes are available to the next owned load, not durability. P0 included per-spill sync and has different timing semantics. |
| `head_delta_sync` | Since P1: successful final sync of the dispatch Head delta before the same ROOT publication; failed attempts remain errors. Each changed epoch is synced once per transaction, even if it spilled multiple times. |
| `head_finish` | Full final Head/reference/catalog preparation before ROOT publication, including all nested final writes. |
| `head_durable_write` | One final epoch-state write and its sync; catalog/reference writes are separate from this count. |
| `head_catalog` | Existing final catalog construction, including its IO/sync, nested inside `head_finish`. |
| `history_publish` | Existing ROOT replacement call only; it is not the whole transaction's durability time. |

Head IDs use epoch and old/new transaction where available; `history_change` item
is raw evidence revision. Preparation and finalization must be read alongside
`history_sync`, `history_ingest`, `history_prove`, `history_index` and `history_footprint`;
subtracting or summing their inclusive totals does not establish exclusive CPU cost.

`history_snapshot` covers snapshot setup including acknowledged-prefix acquisition.
`history_head_read` counts epoch-state resolver calls on permission and proof paths.
Epoch and domain lookup use the live in-memory period tables.
`history_positive_query` counts the cache's PositiveOnly `permits_capture` calls;
`permission_capture_query` counts actual fallback image-permission/occurrence predicates.
P2's `permission_capture_reuse` measures the current cancellation/health check and
consumption of an identical positive query from its returned immutable history;
it is not another interval query. Its success/error outcomes include cancellation. Exact,
rebuilt, negative and changed-query paths have no unconditional positive result.
They distinguish the repeated identical-query path from Exact/negative/Pending paths;
they do not count unrelated final verifier or displayed-interval queries. Epoch and
snapshot/transaction IDs retain the lookup identity; caller items are frame sequences.
This measurement did not change publication checks. The current withdrawal and cleanup rules are specified above.

`repair_scan` emits one compact aggregate for each `stage_video` grouping lifecycle,
never per frame. `scope=final_global` is the final path whose input root is also its
withdrawal root; `scope=live_bundle` identifies bundle-local input. `raw_rows` counts
JSON values returned by Rows, `parsed_rows` successful scalar Frame projections,
and `encoded_frames` input frames routed into groups. `sort_reads` counts the initial
private-sort input and every bounded merge-pass read; it excludes `index_reads`
(the separate sorted scan building the disk index) and `segment_consumed` (frames
in fully consumed groups). `groups` is the indexed group count. A successful group
also emits `repair_segment_rows monitor=… segment=… consumed=…`, preserving its
identity without per-frame logging. The original journal is ingested once; extra
sort passes depend on frame count rather than the number of segments.

A Rows read/JSON failure may precede the next raw_rows increment. Partially read
failed groups do not increment segment_consumed. `outcome=incomplete` retains these
limits; unwind is reported separately. `outcome=complete` requires successful
full consumption accounting and the final cancellation check, not package commit.
`total_us` is inclusive wall time for the grouping lifecycle, including the caller's
interleaved copy/decode/encode work; it is not exclusive scan CPU cost and must not
be added to those timings as independent work. The previous per-segment
fetched/parsed/selected/scan_us format describes P0–P3b only.

The manual history stress fixture now opens a real temporary file sink and flushes
owner summaries at each labeled `history_probe` phase, then includes them in the
native stage log. The unchanged production sink's `log_io` records lock/write wait, maxima and
failed lines. The test-only sink lifetime isolates its statistics from previous
fixtures, forces the final partial window before closing, restores the previous
sink/statistics and preserves assertion failures and their diagnostics. No-sink
or missing output is not zero overhead. The fixture file is not evidence about real-recorder sink contention.
`-Stress` also runs the history fixture without dev-log; that run explicitly prints
`counters=NA sink=disabled`. r8's old fixture did not open this sink, so its timings
must not be treated as an identical logging configuration. Compare counts and the
new paired runs, then qualify actual recording separately.

The PowerShell matrix prints `SOURCE` and `SOURCE_END` fingerprints from actual file
bytes: Cargo.toml/lock plus protocol/core/ui/tools/.cargo, excluding target/.git/fixes.
It hashes ordinal-sorted UTF-8 `relative_path + NUL + lowercase_SHA256 + LF` entries.
A changed fingerprint invalidates a single-source result. Each stage prints the
requested `dev_log` mode and original command; stress inputs are retained separately.
No test or PowerShell execution was performed for P0. The historical r8 PASS 32 result
still refers only to the delivered r8 bytes; the added stress counterpart changes the
future full matrix stage count. New diagnostic checks and all existing native/runtime
acceptance remain for the user's authorized Windows run.

P1 also exposes cumulative successful `head_loads`, `head_mutations`, `head_spills`
and `head_delta_syncs` in `history_operations` and the test Metrics snapshot.
They count completed work, not attempted operations, and are separate from inclusive
stage timings. The history stress matrix prints those counts in both feature modes:
one cold one-epoch transaction sequence has three loads/spills/delta syncs
(registration, raw ingestion, proof) and N+2 mutations for N retained raw reads.
No-change warm queries add none. Interleaved epochs may spill more than once;
P1 promises bounded working state and consecutive-run reuse, not global grouping.
`head_finish` starts after the last working spill; combine the two named stages
without interpreting nested totals as exclusive CPU time. All new P1 timings and
assertions remain unexecuted until the user's Windows run.

## Diagnostics for the 15 December 2026 recording

These fields are limited to dev-log builds. They do not change the journal or select frames.

- Input emits one `pre_motion` summary per owner at teardown. `hooks` counts staged hook movements, `openings` counts first or sufficiently separated movements before display selection, and `excluded` counts those openings on unselected displays. `retired` counts reserved candidates resolved without completion, including suppressed actions. Its subset `suppressed` counts those retired by the Input suppression path. `short_admitted` counts admitted movements without a reservation because the hook interval was too short. Its subset `gap_without_opening` has at least 300 ms between admitted routed requests. Intervening hook activity explains this difference. `confirmed` passes the receipt checks and `dispatched` counts calls to the still owner, without asserting delivery. No motion payload or individual time appears in the summary.
- Capture emits `wgc_approval` at intake teardown. `before_copy` counts early refusals in take_frame, including `closed_before` for closed prohibitions. On a completed copy, `open_rejected` and `open_cleared` separate a previously open prohibition by whether the source still intersects a ban at the first publication check. `new_ban` means clear before copy and prohibited at that check. `source_or_stop`, `elevated_changed` and `final_ban` count subsequent refusal paths. A cleared ban alone does not establish publication. The elevated precheck before take_frame remains separate.
- On the existing rate-limited conversion pressure line, `head_ticket` and `second_ticket` indicate serviced completion tickets. `second_age_us` is elapsed CPU time for the second submission. None means unavailable. A false ticket alone does not establish pending GPU work. Compare the head fence result with GPU intervals, observation delays and callback times. No extra fence poll is performed.
