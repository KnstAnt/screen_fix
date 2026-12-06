# Manual large-frame stress matrix

`large_frame_stress_matrix` is an ignored Windows hardware test. It reuses the
admitted-frame/approved-event fixture, real D3D GPU4/RAM20 readback and production
PNG queue, hashing, encoding, synchronization and file publication. PNG processing
runs on a separate thread. Production behavior and the six-new-PNG/s pacing policy
are unchanged; sustained overload losses are measured, not considered a failure.
Every generated frame has an approved event. Use the existing selective burst test
to check preferential eviction of frames without events.

## Run

From the project root in PowerShell:

```powershell
cargo test -p screen-fix-core --release --lib large_frame_stress_matrix -- --ignored --nocapture --test-threads=1
```

Optional diagnostic build (adds logging overhead): put `--features dev-log` before
`--`. The test prints its own results with or without that feature.

Sustained matrix: 1920x1080, 3000x2000, 3840x2160; each at 6, 20, 60 FPS for ten
seconds (2,580 scheduled frames and about 90 seconds of generation). Each of these
nine variants also has an independent peak run described below. The full matrix
contains 18 runs and 2,760 scheduled frames, plus queue drain, initialization and
cleanup. To extend each sustained mode:

```powershell
$env:SCREEN_FIX_STRESS_SECONDS = '30'
cargo test -p screen-fix-core --release --lib large_frame_stress_matrix -- --ignored --nocapture --test-threads=1
Remove-Item Env:SCREEN_FIX_STRESS_SECONDS
```

Allowed duration: 1..120 seconds per mode. Frames contain deterministic noisy RGB
pixels and opaque alpha; this stresses PNG compression more than a typical desktop.
Distinct frame patterns prevent deduplication from hiding write load. Only the
bounded active expectations are kept, without copies of expected large images.

## Output and interpretation

Console and a persistent CSV in the user's temporary directory include:

- scheduled/generated frames and source slots missed because generation could not
  keep pace (missed slots are not queue losses and are never replayed in a burst);
- saved/dropped generated frames, observed RAM peak, completed readbacks;
- actual source FPS, feed/drain seconds, total saved FPS and PNG MiB/s including
  feed and drain (these are not isolated codec or disk maximum throughput);
- maximum readback and Map/copy durations from production budget counters, maximum
  source-to-observed-save latency.

The CSV path is printed before the first case; each completed row is flushed to
disk. Successful cases remove their PNG files before starting the next case.
Failed cases retain artifacts where possible. Reserve roughly 1 GiB RAM plus
application/driver overhead, and several GiB free disk space. Files are written to
the system temporary drive, so results characterize that drive. Large images,
compression and hashing can heavily load CPU/GPU/disk for minutes.

The fixture checks every generated frame reaches a terminal result, retains its
source/receipt timestamps, respects RAM20, and matches saved outcomes against the
real PNG file count and worker counters. File failures and stalled drain fail the
test; ordinary overload drops are allowed only in sustained runs. Peak runs
require zero drops. Full decoded pixel comparison remains in
the existing small-image acceptance tests, not in this throughput measurement.

This is not a full WGC/Windows input/ordered-journal/Stop benchmark and does not
exercise H.264 or validate AMD video encoder negotiation. Synthetic pixel creation
and CPU-to-GPU upload are included in source performance; missing source slots
must be considered when interpreting achieved load. All events are approved by
the fixture. Existing production readback, admission and PNG work are reused.

Status: statically reviewed only; this new matrix has not been compiled or run by
the assistant. The preceding 103-test result supplied by the user predates it.

## Full-resolution isolated peak runs

Each of the nine resolution/base-frequency variants now starts with an independent
peak run on a fresh pipeline: exactly 20 unique approved frames at 50 ms intervals
in a one-second source window, followed by up to five seconds to finish writing.
The PNG writer operates concurrently during injection and drain. No pacing policy
is bypassed. A missing source slot, injection exceeding one second, any dropped
frame, fewer than 20 saved files, or completion after start+6 seconds fails the test.
Source/receipt timestamp checks and actual PNG file/worker counter checks also apply.

CSV has two new leading columns: `mode` (`peak` or `sustained`) and `base_fps`.
Peak `target_fps` is always 20, independently of the following sustained rate.
Thus the same resolution's peak is repeated for each base rate with clean state.
The matrix now contains 18 runs (nine peaks and nine sustained runs), with 180
additional scheduled peak frames. `SCREEN_FIX_STRESS_SECONDS` changes only sustained
runs; the peak remains fixed at one second plus a five-second write allowance.
The standalone command above is unchanged. The new peak checks have only been
statically reviewed, not run by the assistant.
