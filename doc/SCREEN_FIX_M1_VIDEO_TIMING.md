# Video conversion delay diagnostics

## Capture versus display, 13 December 2026

Follow the [M1 decisions of 13 December 2026](SCREEN_FIX_M1_SPEC_ADDENDUM.md#m1-decisions-of-13-december-2026). A source has one capture stamp from WGC. Preserve max(dequeue, present) as capture receipt. A repeat preserves both stamps while its row receipt advances with the slot grid. Conversion completion, dequeue latency, queue handoff, publication and encode timing measure other events. They never shift capture time, eligibility boundaries or the original PTS. The direct ordinary handoff no longer needs a publication-time sample. Preserve any separate source-certification times.

Under CLK-2/6 keep recv_t_us and reliable source_t_us or null. Order by (recv_t_us, seq). For PNG selection use reliable occurrence time directly. Only without it apply the applicable receiver rule once, including IMG-2 keyboard T8 or mouse T20 p99.9 subtraction from receipt. PRIV-2 compares the cutoff with frame capture and input receipt. Use mapped tick_ms minus 16 ms only for its specified pause cutoff. No added delivery interval, second correction or required third timestamp.

An affected capture invalidates all its uses, including a repeat across segment rotation. A prohibited display interval alone removes the affected presentation and leaves legal uses of a valid source intact. No frame-rate tolerance is added to the capture predicate. P6/14 applies these checks to elevated and ordinary repair, including final revision comparison. P6/15 replaces FrameCoverage with the existing immutable snapshots of scoped prohibitions. Later changes are handled by live and sealed correction. The stages listed below describe dated measurements and do not require new approval waits. A completed still can outlive its pixel buffer and a trimmed prohibition snapshot. The pre-submit check alone cannot prove this case. Mixed MP4 parts and changes after segment closure also depend on live and final correction.

The initial revision added CPU/fence observations. The GPU-detail revision adds
separate GPU timestamp intervals and queues video submission before thumbnail
submission for the same approved native image. It preserves frame selection,
VID-4 slot selection, the A7.3 conversion limits, four GPU textures and the 22-buffer CPU pool and publication approval.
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

- `ready_uncollected`: an extra diagnostic fence probe found the oldest result ready
  at the point where existing code refuses the new frame. This directly detects
  a ready-but-not-delivered state, not the time when the GPU actually completed.
- `gpu_pending`: the fence was still incomplete at that probe. This includes
  queueing behind other commands on the shared context, not only NV12 processing.
- `no_output_resource`: a free logical slot, but submission could not obtain a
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
| `ready_to_deliver` | First observed ready through successful observation enqueue, including input preparation. One sample per queued frame, including replacement of an older frame. Pending polls, lost downloads, rejected frames and closed sends are excluded. |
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

The pressure log reports occupied slots and the active limit (two hardware,
one software). At capacity the probe measures the oldest outstanding result.
Compare identical 4K runs for conversion pressure, resource failures, arrivals
after decision, peak memory and shutdown time. Two slots can absorb a short
delay without guaranteeing a higher sustained throughput.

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
| `thumbnail_copy` | luma→staging CopyResource | same call, `completion_flush` with registration or `thumbnail_flush` alone |
| `video_bgra_nv12` | VideoProcessorBlt | same call, existing view setup |
| `video_nv12_copy` | NV12→software staging CopyResource | same call |
| `still_raw_copy` | BGRA→still staging CopyResource | same call, `completion_flush` with registration or `still_raw_flush` alone |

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

## 4K capture-stage isolation and mapped-row comparison

Run on Windows with a hardware D3D11 device supporting 3840 × 2160 BGRA to NV12 conversion. The existing PowerShell runner includes this ignored test with -Stress. To isolate it from other workloads, run from the project root.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log gpu_stage_stress_matrix -- --ignored --nocapture --test-threads=1
```

The test schedules five seconds per case at each of 30 and 60 FPS. The fixed twelve cases have independent device setup and resource allocation. Initial texture uploads complete before measurement. The first conversion is included. Two synthetic BGRA textures alternate with row indices for readback verification. The feed skips elapsed slots after a late wake. The final drain can extend elapsed time.

| Case | Work submitted |
|---|---|
| Native | Production native copy and flush followed by a measurement fence in an unused conversion slot |
| Video | Native copy and hardware NV12 conversion |
| Thumbnail | Video followed by thumbnail draw, readback and comparison |
| Full | Production SDR publish, video, thumbnail and full-resolution staging readback to CPU |
| FullNoQueries | Full with GPU timestamp and disjoint queries disabled on the test executor. Fence completion, Map and CPU timing remain enabled. |
| Contended | Full plus up to eight 4K copies per generated slot on a second hardware device, with at most one competing batch outstanding |

The second device uses the same executor and default hardware adapter selection. Its submissions consume CPU time too. This controlled workload does not reproduce a particular application's context switch. WGC acquisition, policy changes, encoding, final slot decisions, PNG and disk throughput are outside the measurement. The fixture consumes video and readback outputs directly. It validates video order, counts pressure separately from missed input slots and checks readback identity, row order and pixel markers.

Each PERF_GPU_MATRIX row reports native CPU copy submission time including flush, occupancy after submission, pressure, output counts, completed readbacks and load bursts. Video occupancy bins correspond to zero, one and two pending outputs. The first distribution measures the native marker in Native and the conversion registration elsewhere. Completion times start after Signal, before event registration. The callback and service distributions use existing completion timestamps. A serviced event without a callback contributes to service only. Retries may create additional registrations. Times include scheduling and host notification delays. They cannot establish GPU execution time. Percentiles use nearest rank. Compare sample counts and repeat the run before attributing a tail latency difference to a stage.

After each Full case the test remaps the completed BGRA staging texture and times only the existing copy_rows function. PERF_GPU_ROWS reports the actual RowPitch and 32 samples for each applicable layout. For a tight mapping the same code also sees one contiguous slice. The two paths alternate order and exchange destination buffers every two rounds. Outputs must be byte-identical. With padding, packed_us is null and only the row path runs. This is a repeated-buffer microbenchmark, sensitive to cache state. Production BGRA readback now presents one chunk to copy_from_slice when RowPitch equals the logical row size. The padded path still copies only active bytes per row. The comparison keeps the original unmerged baseline and exercises the production chunk selection for packed_us. Thumbnail and NV12 layout rules are unchanged.

The D3D11 path uses a CPU-readable staging resource, Map with READ and DO_NOT_WAIT, retry on WAS_STILL_DRAWING, checked pitch and extent, and a local Drop guard for Unmap. Rust copy_from_slice copies the active bytes into preallocated storage. The existing software NV12 path retains its own map lifetime and is outside this comparison.

- [Microsoft D3D11 usage](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ne-d3d11-d3d11_usage)
- [Microsoft Map](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-map)
- [Microsoft mapped layout](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_mapped_subresource)
- [Microsoft Unmap](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-unmap)
- [Rust slice copy_from_slice](https://doc.rust-lang.org/std/primitive.slice.html#method.copy_from_slice)


### Completion registrations and nonblocking Map

In the 15 December 2026 initial matrix the 900 full readbacks produced 1,794 completion registrations. The 1,349 thumbnails produced 2,601 registrations. The differences count additional registrations, not distinct frames. The original matrix did not record retry runs. Each retry submits another signal for the same staging copy. It does not resubmit the pixels. Registration percentiles mix the original and retry timings.

The test now counts DXGI_ERROR_WAS_STILL_DRAWING directly in maps.still and maps.thumbnail. For each FIFO head, frames counts successful maps, busy counts busy returns, retried counts completed frames with at least one busy return, and max_retries is the longest run. For BGRA and thumbnail T2, busy_pairs sums floor(busy returns / 2) separately for each completed frame. The matrix checks registrations = frames + busy_pairs after draining. A single busy return followed by immediate success does not rearm. Scope ends before the separate CPU comparison. An event proves fence progress. Keep the existing Map result check and resource lifetime until the actual read succeeds or the existing failure path retires the operation.

Compare Full and FullNoQueries at the same FPS. Check query_pairs first, since an unavailable profiler may issue zero query pairs even in Full. Compare busy per frame and retried per frame across repeated runs. A difference may reflect command timing or the profiler. Persistent retries without queries would rule out timestamp queries as a necessary condition on this setup. These counts cannot identify internal driver scheduling or guarantee the behavior of another adapter.

- [Microsoft Signal](https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11devicecontext4-signal)
- [Microsoft SetEventOnCompletion](https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-seteventoncompletion)

### Isolated staging Map comparison (T1–T8)

Run on Windows from the workspace root with a hardware D3D11 device. The PowerShell -Stress runner also runs this ignored test in a separate process with its stage timeout.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log gpu_map_comparison -- --ignored --nocapture --test-threads=1
```

The test emits 16 PERF_GPU_MAP JSON records. Each case runs on 256 × 144 R8 and 3840 × 2160 BGRA8 staging textures. After four warm-up transfers per case and layout, eight rounds rotate the case order. Each block contains 16 transfers, giving 128 measured transfers per row. Two preloaded sources alternate. The probe checks every active byte before unmapping and excludes validation from latency samples. A single destination is outstanding, with no WGC, encoding or FPS pacing. This isolates readiness, not full application throughput.

| Case | First completion and read policy |
|---|---|
| T1 | Production fence, event, wait and callback retirement. On busy, repeat the normal notification cycle. |
| T2 | After one busy result, try one more nonblocking Map without another D3D call. |
| T3 | After one busy result, service the route and completion owner and perform a fixed 36,864-byte difference pass on CPU source data before one more nonblocking Map. This models useful work, without a second monitor. |
| T4 | After one busy result, call Flush once and try one more nonblocking Map. |
| T5 | Flush1 with an event and the E4 wait callback instead of the initial fence. Includes E4 callback verification and cleanup. |
| T6 | End an event query after the copy and confirm it with GetData(DONOTFLUSH) after the fence. S_FALSE schedules another notification before checking again. |
| T7 | Blocking Map after the production fence. Test only. The five-second sample deadline detects an overrun after Map returns. Only an external process timeout can interrupt a stuck native call. |
| T8 | Use the production wait path with one reusable fence and strictly increasing values for initial and retry signals. Fence creation is outside the measurement. |

T2–T4 attempt their special action only once. Subsequent busy results use the T1 notification path. T5 and T6 also use normal fence notifications on busy. A retry never reissues CopyResource. A failed Map provides no pixels. One successful Map receives one Unmap.

- first_ok and second_ok count successes by attempt. Divide second_ok by map2_ns.n for the conditional second-attempt success rate. Missing distributions are null. busy counts all busy returns. fallback_frames counts frames requiring a fence after a busy Map. rearmed also includes query_pending notifications in T6.
- All timing distributions report n, p50, p95, p99 and max in nanoseconds using nearest rank. map1_ns, map2_ns and later_ns time bare Map calls. between_ns times the T2–T4 intervention. Instrumentation has a nonzero cost even in T2.
- prepare_ns covers registration preparation including event and wait creation. submit_ns covers notification submission, flushing and arming. retire_ns includes the successful service pass, callback drain and release, so it is an upper bound on teardown. retry_cycle_ns covers complete extra registration cycles including scheduling and waiting.
- to_ready_ns runs from preparation to first serviced notification. ready_to_map_ns continues through successful mapping and checked layout. total_ns covers both. Compare total_ns and its tails alongside retry counts. A low count alone does not establish a faster path. Repeat on the same adapter before selecting an implementation.

### Software encoder input comparison

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log gpu_nv12_map_comparison -- --ignored --nocapture --test-threads=1
```

This separate -Stress fixture compares T1 (test-only baseline with rearm on busy) and T2 (production NV12 with one immediate nonblocking retry per serviced ticket). It uses the hardware video processor for BGRA to NV12 conversion, one software staging slot and the production software input path through encode::Input::Nv12. It does not invoke H.264 compression. The configured format is 15 FPS with no pacing. GPU timestamp queries are disabled for both cases.

For each of 1920 × 1080 and 3840 × 2160, compare local packing and the existing download queue with VideoJob::copy on a scoped CPU worker. Warm each case with four frames. Reverse case order in successive blocks of 16 frames for eight rounds. Use two alternating red/blue patterns. Check actual Y and UV sizes and color orientation, then compare both planes byte for byte with the corresponding local C4 reference from the same device, generated before the measured blocks. Keep the staging map until the real CPU reply. No additional device slots or recording threads are used by production.

Expect eight PERF_GPU_NV12 rows of 128 verified native inputs each. Both T1 and T2 require native=true. first_ok counts frames mapped on their first attempt. busy counts all busy results. immediate and rearmed partition the subsequent attempts. T1 rearms on every busy result. T2 rearms on each pair of consecutive busy results within the same frame. The test checks these counts against completion registrations. to_ready_us measures initial conversion readiness, ready_to_queue_us measures time from first readiness to dispatch for queued reads, ready_to_input_us includes packing and transfer to the capture owner, and total_us covers submission through receipt of the packed input. Each distribution reports n, p50, p95, p99 and max. Compare both the input latency tails and rearm counts. A busy-free first attempt is valid on other drivers.

Production uses the same map_after_completion helper as BGRA and thumbnails. A second busy result follows the existing completion path under the original deadline. With no ticket, each call attempts Map once. Hardware texture delivery bypasses this code.

### Software NV12 packing

The C1–C4 comparison paths in Converter::input and VideoJob::copy use Rows::pack_video. Live software capture uses the M7 destination described below. C4 allocates the final Arc<[u8]> once and fills the active Y and UV bytes directly. Rows::into_copy_chunks joins the planes into one copy when pitch equals encoded width. Otherwise copy exactly width bytes for each of height + height / 2 rows. The local guard unmaps after packing. PendingCopy retains the queued mapping through the reply. C1–C4 are test controls and emit native=false. No C1–C4 allocation is compiled into live capture. The separate repair path still receives decoded byte arrays.

Development CPU spans video_alloc and video_rows measure allocation and filling separately. First-touch page faults can be charged to filling. The existing video_download_queue span measures queue delay. The Media Foundation copy and H.264 compression are outside the measurement.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log nv12_pack_skips_padding_in_both_planes
cargo test -p screen-fix-core --release --lib --features dev-log gpu_nv12_copy_comparison -- --ignored --nocapture --test-threads=1
```

The synthetic case covers tight and padded Y and UV with no final padding. The D3D11 test uses T2 throughout. It rotates the four cases across eight measured rounds of 16 frames after four warm-up frames per case. Compare both planes against the local C1 reference at each resolution. The stress runner expects 16 PERF_GPU_NV12_COPY records, each with 128 verified frames.

| Case | Destination | Chunk selection |
|---|---|---|
| C1 | Vec then Arc | Separate rows |
| C2 | Vec then Arc | Merge when tight |
| C3 | Direct Arc | Separate rows |
| C4 | Direct Arc, comparison baseline | Merge when tight |

pitch is the actual mapped row stride in bytes. chunks counts copy calls per frame. alloc_ns, rows_ns and vec_to_arc_ns report per-stage distributions. vec_to_arc_ns is null for direct Arc. pack_ns sums these intervals per frame before computing percentiles. It excludes Unmap and scheduling. Use ready_to_input_us and total_us to compare end-to-end effects. With padding, C2 and C4 retain row boundaries. Compare C1 with C3 to isolate the extra allocation and copy even on a padded mapping.

### Microsoft software H.264 input experiment (M1–M3)

Run on Windows from the workspace root. The test also runs under the PowerShell stress matrix.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log mf_nv12_input_comparison -- --ignored --nocapture --test-threads=1
```

The test uses the existing Microsoft software encoder configuration, encode::record scheduler, tracked samples and E5 output checks. It feeds deterministic tightly packed NV12 from RAM on one MTA thread. Resolution is 1920 × 1080 or 3840 × 2160 at nominal 15 FPS without pacing. No GPU transfer, capture queue, cross-thread MF buffer handoff, file sink or real recording is measured. This fixture explicitly selects the historical RAM input path.

**M1** emits PERF_MF_CONTRACT after media type negotiation. Inspect dwFlags, does_not_addref, in_place, cbSize, cbAlignment, cbMaxLookahead and hnsMaxLatency. The [input stream contract](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ns-mftransform-mft_input_stream_info) governs buffer capacity and alignment. The test checks the actual address before submission and reports no address in logs.

**M2** emits six PERF_MF_INPUT records. All three cases use the same synthetic source pattern at the same picture index over each rotation.

| Case | Preparation |
|---|---|
| M2.1 | C4 packs into Arc, then write_buffer copies into the default MF buffer |
| M2.2 | Fill the default MF buffer directly from the source |
| M2.3 | Fill an MF buffer using the required alignment mask directly from the source |

When cbAlignment is zero or one, M2.3 repeats M2.2 as a control. Each resolution runs twelve 30-frame streams. Rotate case order per stream and discard the first three frames of each stream for statistics. Each case contributes 108 timed frames. Validate every input byte before ProcessInput and check output count, PTS, media type, forced IDR and absence of B slices using the existing output checker.

All distributions use nanoseconds and nearest rank. pack_ns covers C4 in M2.1 only. alloc_ns, lock_ns, copy_ns and unlock_length_ns cover the MF allocation, entry to the write closure, payload copy and Unlock plus SetCurrentLength. sample_ns includes attaching the buffer and registering the release callback. prepare_ns covers the whole preparation through that registration. process_ns covers the native submission with tracing. prepare_process_ns adds those two intervals per frame, excluding verification, the withdrawal check and IDR configuration. The verification read can warm cache before submission. release_ns measures from submission start to the tracked callback and can overlap processing. Never add it to processing time. No timing threshold determines pass or fail.

**M3** emits PERF_MF_OWNERSHIP per resolution. Reuse one immutable source for 30 submitted pictures with distinct PTS. Keep the first sample until the second one is attached and verify distinct MF buffers. Withdraw one extra sample before ProcessInput and replace it at the same PTS. Hold the final sample through drain and encoder teardown. Require 30 outputs, 31 release notifications and the original delayed-release check. This exercises independent buffers for overlapping uses. It does not establish that concurrent reuse of one native buffer is safe. See [input stream flags](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ne-mftransform-_mft_input_stream_info_flags) and [tracked sample release](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nf-mfidl-imftrackedsample-setallocator).

### M4 and M5 software NV12 handoff and repeated frames

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log mf_nv12_handoff_and_reuse -- --ignored --nocapture --test-threads=1
```

This Windows stress fixture uses a D3D11 device and the Microsoft software encoder. It leaves recording unchanged. It expects eight PERF_MF_HANDOFF records and eight PERF_MF_REUSE records. No performance threshold determines success.

**M4** exercises 1920 × 1080 and 3840 × 2160. Capture creates a known NV12 texture, copies it to staging, services the completion ticket and maps with T2. It calls download_video and exercises VideoJob::copy on a scoped CPU worker. PendingCopy retains the map and the MF lock. The cancellation pass uses the same E4 cancellation fixture, which asserts that the worker finishes before the guards retire. Successful replies go through Locked::finish. The CPU worker receives no COM interface.

The existing bounded FIFO carries the actual immutable frame between two threads in the same process MTA. Capacity one forces eviction before video dequeues. Verify identity and every byte of both planes. Weak frame references and Arc counts cover eviction, closed receiver and receiver teardown. They measure Rust owner lifetimes. verified is a byte count. The test isolates lifetime and layout.

**M5** uses the delivered buffer with new tracked samples and PTS. The [MFT input stream flags](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ne-mftransform-_mft_input_stream_info_flags) prohibit reusing memory while a transform may still retain the sample. The test requires default input alignment and rejects in-place transforms. It never submits the same memory concurrently. A [tracked release callback](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nf-mfidl-imftrackedsample-setallocator) permits another use. The video owner never waits for this callback to choose the next input. When the callback has not arrived, the fixture fills a fresh buffer from its independent synthetic reference without accessing the busy buffer.

- forced=true runs unpaced. Hold the first sample through the second attachment, require a separate buffer, withdraw one additional sample before submission, and hold the final sample through encoder teardown. Check 30 outputs and 31 callbacks.
- paced=true starts from its own M4 delivery. Submit at nominal 15 FPS without forced retention or withdrawal. Check 30 outputs and 30 callbacks. Count actual fallback submissions even if they are zero.

Within each stream direct includes the initial submission. reuse_after_release counts later direct submissions. fallback counts independent copies. Their preparation distributions are in nanoseconds and exclude byte verification and ProcessInput. A missing distribution is null. The synthetic reference is retained for comparison and fallback. An implementation that keeps only a native buffer cannot rely on having this extra source. A successful test does not authorize concurrent reuse, introduce a second frame store, or prove that a fallback is unnecessary on other machines.

Each resolution and pacing mode runs twice. wrapped=false attaches the original buffer directly. wrapped=true attaches a new [MFCreateMediaBufferWrapper](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mfcreatemediabufferwrapper) view of exactly the valid NV12 bytes per direct submission. Both variants require the prior callback before sharing the same memory again. Every case moves a fresh M4 buffer into the stream. No caller keeps a second COM reference while waiting for release.

After encoder teardown and dropping the deliberately held sample, PERF_MF_PENDING phase=before_drop identifies callbacks not yet observed at inspection. The zero-based index includes the withdrawn preparation at index 3 in forced runs. direct identifies the shared allocation, submitted distinguishes withdrawal, age_us starts at preparation and stamp_refs counts Rust timestamp handles, not COM references. A pending notification at this stage can be normal. The fixture drops its remaining native buffer owner before the final wait. PERF_MF_PENDING phase=deadline identifies unresolved entries at the original five-second limit. A missing callback still fails the test. Independent cases continue after a returned error and report an aggregate failure. Compare reuse_after_release and fallback in paced runs. Zero reuse does not establish a viable direct path even when cleanup succeeds.

### M6. Single-buffer repeats in the software encoder

Run with the Stress suite or separately on Windows.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log mf_nv12_pending_comparison -- --ignored --nocapture --test-threads=1
```

Each 1080p and 2160p case starts with a fresh M4 handoff. M6 uses the recording Input::Nv12, Frame::busy, Frame::submission and SampleLease. The video owner holds one marker reference and a live submission holds one more. The test independently requires the previous callback stamp before preparation. Only M5 uses comparison views and an independent copy when busy. M6 retains a synthetic source for byte comparison. A busy repeat stays in stream.pending under the existing watchdog. Output polling and admission checks continue, including the normal progress reset after output or resume. No test-only condition decides when the pending sample can proceed.

| Case | Stimulus | Required observation |
| --- | --- | --- |
| M6.1 | Read AVLowLatencyMode on each configured encoder | PERF_MF_M6_CONFIG records true, false or null if unavailable or unreadable |
| M6.2 | 15 fps | 30 outputs, no artificial retention |
| M6.3 | Unpaced | 30 outputs, natural pending count may be zero |
| M6.4 | Retain sample 0 for 80 ms after submission | Repeat 1 enters pending and resumes, 30 outputs |
| M6.5 | Retain 28 and withdraw 29 while pending | Final preparation withdrawn before ProcessInput, 29 outputs and 30 callbacks |
| M6.6 | Retain 14 and 18, request IDR at 15 and Stop while 19 is pending | Finish the admitted repeat, drain, verify and publish two temporary MP4 parts of 15 and 5 pictures |

Indices are zero-based. The test owner injects withdrawal and Stop from observe_admission. It services the existing MP4 finish queue on the fixture thread after drain. Live controller delivery, PNG contention and end-to-end Stop latency are outside this test. Temporary parts are removed on scope exit.

PERF_MF_M6 counts distinct pending repeats and elapsed microseconds from first blocked attempt until sample attachment, including idle waits and preparation. polls_busy counts synchronous ProcessOutput attempts starting with a live token, including attempts before a pending repeat exists. need_input_busy counts their MF_E_TRANSFORM_NEED_MORE_INPUT results. A single such result does not imply a stall. PERF_MF_M6_ERROR reports the outstanding PTS and age on stream failure. peak_leases must equal one and fallback must equal zero. prepare_ns excludes byte comparison, pending time and ProcessInput. These results measure the fixture and cannot establish end-to-end latency savings.

### M7. Live software input and native recording comparison

The ignored E5 test `e5_capture_nv12_queued_delivery` drives VideoFeed with a controlled download queue. Dropping a job with the queue open simulates eviction and must mark conversion pressure at source time. An admission change during the next copy must discard it. Only the final native NV12 observation contributes to `ready_to_deliver` with dev-log enabled.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log mf_nv12_recording_comparison -- --ignored --nocapture --test-threads=1
```

With dev-log enabled, ready_to_process_input measures from the first observed completed conversion fence to the point just before ProcessInput on a successful submission. Consecutive uses of the same allocation report repeat_source_age instead. The times include staging, CPU delivery, scheduling and sample preparation. They exclude ProcessInput itself. The recorded interval ends at the saved entry timestamp even though success is known only after return. Live Video labels the interval by monitor, admission epoch and slot. nv12_pending counts one completed busy interval per affected picture from the first blocked attempt through observed release, including a repeat later withdrawn. video_alloc, video_lock, video_rows and video_unlock_length separate buffer allocation, lock, pixel writes and unlock with length publication. GPU timestamps and encoder throughput are separate measurements.

The ignored Windows test uses two alternating BGRA patterns and the production D3D11 converter, CPU download worker, cross-thread FIFO, synchronous Microsoft H.264 stream and E5 output checks. Compare complete Y and UV bytes against C4 before timing. A capacity-one queue forces eviction and checks release of the displaced allocation. A fixture request selects one synthetic conversion at a time. This isolates transfer latency from capture cadence and backlog.

- C4 and direct each submit 30 changing pictures at 1080p and 2160p. PERF_MF_M7_TIME includes fresh pictures only. Compare the same resolution across cases. C4 runs first. No performance threshold determines success. The test compares each native duration with the production diagnostic sample and checks native_fresh, native_repeats and pending against the fixture schedule. The unmodified RAM control must generate no native transfer metrics.
- M7 mixes changing frames and repeats. Holding the sample for 80 ms at indices 8, 14 and 18 must keep the next repeat pending. Withdraw repeat 9 before ProcessInput and supply a fresh picture at that same PTS. Rotate at IDR 15 and request Stop during pending repeat 19. Expect 11 fresh pictures, nine submitted repeats, 20 outputs, all native frames retired and two published temporary MP4 segments of 15 and five samples.
- The recording fixture supplies the schedule, withdrawal and Stop and services the existing finish queue as in M6. It does not drive WGC, UI input, admission policy or a concurrent PNG workload. Use normal recording and the E5 capture tests for those boundaries.


### Joint 4K software recording stress

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log joint_capture_registration_4k_stress -- --ignored --nocapture --test-threads=1
```

The `-Stress` matrix retains the original 128 × 64 registration-only test as a control.
The 4K variant runs the same capture owner for ten seconds at 15 Hz. It offers 150
source frames and up to 60 PNG selections in fixed windows. The two M7 BGRA
checkerboards carry a changing counter patch. Missed source slots and skipped
PNG windows remain visible. There is no catch-up burst.

VideoFeed uses the normal software converter and a CPU download worker. Each consumed
native NV12 observation supplies one picture to the synchronous software H.264 MFT.
A fresh IDR starts each 30-picture segment. The PNG owner also finalizes, releases
and syncs the MP4 parts through its normal handoff queue. The video thread collects
replies while encoding and drains the last partial segment at shutdown. It checks
output PTS, IDR and SPS/PPS at boundaries, rejects B slices, publishes nonempty files
and reads back all registered frame rows. Two or more segments are required, with
registration and a PNG publication during the feed. The test checks the actual
MFT output dimensions and frame rate. A lossless run produces five segments of 30 frames.

Each synthetic Next request enters the Input journal in the same journal group as
Stills. The fixture records the source frame ID, timestamp and request index.
It uses controlled admission and synthetic events. WGC, physical input hooks,
the live slot decision and repeat policy, production rotation deadlines and
decoding are outside this workload. The picture clock advances per consumed
observation. Source losses are accounted separately.

Read `PERF_JOINT_CODEC` for submitted, native, encoded, registered and per-segment
counts and total published bytes. Compare `PERF_JOINT_INPUT` with the PNG offers.
The `joint_register,150,0` rows include ready_to_process_input, mft_input, MP4
publication and registration. The `joint_png,150,0` rows include PNG work and
mp4_finalize, mp4_release and mp4_sync. The control retains its 600-slot keys.
The runner checks completeness independently of the test exit status.
