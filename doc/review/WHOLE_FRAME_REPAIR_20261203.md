# Whole-frame repair correction — 2026-12-03

## Decision and cause

C6.4 authorizes false-positive removal of doubtful frames. Capture uncertainty and
whole display intervals must fit authorization; matching endpoints alone is insufficient.
The real supplied attempt failed on an exact 100 ns comparison after 30000 Hz MP4
quantization. A second defect split 30 FPS representation gaps into hundreds of runs
and decoded the entire source once per run.

## Changes

- Reuse the existing History, codec scheduler, software encoder, MP4 writer and verifier.
- Remove a doubtful frame whole. Reserve gate 2's existing 1 ms endpoint error bound
  inside the allowed interval, plus one representation tick. Never trim partial frames.
- Join only consecutive retained source samples with a 0–1 tick gap, and check the
  entire extended display envelope. Keep original PTS; dropped samples leave gaps.
- Add a narrowly scoped read-only timing-table check, not a new muxer: one video track,
  mdhd/stts, optional zero ctts, no edits/fragments. Rational endpoints are rounded
  outward with integer arithmetic. This avoids inventing a decoder rounding bound.
- Check actual container and decoded output against the same history before mapping;
  write actual media timing. Final sealed-history rescan and Complete ordering remain.
- Finalize runs sequentially while consuming the source once; release source/cache and
  encoder resources before sequential gate-2 verification. Parts and metadata are O(N)
  per source segment; no extra raw-pixel history or concurrent codec chain is retained.

## Regression coverage and limits

Added whole-frame tests using the real evidence journal/history for interior exclusion,
capture uncertainty, repeated pictures and boundary loss; rational MP4-table fixtures
include the actual failing stts values, malformed/unsupported timing and cancellation.
The native visual/non-IDR fixture now covers both 10 and 30 FPS, whole-frame removal,
non-grid exclusions, rational output bounds and monotonic one-pass source consumption.

Static arithmetic replay of the supplied preliminary index and original MP4 gives
1481 retained samples, 116 removed samples and four runs (365,118,991,7), instead of
501 clipped runs. This is not a Windows execution or the later sealed-history result.

No build, typecheck, formatter, test or application was run, per project instructions.
Independent static review: accepted after the second immutable-snapshot review.
The container-union regression is distinguishing; an unsafe one-tick join creates
a separate run instead of aborting the recording; acceptance text matches the new test.
Native Windows acceptance and full History → repair → package publication remain required.

Suggested targeted Windows command (existing native test renamed for its new contract):

```powershell
cargo test -p screen-fix-core --release --features dev-log --lib repair_non_idr_chain_and_whole_frame_exclusion -- --ignored --nocapture --test-threads=1
```

Run the ordinary core suites with and without dev-log as well. The full pipeline runner
discovers ignored tests by name; it needs no source change for the rename. Deliver only
a delta relative to screen_fix_powershell_log_fix_delta_20261203.zip and prerequisites.
