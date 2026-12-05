# Conditional audit review — 2026-12-04

Static source analysis only. No build, tests or measurements have run. The Critic accepted these designs, A03/A06/A08 deferrals and corrected P6 implementation. P8 remains pending.

## A03 — video source permission

The existing `video::source_permission` already has a bounded FrameId/repair-revision/withdrawal-revision decision cache, then a cheap current-source bracket check and the shared live history fallback. P4 now makes that fallback reuse acknowledged suffix progress and immutable indices. Keep this existing path. Further removal of withdrawal filesystem reads on misses needs a proof of publication ordering: the durable withdrawal marker and dependency dispatch precede the capture revision increment. A negative Stop fallback is not necessarily a permanent withdrawal either. Merely broadening revision cache reuse would not prove unchanged authority. No separate proof thread/service or additional cache is justified by unmeasured latency. Disposition: P4 improves the fallback; further A03 simplification deferred with those ownership/invalidation constraints.

## A06 — verifier timing memory

`package/verify.rs::decode_segments` retains all expected sample timing in `BTreeMap<(MonitorId, SegmentId), Vec<(pts, duration)>>`, including fragment mappings. This is O(total encoded samples), and remains so. The decoder compares complete expected timing for one segment at a time. Existing revocation grouping is typed to its evidence records; using it here requires a new timing spool format, independent temporary-directory ownership for a read-only API, cleanup/error handling and fragment routing. Reading the entire frames journal again for every segment would trade memory for O(segments × journal) scans and is not accepted. No local change gives the desired bound while preserving every comparison; defer the external timing-spool design rather than weakening verification. This is a concrete conditional deferral, not an A06 fix.

## A08 — repair image copies

`repair_video::Pictures` decodes monotonically and caches the current picture as `Arc<[u8]>`. Repeats clone Arc ownership, not pixel storage. `nv12` copies one distinct decoded source into that Arc: `IMF2DBuffer::ContiguousCopyTo` initializes one allocation, while the tightly packed fallback copies under Lock and then Unlocks. `encode::sample` copies into an MF-owned encoder input buffer whose tracked release may outlive submission; three outstanding input leases remain bounded. Eliminating that actual copy needs a native buffer/sample lease or a custom MF buffer with verified layout, mutation and release semantics. Reusing the decoder sample across asynchronous encoder inputs would not be a local ownership-preserving edit. No codec or unsafe lifetime rewrite is justified here. Defer A08; no repeated Arc clone is reported as an expensive byte copy.

## A11 and PNG inventory traversal

P4 shares the narrow `ImageProvenance`/`ImageEvidence` parser between live and final paths, preserving legacy elevated successful publication and ordinary source validation. Pending live behavior remains separate from final sealed validation. P4 also reduces all linked occurrences of touched digests and performs one inventory filter per deletion batch, including Stop reconciliation. These are implemented portions of A11/A10; their static review is recorded with P4.

## A09 and remaining A10

Implemented and statically accepted narrow change: a bounded pass-local cache of 32 successfully validated PNG kinds/dimensions inside JournalScan, with expected-kind and per-row dimensions checked on every use. No global cache or full PNG decode. Exclusion queries can sort existing intervals by start and replace ends by prefix maxima, then use binary partition at query end and compare prefix maximum against query start. This handles overlap/nesting and nonmonotonic query order without another attempt-sized vector. Native execution and full gate regressions remain pending.

The separate `paused_at` linear lookup remains. Its pause vector also drives ordered synthetic release and open-pause handling, so in-place prefix maxima would destroy data used by those consumers. A separate query index would add storage and lifecycle updates beyond the two local traversal fixes. Query time monotonicity and a measured bottleneck have not been established. This remaining A10 subitem is explicitly deferred, not claimed fixed.
