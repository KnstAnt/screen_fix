# Still logging review — 2026-12-02

Independent critic accepted immutable logging_review_v2 statically. v1 findings
were fixed: disabled logging no longer evaluates log-only arguments; all readback
refusals/cancellations report stage and typed reason without false submission;
per-pool category updates are atomic as a batch before peak observation.
The final edit corrects stale default-on wording in the UI comment and architecture.

The review found no evident Rust type/borrow errors, unrelated policy changes or
private payload in new diagnostic messages. Mandatory manifest counters remain
independent of the opt-in development log. Added tests cover enabled real sink
output, disabled zero-state diagnostics, reason vocabulary, exact physical peaks,
category swaps and stale allocation tags. No build, tests or Windows execution
was performed. Commands and measurement limitations are in SCREEN_FIX_M1_LOGGING.md.

No capture/selection/overflow priority or file-format requirement was changed.
Diagnostic token accounting tracks existing raw owners; it is not another image
queue. Existing source/event times, privacy checks and forced OS bounds remain.
