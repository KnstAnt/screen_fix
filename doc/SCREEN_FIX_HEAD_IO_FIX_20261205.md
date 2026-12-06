# P1: bounded intermediate Head preparation

Date: 2026-12-05. Input: statically accepted P0 full archive, SHA-256
`96e6f2fb7c0b7d3c9a79369a44392197bd4630d065d15c3798f50eeab4cbcd62`.
Cumulative delivery base remains r8, SHA-256
`0a22d411b7f0eff249cabdb9af28d62e07ff779e4f0d0e70d14f47705b58944b`.
Stage-delivery scope: F01/P1 only; P2–P7 were outstanding at this checkpoint.
For the completed static-work scope see SCREEN_FIX_ALGORITHM_RESULT_20261205.md.
This implementation is uncompiled
and unexecuted; no numerical speedup or real-recording qualification is claimed.

## Change and preserved transition

The existing transaction callback now owns one working Head. Consecutive updates
of its epoch reuse it. On an epoch switch the latest value is serialized to the
same private `head-deltas` location with a bounded BufWriter, explicitly flushed
and closed. A later return loads that private value. Registration updates,
ordered raw changes, footprint/domain invalidation, proof publication and replay
retirement all use this path. No second mutable authority or duration-sized map
was introduced. All raw reads and global invalidations still execute in order.

Stable updates retain the existing Exact→PositiveOnly transition and cannot
clear Dirty. Dirty updates retain minimum impact and the actual evidence revision.
Global callbacks act on the working object itself; they cannot update a file
behind a stale cached Head. Their existing domain/footprint selection is unchanged.

The final spill completes before the final Head pass. That pass validates each
latest private Head, syncs its delta file, writes/syncs the existing epoch-state
file, flushes/syncs references and constructs/syncs the existing catalog. Only then
does the unchanged Store callback validate authority and write/sync ROOT candidate
and version before the existing atomic replacement. In particular, delta sync is
required: after RootView adoption, Reservation dispatch reads these files to mark
bundle/PNG dependencies dirty; the epoch-state catalog does not replace them.
Existing raw-prefix/partition/rollback durability remains in Store unchanged.

The working value retains no open IO object and has no flushing destructor.
Every spill writer is local and closes before returning, including errors. A
callback error or interruption drops the pending Head before Store completion
and any subsequent abandoned-transaction cleanup. A partially prepared transaction
cannot become authority. Post-move failure continues to retain the actual committed
ROOT and latch failure; it is not misclassified as rollback or successful Stop.
No IO was moved under the common state mutex.

## Cost and diagnostics

For N consecutive raw changes in one epoch, ingestion performs N mutations but
one load/spill/final delta sync. The cold fixture includes separate registration
and proof transactions: three loads/spills/delta syncs and N+2 mutations overall.
Interleaved epochs can cause more spills; final delta sync remains once per changed
epoch per transaction. Memory is one Head plus the existing bounded writer buffer.
The existing full catalog pass is retained and is not claimed eliminated.

The fixed timing table adds `head_delta_sync`. Successful cumulative load,
mutation, spill and delta-sync counts are available in `history_operations` and
test Metrics, with stress output in both feature modes. P0 `head_spill` included
sync; P1 spill does not, so timing versions must not be conflated. The final spill
is outside `head_finish`. Nested wall times are not independent CPU costs.

## Authored preservation checks and remaining evidence

- Ordinary one-epoch batches retain every raw change and assert constant Head IO
  counts; the existing 10/100/1000/5000 matrix now asserts and prints those counts.
- Two registered epochs are alternated in one raw suffix, then receive real global
  loss, unknown source timing and a late transition. Both final histories are
  compared against complete sealed reconstruction.
- Working-state transitions check same-epoch stable→dirty→stable, returning to a
  spilled epoch, minimum impact/evidence and exact dispatch-delta/epoch-state equality.
- Cancellation before/after spill, before/after final delta sync, after epoch-state
  writing and after final preparation preserves old ROOT; retry removes abandoned
  work with no late destructor writes. A failed cached mutation produces no spill.
- Removing the final delta before its real open/sync path verifies that final IO
  failure cannot publish ROOT. Pre-publication cancellation and a reported error
  after the actual atomic replacement check old-or-complete-new authority.
- Existing live publication/dispatch, pinned-history and sealed-reference tests
  remain connected. No privacy predicate, final validator or Store recovery path
  was removed or weakened.

Static review traced all former `staged_head` callers and all `head-deltas`
consumers, the writer lifetimes and both feature-mode metric consumers. The tests
above are authored checks, not passing results. Run the existing Windows matrix
with `-Stress` in both modes and compare cold Head stages plus the real recording;
P0's real fixture-file sink differs from r8's old no-sink fixture. Hardware crash
persistence and real OS-sync failures are not simulated by the boundary fixtures.
