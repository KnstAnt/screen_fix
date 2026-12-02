# Video conversion diagnostics — static review, 2026-12-02

Scope: monitor.rs, gpu.rs, windows.rs, new video_diagnostics.rs and
SCREEN_FIX_M1_VIDEO_TIMING.md. Baseline is the delivered GPU4/RAM20 + logging +
stress peak source before this change. No scheduling repair is included.

Independent critic accepted immutable conversion_logging_review_v1 with no confirmed
blockers. Reviewed compile-time exclusion without dev-log; local Rc/Cell ownership;
extra fence probe not changing refusal or delivery; bounded fixed-stage statistics;
privacy and documented measurement limits. No production capacity, approval,
encoder selection or video slot disposition was changed.

New unit tests check accumulation of every sample, maxima, tail flushing to the
actual diagnostic sink, fence observation brackets and single completion counting.
No project build, unit test or recording was run by the assistant. Windows
compilation and feature-on/feature-off regression remain for the user.

Limits: observations are CPU-side fence polling, not GPU timestamp profiling.
Aggregate maxima may refer to different frames. No complete individual-frame
trace is claimed. Feature-on logging itself can add latency. Extra output
processes or in-flight conversions were neither added nor validated.
