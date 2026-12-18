# Still pipeline logging and diagnostics

## R17 encoder recovery

Correlate the monitor and timestamps in the existing video, health and MP4 records. CaptureHealth records a hardware interruption as `video_failure` with `ongoing=false`. Terminal video loss uses `ongoing=true`. The original operation and available HRESULT identify the failure.

The video log records `encoder negotiation` for each attempt. At selection, `qualified=true` includes the 30-picture check. At same-configuration hardware reactivation it means configuration succeeded. For recovery, `encoder ready` follows acceptance of the verified IDR into the new segment. Check the actual FPS and software flag against segment metadata. Frames supplies the missing slots and the first encoded slot after the interruption. The MP4 publication result establishes file publication.

`MF_INJECT`, `MF_REJECT`, `MF_BALANCE` and `MF_VIDEO_RECOVERY` are fixture output. A normal recording does not emit these test markers.

## R17 PreAction foreground fallback

With dev-log, filter still_selection for selector=preaction_fallback. recv_us identifies the receipt, adjusted_us is the original corrected action and last_us is the last microsecond before the transition. before_age_us_present and seen_age_us_present each report Ok((age from receipt in microseconds, work entry present)) or Err(reason). An entry may still await pixels or have failed. Presence does not certify publication. A missing entry for selected metadata leads to HistoryLost at attachment. See selector=opening for rejected interval lookups and the ordinary Before and Seen traces for successful normal lookups.

## R17 development log delivery

The attempt's dev-log FIFO holds 256 messages. An owner submits its final transport counters as one message per report. The writer emits each constituent line in order with its original producer UTC, QPC, thread, tag and text. Start, errors and individual events remain separate messages. A full FIFO discards the oldest whole message without waiting. The native FIFO default and all recording queues keep their existing limits.

The final `transport=Counts` describes FIFO messages, including its peak and evictions. `evicted_lines` counts all lines in displaced messages. The `devlog_end` fields `submitted`, `received` and `lost_lines` count producer lines. `remaining` is the final FIFO depth after drain. A transport loss still marks the Stop summary incomplete, independently of file write errors. The `r17_devlog` tests exercise a full 256-message burst and forced eviction of a multi-line report.

## R17 Stop and PNG correction

When the sealed history matches the preliminary prefix, `action=reuse_staged revision=… same_prefix=true` identifies the single pass. Its revision matches both preliminary and sealed revisions. The summary reports `second=false` without compare phases. Otherwise the comparison remains required on successful repair, including reuse after comparison without the same-prefix marker. Count both `stage_video` and `stage_stills` in Stop rows and bytes.

The dev-log writer compares thread IDs and roles from actual `media_owner_started` and `media_owner_released` events in `stop_summary`. A mismatch or an empty owner set on Complete produces `media_owners` in `gaps`. Eviction, disconnect, residual depth or unequal submitted and received counts produce `transport`. Failed log lines produce `io`. These gaps can coexist. They describe the completeness of diagnostics. The controller owns the recording outcome.

