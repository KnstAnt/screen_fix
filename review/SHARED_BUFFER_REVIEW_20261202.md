# GPU4/shared RAM20 static review and delivery

Date: 2026-12-02. Scope: B1–B6 code/documentation preparation, cumulative delta
against the original uploaded `screen_fix.zip`. Runtime acceptance remains open.

## Independent review

The existing independent critic reviewed immutable snapshots, without editing,
building or running the project. v1 was rejected for four concrete defects:

1. Approved scroll-next references were missing from selected category.
2. Deferred dependent scroll commands could be processed out of order.
3. Victim tie-break used source time instead of latest consumer receipt.
4. Proven-irrelevant GPU history was copied instead of directly released.

v2 fixed all four and was accepted statically. Its diff SHA256 is
`535201a6432a26c5dc22d96a299f53d5af5a24e4db093d567664d1537cad1f57`.
The critic additionally inspected real shared RAM ownership, metadata holes,
readback/PNG cancellation release, external video Arc protection, resize, and
test constructions. No confirmed blocking or unrelated-scope findings remained.

The final delivery adds an explicit fifteen-second retired-raw-owner failure
bound to the new resize wait; it does not cancel healthy selected drain.
Final documentation and cumulative packaging are reviewed separately before delivery.

## Verification limits

Static source/diff/ownership inspection only. No compiler, cargo tests, recorder,
Windows D3D/WGC, AMD, Intel or software-video hardware acceptance was run.
Tests are supplied, not reported as passing. Amendment §8 contains commands and
the acceptance matrix. Metadata compaction is conservatively lossy for old
uncertain prefixes and does not manufacture replacement images.

## Cumulative delivery

Archive includes complete changed files for encoder negotiation, still-burst
RAM/pacing/drain changes and the GPU4/shared-RAM20 implementation. Apply it once
over the original upload or the earlier delivered deltas, preserving paths.
There are no deletions. PDF bytes, unrelated files and earlier encoder source
are verified unchanged relative to their appropriate baselines. ZIP integrity,
per-entry source hashes and the exact changed-file set are checked statically.
`CHANGESET.json` in the archive records original/current hashes and base identity.
