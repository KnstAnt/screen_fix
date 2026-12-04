# Test-suite audit — 2026-12-03

## Evidence and limits

The complete user-supplied `event-pipeline-20261203-141000.log` records:
186 passing core tests without dev-log (23 ignored), 193 passing core tests with
dev-log (25 ignored), and a successful release recorder build. E4 then records
successful callback checks and the RegisteredBeforeFlush pixel check. It contains
no test outcome or outer END/RESULT/FINISH after that line. The user confirms that
the process exited. The cause of that exit is not established by this log.
The preceding 140453 log completed E4 and failed the now-corrected provisional
ordinary-video assertion in E5. It does not validate the subsequent E5 correction.

This review is static. No new build, formatter, test or application was run here.
The project requires separate authorization for execution. Existing user results
are not results for this revision. In particular, native driver/MF behavior and
the revised PowerShell runner remain to be executed on Windows.

## Findings and changes

1. E1 raw copy and E4 callback probes incorrectly required the first nonblocking
   Map after completion to succeed. They now reuse the existing production
   one-shot completion owner to retry WAS_STILL_DRAWING, within one original
   five-second readback deadline. Exact byte equality and fence/query assertions
   remain. No production wait or deadline changed.
2. The E4 mode loop lacked entry/teardown/exit markers. New markers distinguish
   callback destruction, D3D resource destruction and entry into the next mode.
   No demonstrated callback use-after-free was found: drain precedes destruction.
3. The repair codec test used adjacent luminances five units apart with a tolerance
   of fifteen. It could accept a neighboring frame. Three wide binary luma bands
   now uniquely identify every retained picture. The decoded original is checked
   first, including the forbidden bright marker. Non-IDR pictures are required at
   the split, removed picture and retained successor, not merely somewhere in the
   source. This checks encode_run with controlled pieces; it is not an end-to-end
   test of live observation, interval reduction and final package publication.
4. The runner omitted workspace crates and ignored tests outside e4_/e5_. It now
   runs the workspace suites in both feature configurations, discovers ignored
   core/native-observation library tests and runs each exact test separately.
   A crash cannot skip all later hardware tests. Zero-test matches, missing exit
   footer, timeout and nonzero exit all fail the aggregate. Native output is
   written directly to individual files before PowerShell reads it, retaining
   evidence if the outer host exits. This does not claim to prevent host termination.

Production capture, admission, revocation, repair and publication code is unchanged.
The three Rust edits are test-only, including the cfg(test) part of repair_video.rs.
C6.1/C6.2 and the original PDF are unchanged.

## Audit scope

Reviewed fixture expectations, boundary cases, ownership/teardown, deterministic
versus wall-clock conditions, serialization provenance, ordinary/elevated identity,
error propagation and run selection. The author reviewed the Windows capture,
GPU/WGC, pipeline, scheduling, context and still-work fixtures; the independent
critic reviewed revocation, repair, controller, input, package, native observation
and protocol fixtures and the final changes. A static review cannot prove that
all races or all supported GPU/codec combinations will pass.

Unchanged performance fixtures intentionally enforce their burst/drain budgets;
a slow or unsuitable machine may fail qualification. Their limits were not relaxed
to obtain green tests. Fake input/foreground fixtures do not establish OS event
delivery guarantees beyond C6.2. The current inventory has no UI test declarations;
workspace testing cannot substitute for interactive UI acceptance.

## Running the complete current matrix

