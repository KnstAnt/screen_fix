# Current remediation qualification — 2026-12-04

The audit remediation now supersedes the code revision qualified by the historical user run below. No build, typecheck, formatter, tests, application or benchmarks have run for A01/A02/A05/A07/A09/A10/A11 changes. Static Critic acceptance and authored regressions are not a new Windows PASS. See `SCREEN_FIX_AUDIT_REMEDIATION_RESULT_20261204.md` for exact current commands and remaining native scenarios. The historical whole-history limitation below is superseded by P4 for routine live updates; full final verification remains.

---

# Current validation and accepted seen behavior — 2026-12-04

## Scope and baseline

Current code is the full live-repair workspace plus the cumulative event-repair delta
screen_fix_event_repair_delta_20261204.zip. This documentation refresh changes no Rust,
Cargo, test, build or deployment code. All original PDFs are preserved byte-for-byte.
This document supersedes older execution-pending statements for the checks listed here;
historical checkpoints remain evidence of their own revision, not the current status.

## User-run Windows matrix

Source: event-pipeline-20261204-024138.log, 02:41:38–02:46:24 MSK.
The runner reports COVERAGE stages=31 failures=0 skipped=0 and RESULT PASS.
Core: 206 tests passed without dev-log; 213 passed with dev-log. All 26 isolated native
checks passed, including codec/stress checks. Recorder build passed. No compiler warnings
were reported. Printed panics belong to deliberate failure/unwind fixtures whose tests pass.
The new event-readiness, pending PNG, epoch-notification and fast-source regressions passed.
This evidence comes from the user's Windows execution; the assistant did not run builds,
formatters, typechecks, tests or the application. Do not infer universal platform qualification.

## User recording

Source: screen_fix.zip, attempt 18ede3444ff0e984-1dcc-0 (latest attempt).
The manifest records Complete / Recorded, no failed step; dev.log records validation_ok=true.
Capture duration is 59.725023 seconds at 3840x2160, requested 30 FPS. Stop request to manifest
publication is 1.268678 seconds. A live repair committed during recording, retaining 41 of
43 source samples in the affected bundle. After Stop, reuse_staged is recorded; no post-Stop
re-encode action appears in this log. PNG: 93 accepted jobs, 82 new images, eight deduplicated
jobs, three processing drops, no failed jobs or pending jobs, queue peak two.
The archive also contains two earlier 02:05 startup failures and an 02:48 user Stop before
the first frame. Those must not be reported as failures of the latest completed attempt.

## PNG maximum-delay investigation

The manifest's new-image maximum is 3,439,382 microseconds. The stills journal row 25 links
pre_motion at 14,643,962 us to before frame 254 (source 14,636,222 us) and seen frame 253
(source 11,406,487 us). Refresh 59997/1000 Hz gives a 16,668 us seen adjustment and a
14,627,294 us boundary: frame 254 is too new for seen, so the existing selector chooses 253.
The old frame is already 3,237,475 us old at the event. The log shows foreground exclusion
near 11.464 s and approval restored near 14.591 s.

PNG 07a3b2c07c69dd7ac774bb975c0ae3f17e9bcd5ad4d6843dbf3bde1435302e93.png has
an NTFS modification timestamp approximately 14,842,788.4 us after the initial UTC anchor,
giving source age 3,436,301.4 us. That strongly supports its association with the maximum,
but the aggregate maximum has no FrameId and filesystem UTC is not the measured QPC
publication timestamp. The approximately 0.202 s event-to-save remainder is conditional
on this association, not an exact queue/encoder breakdown. Queue-wait maximum 122,861 us
and processing-invocation maximum 62,786 us are independent aggregate maxima.

The user explicitly accepted the existing older-permitted-seen selection, preferring it
to an absent image. C1.1 records that decision; selector and authorization code are unchanged.
The 3.44 s value is not evidence of a three-second PNG-worker stall.

## Remaining limits

The tests and this recording qualify the exercised Windows configuration/scenarios.
They do not prove every hardware/OS configuration, every late-event ordering, or every
suspend/shutdown scenario. Exact timed-owner waiting and a per-stage trace of this single
PNG were not separately measured. Necessary whole-history scans still exist; the event
change removes periodic retries, not the cost of each necessary scan.
