# Registration and live PNG correction measurements

The dated revision notes below describe the original measurement fixtures. For current R17 comparisons use [PNG prefix and hash measurements](SCREEN_FIX_PERFORMANCE_TESTS_20261205.md) and [joint 4K software recording](SCREEN_FIX_M1_VIDEO_TIMING.md#joint-4k-software-recording-stress). References to the 600-slot workload and excluded MFT encoding apply to the control only.

## Why these workloads

The supplied attempt showed expensive registration of segments containing hundreds of frame rows and long `png_correction` calls before queued PNG work. Earlier registration scaling tests used one row per segment; native PNG burst/stress fixtures used `fixture_step` without attached live correction. They do not execute this combined path. These new fixtures execute those paths deterministically; they cannot guarantee a particular number of seconds or reproduce every capture/driver/disk condition on every machine.

`registration_dependency_stress_matrix` calls actual `Handle::register_video` with 1, 128, 589 and 1000 rows, distinct/repeated frame IDs, three independent repetitions. It checks moved bytes and every complete journal mapping against its input row, including source identity, times, repeated status and physical mapping; it rejects missing/extra rows. Marker files, unique link counts and internal generation increments are not performance-workload acceptance conditions. Input media is the existing released-file handoff fixture, not codec output: this measures durable ownership transfer and metadata, not media encoding or verifier correctness. Each frame has the same deterministic workload identity across repetitions. No random generator is used (seed field is 0).

`png_live_correction_stress_matrix` runs actual `Worker::run`, attaches the real live policy/history and preloads 1, 20 or 80 committed occurrences. Twenty queued jobs enter before initial correction. Initial occurrence states must become Allowed (the existing read-only test seam remains until P3/P4 replaces the private backend). At the existing AFTER-correction iteration seam, the fixture supplies either stable evidence or a genuinely invalidating late event (source 120 after last accepted read 100, image source 150). New jobs have source 420 and remain allowed after reads at 300/400. The next correction must remove old images/withdraw IDs in the late case while preserving them in the stable case, at every subsequent post-correction gate before permitting the next queued publication. The fixture checks all twenty saves, zero failures/drops/pending jobs, final complete provenance count, without requiring a particular internal phase decomposition or count. Seed inventory is loaded and must remain in the stable case and disappear in the late case.

Preloaded image bytes are released-image stand-ins: correction does not decode them. New jobs use the existing 8x6 CPU pixel fixture and actual PNG encode/sync/publication. This isolates ownership/history disk work; it is not a 4K PNG codec benchmark. Use the existing `large_frame_stress_matrix` alongside it when investigating pixel-size costs. The resume helper validates every committed provenance sequence and EOF offset and the complete inventory/file sizes before adopting the same journal for append; it cannot fabricate progress.

Three repetitions are separate fixtures with fresh directories. Each CSV row reports actual samples for one stage in one repetition. For a stage called once, n=1 and p50=p95=max legitimately identify that one sample; compare all three repeats. Quantiles use nearest rank. Do not interpret repeated fixture setup or deliberate synchronization as algorithm latency.

## Log schema and attribution

The existing bounded `owner_timing` line remains one aggregate per owner/window, plus the final flush. There are no per-frame/per-occurrence log lines. The feature-off path has no timing/sample/queue inspection work. New fields preserve the previous `n/total_us/max_us@id:outcomes` prefix and append `~begin_us,end_us` for the maximum sample. `origin_unix_us + begin_us/end_us` maps its interval to the log clock. Origin is wall-clock anchored once, then advanced monotonically; subsequent wall-clock jumps are not followed. An age sample may begin before this owner's origin (negative begin). Logging is still deferred to existing owner loop boundaries, so a long call is identified retrospectively, not by an extra synchronous start write.

Registration stages: `register_reserve`, `register_rows`, `register_rows_finish` (flush/sync), `register_media_move`, `register_current`, `register_dependencies`, `register_frame_link`, `register_ready`, `register_descriptor`, `register_commit`. ID is monitor/epoch/segment except legacy `video_register`'s epoch=0. `bundle_mark_create` counts attempts, `bundle_mark_sync` counts newly created durable markers, `bundle_mark_existing` counts AlreadyExists. These marker stages also cover dirty markers on the same thread, not solely unique frame links. AlreadyExists is an expected failed create attempt, not a recording failure. No preflight exists check or deduplication was added.

PNG stages: `correction_ingest`, `correction_dependency`, `correction_initial_state`, `correction_link`, `correction_mark_sync`, `correction_prepare`, `correction_pending`, `correction_dirty`, `correction_evaluate`, `correction_state`, `correction_digest`, `correction_cleanup`. The existing final `png_operations` counters report ingested/evaluated/pending rows/digest links. The main correction-stage ID is 0/0/committed-provenance-sequence; dependency/initial-state ID is 0/0/occurrence. Marker/link stages without an identity use 0/0/0. `history_lookup` and existing head/sync/query stages retain their deeper breakdown.

`png_correction_queue_age` records the oldest queued age immediately before and after each correction call when the queue is nonempty. Its ID is **depth/committed-provenance-sequence/edge**, edge 0 before, 1 after (not monitor/epoch/item). The maximum therefore carries its exact observed queue depth. Each sample is a queue age, not execution time; do not sum it as blocked CPU time. A correction error still leaves the pre-call sample and the error/unwind outcome, without a fictitious after-call sample.

Durations are inclusive and nested. Do not add `register_dependencies` to its children or `png_correction` to history/state/digest work. A long `bundle_mark_sync` localizes marker durability work; a long `correction_evaluate` with `history_lookup` localizes history proof, versus `correction_state`/`correction_digest` disk work. Correlate maximum-call intervals with `video_late`/pressure and oldest PNG age. Aggregates preserve count/total/max and max interval, not every individual interval or percentiles in production. Test-only sampling is thread-local, explicitly enabled, bounded to 262144 samples and fails rather than silently truncating.

## Before/after on Windows (manual; not executed here)

Use the same machine, volume, power mode, release profile, dev-log setting, workload source and runner timeout for both revisions. Keep the instrumented unchanged algorithm as the baseline; apply only the eventual algorithm fix to the second copy. Do not compare old logs without these stages against new stage totals. Keep the source fingerprint and native logs from both runs.

From the baseline project directory:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1 -Stress -StageTimeoutSeconds 1800
```

Run the identical command from the after-change project directory. Without `-Stress`, both new ignored tests are explicitly skipped. They require Windows and `dev-log` and are discovered under the runner's existing dev-log target. The runner also runs the existing regression matrix. To run only these measurements manually:

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log registration_dependency_stress_matrix -- --ignored --nocapture --test-threads=1 2>&1 | Tee-Object before-registration.log
cargo test -p screen-fix-core --release --lib --features dev-log png_live_correction_stress_matrix -- --ignored --nocapture --test-threads=1 2>&1 | Tee-Object before-png.log
```

In the after-change copy use the same commands with `after-registration.log` and `after-png.log`.

Save stdout/stderr separately for each revision. Extract stable records with `Select-String -Path <native-log> -Pattern '^PERF_'`. `PERF_CSV` columns are case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us. `PERF_COUNTS` distinguishes on-disk unique links from marker sync/create reuse counts. `PERF_LOOP` reports full worker wall time and maximum queue wait **including observer gates**, plus explicitly labelled observed gate time and queue peak. Observer gate time begins when the receiver observes the worker seam; channel scheduling overhead is not subtracted. Pure correction/history/register spans exclude the seam entirely. Do not subtract aggregate gate time from individual job waits or claim gate-adjusted latency from these records.

Jobs use the existing exempt priority path, so this workload measures correction without the six-images/second pacing confounder; the separate existing burst tests cover normal pacing. Readiness/control wakes can still add iterations; no iteration-count bound is imposed. The 120-second rendezvous and 300-second overall watchdogs diagnose a stuck fixture, not a performance regression (the runner also has its stage timeout). Acceptance of measured speed has no hard threshold. Compare phase distributions and operation counts at identical sizes, inspect normal scatter across repeats, and verify all assertions still pass. An optimization may reduce redundant per-row calls/syncs; tests retain outcome/link/row integrity checks rather than requiring the old redundant operation count. The fixture reproduces execution of the suspected work, not GPU loss itself. If these measured phases do not explain a target-machine stall, retain the logs and report that the remaining cause is not established.

## Follow-up measurement corrections after the 03:09 Windows run

The supplied `event-pipeline-20261206-030944.log` exercised the first measurement version. This follow-up keeps the production algorithm and the existing fixed registration/PNG workload. The new source has only been reviewed statically; no build, test, formatter, benchmark or application was run while preparing it.

The synthetic PNG fixture's source times 150/420 belong to its artificial evidence clock, while the worker's publication clock reads live QPC. Their subtraction was not a latency measurement. This fixture now explicitly emits `PERF_NA,...,png_source_age,synthetic_evidence_clock_not_live_qpc`, omits those timing samples, and leaves publication-age counters at their unmeasured zero defaults. Do not interpret those zeros as measured zero latency. Instant-based queue/processing times remain measured. The new joint fixture below has a real shared ClockOrigin and does not suppress source age.

`PERF_CSV` retains its original total columns. `PERF_PHASE_CSV` additionally reports case,size,repeat,work_phase,stage,n,total_us,p50_us,p95_us,max_us. Phases partition the same samples:

- `initial`: initial real correction, with all twenty requests already queued, ending at the first existing after-correction seam.
- `update`: after the first seam releases, the first queued PNG publication and the subsequent stable/late correction; it ends at the second seam.
- `steady`: remaining publications/corrections and drain.

These are worker lifecycle phases, not three independent latency experiments. The update phase deliberately includes the first publication because the existing seam is after correction and before queue processing. Gate waits remain outside correction timers. Assertions require one `png_correction` in each initial/update phase and verify that phase counts/totals exactly partition total counts/times. No time samples are double-counted or discarded to produce this partition.

`state_json_*`, `dependency_json_*` and `repair_json_*` now split the existing JSON helpers into create, write, sync and replace. `write` measures **serialization plus write plus newline**, since `serde_json::to_writer` streams directly to the file; it is not pure serialization CPU time. `sync` measures the existing `sync_all`. `replace` measures the existing atomic replacement helper including its checks/retry behavior, not an invented rename. STATE.pending and DEPENDENCY.pending retain their descriptor category. Other JSON descriptors use repair_json. No IO call, check or publication step was added, removed or reordered. Parents and children remain inclusive. The timers preserve Result error outcomes and unwind accounting. Paths and contents are not logged.

`png_correction_active` wraps only actual `live.correct_images` invocations. It excludes the unchanged-history fast return from `correct_live_images`; the legacy `png_correction` still measures the entire polling call.

### Joint capture-side workload

`joint_capture_registration_stress` extends the existing monitor integration fixture. Its old wrapper retains the old clock, queue and behavior. Joint mode uses the real shared clock, evidence journal, live handle, observed policy reads, healthy disk fixture, D3D conversion, production `VideoFeed` send path, production queue capacity `video::OBSERVATION_QUEUE`, native still retention/readback and actual PNG `Worker::run` with live correction. It feeds 600 scheduled source slots at 60 FPS over ten seconds and requests a still every ten source slots throughout the feed. Image bytes use the existing deterministic `sequence mod 256` pattern; actual new/reused/drop/rejection outcomes are reported instead of assuming every image is new.

A separate handoff consumer receives real Observations, releases each native input immediately, and retains only immutable frame metadata. Every 128 consumed observations it creates a uniquely named released-file stand-in and calls real `register_video`; a final partial fragment is also registered. IDs and capture times remain those of the real producer. These fragment rows model the released handoff boundary, **not** final Video::run slot choices. WGC acquisition, Video::run, MFT encoding, verifier validation and final video-slot verdicts remain excluded. This is a joint ownership/IO and capture-side pressure experiment, not full end-to-end video recording.

The feed never blocks waiting for every GPU operation. It services ready work and records missed source schedule slots separately; generated+missed must equal scheduled. Observed policy reads occur only on scheduled source attempts (during drain, at most once per 100 ms). Wake notifications do not generate additional policy reads. Calls are labelled observed_read_attempts (not accepted reads). A shared test-only gate serializes these reads with the existing healthy-disk sampler. After sealing the raw journal, PERF_EVIDENCE separately reports actual Snapshot rows and the two setup read attempts; a stable publication returning no Transition is not classified as rejection. Production `try_send` success/full/disconnection outcomes are observed by a test-only hook; no queue is substituted and no delay is injected to force pressure. The consumer must account for every successful send. Generated frames reconcile with consumed frames and existing pressure/discard/pace/approval counters. PNG jobs reconcile with accepted/rejected/evicted/new/reused/dropped/failed/pending counters.

Assertions require registration during the active feed, PNG selection in every feed quarter, real correction evaluation, and complete owner drain. Pressure is permitted to become zero after optimization. The observed register/active-correction interval overlap is reported but may also become zero; merely running two threads is not reported as measured overlap. The pressure-slot figures are explicitly the **current evidence-ring window**, with its first/last slot printed, not a reconstruction of overwritten whole-run evidence. Actual send/capture counters cover the whole run.

`PERF_JOINT` and `PERF_JOINT_RESULT` are JSON records with case/repeat IDs, schedule accounting, source/readback/queue outcomes, complete PNG counters, and observed overlap. `PERF_CSV,joint_register` and `PERF_CSV,joint_png` retain the same stage distribution format. This manual case has one repeat (reported as 0); rerun the identical command for independent trials. All watchdogs are hang protection, not accepted performance limits.

### Choose and record the measurement volume

The earlier fixtures defaulted to the Windows temporary directory, which can be on a different volume from the supplied recording (`S:\...`). Those IO timings cannot be compared as if storage were identical. The manual registration/PNG/joint fixtures accept optional `SCREEN_FIX_PERF_ROOT`; ordinary tests retain their existing temporary-directory behavior. The fixtures emit the workload identity in `PERF_ENV` and redact `fixture_root`. Record the selected volume separately when comparing runs.

For both baseline and after-change measurements, select the same volume and folder policy. To investigate the supplied S: recording use an appropriate S: scratch directory:

```powershell
$env:SCREEN_FIX_PERF_ROOT = 'S:\screen-fix-perf'
cargo test -p screen-fix-core --release --lib --features dev-log joint_capture_registration_stress -- --ignored --nocapture --test-threads=1 2>&1 | Tee-Object before-joint.log
```

Run the identical command on the after-change copy with `after-joint.log`, retaining the same environment variable for the existing two commands above. Without the variable, the actual default temporary path is still printed. The full runner discovers the joint case and skips it unless `-Stress` is supplied. These commands are instructions for a later Windows run, not commands executed during this change.

## R3 joint workload and failure diagnostics — 2026-12-06

The supplied 12:51 run identifies 255 inputs with fingerprint
`a5db61a7bf3e6d22e169dc406347bfe9ea85bc6e96c612b8ed9943a4b40a55df`.
It completed 35 of 36 runner stages successfully; joint failed its PNG-quarter
coverage assertion before its summaries. Its native abort follows ProbeGuard
handling the assertion and is not independent evidence of GPU/memory corruption.
The exact empty quarter and reason are unavailable in that log.

R3 changes test workload generation and diagnostics only. Fixed workload: 600
source slots at 60 Hz, 60 ten-slot PNG offer windows, four equal observation
quarters. Offer at the first available frame in the current window, with wall time
sampled after image publication. Never replay expired windows or extend the feed
to obtain a pass. Unoffered windows remain counted. No frame means no fabricated
PNG request; insufficient offered/retained coverage reports a workload failure.
Retained means native selection succeeded, not PNG queue acceptance or publication.
PNG worker admission and terminal outcomes are reported separately.

Required observable contracts: every scheduled source slot accounted; every generated
video observation accounted; successful sends match consumed observations; queue
pressure accounted; consumer remains connected through drain; nonempty offered and
retained coverage in each quarter; registration occurs during feed; PNG admission and
terminal balances close; zero failed/pending jobs after normal drain; at least one
published or deduplicated image. Workload coverage failures use `workload_*` labels,
separate from data-accounting failures. No minimum correction calls, exact internal
phase names, minimum delay, positive overlap or mandatory overflow is required.

`PERF_JOINT` reports feed/queue evidence and contract labels before normal owner closure; its capture-counter field directs the reader to the final result.
`PERF_JOINT_FEED` is one bounded scope-exit record with the last work phase, panic flag,
source losses, offered/retained quarter counts, missed PNG windows and count/total/max
microseconds for feed service, feed policy refresh, image creation, publication and
separately drain policy refresh.
`PERF_JOINT_PNG_EXIT` reports worker counters and its error before propagating it.
`PERF_JOINT_RESULT` reports final capture counters, PNG outcomes/overlap and all collected contract failures
before the final assertion, after ordinary closure. Early operational failures retain
scope diagnostics where Rust unwinding occurs; process termination, hung OS calls or
failed output are not claimed to deliver a final record. The native-resource abort
policy remains unchanged, with wording distinguishing guard abort from a GPU diagnosis.

Three deterministic scheduler tests cover skipped exact slots without catch-up,
rejected offers not certifying retained coverage, and the fixed horizon/offer bound.
They do not require a particular performance result. Existing functional media,
privacy, lifecycle and repair tests remain unchanged. The joint fixture still excludes
WGC acquisition, Video::run/MFT, verifier, live-video correction worker and final slot
verdicts. It cannot certify full recording behavior or privacy on its own.

No build, check, formatter, test, application or benchmark was run for R3. Authoring
these assertions and statically reviewing them is not execution evidence.

## R4 compilation correction and runner coverage — 2026-12-06

The supplied 13:19 R3 run matches source fingerprint
`a0cdd0a1eaa623550e0b836ffc489fe85bc2da8c931b7e2c68c82a31341b07c4`
(255 inputs). Core without dev-log passed 307 tests with 24 ignored; recorder build
passed. Test compilation with dev-log failed E0509 at FeedDiagnostic initialization.
The same failure blocked ignored-core discovery; no R3 joint/performance execution
can be inferred. The earlier static review missed this compile defect.

R4 initializes the entire Drop-bearing FeedDiagnostic through Default and then sets
its phase. It does not move PngSchedule out of a Drop-bearing temporary. No Clone/Copy
workaround, change to native-resource cleanup or production algorithm is introduced.

Runner summaries now emit one STAGE_RESULT with PASS/FAIL and a cause category.
Compiling failures, timeouts, other native exits, invalid exit footers and missing
single-test results are distinguished. A panic line alone does not determine failure;
expected-panic fixtures retain their actual process/test verdict.
Failed ignored-test discovery emits BLOCKED with group, cause and unknown test count.
Successful discovery reports its count. No fabricated zero blocked-test count is used.
COVERAGE separates launched stages, passed/failed stages, failure records, blocked
groups and intentionally skipped tests. coverage_complete means the full matrix passed
without missing/blocked/skipped coverage or integrity failures. It does not certify
untested product behavior. A selected successful matrix may PASS with incomplete full
coverage. Unexpected runner exceptions report interrupted/incomplete coverage without
claiming the unvisited test count is known. Native output and source fingerprints remain.

R4 has not been built or executed. No new performance or correctness results are claimed.


## Migration P1 baseline correction — 2026-12-06

The supplied R4 Windows run reached 35/36 stages; the joint failure is not proof of
production frame loss. Its fixture omitted `Stills::prepare_capture`, which the real
capture loop calls before native copy. Without this handoff, old native history could
occupy the pool even though the consumer dropped each received input. P1 uses that
same existing call before each fixed offer, allowing its existing readback/release
path to progress. A busy pool does not wait or replay a missed source slot.

The 600 slots at 60 fps, 60 ten-slot PNG windows, 128-observation handoff batches,
registration sizes/repeats and PNG sizes/20-job schedule are unchanged. `prepare_blocked`
counts offers denied before copy; `native_missed` now counts only copy attempts that
returned no destination. Both are included in `missed_source_slots`, together with
scheduler misses. These are fixture-source omissions, separate from actual generated
video observations lost by queue/conversion/approval. Use the corrected P1 run as the
before/after baseline; R4's fixture-starved throughput is not directly comparable.

The native consumer still drops each input before metadata IO. No forced native release,
GPU wait or extra pool was added. Existing completion/readback service and owner finish
remain responsible for release. Capture counters are returned after owner finish;
allocation peaks are sampled through the same existing methods as production startup.
The final result therefore includes actual still-buffer/readback counters, not a
pre-finish default snapshot. PNG counters remain collected after PNG owner exit.

The registration/joint workload reads transferred bytes and complete rows at the current
backend location. Those access paths must move with the backend in P3/P4; no future API
or new recorder is introduced in P1. Joint validation now reads transferred bytes and
rows on the consumer between registrations, outside the timed register call; this added
validation IO is another reason to establish a fresh P1 baseline rather than compare
R4 joint totals as identical implementations. Initial PNG Allowed STATE remains a
read-only observation of the worker result: the existing permission API can itself build
proof and would mask a skipped correction pass. Replace this seam with the backend in
P3/P4; do not delete the initial-work oracle in advance. Timing phase
samples are retained as observations, without requiring redundant scans, marker writes,
sync counts or a specific loop count. Only the synthetic-clock PNG correction fixture omits source age. Both joint workloads use live QPC and report source age. Late correction remains checked at every existing
post-correction gate before allowing further queued publication, plus final inventory,
withdrawal, job balances and provenance completeness.

Existing low-level registration race/corruption tests in `live_repair/tests.rs` still
exercise the current private protocol (READY/commit generation, dirty claims, invalid
catalogs); simply deleting those assertions would remove their fault-injection oracle.
They remain until the corresponding P3/P4 implementation replaces that protocol and
its tests together. `repair_groups_tests.rs`, journal/revocation and still tests retain
their current algorithm/outcome coverage. P1 does not claim that every existing unit
test is already backend-independent. Plan section 4 assigns new FIFO/eviction,
flushed-prefix, concurrent-tail rewrite and cross-stage loss contracts to the stages
that implement them; they cannot be executed against nonexistent APIs now.

No build, check, formatter, test, application or benchmark was run for P1. These are
static fixture/contract corrections only; no runtime success or speedup is claimed.