From the project directory, on an interactive Windows desktop:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1 -Stress
```

Without `-Stress`, only `large_frame_stress_matrix` is explicitly skipped and the
result is labeled selected-matrix PASS, not full-matrix PASS. Other hardware tests
include full-resolution PNG bursts, WGC windows, native subscriptions and MF codecs.
The default outer timeout is 900 seconds per stage; `-StageTimeoutSeconds` can raise
it for long stress configurations. A timeout terminates only that stage's process
tree. The inner production/test deadlines are not extended. Test processes run
sequentially. The runner never retries a failed test to hide its first result.

Send the main `event-pipeline-*.log` and, if its end is absent, its same-named folder
containing numbered native logs. The folder also retains the exact stage commands.
The script's ignored discovery targets match all currently ignored declarations;
new ignored targets in other crates must be added to that explicit target list.

## Source inventory

Counts below are declarations, not executed tests: cfg(test), Windows and feature
conditions alter runtime totals. Ordinary workspace suites include unit, binary
and documentation tests; ignored hardware fixtures run with dev-log where defined.

248 declarations in 78 files; 26 ignored declarations.

| File | Tests | Ignored |
| --- | ---: | ---: |
| `core/capture/elevated/src/wire.rs` | 1 | 0 |
| `core/capture/native-observation/src/events.rs` | 5 | 1 |
| `core/capture/native-observation/src/identity.rs` | 1 | 0 |
| `core/capture/native-observation/src/input/hid.rs` | 2 | 0 |
| `core/capture/native-observation/src/input/hooks.rs` | 1 | 0 |
| `core/capture/native-observation/src/input/loss.rs` | 3 | 0 |
| `core/capture/native-observation/src/lib.rs` | 2 | 0 |
| `core/src/capture/input/blind.rs` | 1 | 0 |
| `core/src/capture/input/control.rs` | 1 | 0 |
| `core/src/capture/input/held.rs` | 1 | 0 |
| `core/src/capture/input/hid.rs` | 2 | 0 |
| `core/src/capture/input/loss.rs` | 1 | 0 |
| `core/src/capture/input/matching.rs` | 1 | 0 |
| `core/src/capture/input/normalize.rs` | 2 | 0 |
| `core/src/capture/input/publication.rs` | 1 | 0 |
| `core/src/capture/input/sampling.rs` | 1 | 0 |
| `core/src/package/frozen.rs` | 2 | 0 |
| `core/src/package/journal.rs` | 1 | 0 |
| `core/src/package/outcome.rs` | 2 | 0 |
| `core/src/package/reader.rs` | 1 | 0 |
| `core/src/package/revocation/journal_tests.rs` | 13 | 0 |
| `core/src/package/revocation/reconcile.rs` | 10 | 0 |
| `core/src/package/revocation/repair_tests.rs` | 2 | 0 |
| `core/src/package/revocation/timeline.rs` | 8 | 0 |
| `core/src/package/row.rs` | 6 | 0 |
| `core/src/package/tests.rs` | 11 | 0 |
| `core/src/platform/windows/clock.rs` | 1 | 0 |
| `core/src/platform/windows/context/elevated.rs` | 1 | 0 |
| `core/src/platform/windows/context/frame_policy.rs` | 20 | 0 |
| `core/src/platform/windows/context/refresh_diagnostics.rs` | 2 | 0 |
| `core/src/platform/windows/context/routes.rs` | 1 | 0 |
| `core/src/platform/windows/context/timeline.rs` | 3 | 0 |
| `core/src/platform/windows/context.rs` | 1 | 0 |
| `core/src/platform/windows/controller/facts.rs` | 2 | 0 |
| `core/src/platform/windows/controller/source.rs` | 1 | 0 |
| `core/src/platform/windows/controller/worker.rs` | 3 | 0 |
| `core/src/platform/windows/encoder.rs` | 2 | 1 |
| `core/src/platform/windows/event_api_tests/e4.rs` | 1 | 1 |
| `core/src/platform/windows/event_api_tests.rs` | 2 | 1 |
| `core/src/platform/windows/gpu_completion.rs` | 2 | 2 |
| `core/src/platform/windows/gpu_diagnostics.rs` | 3 | 1 |
| `core/src/platform/windows/h264.rs` | 2 | 0 |
| `core/src/platform/windows/input/gate.rs` | 1 | 0 |
| `core/src/platform/windows/input/rows.rs` | 3 | 0 |
| `core/src/platform/windows/input/saves.rs` | 1 | 0 |
| `core/src/platform/windows/input/text.rs` | 7 | 0 |
| `core/src/platform/windows/input/writer.rs` | 1 | 0 |
| `core/src/platform/windows/monitor/integration_tests.rs` | 7 | 7 |
| `core/src/platform/windows/monitor/scheduling_tests.rs` | 4 | 0 |
| `core/src/platform/windows/pipeline.rs` | 14 | 0 |
| `core/src/platform/windows/preflight.rs` | 3 | 0 |
| `core/src/platform/windows/readback.rs` | 5 | 0 |
| `core/src/platform/windows/repair.rs` | 2 | 0 |
| `core/src/platform/windows/repair_video.rs` | 1 | 1 |
| `core/src/platform/windows/slots.rs` | 3 | 0 |
| `core/src/platform/windows/still_png.rs` | 5 | 0 |
| `core/src/platform/windows/still_rows.rs` | 5 | 0 |
| `core/src/platform/windows/still_time.rs` | 1 | 0 |
| `core/src/platform/windows/stills/burst_acceptance.rs` | 2 | 2 |
| `core/src/platform/windows/stills/deadlines.rs` | 2 | 0 |
| `core/src/platform/windows/stills/diagnostics.rs` | 3 | 0 |
| `core/src/platform/windows/stills/event_acceptance.rs` | 1 | 1 |
| `core/src/platform/windows/stills/mod.rs` | 1 | 0 |
| `core/src/platform/windows/stills/slot.rs` | 6 | 0 |
| `core/src/platform/windows/stills/stress.rs` | 1 | 1 |
| `core/src/platform/windows/stills/work.rs` | 6 | 1 |
| `core/src/platform/windows/video.rs` | 1 | 0 |
| `core/src/platform/windows/video_diagnostics.rs` | 2 | 0 |
| `core/src/platform/windows/wgc/e1_tests.rs` | 5 | 5 |
| `core/src/platform/windows/wgc/intake.rs` | 2 | 0 |
| `core/src/platform/windows/wgc/returns.rs` | 6 | 1 |
| `core/src/session/fault.rs` | 2 | 0 |
| `core/src/session/labels.rs` | 2 | 0 |
| `protocol/src/exit.rs` | 1 | 0 |
| `protocol/src/ipc/elevated/attachment.rs` | 2 | 0 |
| `protocol/src/ipc/elevated/runtime.rs` | 3 | 0 |
| `protocol/src/ipc.rs` | 3 | 0 |
| `protocol/src/time.rs` | 5 | 0 |

Independent critic accepted the combined test-only changes statically on 2026-12-03. No mandatory findings remain from this review; revised execution is still pending.

## Full user matrix 14:29–14:35 and WGC fixture correction

`event-pipeline-20261203-142956.log` completes 31 stages, no skips/timeouts:
workspace suites passed (214 tests without dev-log, 221 with it), recorder build
passed, and 23/26 ignored tests passed, including native codec repair and stress.
Three WGC probes failed the same strict raw-timestamp assertion (E1/E3/E5).
E1's 0xC0000409 follows its explicit ProbeGuard abort after the assertion; this
is not independent evidence of a buffer overflow. The log lacks the rejected
values and cannot distinguish equal from decreasing source time.

The probes bypass the existing CaptureOwner admission filter, which rejects
source <= previous and resets the boundary on capture geometry replacement.
All three fixtures now follow that policy with Close/return_ready, an unchanged
per-frame deadline, and rejection diagnostics retaining both original values.
The sixteen-frame, exact pixel, source/receipt preservation and resize checks
remain. Production is unchanged. The prior static audit missed this unsupported
raw-order expectation. This correction has not been built or executed here.
Microsoft documents SystemRelativeTime as compositor QPC time, not a unique frame
sequence number: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime

The independent critic accepted the combined WGC test/documentation correction statically. Execution of these three corrected fixtures remains pending.