In `approval_repair action=png_passes`, `provenance_opens` and `evidence_opens` count successful opens by the two persistent PNG readers over their lifetime. Full ordering and sealed verification are outside those counters. Use `prefix_hits`, `prefix_captures`, `prefix_fallbacks` and `prefix_us` with [the measurement definitions](SCREEN_FIX_PERFORMANCE_TESTS_20261205.md#r17-live-png-prefix-verification). A fallback group uses full ordering. A read error propagates.

## Pointer receipts around foreground changes

For a published pointer down, compare the input receipt with the following dev-log fields in session microseconds. The log line timestamp is the emission time.

- `foreground_boundary stage=policy` reports the callback receipt, inclusive bounds used by the policy after clipping to receipt, and the decision for that notice. A missing interval is unknown. A merged prohibition can start earlier. For fallback the actual exclusive cutoff is `last_us + 1`.
- `approval_event_latency.poll_source_us` reports the same initial projection before clipping. Equal callback receipts and identical ticks can occur on different items. Use queue order and event details when comparing traces. Deferred notices keep the first projection, including an unknown result.
- `stage=read` brackets the foreground read and validation on changes. Match `sweep_us` with `stage=suppression` to distinguish the recorded start, its basis, and the old visit replacement stamp. A read may precede the notice. Neither endpoint establishes the physical instant of a switch.
- INP-4 admission uses the receipt proof. M1 A6.2 replaces the original PRIV-2 auto-pause on unapproved foreground. An interval overlap alone cannot establish input eligibility or PNG approval.

Context opens `suppressed_interval` at the last verification of the previous visit, or the previous sweep when available. Gate counts suppressed items inside that range. The range can overlap a pointer row approved independently from foreground evidence at receipt. Gate's development log of suppressed runs follows actual input decisions and can have different endpoints.

With `dev-log`, inspect `pointer_down_submitted` and `pointer_up_submitted` for submitted unlinked transitions and historical or unknown-focus downs. `physical_prior` describes the existing button match before update. Exact means the same known identity, Anonymous means a prior identity without device evidence, Compatible means a unique nonidentical match, None means absent. Ambiguous and Uncertain cannot establish a unique prior. Compare `physical_repeat`, `correlation`, public `held_before`, `publish_edge` and `decision`. The latter distinguishes a denied repeat, an up lacking a public press and a permitted action without a link. No separate log is emitted for a suppressed packet.

Run `cargo test -p screen-fix-core --release --lib --features dev-log -- r17_click_237 r17_click_837 --nocapture --test-threads=1`. The #237 fixture supplies the approval decisions and synthetic prehistory. Check the real matcher, physical state, public draft and opening queue. A lost pair of release messages and a physically continuous hold yield identical observations. No diagnostic can distinguish those two histories from the surviving packets alone.

`gate: held_suppression_end count=N` counts prior public holdings closed together on return. It logs no device, key, button or private receipt. Run the `r17_click_837` tests to check pairs with and without suppression interval exemptions. A private re-press intentionally stays absent from public pointer masks.

With `dev-log`, `gate: pointer_down_submitted` covers submitted button downs with an unknown or historical visit or without a still link. Match `recv_us` to input receipt time. `raw_proof` indicates raw receipt evidence. `held_before` checks the compatible published holding before the update. `permit_observation` gates opening the action. `linked` records a journal link and does not guarantee a saved image. No device, window identity, button number or position is added.

For a failed opening, `still_selection` reports the same receipt and the decision point `at_us`, receipt proof presence, elevated binding and the matching open foreground, open admission and closed prohibitions from the selection snapshot. The existing geometry and admission comparisons remain independent.

## R17 input comparisons

Run `cargo test -p screen-fix-core --release --lib --features dev-log -- r17_motion r17_winevent r17_pairing r17_click_837 one_key_dispatches --nocapture --test-threads=1`. Run the equal-tick queue test separately with `cargo test -p screen-fix-native-observation --release --lib --features context -- r17_winevent --nocapture --test-threads=1`.

`motion_match` compares the production matcher (current), the former D-7 A reference (old), interval and FIFO models. Report correct, wrong, missed and extra associations separately. A missed association can still leave independent Raw evidence. `motion_progress` is a synthetic exclusive progress bound, not a measured runtime delay. `motion_boundary` probes media eligibility at each receipt. It does not certify publication. `motion_crossing` must report zero. The WinEvent comparison deliberately includes a fresh projection as a counterexample. Compare the pinned result with the original. `pairing_sync` and `pairing_conflicts` report the expected zero counts after their assertions.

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

## R17 follow-up · 16 December 2026

These dev-log fields observe existing decisions. They do not request another policy snapshot, keep pixels alive or authorize any image.

- `still_final` reports the monitor and metadata record count at Stop when capture is available. `candidate` means the selector found a matching metadata entry before the cutoff. `newest` compares that entry with the history tail. `work_present` checks for the corresponding work entry, which can also hold a completed result. `released_by_ban=true` identifies the release of that newest ready payload under a closed prohibition. The bit resets on the next arrival. For an older candidate, false gives no evidence about the release cause.
- `approval_repair action=png_passes` and the aggregate `PERF_CORRECTION` metrics include `fallback`. The group counts `other_scope`, `no_grant`, `empty_span` and `outside` sum to `prefix_fallbacks` for a completed run. They distinguish an incompatible source or admission, no proven allowed start, no remaining interval and a group outside the proven interval. Within `outside`, `mixed` counts groups with both covered and uncovered requests. `covered_rows`, `earlier_rows` and `other_rows` count individual requests within the interval, starting before it or otherwise failing coverage. Only uncovered requests seed full ordering. A mixed group contributes to both `prefix_hits` and `prefix_fallbacks`.
- `wgc_open` partitions `open_rejected` by the pre-copy snapshot into `foreground_only`, `admission_only` and `both`. The monitor is absent if no such rejection occurred. `copy_total_us` and `copy_max_us` measure CPU elapsed time from texture access through finish_copy, including returning the borrowed WGC frame. These intervals do not measure GPU execution or guarantee reclaimable time. Check `wgc_approval.open_cleared` separately. An open restriction can end before a queued frame's source time.

Run the focused checks from the workspace root on Windows.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_diag_ r17_final_reports_ban_release r17_png open_ban_can_end --nocapture --test-threads=1
```

## Still links, retention and PNG age

With dev-log enabled, compare the journal producer's still_link records in emission order.
input_written follows the input write and reports the receipt, sequence and number of operations supplied.
missing follows a published PreAction, PreMotion, Next or Settled row with no input reference.
Use still_seq and input_seq to inspect the corresponding journal rows. A receipt can be shared.
Only operation identity establishes a link. Missing log lines alone cannot prove message loss.

still_capacity reports a rejected CPU copy once a public slot uses it. The trigger belongs to that slot.
Occupancy, open scroll count, incoming and victim ranks (selected, priority) and victim busy state
are captured at rejection. A rank tie rejects the incoming copy. A busy victim also prevents replacement.
A positive scroll count alone does not establish why every retained copy was still needed.

PNG publication delay starts at the source frame time. png_job age_us starts at the job offer.
For Final, subtract source_t_us from the Stop time to separate existing frame age from work after Stop.

## R17 input and scroll checks

From the repository root on Windows run

```powershell
.\tools\test-event-pipeline.ps1 -Stress -CompareWake
```

This rebuilds both programs with dev-log and starts the interactive comparison before the workspace and stress suites. For each of the two 12-second passes, click and tap Shift on a safe surface for three seconds, then repeat while scrolling for nine seconds. Avoid sensitive input. The comparison alone runs with `.\tools\test-r17-joint.ps1 -CompareWake -Log .\input-wake.log`. Keep the recorder and helper on the same build.

The combined run writes input-wake.log in the run directory. Both passes launch the same helper with event-driven producer progress. idle5 models the former 5 ms idle wait with no media wakeups. event waits on the buffer event. The passes use different physical input. Compare sample counts and p50, p95, p99 and maxima for raw_ipc, hook_ipc and matcher readiness. These start at native receipt. CLK-4 T8 injection-to-receipt timing and journal writes are separate measurements. A live comparison cannot establish event identity across passes.

The fifo input_ipc line reports received records, deferred passes and full passes. A full pass alone does not establish loss. The Resume fixture verifies that unread records remain in IPC. The helper finish test checks a full ring and a single wake without a retry loop. r17_scroll_248 covers a long burst, the exact end, late input certification and the 500 ms quiet boundary. The 4K variant uses the full 22-buffer pool with -Stress.

### R17 native input collector

Run from the workspace root on Windows.

```powershell
.\tools\test-r17-joint.ps1 -Collector -Log .\collector.log
.\tools\test-r17-joint.ps1 -Collector -Native -Log .\collector-native.log
```

The first command exercises the production read loop with synthetic portions, scoped retention, Stop, errors, empty decoded portions, hook tails, overflow, IPC shutdown, Resume and SequenceMulti. In collector_raw, first_at_rows is the number of decoded rows at first delivery. The 32-row simulated buffer is a fixture size. In collector_hook, passes counts turns on a private ring. Neither metric measures elapsed time.

The second command builds the standard helper and runs one 12-second shipping pass. Move the mouse, tap Shift and click on a safe surface, then repeat while scrolling. Avoid sensitive input. The test records raw_ipc, hook_ipc and shipping_ready from native receipt to IPC consumption or matcher readiness. Check collector_ipc, producer progress, sample counts, transition groups and Gate results. A collector_gap invalidates the run. The separate CompareWake command remains available.

### R17 Frames admission

With dev-log, MP4 emits `phase=frames_budget` on crossing the admission threshold.
`monitor`, `held`, `limit`, `operations` and `queued` describe the lane after admission.
Held counts logical rows including the partial correction index. Queued counts packets.
Reaching the limit alone does not indicate loss. `phase=frames_reply_lost` identifies
the monitor, segment and row count when an admitted job closes without a result.
Use existing MP4 send and publication records for transport loss and rename timing.
Synthetic tests use PERF_LAST with scope=wall for observation after a merge pass
and scope=modeled for simulated time. Neither measures native encoder throughput.
