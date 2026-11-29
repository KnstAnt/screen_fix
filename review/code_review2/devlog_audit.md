# dev.log completeness audit (2026-11-27, read-only)

## Inventory
The log has about 40 call sites, plus the open and close lines. The line format is `secs.micros [thread] tag: msg`, with Unix time only.

| Tag | Where | What is logged |
|---|---|---|
| session | 9 lines | Phases; `stop requested` (latched); `stopping`; controller failed (operation, message); source failure (+ guidance) |
| fault | `FaultLog::record` | class, component, operation, message, native_code, monitor, detected_us |
| approval | 8 lines | continued/replaced foreground with refusal, same_process and class; new or cleared approval; 4 "receipt approval none" variants |
| gate | `SuppressionLog` | suppressed interval start and end, approval-unknown causes (at most once per second) |
| monitor | | the first 20 rejected frames; approval rejection runs and per-second counts; per-second reject counters; first accepted frame; 3 pressure lines |
| video | | lost, opened, IDR rotation interrupted, close failed, closed (reason), published, revoked, verify failed |
| stills | | slot outcome |
| package | | manifest published |

## Gaps
Each gap lists the event, the place in the code and what to log.

### High
1. **Pause reasons are not logged when they change.** Add to `controller/transitions.rs:set_pause`, after `changed`: `pause reason=.. active=.. phase=.. reasons=..`.
2. **No health row reaches dev.log.**
   - Add to `package/journal.rs:submit_health`, before the paused branch: kind, component, operation, native_code, monitor, detected_us, ongoing, count.
   - Also add to `controller/facts.rs:push_health` (the path before the clock exists).
3. **The final error message is missing.**
   - `controller.rs` (~114) logs only `error_operation`. Add the message and the further failures. Do not log the completion text, because it contains the attempt path.
   - `finish_controller`'s error "The recording worker did not finish the admitted producer prefixes" (~205) is never passed to `record_fault`.
4. **Input helper failure detail is lost.** Add to `input.rs:note_helper_failure`: the HelperError variant, producer, exit code, HelperFailure.stage, InputBlindReason, first_missing_us, and whether this failure is the first.

### Medium
5. **Encoder and format.**
   - Add to `monitor.rs:report_video_ready`: monitor, source size, encoded size, fps, software flag, and the number of rejected candidates.
   - Add to `video.rs:Video::decide`: FormatReply Missing / ChangedAgain.
6. **Elevated lifecycle.**
   - Add to `elevated/selector.rs:apply_change`: Registered / InputOpened / InputClosed(cause) / Invalidated(Revocation), with the visit id, epoch and at_us.
   - Add to `poll_launch`: the consent and readiness result.
7. **Standard helper.**
   - Log started, ready (wait in ms, registration flags) and the shutdown result.
   - Log OptionalUnavailable, Gap and Environment as enums or counters.
   - Log device add and remove with id and kind only, never the descriptor strings.
8. **Pressure lines can flood the log.** The 3 `video pressure` lines (monitor.rs:1122, 1134, 1195) are written once per frame with no limit. Change them to AdmissionLog-style output: the first N, then a per-second count.
9. **Session config at open.** `devlog::open` writes only "opened". Add the build version and features, monitor count, profile and fps, clipboard setting, and whether an elevated target is configured.

### Low
10. **AdmissionLog at epoch boundaries.** `AdmissionLog.accepted` is set once per capture owner. Reset it on epoch change, and flush the summary when the owner exits.
11. **Countdown.** Log a held countdown with its reason, a start blocked by a pause, and the startup admission result (`startup.rs:advance_countdown`).
12. **Context `record_loss`.** Log kind, span and count.

## Privacy (A7.5)
There are no hard violations, only two minor points.
- **`log_approval` reads the class at log time** (`GetClassNameW`). Two problems follow:
  - The window handle could already have been reused by another process.
  - With a `hung_ghost` refusal and same_process=true, the candidate is the DWM ghost window.

  Fix: read the class only when refusal is None or `window_mismatch`.
- **`source failure {failure:?}` prints `token_identity` and `raw_input_registration`.** These are enums and codes, so this is acceptable, but it should be noted in A7.5.

New log lines must never contain:
- the completion message (it has the attempt path);
- device descriptors;
- io::Error text built from paths.

## Timestamps
Unix time is enough to measure durations. It is not enough to correlate log lines with the journal `t_us`:
- only about half of the lines carry `at_us` or `source_t_us`;
- converting through the UTC anchors breaks when the system clock changes.

Recommendation: add `devlog::set_origin(origin_qpc, frequency)` at Start. From then on, every line prints `t_us=<session µs>`, or `t_us=-` before Start. The cost is one atomic pair and one QPC read per line.

## Subprocesses
- **What already arrives.**
  - Helper: Ready(registration), Failed(stage), Gap, Environment, OptionalUnavailable, device records, and the exit code.
  - Collector: a typed Failure. This already reaches dev.log.
- **Cheap improvement.** Give every early exit in `capture/input/src/windows.rs:run_child` and in `capture/elevated/src/main.rs` its own exit code. Today all of them return 1. Core already logs the code (gaps 4 and 6).
- No separate log channel from the subprocesses is needed.
