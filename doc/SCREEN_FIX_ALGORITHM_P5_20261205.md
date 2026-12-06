# P5 — verifier memory and pause lookup

Status: independently accepted by point and plan owners after static review. No build,
typecheck, formatter, test, application or benchmark has been executed. The user's
explicit execution prohibition applies; expected operation counts below are
source-derived bounds and authored assertions, not measured performance.
Base: accepted P4 full, SHA-256
`09481d4f4db8fb8d5ee3b0d809ccd94972f6a17ba4337044101ff03399865ff9`.

## F05 — explicitly deferred; full external verifier retained

The external verify_attempt API first performs PackageReader gate validation, then
collects expected timing from every encoded scalar mapping and media fragment and
decodes every listed segment. Its timing map retains N pairs of i64 values across
all segments: the element payload alone is 16 × N bytes. Vector spare capacity,
map nodes, row parsing and decoding allocations are additional. For example,
1,000,000 timing entries have 16,000,000 bytes of element payload; this is arithmetic,
not an observed peak. verify_segment_decoding also copies the current segment's
expected slice for the mutable decoder comparison. Removing required comparisons
or fragment entries would change acceptance and is not permitted.

P4's FrameGroups is not a drop-in replacement. It accepts a scalar capture Frame,
uses original recording admission/segment capacity fields and owns a writable
repair stage directory. The read-only verifier accepts closed attempt timing,
including fragment mappings, and has no caller-owned scratch directory. Reusing
that exact private repair projection would narrow verifier inputs; creating its
work directory inside the attempt would break read-only inspection. The underlying
generic external sorter is reusable, but still requires a separate timing record,
unique external scratch ownership, failure/cleanup policy and grouping adapter.
The decoder currently requires a complete segment timing slice; fully bounded
streaming would additionally change that interface, while a per-segment spool
would retain the largest segment's timing allocation.

Therefore this conditional change is deferred, not claimed fixed or measured
negligible. The existing verifier and all its comparisons remain byte-for-byte
unchanged. This is not a confirmed live-recording bottleneck: the identified caller
is the standalone verify_attempt example, not the capture loop. Reopen when a
representative long closed attempt establishes unacceptable verifier peak memory
or verifier failure due to allocation, and an external scratch lifecycle is chosen.
Capture timing-entry count (scalar plus fragments), vector capacity bytes and
process peak separately so decoder allocations are not mislabeled as timing-map
cost; compare complete decoded timing and error outcomes for mixed fragment/scalar
attempts before accepting a spool replacement. These measurements were not run.

## F06 — local lookup correction implemented

Input is the same context-derived pause list. Context is always read first in
STREAMS; its successful finish now builds a separate sorted lookup containing each
cutoff and the maximum resume of its prefix. An open None end dominates finite
ends without substituting i64::MAX. Input, frame-slot and still-trigger checks use
partition_point to select the prefix with cutoff strictly less than the queried
time and apply the existing strict PauseInterval::contains predicate to its maximum
end. This supports arbitrary query order, nested/overlapping ranges, identical
cutoffs and open pauses. Empty/reversed finite ranges cannot introduce membership:
their end is at or before their own cutoff, hence before any query selecting them.

The original pause vector is neither reordered nor modified. pass_pauses,
synthetic-release accounting, original exclusion endpoints and Stop/open-pause
processing continue to use it. Context row validation still runs before lookup
construction; failure aborts before later streams. Missing Context in a non-strict
attempt leaves an empty lookup, as the original empty pause list did. No admission,
privacy boundary, publication, repair, IO or decoder path changes.

The existing gate-3 exclusion code already uses sorted prefix maxima and binary
lookup; the same local pattern is used here with the distinct strict pause
membership rule. Sharing the exclusion vector would be wrong because it also
contains non-pause spans and uses a different overlap predicate. A monotonic cursor
was rejected because frame PTS and still trigger queries need not follow input
receipt order.

Cost changes from up to Q × P pause comparisons to O(P log P) one-time preparation
and O(Q log P) queries, for P pauses and Q membership queries. Extra storage is P
pause descriptors, O(P), not constant memory or a bound independent of duration.
Existing pause/exclusion storage already scales with P; this local index trades
additional metadata for avoiding repeated scans. No new dependency or service is
introduced. Elapsed-time improvement and memory peak remain unmeasured.

Authored tests compare the real lookup with the previous linear predicate for
reverse/nonmonotonic queries, nested/overlap/duplicate intervals, reversed/empty
intervals, finite MAX versus open None and MIN/MAX times. They check Context finish
integration with Input/Frames/Stills and unchanged original endpoints. A 4096-pause
fixture checks every reverse query against the linear reference and asserts at most
14 partition comparisons using a test-only counter in the actual lookup. Existing
package validation tests remain intact and discover these tests in the regular lib
suite. No test has been executed, and no existing r8 PASS qualifies this change.
