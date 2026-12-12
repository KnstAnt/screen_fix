# P4 — frames owner checkpoint (partial WIP, statically accepted by point and plan owners)

Accepted input: P3 full. This checkpoint implements only the first connected P4 transition, not the complete migration.

## Connected production path

The existing verifier decodes and validates into a prepared `.part`. Existing synchronous repair uses the same verify/publish wrapper. Video keeps the old two-entry verifier owner bound, resolves all index rows together, and transfers the contiguous mixed prefix with all prepared media in one capacity-10 FIFO/drop-oldest packet. The receiving frames merge publishes canonical media through the old claim/rename path and writes rows itself through JournalFile. There is no second independently lossy rows hop. Lost unpublished packets leave the existing unverified `.part` state; Drop does no filesystem work. Only actually published media enters the returned inventory.

The merge retains one current packet per monitor and refills its exhausted iterator before comparing global RowKey. Opening and flush transports now have capacity10 and no acknowledgements. Rows whose opening has not yet arrived wait in the existing current packet; absent required boundary at final drain is an actual terminal error. Enqueue progress never certifies survival or readable prefix. Transport evictions produce counters only, not a new fatal overflow policy. Required final validation is unchanged.

JournalFile remains the only writer, with old buffered/OS flush intervals, local required requests and final OS flush. Returned journal and MonitorVideo counters describe received/written rows using the old repair::count_frame accounting. Capture/encoder diagnostics remain those of their owners. Canonical inventory is retained even if a later local write fails.

Abandon freezes the existing slot mark, limits queued receives to at most10, rejects entire packets crossing that cutoff and never adds a local packet queue. It tracks the actual released key per monitor and reconciles UndeliveredFrames after survivor drain. The immediate stall diagnostic reports cutoff and actual last-written slot, without claiming queued data was written.

## Static coverage and remaining work

Contract tests authored: cross-monitor RowKey order across packet boundaries; bounded abandon with a post-cutoff packet and actual delivered boundary; finite release pass with replenishing queued input; failed append does not count a written row; backlog does not disable the existing stalled-mark watchdog. A release pass has only the initial current-packet row budget, with refill solely to preserve the next RowKey. Row accounting runs after successful append. Transport loss is logged only in final aggregate counters. Existing ordinary closing fixture consumes bundled rows without changing behavioral assertions. Tests, builds, typechecks, formatters, benchmarks and application runs are prohibited and were not executed.

Still pending in P4: full verifier/capture/PNG event transports and ownership; prepared P3 journal correction connected to live and final paths; removal of synchronous history calls and old filesystem registration/index producers; full temporary journal cleanup and complete terminal review. Existing live registration and final correction remain connected in this checkpoint. P5 cleanup must not run against this partial transition. No architecture-complete or runtime-success claim.

## Acceptance and open architecture questions

Frozen code diff 35c34d4d4b10044b2ad9921207ea3a25f6d8e241b6e453d818ee446c988c72ba was statically accepted by point and plan owners. No runtime validation. Existing unpublished .part retention is preserved: there is no general .part cleanup/recovery implementation in this base (REL-3 remains deferred). Retained files must not be described as cleaned. The eventual cleanup policy for newly evicted prepared media and the exact bounded active-source metadata/results route to the history owner are open questions, immediately escalated before dependent changes. No current-only authorization substitute, per-frame request/reply, new registry or disk-I/O Drop was introduced.
