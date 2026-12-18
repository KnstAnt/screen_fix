# Windows acceptance for the event pipeline

From the project directory, on an interactive Windows desktop:

```powershell
.\tools\test-event-pipeline.ps1
```

The runner discovers and runs the release workspace with dev-log disabled and
enabled, builds the recorder with dev-log and runs ignored core and native
observation cases individually. FIFO measurements run in both modes. Use
`-Stress` to include large frames, GPU staging and NV12 comparisons, MF input and recording cases, history, registration dependencies, PNG correction and both joint capture runs. History then runs in both modes as well. The normal runner tests the configured BLAKE3 build. Use [the dedicated comparison](SCREEN_FIX_PERFORMANCE_TESTS_20261205.md#r17-png-hash-comparison) to check it against the pure build.

## Joint workload boundaries

The 600-slot control uses a released-file stand-in. The 150-slot [4K test](SCREEN_FIX_M1_VIDEO_TIMING.md#joint-4k-software-recording-stress) runs the software H.264 encoder at 15 fps with synthetic input and real MP4 registration. Require the number of input rows to match offered selections with no input drops. Check for PNG publication during the feed and at least two registered parts. Each non-final part has 30 pictures and the final part has 1–30. Their sum must equal consumed, submitted, native, output and registered picture counts. A run without source losses has five parts of 30. Report source misses separately. Zero observed registration/correction overlap is allowed.

## Reading the runner result

Independent stages continue after a failure. The project root contains the
`event-pipeline-*.log` summary and a matching directory of filtered stage logs.
Check FAILED, BLOCKED, SKIP and telemetry gaps separately. A blocked group is
missing coverage. A successful process exit alone does not establish that the
expected test ran or that its measurements were complete.

The notification tests exercise the capture, buffer, video, PNG and repair
wake endpoints. The test-only dispatcher assists native probes. Its mailbox
bits and dispatch order are not recorder acceptance criteria. Stop and clock
failure are observable independently of the Input completion message.
No test is run by creating or unpacking this archive.

## Evidence produced

| Check | Evidence | Limit |
| --- | --- | --- |
| Ordinary tests | Queue/latch/row/deadline regressions and retained project tests | No claim about real driver latency |
| e4_gpu_notification_lifetime | Native wait/callback API cases and actual pixels | Entry probe, not the capture loop |
| e4_production_completion_slots_and_pixels | Production 1/3/1 owner, cancellation, real GPU wake and pixels | No physical driver hang injected |
| e5_wgc_gpu_events_pixels_and_resize | Real WGC intake/return, destination event, 16 controlled images, two real sizes | Small window; no OS privacy input classification |
| e5_event_burst_twenty_real_png_worker_and_journal | Three full resolutions, 20 images in 1 s, up to 5 s for drain, PNG and journal threads, timestamps and decoded pixels | Frames admitted synthetically; does not instantiate the entire CaptureOwner |

## Complete recorder lifecycle gate

Use the built dev-log recorder with its normal approved application. Retain the
recording log/package. Exercise ordinary activity, a short rapid activity burst,
Pause/Resume while work is pending, Stop while work is pending, and a real
resolution/monitor change. Also switch away from the approved application and
back; automatic Observe/settled stills and video must retain their normal behavior.
A separate sleep/resume case verifies deadline adjustment. These are existing
contract behaviors, not permission to change privacy, frame counts or source time.

Check that capture/PNG waits wake from their recorded reasons, old-generation
completions never authorize publication, pause/stop finish or report their existing
failure result, and there is no busy readiness loop. A held allocation from the old size may outlive replacement. Verify that idle old storage is released, capture continues before the last PNG completes, and every old allocation is released when its user finishes. Observe WGC Close and GPU service on the shared capture owner. Synthetic failure probes do not demonstrate recovery from an actual driver hang.

E4/E5 runtime closure requires these Windows results. A green synthetic burst or
successful compilation alone does not close the complete lifecycle gate.

## Additional checks

The lifecycle
checks use the production capture service, video submission/delivery, completion
owner, source return and lifecycle drain methods. A controlled PNG gate prevents
early pause acknowledgement; suspend/resume is injected while the drain remains
pending. Real WGC leases exercise admission cancellation. Automatic encoder
selection and forced software reuse the existing 30-picture H.264 self-check.

Check the current run log for RESULT PASS and every stage END exit=0. Prior stress runs do not establish lifecycle acceptance.

## Large-frame PNG measurements

The stress run with dev-log emits a second PERF_CSV group per case named
`stress_png_<mode>_<width>x<height>,<base_fps>,<repeat>`. Match it to the existing
`stress_<mode>_...` group and summary. Peak always supplies 20 pictures in one
second. Sustained uses the specified input rate. Use total_us / n for the
mean and read p50, p95 and max in microseconds. These are elapsed times on the
PNG worker, including preemption. They do not measure CPU cycles or device time.

| Metric | Measurement |
|---|---|
| png_hash | BLAKE3 over the input and its metadata. A deferred job retains the digest. |
| png_convert | Sum of timed BGRA to RGBA row conversions per image. Row timing adds overhead. |
| png_codec | Encoder setup, stream, finish and loop overhead after subtracting conversion and file calls. |
| png_encode | Inclusive sum of png_convert and png_codec before rounding. |
| png_file_io | Time inside File write and flush calls below the 256 KiB buffer. Excludes sync_all. |
| png_sync | File sync_all after encoder completion. |
| png_write | Inclusive write_png call including png_encode, png_file_io, png_sync and metadata. |
| png_publish | Final file publication after sync. |
| png_after_admit | Successful admission through publication and rate accounting, including file creation and png_write. Excludes hash and limiter wait. |
| png_attempt | Processing of each attempt, including deferred attempts and other bookkeeping. |
| png_pending_rate | Processing time of the attempt that deferred. Its count gives the number of deferrals. |
| png_rate_wait | Time from returning a deferred job to the queue until eligibility, capped at its actual retry. |
| png_rate_late | Time from eligibility until retry, including fixture polling and scheduling delay. |

Each dev-log stress case emits one PERF_COUNTS row keyed by the original
stress case, base FPS and repeat. Check buffer_bytes (262144), files, file_bytes
and positive_writes. The fixture uses the recorder's one-slot progress channel
without consuming intermediate timestamps. Its submitted count measures successful
nonempty File writes, including the final partial buffer. It does not count
physical disk operations. Divide file_bytes by positive_writes for the mean
write size. Compare calls per file at the same resolution and workload.
A full progress slot can replace an old timestamp. This is separate from loss
of a still image. The fixture does not model wake handling by the live receiver.

Add only disjoint components. Retain the original worker_step series for the cost of
all steps including idle polls. A job may spend time behind another job, so queue
age is not limiter wait. Each deferral contributes one wait and one late sample.
If there are no deferrals all three rate series are absent. The stress harness
polls at 1 ms intervals. It does not measure production wake latency. File creation
and other unclassified work remain in the attempt total. Measurements are printed
after drain. The synthetic source has no session clock.

The per-monitor window counts successful new non-exempt images by admission
time after deduplication. Check that the seventh admission waits until the
oldest of six admissions is one second old. Failure does not consume a slot.
Actual publication times may cluster if encoding durations differ. A six-per-second
limit alone does not establish a sustained throughput of six.
Do not extrapolate solid-color correction fixtures to unique noisy input.

## Native MP4 ownership qualification

Use Windows release builds with and without dev-log. Run the exact ignored test `consecutive_finish_jobs_on_one_monitor` first on the affected machine. Require two ordered results, eight independently decoded pictures per file, matching PTS, durations, byte counts and EOF. Any proxy registration error is a failure. Include both additional native tests in the full stress inventory.

- `finish_release_on_both_mta_owners` holds PNG until the FIFO overflows, then exercises deadline failure, close, late send and unwind. Require the exact sequence of owner IDs and MTA observations. The witness records Rust ownership teardown and does not measure internal COM reference counts.
- `same_segment_numbers_on_two_monitors` queues both segments from each producer before PNG service. Check monitor-specific decoded patterns and per-route order. Cross-monitor ordering is unspecified.
- Check controller delivery of system events during delayed PNG startup, thread creation failure, retry after owner exit, Stop between Video launches and no false recording admission. Check failure of Frames submission, Finalize, flush and rename separately. Verify no false publication or damage to adjacent files.
- On actual capture verify Frames rows, rotation beyond 60 seconds, Pause before Resume, suspend, delayed PNG, final partial Stop, and late withdrawal. Check IDR and headers on new parts, bounded shutdown, and disposal of temporary files under existing rules. Run the complete stress matrix with no blocked groups, skipped cases or incomplete telemetry.

## GPU copy submission

For thumbnail and full-size staging copies, verify one completion Flush after Signal and event registration, including registration failure. Without a prepared registration expect the standalone thumbnail_flush or still_raw_flush instead. Preserve native_flush before WGC return. Exercise Signal failure with a live neighbour, last frame before idle, Pause and Stop. Verify exact pixels, nonblocking Map retries and retirement. Compare CPU call time separately from elapsed time to readiness.

## WGC rejection before copy

Compare SDR and HDR with identical input. For matching sizes skip native copy and tone mapping on an invalid fixed boundary, an already closed foreground or admission prohibition covering the source, or Stop. Preserve cadence, last source and sequence as for a copied rejection. Test both endpoints of [start, end), an open ban later shortened, a change during copy, late revocation and elevated expiry. Check size mismatch and the next accepted frame. Count early rejection log entries separately from publication failures and compare native copies. The 255 historical rejections alone do not identify their state at dequeue.

## Two hardware outputs per monitor

Delay the first completion beyond one capture period. Admit the second and reject the third as pressure without replacing either. Observe both simultaneous readiness and reversed notifications. Verify submission order, distinct NV12 surfaces, thumbnail association, source timestamps, PTS and reuse after the last lease. Repeat with sleep, a ban affecting one source, geometry and device replacement, Pause, Stop, receiver closure and device failure. Verify retirement of both tickets and no output in the next epoch. Exercise one software conversion and one probe separately. Compare the same 4K workload using VIDEO_TIMING.

## Recording follow-up, 15 December 2026

- `suppressed_hook_resets_idle_without_publishing_a_still` exercises provisional retirement, 299,999 and 300,000 µs, a selected display and an admitted hook without a packet stamp. In a real recording keep the approved application in focus and wait at least one second before each movement. Check the pair and its Input reference after the first image is available.
- `open_ban_can_end_before_a_queued_wgc_source` checks a closed interval followed by an open one, the exclusive end and a new epoch-specific restriction. Compare the WGC summary against actual copies and refusals on a run with foreground changes.
- `e5_capture_three_video_routes` also exercises two completed hardware outputs with a late prohibition covering only the first. The same delivery pass must release both slots and send only the second source.
