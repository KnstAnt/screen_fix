# Indicator placement and recording log review

Input: attempts(3).zip. Static code review and log analysis only; no build or
recorder/test execution by the assistant or independent critic.

## UI change

Reuse the existing status indicator. Increase its right inset from 12 physical
pixels to 160 pixels at 96 DPI, scaled using the foreground window's DPI.
At the recorded 144 DPI this is a 240-pixel inset (228 pixels farther left).
Preserve vertical position, label size, monitor selection, click-through,
non-activation, timer and work-area clamping. This reserves space near the
monitor corner; it does not track arbitrary application caption-button geometry.
Independent critic accepted the minimal change and existing feature/API use.

## Log scope and completion

Attempt 18ed7556a1461658-128-0 was cancelled before its first frame.
Attempt 18ed7559cb74e6e0-128-0 recorded 66.317512 seconds, completed with
validation_ok=true, NVIDIA hardware encoding at 3840x2160/30 FPS. No software
fallback. Completion is not evidence that every capture stage is timely.

There are 74 accepted PNG jobs: 62 new images and 12 reused results, no failed
PNG jobs and no pending jobs at exit. PNG processing maximum is 37.676 ms and
queue-wait maximum 28.984 ms. Of 100 still journal rows, 92 reference saved
images; 6 report capture_interval_changed, 2 no_eligible_frame. All referenced
image files exist, and all 92 row source timestamps agree with nested frame
source timestamps. This is consistency checking, not verification against an
external physical clock or video decoder.

## Capture-thread timing

Only capture-monitor-0 is included below; totals combine all summary windows.

| Stage | Samples | Average | Maximum |
| --- | ---: | ---: | ---: |
| Thumbnail draw GPU interval | 1139 | 0.159 ms | 1.225 ms |
| Thumbnail copy GPU interval | 1139 | 0.033 ms | 6.754 ms |
| Native copy GPU interval | 1140 | 0.151 ms | 6.071 ms |
| Raw still staging copy GPU interval | 359 | 3.140 ms | 45.615 ms |
| Still CPU row copy | 359 | 2.892 ms | 6.643 ms |
| Approval park | 1628 | 8.210 ms | 16.776 ms |
| WGC frame close | 2567 | 0.096 ms | 53.941 ms |
| Video fence ready observation offset | 1113 | 9.685 ms | 146.692 ms |

Approval park totals 13.366340 seconds; complete approval handling totals
13.370544 seconds. Thus this phase is dominated by waiting, not lookup CPU work.
Long parked durations include scheduler wakeup delay. Main-loop park and nested
phases must not be added as independent costs. Rare WGC close and raw copy
intervals are significant; thumbnail computation is not the dominant measured
stage in this recording. These observations do not prove the cause of every
individual conversion delay.

There were 4 ready-but-uncollected observations and 22 GPU-pending observations.
The former confirms that the previous ordering defect still occurs; prioritizing
video submission ahead of thumbnails did not implement ready-result servicing.

## Remaining diagnostic limitation

VideoProcessorBlt GPU timestamp intervals contain 1113 samples but only 1 us in
total, maximum 1 us. Do not interpret that as the conversion taking no time.
Although no query_error, invalid_gpu_clock, capacity skip or unresolved-at-reset
was logged, query transport validity is not proof of video-engine coverage.
The actual video-processor execution duration and the origin of its long pending
fences are not established by this capture. Additional video-engine-specific
validation/tracing is required before attributing the delay to conversion.
Microsoft documents conditional query-accounting limitations for this API:
https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11videocontext-videoprocessorblt
That note alone does not establish which limitation applies to this device.

The 70.601-second submit_to_observed value on video-monitor-0 belongs to a startup
probe, collected at thread exit, with no session submission timestamp. It is not
a 70-second recording conversion and is excluded from the table.

The independent critic recomputed the key numbers and accepted these conclusions.
This archive changes only indicator placement, plus this report. Capture logic
and logging are not modified; original PDF remains untouched.
