# Video conversion delay diagnostics

## Capture versus display, 13 December 2026

Follow the [M1 decisions of 13 December 2026](SCREEN_FIX_M1_SPEC_ADDENDUM.md#m1-decisions-of-13-december-2026). A source has one capture stamp from WGC. Preserve max(dequeue, present) as capture receipt. A repeat preserves both stamps while its row receipt advances with the slot grid. Conversion completion, dequeue latency, queue handoff, publication and encode timing measure other events. They never shift capture time, eligibility boundaries or the original PTS. The direct ordinary handoff no longer needs a publication-time sample. Preserve any separate source-certification times.

Under CLK-2/6 keep recv_t_us and reliable source_t_us or null. Order by (recv_t_us, seq). For PNG selection use reliable occurrence time directly. Only without it apply the applicable receiver rule once, including IMG-2 keyboard T8 or mouse T20 p99.9 subtraction from receipt. PRIV-2 compares the cutoff with frame capture and input receipt. Use mapped tick_ms minus 16 ms only for its specified pause cutoff. No added delivery interval, second correction or required third timestamp.

An affected capture invalidates all its uses, including a repeat across segment rotation. A prohibited display interval alone removes the affected presentation and leaves legal uses of a valid source intact. No frame-rate tolerance is added to the capture predicate. P6/14 applies these checks to elevated and ordinary repair, including final revision comparison. P6/15 replaces FrameCoverage with the existing immutable snapshots of scoped prohibitions. Later changes are handled by live and sealed correction. The stages listed below describe dated measurements and do not require new approval waits. A completed still can outlive its pixel buffer and a trimmed prohibition snapshot. The pre-submit check alone cannot prove this case. Mixed MP4 parts and changes after segment closure also depend on live and final correction.

The initial revision added CPU/fence observations. The GPU-detail revision adds
separate GPU timestamp intervals and queues video submission before thumbnail
submission for the same approved native image. It preserves frame selection,
VID-4 slot selection, the single conversion, four GPU textures and the 22-buffer CPU pool and publication approval.
This ordering change is not a repair for ready-but-uncollected conversions.
All new state, timers, formatting and extra fence probes are compiled only with
`dev-log`. Use a release diagnostic build:

```powershell
cargo build --release -p screen-fix --features dev-log
```

Run the resulting recorder normally and retain the whole attempt, including
`dev.log`, manifest and journals. Tests for the new timing accumulator:

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log video_diagnostics -- --nocapture --test-threads=1
```

## Pressure reason at refusal

A conversion fence observation measures completion of the original conversion commands.
It does not prove that the separate completion notification, a later Map retry, or CPU
row copying has finished. The extra diagnostic read never retires a completion ticket
or wakes the capture owner. Normal sample access still requires the owner's completion
check, including the applicable ticket.

The existing bounded `video pressure: conversion busy` series now includes:

- `ready_uncollected`: an extra diagnostic fence probe found the old result ready
  at the point where existing code refuses the new frame. This directly detects
  a ready-but-not-delivered state, not the time when the GPU actually completed.
- `gpu_pending`: the fence was still incomplete at that probe. This includes
  queueing behind other commands on the shared context, not only NV12 processing.
- `no_output_resource`: no pending conversion, but submission could not obtain a
  resource. Separate `software_input_limit` / `nv12_texture_limit` counts identify
  which pool refused admission.
- `probe_error`: the diagnostic check reported GPU unavailability. It is not
  rethrown from the diagnostic path; the existing normal checks retain their
  original error behavior.

Detail fields use monotonic CPU times: `since_submit_us` is measured after Flush;
`since_probe_us` is time since the preceding readiness observation (or submission
if never checked); `ready_observed` and `ready_age_us` describe previously observed
readiness. These fields are sampled BEFORE the extra diagnostic probe. Thus
`ready_uncollected` with `ready_observed=false` is valid: readiness was first found
by the new probe. `iteration_age_us` is time since the capture iteration's existing
`now` sample. None of these is a GPU execution timestamp.

RunLog still prints the first detailed message and repetition counts. Every
refusal ALSO increments its distinct reason counter in `video_gpu_timing`, even
when RunLog suppresses that event's detail. No frame/input payload is added.

## Phase summaries

`video_capture_timing` and `video_gpu_timing` report fixed-name stages with
`count`, `total_us`, `max_us`, `window_us`. Active observations trigger summaries
roughly once per second; destruction flushes the tail. Accumulation uses fixed
storage. CPU submission sub-stages do not write summaries between Blt and Signal;
summaries are serviced by readiness/refusal checks and at capture iteration end.
The existing log-line thread name identifies the monitor owner.

| Stage | Measured interval |
| --- | --- |
| `capture_stills` | Existing still-event/selection service |
| `capture_readbacks` | Readback poll and still work, including Map/copy |
| `capture_thumbnails` | Thumbnail completion handling |
| `capture_prepare` | Preparing an available native capture destination |
| `capture_dequeue` | Obtaining the newest WGC frame |
| `capture_approval` | Approval catch-up loop, including its sleeps |
| `capture_copy` | Copying the WGC texture into the recorder pool |
| `capture_publication_approval` | Final current-approval lookup |
| `capture_publish` | Thumbnail submission and video submission |
| `capture_take` | Whole admitted-frame handling, including nested phases |
| `capture_staged` | Publishing certified elevated staged frames |
| `capture_deliver` | Whole conversion readiness/delivery step |
| `capture_park` | Explicit capture-loop park, including scheduler oversleep |
| `capture_iteration` | Whole loop iteration, including park and nested phases |
| `acquire_output` | Output texture lookup/allocation |
| `create_views` | Input/output processor view preparation |
| `blit_call` | CPU duration of VideoProcessorBlt and releasing its input view |
| `signal_flush` | Optional software staging CopyResource, Signal and Flush calls |
| `submit_call` | Complete converter.submit call, including nested phases |
| `fence_poll_gap` | Gap between observed fence checks (first: since submission) |
| `fence_not_ready_until` | Last observed incomplete fence offset, once per completion |
| `fence_ready_observed` | First observed complete fence offset, once per completion |
| `ready_to_deliver` | Observed-ready to normal delivery processing, before input preparation; also sampled if approval rejects publication |
| `encoder_input` | Preparing texture input or software Map/packing |
| `send_input` | Nonblocking send to the video owner's observation queue |

Timing stages overlap/nest and must not be added as independent costs. Deferral
ages are repeated samples, not incremental wait durations. Zero-duration pressure
stages are event counters; their `count` is the useful quantity. Summary maxima
from different stages can belong to different frames. These are capture-side
measurements; `send_input` does not measure waiting in the encoder thread.

The completion observation interval, from last incomplete observation to first
complete observation, separates long observation gaps from repeated incomplete
fence checks. It is approximate CPU-side evidence, not precise GPU profiling.
No failed probe gives a zero lower bound. If a long CPU Blt/Flush call returns with
GPU work already complete, the following observation may be short; inspect both
submission-call timing and fence timing. Wall durations can include OS suspend,
scheduling, shared GPU work and diagnostic overhead. Avoid suspend while measuring.

## Interpreting the next recording

- `busy_ready_uncollected > 0`: review delivery order before increasing capacity.
- Long `capture_approval` / `capture_readbacks` / `capture_park` with long poll gaps:
  the capture owner was unavailable to service conversion promptly.
- Frequent short polling gaps with large incomplete-fence offsets: the GPU queue
  remains unfinished; this is not explained by merely infrequent CPU checks.
- Large `blit_call` / `signal_flush`: CPU/driver calls themselves held the owner.
- Resource-limit counts or missing encoder inputs: downstream
  ownership/consumption pressure, distinct from pending conversion.

Two in-flight conversions could hide short GPU latency but would require changing
the documented single-conversion contract and bounding output surfaces/software
staging separately. They do not increase sustained GPU throughput. Separate OS
processes are not needed for this experiment. No such change is included here.

## GPU-detail revision (2026-12-02)

The user explicitly retained the existing functions and contract. Thumbnails
continue for every admitted/publication-eligible image: Observe without input,
settling, and changed-late evidence consume them. They cannot be limited to
input-confirmed screenshots. The video owner selects the newest converted frame by source time for both hardware and software encoding (§31).

`Resources::publish` now submits video first, then the independent thumbnail.
Both read the same native texture; history publication still follows both.
A normal video refusal does not suppress thumbnails. On either submission error,
the existing capture finish path clears pending conversion
before closing capture. The optimization removes the same image's thumbnail from
in front of its video conversion, without changing either consumer's coverage.

### New measurements

All new instrumentation is compiled only with `dev-log`. `gpu_detail` contains
per-stage `kind`, `count`, `total_us`, `max_us`, `window_us`. One capture-thread
profiler collects at most 96 query bundles (three D3D11 queries per bundle),
reuses completed bundles, and polls with DONOTFLUSH without waiting. There are no
new textures, frame holds, threads or processes. Summary output is approximately
once a second and at capture exit; teardown does not wait for outstanding queries.

| Stage | GPU interval | Separate CPU work |
| --- | --- | --- |
| `native_copy` | WGC→native pool CopySubresourceRegion | same call, `native_flush` |
| `hdr_draw` | immediate ExecuteCommandList for HDR | `hdr_prepare`, same call |
| `thumbnail_draw` | immediate ExecuteCommandList for luma | `thumbnail_prepare`, same call |
| `thumbnail_copy` | luma→staging CopyResource | same call, `thumbnail_flush` |
| `video_bgra_nv12` | VideoProcessorBlt | same call, existing view setup |
| `video_nv12_copy` | NV12→software staging CopyResource | same call |
| `still_raw_copy` | BGRA→still staging CopyResource | same call, `still_raw_flush` |

Additional CPU stages: `video_signal`, `video_flush`; per-consumer
`thumbnail_map/rows/unmap`, `video_map/rows/unmap`, `still_map/rows/unmap`;
`thumbnail_compare`; `wgc_try_next`, `wgc_texture_access`, `wgc_frame_close`
and its drop fallback; `approval_lookup`, `approval_park`. `hdr_prepare` / `thumbnail_prepare`
include shader views and deferred command-list recording, separately from GPU
execution. `profiler_prepare`, `profiler_poll` and `profiler_markers` expose instrumentation costs.
GPU scope CPU timers exclude Begin/End marker calls; ordinary Rust scope
bookkeeping and any enclosed cleanup remain part of the measured wall duration.

`kind=gpu_interval` is the elapsed GPU timestamp interval around the operation,
validated by TIMESTAMP_DISJOINT and frequency. It is not exclusive GPU-engine
utilization; scheduling/concurrent GPU work can affect it. `kind=cpu_call` is CPU
wall duration, including driver stalls and OS scheduling. `submit_to_observed`
includes submission, GPU queue/execution, and the delay until a CPU poll sees the
result. Do not subtract these values to claim exact GPU queue latency: CPU and GPU
clocks are not calibrated and observation is discrete. Existing fence bounds and
capture phase measurements remain necessary.

`gpu_detail_sample` retains two real samples per stage per summary window:
maximum GPU interval and maximum submit-to-observed interval. Each line contains
both durations from that same sample and its `submitted_session_us` (Some(value),
or None before the session origin). This supports correlation with approval and
capture stalls without combining unrelated maxima.

`query_creation_failed`, `gpu_unavailable`, `query_error`, `invalid_gpu_clock`,
`query_capacity_skipped`, `nested_scope_skipped`, `unresolved_at_reset` are counts,
not zero-duration GPU operations. Failed queries are retired, never reused as if
completed. A GetData HRESULT of S_FALSE remains pending (the generated Result<()>
wrapper would erase this distinction); S_OK is the only completed result. Invalid
clock samples never contribute to GPU intervals. The recorder continues when
diagnostic queries are unavailable. Features such as video processors may need
adapter-specific verification; an absent/invalid timing is never proof of cheap
conversion. All labels are fixed and contain no captured content.

Interpretation: a long `thumbnail_draw` GPU interval identifies luma-stage delay;
a long `video_bgra_nv12` interval identifies the processor interval; long CPU
Flush/Map identifies driver-call delay; short GPU intervals with long observation
and approval/park durations identifies delayed servicing rather than proving a
slow converter. This profiler does not expose WGC's internal compositor work or
calibrated CPU→GPU queue waiting; those require an external GPU trace if needed.

### Validation

Pure timing/log tests (no hardware):

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log gpu_diagnostics -- --nocapture --test-threads=1
```

Separate real-device query/readback smoke test (ignored by default):

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log hardware_timestamp_copy_smoke -- --ignored --nocapture --test-threads=1
```

Then use a normal diagnostic recording for actual thumbnail, HDR (where enabled),
video processor and still readback timings. The smoke test is not a throughput or
end-to-end recording test. The assistant performed static inspection only, not a
build or test execution. Original specification PDF was not changed.
