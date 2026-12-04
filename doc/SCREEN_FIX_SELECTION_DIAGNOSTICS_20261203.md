# Selection and GPU observation diagnostics

This delta changes diagnostics only, behind `dev-log`. It does not change frame
selection, retention priority, publication permission, deadlines, buffer sizes or
public outcome names. In particular, `history_lost` retains its existing conservative
meaning; a log must not present it as proof that a particular eligible frame existed.

## Selection evidence

`still_selection` records before/seen selection snapshots with candidate/native
presence, record count, interval/time match counts and independent rejection counts:
geometry, capture epoch, admission epoch, approval generation, elevated visit,
coverage and time predicate. Counts overlap; do not sum them as a partition.
The snapshot also records whether metadata was previously compacted and whether
the last compacted metadata matches the requested interval/time predicate.
`history_lost_is_conservative=true` identifies a conservative result based on historical metadata eviction,
rather than a demonstrated loss of a chosen payload.
The early next-selector history-loss branch records the same snapshot with selection_performed=false: candidate=false in that branch means selection was skipped by the eviction guard, not that no eligible candidate exists.
Opening rejection distinguishes absent approval, geometry mismatch and admission
mismatch. Existing published still rows retain their event references and timestamps.

`still_retention` distinguishes unavailable payload/no live owner, invalid extent
and budget refusal. Native frame aliases share a dev-log-only record of the first
shared native-reference release cause: certified predecessor retirement, readback submission or
a specific work-drop reason. Readback submission is a transfer, not by itself a
loss. Releasing this reference does not prove destruction of a GPU texture: video
may still own an Arc. If no live retained owner remains, the diagnostic makes that distinction
visible at the subsequent failed retention. `still_history` records metadata
compaction through the existing first/repeat-summary/final RunLog mechanism, and whole-history clearing with ownership counts. Selection snapshots include the exact cumulative metadata compaction count since the last history clear. No per-capture compaction write is introduced.

Private selection diagnostics intentionally contain no provisional event/frame
identities, private source timestamps, input text, paths or image contents. They
are local snapshots on the capture thread, not a durable per-frame audit trail.
They cannot reconstruct the exact contents of already compacted metadata.

## GPU observation evidence

`gpu_detail_sample` retains actual GPU interval and submission-to-observation time.
It additionally reports `query_polls` and `query_poll_gap_max_us`, including the gap
from submission to the first diagnostic poll. `observation_is_completion_upper_bound`
explicitly distinguishes observation latency from GPU execution duration. A startup
sample first read at shutdown will now show one poll with a correspondingly large
gap. No new polling, flush, wait or GPU synchronization is introduced.

## Validation

The new ignored `e5_history_selection_diagnostics` test uses a real native texture
and the real log sink. It checks interval rejection versus unavailable payload,
first-release-cause preservation and omission of private identity/time fields.
It is included in the existing E5 filter of `tools/test-event-pipeline.ps1`.
The author and critic perform static review only; new Windows results are pending.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log e5_history_selection_diagnostics -- --ignored --nocapture --test-threads=1
```

Independent critic accepted the seven-file delta by static review on 2026-12-03.
This validates diagnostic preparation, not a fix for the history_lost selection outcome.
