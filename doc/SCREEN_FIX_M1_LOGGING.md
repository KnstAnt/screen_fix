# Still pipeline logging and diagnostics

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

- Resource configuration logs native extent, GPU4/RAM20/staging1 capacity and
  allocated native/RAM bytes once per successful resource epoch.
- `still_buffer` uses bounded RunLog series: spill, promotion, eviction/rejection
  for each category, GPU/readback wait, readback submission, retired-owner wait,
  and certified irrelevant release without copying. First occurrence is written;
  subsequent repetitions are counted per second and flushed at boundaries/drop.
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
