# E4/E5 Windows acceptance — 2026-12-03

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

The implementation is delivered for Windows validation. No author/critic build,
test or application execution is claimed. Earlier user logs validate E1/E3, the
entry E4 API probe, routing and the preceding scheduling slice; they are not runs
of this new implementation. The original PDF is unchanged.

From the project directory, on an interactive Windows desktop:

```powershell
.\tools\test-event-pipeline.ps1
```

This runs ordinary core tests both without and with dev-log, builds the recorder,
then runs ignored e4_ and e5_ tests and the selective-event regression serially.
It stops on the first failure and retains an event-pipeline-*.log file beside
Cargo.toml, explicitly capturing native stdout/stderr with stage/exit markers. The optional -Stress
switch additionally runs the existing large-frame sustained/peak measurement.
No test is run by creating or unpacking this archive.

## Evidence produced

| Check | Evidence | Limit |
| --- | --- | --- |
| Ordinary tests | Queue/latch/row/deadline regressions and retained project tests | No claim about real driver latency |
| e4_gpu_notification_lifetime | Native wait/callback API cases and actual pixels | Entry probe, not the capture loop |
| e4_production_completion_slots_and_pixels | Production 1/3/1 owner, cancellation, real GPU wake and pixels | No physical driver hang injected |
| e5_wgc_gpu_events_pixels_and_resize | Real WGC intake/return, destination event, 16 controlled images, two real sizes | Small window; no OS privacy input classification |
| e5_event_burst_twenty_real_png_worker_and_journal | Three full resolutions;20 images in1s, at most5s further writing; actual PNG/journal threads; timestamps and decoded pixels | Frames admitted synthetically; does not instantiate the entire CaptureOwner |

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
failure result, no old/new raw pools overlap, and there is no busy readiness loop.
Compare WGC Close intervals with continued GPU service using the existing intake,
return and GPU diagnostics; do not infer actual driver overlap solely from thread
separation. No real device-removal/driver-hang recovery is claimed by synthetic
failure probes.

E4/E5 runtime closure requires these Windows results. A green synthetic burst or
successful compilation alone does not close the complete lifecycle gate.

## Observed Windows evidence and new preparation

The user supplied successful 2026-12-03 runs: 132 ordinary tests without dev-log,
137 with dev-log, recorder release build, both earlier E4 tests, both earlier E5
tests, and all nine 20-frame peak cases in the stress matrix. Those results include
the Map retry correction. The old Start-Transcript output was incomplete; the
console copy supplies this evidence. The revised runner captures native output.

A subsequent readiness audit identified missing controlled integration coverage.
See SCREEN_FIX_SYNTHETIC_COMPLETION_PLAN.md for the new scenario/method matrix.
New ignored E4/E5 checks are selected by the same runner filters. Their Windows
results are pending; the earlier counts must not be presented as their validation.

## Audit remediation delta

The completion plan records independent static acceptance item by item. The new
checks use the production capture service, video submission/delivery, completion
owner, source return and lifecycle drain methods. A controlled PNG gate prevents
early pause acknowledgement; suspend/resume is injected while the drain remains
pending. Real WGC leases exercise admission cancellation. Automatic encoder
selection and forced software reuse the existing 30-picture H.264 self-check.

Run the same command above after applying this delta. New tests are ignored by
default and selected by its E4/E5 stages. A successful old stress CSV does not
substitute for these new results. New builds and tests have not been run by the
author or critic; inspect RESULT PASS and every stage END exit=0 in the new log
before moving to manual lifecycle acceptance. The optional stress matrix was
not changed by this delta.

The unavailable-video regression exposed an ordering defect: release_waiting
could send an already-ready conversion before service_ready discarded an
unavailable target. The availability check now precedes that first route. The
test explicitly primes a readable result before changing availability, avoiding
a pass that depends on GPU/Map timing. Other still/thumbnail service continues.
