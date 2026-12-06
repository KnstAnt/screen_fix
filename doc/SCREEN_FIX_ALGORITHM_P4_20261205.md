# P4 — bounded frame grouping for video repair

Status: implemented and independently statically accepted by the point and plan
owners. P7 additionally aligns the shared journal seek API with its Windows-only
consumer/import configuration. Compilation and execution
are prohibited by the user and have not been performed. No runtime speedup or
decoded-output equivalence is claimed from authored tests.
Base: accepted P3b full, SHA-256
`00a8adf0db9c02c112e8e17f657786a3cd73b0705d3ba808632fa0c483cfaf52`.
The prior P4 WIP is incorporated; do not apply it after this delivery.

## Transition and preserved behavior

Each stage_video invocation ingests the original frames journal once using the
existing Rows validator, including sequence, length and JSON checks. It parses
each row using the same scalar Frame projection as P3b. Unencoded rows are
accounted for without entering the video groups. Encoded rows require their
segment and frame-in-segment routing identity. The existing external sorter orders
this fixed-size projection by monitor, segment and original sequence. Its chunks
hold at most 1024 records and its merge fan-in is 16. The original JSON row limit
is unchanged; large unrelated context is not copied into the private projection.

A 40-byte-per-group disk index holds monitor, segment, sorted byte offset, count
and consumed state. Binary lookup preserves the caller's original monitor/segment
iteration and replacement-ID allocation. Each requested group is checked against
manifest count/capacity, frame order and admission epoch before returning the same
bounded Vec used by the old repair algorithm. Duplicate consumption, missing
nonempty groups and unconsumed encoded groups fail the stage. An empty manifest
segment retains the previous empty-frame behavior.

The spool never replaces the original journal. Additional fields, including
media_fragments, retain P3b's projection behavior; stage_frames still reads the
original JSON and applies the existing mapping. The initial WIP's blanket fragment
rejection was removed because it added a restriction. No fragment-only input
support is invented: the existing whole-frame repair contract uses one scalar
physical mapping per retained sample (algorithms §14 step 6). Existing mapping,
withdrawal and final inventory validation remain authoritative.

Production input trace: slots::verified writes scalar segment/index/PTS/duration.
Live bundle correction normalizes its stage_frames output through normalize_frames;
bundles::install applies one direct mapping back to each original logical row.
Final stage_frames retains this scalar mapping policy. record_with_disk creates
the Frames journal before starting capture, including successful attempts that
record no video; the one-pass reader does not depend on a first encoded frame.
This does not change the reader's separate support for imported manifest fragments.

Capture/display authorization, container bounds, withdrawal checks, unchanged
copy, decoder/encoder, publication and mapping code after group selection are
unchanged. Grouping caches no authorization result. Changed final evidence is
checked again by retained; complete sealed reconstruction and staged-package
validation remain independent and unchanged.

## Ownership, errors and accounting

The existing repair owner owns one private work directory. create_dir must succeed
before RAII assumes ownership, so collisions cannot remove foreign files. Local
writers/readers and returned FrameGroups handles close before directory cleanup
on normal return, error, cancellation or unwind. Temporary data is not published
authority; existing final durability/installation barriers remain unchanged.
No IO is added under the common state mutex. Disk use scales with frame count;
resident memory is bounded by the existing sorter chunk/fan-in plus one segment's
existing capacity. Open file count does not scale with segment count.

repair_scan emits one aggregate per build/stage lifecycle with final_global versus
live_bundle scope. raw_rows counts fetched Rows values; parsed_rows counts successful
Frame projections; encoded_frames counts routed input frames. sort_reads counts
initial sorter input plus every merge read, excluding index_reads (the separate
ordered scan constructing the index) and segment_consumed (fully consumed groups).
repair_segment_rows reports each completed group. A failed partial group does not
increment segment_consumed. outcome=complete requires successful full group
accounting and final cancellation check; errors/early exits remain incomplete,
and panic is unwind. Timings are inclusive wall time, not additive CPU stages.

The structural operation result is one original-journal scan instead of one per
segment. Extra bounded sort/merge passes depend on frame count, not segment count.
No elapsed-time improvement has been measured for this source.

## Authored verification and remaining execution scope

Tests cover two monitors/four interleaved groups, original requested segment order,
full typed projection equality, repeated source-frame identity, raw context larger
than the private record limit, empty groups, count/capacity/index/admission mismatch,
unrouted and duplicate groups, malformed sequence/shape, unchanged original fragment
metadata, cancellation during spool/index/segment/finish, foreign work preservation,
corrupt private index/projection, and more than 16 initial runs (two merge passes).
The dev-log test uses real grouping calls for complete and incomplete diagnostics.
The changed-final-evidence test passes a grouped row through retained with earlier
allowed evidence and later sealed exclusion, comparing the original projection.
Existing whole_frame_repair_rejects_uncertainty_and_interior_exclusion retains
its independent authorization/container-edge cases.

Expected operation counts are assertions, not measured results: the 2400-frame
fixture expects 4800 sorter reads, and the 17408-frame fixture expects 52224 sorter
reads. Source ingestion remains one pass in both. All tests are authored only.
Decoded media output and Windows integration remain unexecuted under the explicit
prohibition. Historical r8 test results do not qualify P4.
