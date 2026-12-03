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

Enabled only by dev-log. Three bounded series emit first occurrence, at most once
per second thereafter, and pending summary at executor exit:

- `wgc_intake`: batch/acquired counts, request_wait_max_us (request publication to
  intake work start, including waits for source arrival/capacity), work_max_us
  (bounded native batch), matched work_sample=(monitor,generation,request,wait,work).
  Existing gpu_detail `wgc_try_next` now executes on intake and measures each
  native dequeue CPU call, independently of request waiting.
- `wgc_return`: counts/failures, handoff_max_us (forward publication to GPU pickup),
  held_max_us (dequeue to return-ready transfer, including approval/source copy),
  return_queue_max_us (return-ready to Close start), close_max_us (native Close
  only), close_sample=(monitor,generation,request,lease,source_100ns,receipt_qpc,
  close_us,queue_us). Failed metadata acquisition is represented by None in the
  sample's source/receipt fields. Never interpret separate maxima as one job.
- `wgc_release`: interface_release_max_us (final interface destruction after
  Close), capacity_return_max_us (permit release and notifications), matched
  release_sample=((monitor,generation,request,lease),release_us,capacity_us).

These intervals distinguish a slow Close from a slow final COM release or a
queued return. GPU work/approval timing retains the existing GPU-owner diagnostics;
none of the WGC CPU timings claims actual GPU completion. Callback and dispatcher
code do not log. Fixed metadata samples contain no pixels, window title or input
payload. No per-frame log stream is added. Clock/aggregate/sample fields and
measurement work compile out without dev-log; ownership ids/permits remain functional.

### E4 approval residence

With dev-log, video_capture_timing stage=capture_approval_wait measures the
wall-clock residence of the single pending WGC approval lease until its decision
or cancellation, excluding take_frame processing. capture_approval measures the
nonblocking policy lookup; capture_take retains copy/publication processing time.
These are CPU/owner intervals, not GPU execution timings. Existing bounded
count/total/max aggregation and compile-time exclusion apply.
<<<<<<< HEAD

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
=======
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
