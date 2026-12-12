# screen_fix: simple event-driven architecture

Updated: 2026-12-07. Revision: 11 — source/permission facts travel with the frame; unreferenced video is removed only at Stop after all handlers exit.
Status: P0/P1/P2 statically accepted. P3 correction inputs statically accepted by point and plan owners; coherent live/final switch remains P4.
Baseline: screen_fix_joint_diagnostics_full_r4_20261206.zip.
This revision replaces the earlier elaborate handoff proposal. Original PDF and
production call sites retain their previous behavior until the coherent switch. Existing specification and accepted amendments govern
functionality, privacy, resource limits and data-loss policy.

## 1. Design rule

Use ordinary Rust threads, bounded channels and the existing processing algorithms.
Each handler owns its mutable state and bounded work queue. Communication is by typed
events and ordinary Rust move; immutable data may retain existing Arc references.
No Tokio, generic actor framework, custom handoff slots, credit system, operation ACK
protocol, lock-free mailbox or new recovery subsystem.

Do not add architectural mechanisms, extra threads or intermediate states beyond this
proposal without the user's explicit requirement or explicit approval. If an existing
contract needs more than a local change, describe that specific conflict and ask before
expanding the design. Reuse working code first.

## 2. Disk contents: latest user decision

The target writes only artifacts explicitly required by the specification for the
recording result. Preserve their existing names, schemas and readers. Requirements in
accepted amendments remain applicable; an implementation plan is not a requirement.
The original PDF is unchanged. This decision replaces the previous proposal's requirement
to preserve durable dependencies, READY files and the existing filesystem commit stages.

Required output categories are the manifest, video segments, PNG images, specified
stream journals, timing/frame indexes, cursor artifacts and other explicitly specified
package records. This is a category list, not permission to invent new sidecars. Before
implementation, map every retained concrete path to a specification clause. Existing
user-requested diagnostic output remains; it is not an authoritative state store.

Remove the internal filesystem database: DEPENDENCY.json, STATE.json, CURRENT, READY,
epoch/registration descriptors, per-frame and per-epoch link files, withdrawal markers,
dirty/work/pending/touched markers, private history snapshots and derived persistent
indexes that are not required output. Remove their pending variants, reads, replacements,
syncs and directory scans too. A directory name matching an output concept does not make
its internal contents required. Required output records must not be deleted with similarly
named internal metadata.

Do not replace these files with another database, spool, hidden sidecar or serialized cache.
The later explicit user exception retains the EXISTING temporary approval and PNG evidence
journals listed below; it does not permit a new stream or marker database. Filesystem existence/rename is no longer the message queue or the
state machine. Keep necessary status and relationships in the owning handler's fields.
The design removes filesystem registration as a subsystem; receiving a verified segment
and recording its required output metadata are ordinary handler operations.

### 2.1 Temporary files: explicit decisions

A temporary filename is not an exemption. First retain temporary output explicitly
mandated by the specification (REL-7 below). For other temporary files, keep one only where removing it substantially
complicates the implementation and increases resource cost. Reuse an existing mechanism;
do not create a new temporary-file framework.

| Kind | Target decision and reason |
| --- | --- |
| Active video segment .part | Keep the existing single streamed segment under construction. Encoding a whole segment in RAM costs segment-sized memory; writing it directly as a finished file would require partial-file handling in readers/recovery. Finalize and publish with existing rules (VID-7). |
| Corrected video segment | Keep the bounded replacement output of one existing repair job alongside its old segment until replacement verification succeeds; existing gap handling may produce several output segments. In-place rewriting risks destroying the verified original; avoiding temporary output requires segment-sized buffering or a more complex codec/publication scheme. Reuse existing encode/verify/replace functions. No directory of historical generations. |
| PNG under construction | Keep existing png.pending for the single active PNG encoder. For each admitted W×H extent, readback::image_bytes checks 4×W×H and the existing shared budget is (4 GPU +20 CPU +1) image-equivalents; the CPU pool already reserves 20 raw images. A compressed whole-PNG Vec is additional image-sized variable memory and would require another budget/reservation and failure path. Streaming the current output avoids that allocation and changes no encoder/publication algorithm. No universal numeric maximum extent or compressed size is claimed: size follows the admitted native extent and actual encoded output. One active temp, removed on existing publication/failure cleanup; no duplicate retained after publication. |
| Approval and PNG evidence journals | Keep raw/approval_native.jsonl and raw/image_provenance.jsonl through live correction, sealed repair and package finalization. At the end of each attempt, after owners exit and final checks/publication return, remove both if present. The fallback validates the native source in session time without creating raw/approval_evidence.jsonl. |
| Manifest temporary file | Keep: REL-7 explicitly requires each manifest write through a temporary file, FlushFileBuffers and MoveFileExW replacement. This is a specification requirement, not an exception justified by the size of the manifest. |
| Corrected required frames/stills journal | Keep one streamed replacement for an actual correction. Variable-length JSONL cannot generally be overwritten in place without shifting the remaining content and exposing partial changes; retaining the full replacement in RAM costs journal-sized memory. Reuse existing row transformation and file replacement. Ordinary recording remains append-only; do not rewrite to persist runtime status. |
| Other required index replacements | No blanket exception. Assess each concrete output under the same complexity/resource criterion or its explicit specification requirement. |
| .pending versions of removed internal metadata; filesystem claims; READY/CURRENT markers | Remove. Their parent mechanism is removed; atomic replacement of an unnecessary file is not a reason to keep it. |
| Existing source/resolved/start/end sort files for one correction | Explicitly permitted by the user after P3 review. Reuse the old 1024-record chunks and fan-in 16 for native source order, reconciliation output and its start/end order. Keep only during one received late-event correction (including current segment/PNG batches), then remove on success/error. Normalize native records directly into source-sort chunks, without an extra normalized snapshot. Their O(N) temporary disk use replaces the rejected nested repeated journal scans; sorting is O(N log N). Buffered flush suffices for these disposable files; no extra disk sync. |
| Other history snapshots/spilled indexes | Still removed. The specific sort exception does not restore allowed-run .idx, mapping.idx/bin, frame-group spool, per-image state, marker databases or historical generations. |
| Historical backup copies and redundant staging copies | Remove. Keep only the old valid result and the single replacement needed by an active publication; release the old version when no existing reader needs it. |

Kept temporary output must have one owner and a bounded concurrent count. Media temp
size follows its admitted extent/segment limits; corrected journals and the explicitly
permitted evidence journals grow with recorded history on disk, never as all-history RAM.
State the actual size/lifetime and cleanup; evidence cleanup is at attempt completion,
not unconditionally at correction/Stop. Required
partial-attempt recovery rules still apply. Do not retain temporary content as an
undocumented recovery database. No new periodic directory sweep is prescribed.

### 2.2 Late events: existing journals and existing correction

Use existing required journals to find affected media and the explicitly permitted existing
temporary approval/PNG evidence for facts absent from result records. Reuse current
normalization and interval/shared-use algorithms; no separate dependency store.

1. Determine the affected interval using existing event interpretation.
2. Stream the relevant existing required/evidence journals with existing readers to find
   affected recorded data. Do not load the complete history into memory.
3. Pass the affected data to the existing deletion/correction code. Reuse its current
   authorization, shared-PNG, video correction, publication and cleanup rules.

Change the lookup source, not the deletion algorithm. Do not invent a new deletion
service, repair protocol or reimplementation of working media processing. Preserve
allowed neighboring video frames, valid shared PNG uses and final full verification
through the existing mechanisms.

Keep only bounded current work in memory. Do not recreate the deleted file links as a
permanent all-history in-memory dependency graph. A late-event lookup may need to stream
older journal records; it happens for the received event, not for every frame/PNG or
through periodic full-history scans. Reuse only the explicitly permitted temporary source/
resolved sorts for one correction; no new persistent index or cache. Reuse existing
required indexes where useful, without making an additional index a prerequisite.

Owners update current runtime state on relevant events. Unchanged state causes no disk
write. Required journals retain their existing write/visibility ordering; removing the
service files is not a reason to add per-event disk flushes. Existing final verification
remains unchanged. Record the journal work in aggregate diagnostics to expose its actual
cost; do not promise constant-time lookup or invent a new search subsystem.

### 2.3 Reading a journal that is still being written

Reuse the existing journal writer and its Buffered/Os flush distinction. A successful
append/Entry::Data confirmation does not mean that BufWriter has flushed. A successful
message send does not mean the requested operation has run.

For a received correction, the writer finishes complete rows, performs or uses its
normal successful buffered flush, then identifies the readable prefix ending at a
complete row. An existing reader scans only that prefix. Use the existing operation
completion path and ordinary current-operation data; do not introduce a durable frontier
file, per-row ACKs, polling loop or global synchronization service. A request on another
channel must not be assumed to run after data still waiting in the data channel.

BufWriter::flush makes already accepted buffered writes available through the underlying
file; it is not a durability guarantee. No extra sync_all/FlushFileBuffers is needed just
to read. Keep REL-1/REL-7 durability points. Use the normal scheduled flush when its delay
is acceptable, or the existing buffered flush operation for the particular correction;
never add a physical-disk sync per frame or event.

The readable prefix covers only rows received by that writer. Pending media/jobs remain
with their existing owners and undergo existing authorization checks before publication.
Reaching the prefix end is not proof that all in-flight work has been examined. Retain
normal post-flush/new-data processing and final checks; do not treat an absent buffered
row as proof that no affected data exists. No recovery of an evicted channel message is
promised by this ordering.

### 2.4 Updating the required journal during recording

Use the existing media correction worker to prepare and verify corrected media. The
existing journal owner serializes the final journal update with its ordinary appends.
Before installing a correction of already published media, establish that its associated
old mapping rows have been locally handled by the publication/journal owner. Unpublished
bundles dropped before receipt create no media/mapping obligation. Existing ordered
publication and complete buffered-prefix checks still apply to actual published rows. Rows still queued at the producer or journal input are not
covered by a file flush. A published in-progress operation retains its bounded local state and existing terminal
errors; do not create an endless wait for rows of an evicted unpublished bundle or install
then allow independently queued old mappings to arrive.
Do not treat transport eviction as successful receipt. Use existing loss/error handling,
not retries or a new reliable-delivery protocol. Only then perform the journal update:

1. Stop appending to that journal, explicitly flush the buffer and close its writer.
2. Stream the CURRENT journal into one replacement, using existing row transformations
   and the current correction's frame mapping. Include all rows appended while media
   correction was running. Never install a copy made from the earlier lookup prefix.
3. Leave unrelated rows and their sequence identities intact; apply the established
   withdrawal/mapping changes only to affected rows. Retain existing summary/count
   reconciliation and append numbering rather than starting a new journal sequence.
4. Close readers/output, perform required output flushes and the existing MoveFileExW
   replacement, then reopen for append through the same owner. No other writer appends
   during this operation. Subsequent corrections use this updated journal and media.

Do not hold the journal writer stopped for video decoding/encoding. While the journal
itself is being rewritten, its bounded input can accumulate and, on overflow, drop oldest
under the agreed policy. A stalled I/O operation or long scan is an accepted limitation;
do not add threads or a second writer to hide it. Unwritten work remains subject to
existing owner-local limits and handling.

Reuse existing installation rules for verified media, actual timing, segment identities,
metadata updates and obsolete-file removal. Existing segment numbering/renumbering must
still prevent collision with concurrently recorded segments; removing private directories
does not authorize reusing their local names as final names. Do not copy unchanged media
merely to reconstruct the former private version tree.

File replacement is not an atomic transaction across multiple journals and media files.
Preserve existing error handling, Incomplete until final checks succeed, and Complete
publication last. If any step fails, do not report the correction or recording as complete.
No WAL, delta-journal schema, backup-version tree or new transaction/recovery subsystem.
The format of required output remains unchanged.

### 2.5 PNG publication and the boundary of code reuse

A PNG without its final journal row is a disk-publication case, not a GPU queue case.
The current PNG path can finish/publish an image before its requesting owner emits the
still row. Existing pending jobs and publication outcomes therefore remain under owner
control until their normal completion/error handling; file existence alone is not proof
that the journal side is complete. Do not replace removed intent files with a new
new persistent intent log or an unbounded in-memory registry. Reuse the explicitly
permitted temporary image_provenance journal for intent/publication facts.

Retain current handling of cancelled/failed writes, failed removal, shared image digests,
ordinary/elevated sources and successful images whose requesting slot later loses its
row. Preserve these facts using existing image_provenance, required records and bounded
current-operation state; the explicit temporary-journal exception resolves the old gap.
Dropping a reference bundle never automatically deletes an already published shared PNG. Preserve
existing final inventory reconciliation and verification.

Reuse existing capture/display authorization predicates, codec operations, actual output
timing verification, row transformation, shared-PNG decision rules and deletion/error
handling. Adapt their inputs/storage locally. The current top-level correction functions
cannot be reused unchanged because they directly read CURRENT/PROOF/DEPENDENCY and
other files being removed.

The old-to-new frame mapping is necessary data, not a requirement for mapping.idx/bin.
Keep the mapping for the bounded current segment/job in ordinary memory and consume it
when updating the required journal; do not accumulate mappings for the entire recording.
Select affected records using existing journal readers rather than rebuilding an all-frame
filesystem grouping for each correction. Preserve gaps and valid neighboring frames.
Do not introduce a generic storage abstraction, new correction service or rewritten codec.
Any remaining temporary computation files must satisfy section 2.1 individually; calling
an old function is not permission to recreate the removed filesystem database.

## 3. Execution placement

| Handler | Work |
| --- | --- |
| Capture/GPU per monitor | Existing native capture, prepare_capture, GPU context, selection and readback |
| Video per monitor | Existing encoding, mux and slot accounting |
| Verifier | Existing segment verification |
| History/metadata | One proposed dedicated thread: existing authorization/history algorithms over required records, allowed temporary evidence and bounded working state; no filesystem registration database |
| Live-video repair | Existing repair worker and codec algorithms |
| PNG | Existing encoding, file publication/deletion, provenance and inventory |
| Controller and journal writers | Existing lifecycle and ordered journal work |

Keep existing native thread-affinity and resource-release rules. Do not send GPU/COM
objects to arbitrary workers. No separate forwarding thread for every channel.

History processing advances on actual history changes and affected work. Publish reusable
readiness/results through ordinary events; do not introduce a request/reply exchange for
every video frame. Video/PNG use existing Pending/readiness semantics and continue other
eligible work, without rebuilding history synchronously as a fallback. No blocking ACK.

Keep one PNG publisher and existing codec algorithms. Actual PNG changes remain with
that owner. Reuse history predicates, shared-digest protection and per-occurrence checks.
If separating computation requires a new publication protocol, present that specific
issue rather than introducing a second publisher or silently weakening authorization.

## 4. Channels and local queues

Use channels of exactly 10 packets with non-waiting enqueue and drop-oldest overflow semantics.
This capacity applies to every migrated ordinary, important, request and result channel.
It does not change resource-return permits, native callback internals or coalesced wake signals
into lossy payload channels. Existing handler job counts and resource-pool limits remain unchanged.
A plain try_send that rejects the newly submitted message does not implement this
policy; the previous claim that a standard bounded channel alone is sufficient is
withdrawn. The user approved direct concurrent-queue 2.5.0 (already transitive in Cargo.lock):
bounded + force_push with existing Wake and local owner lifecycle. Swallow evicted payload
inside the endpoint and count it; no returned message or formal wait-free claim. This is
not permission for a generic queue framework, retry loop or new sender/receiver protocol.

Separate important and ordinary inputs may be used where already agreed; they are not
mandatory duplicated channels for every handler. Important events
include file readiness, revocation, completion, Stop and errors. Media traffic cannot
consume their capacity. Every input is FIFO: no in-channel sorting, priority promotion
or priority-based eviction. Separate channels do not establish an ordering between
their messages; journal operations still obey the local prerequisites in section 2.3.

Send without waiting. When full, discard the oldest queued message and admit the new
one. Apply this to every channel, including important events: there is no protected event
class or guaranteed delivery on overflow. Preserve FIFO order among surviving messages.
The channel does not return the discarded message to the caller, retry, wait for an
acknowledgement or write a synchronous log line. Count evictions and disconnections
separately. Overflow is abnormal overload/stall behavior, not normal flow control.

Data/resources use their existing release path; native release retains its required
thread affinity. Do not introduce heavy destructor work on capture or a new disposal
subsystem. Count the lost event separately from existing owner data-loss accounting.

Data and ALL associated journal rows/metadata travel as one bounded operation payload.
Apply this rule at EVERY later transfer after dequeue, not only the first capture channel.
Do not enqueue data and its rows/results on independently lossy routes. Eviction loses
that whole unpublished operation; it creates no obligation to wait for nonexistent mapping
rows. Existing rows/data with other valid shared uses are not deleted by this eviction.
A transport payload is not an atomic disk transaction. After a successful publication,
the receiving owner retains only its current bounded operation until existing local
completion/error handling; it does not recreate a reliable delivery queue or replay a
lost payload. Stage boundaries for video merge/publication need the concrete review below.

When runnable, a handler promptly drains events into its bounded local queue, then
processes work. Channel capacity is 10 packets; local queue and active-job limits remain
the old handler limits, in their original units. The channel capacity is not an allowance
to add 10 jobs to a handler or enlarge its queue. Existing GPU/RAM pool limits still apply
to resources retained anywhere. No exact equality with the old aggregate metadata RAM
budget is required. No unlimited intermediate queue. Local admission, priorities, eviction and loss
accounting follow the old contracts. IMG-3/IMG-7 and accepted still-buffer amendments
govern owner-side image selection/retention, not transport ordering. Preserve their
required behavior, shared-frame reuse and per-occurrence authorization inside the owner;
do not use them to justify a priority channel or preserve the current shared-mutex queue.

An OS call can prevent that particular thread from receiving until it returns. Separate
handlers isolate that delay; channels bound its backlog. Do not promise instantaneous
intake during blocking I/O or add threads just to make that claim true. The user explicitly
accepts this delay and the time needed to scan journals for a late event.

### 4.1 Concrete operation boundaries after dequeue

| Route | Indivisible current operation and receiving owner |
| --- | --- |
| Capture -> video | Existing Observation/frame lease and its capture provenance together; no separate metadata queue. Video creates logical slot outcomes locally using existing selectors. |
| Video -> verifier -> frames publication | Current closed segment media/verification result, summary and all its associated resolved rows together. Resolve the whole existing index into the already bounded Publication.staged first; use published_through to take a contiguous prefix INCLUDING interleaved nonencoded rows. Do not send an encoded-only index ahead of an earlier unresolved slot. Keep existing segment/verifier ownership until its complete payload can be handed off, no new registry. |
| Frames publication -> disk | Execute existing multi-monitor Merge within the existing frames journal owner, not a second lossy per-row hop. Its RowKey ordering remains local. This owner executes existing canonical media installation/bookkeeping before locally writing associated mappings. Keep current pending operation on local failure and use existing errors/Incomplete/final checks. No independent media/row queue after dequeue, no disk transaction guarantee. |
| Readback -> PNG -> still selection | Pixels/result with its CURRENT operation provenance/outcome. Preserve shared FrameWork, existing cancellation and IMG rules. A future slot attaching after Encoding is a separate reference operation with its own associated rows, not a retroactive member of an earlier message. Unknown future uses need not be bundled forever. |
| Still selection -> still rows -> journal | Each current before/seen half carries its own reference/outcome and row evidence. Existing bounded Reservation/Slot joins the received halves. Completed logical row travels with all its current file/seen_file references and metadata as one payload; no independent downstream data queue. Losing a reference operation does not delete a previously published shared PNG. |
| Correction -> publication/journal | One current replacement media result + affected row mapping/metadata; owner publishes media, updates CURRENT required journal, then cleans obsolete media locally. Neither queued result nor drop is completion. |
| Approval/PNG evidence | Existing owner appends the current operation's facts to the explicitly retained temporary journals; the sender does not independently enqueue its data and matching provenance to two channels. Existing current processing fields remain bounded. |

Moving existing Merge into the existing journal owner is an approved local placement
change, not an extra worker, framework or rewritten ordering algorithm. Other journal
owners remain single writers. Partial I/O failure still uses current error semantics.

The user resolved the remaining capacity choice: each channel holds at most 10 complete
operation payloads. A video payload contains at most the existing staged_slots logical
rows, not merely its encoded index. Existing active-segment, staged-slot and two-verifying
limits remain; moving a prefix does not clone it. Do not copy VERIFIER_QUEUE as another
handler allowance or reinterpret old lane_rows as a number of packets.

Every available handler drains its incoming messages into bounded owner storage and applies its existing admission and loss policy. A future frame, unfinished packet, pending permission or cross-monitor ordering constraint delays selection or release only. After a blocking OS call the handler resumes intake. Frames preserves one current RowKey head per monitor for ordered release while admitting waiting operations separately under the existing logical backlog limits. Channel eviction discards the oldest complete operation at capacity 10. Owner limits and drop accounting keep their existing units.

Metadata retention is finite for fixed format and monitor count; it need not equal the
old byte footprint. Media bytes follow the existing format/resource limits. No credits,
charge-lifetime extension, ACK or additional synchronization is introduced for this bound.

## 5. Important events, output and completion

A separate important channel isolates file readiness, revocation, completion, Stop and
errors from media traffic. It uses the same drop-oldest policy and gives no delivery
guarantee when full. Under normal load, owners promptly receive and service messages;
queue capacity absorbs bursts rather than hiding sustained overload.

The user's latest decision supersedes the earlier requirement to preserve every important
message across channel overflow. Do not add durable notifications, ACKs, resend, recovery
scans or retained-payload stores to reconstruct evicted events. Preserving delivery is
not a migration blocker. A lost event is genuinely lost; diagnostics must not imply it
was processed. There is no promise that a revoked source or Stop carried only in an
evicted event will be handled as though that event arrived.

This channel policy does not change owner-local admission, priority or data-disposal
contracts after receipt, and does not authorize deleting unrelated already saved output.
Existing error handling and full final validation remain; they must not be bypassed to
report success. Do not invent new failure/recovery behavior for overflow. If an event
was evicted, report the actual loss and observed outcome, rather than claiming normal
lossless behavior. Channels do not make a stalled handler runnable.

Publish actual output through the existing single file owner and minimal temporary-output
replacement described in section 2. A successful channel send is not a durable commit.
Preserve required journal/output flushes, final publication and failure handling, not
internal marker sequences. REL-1 journal flush and FlushFileBuffers requirements remain;
there is no per-dependency fsync because those files no longer exist. Internal runtime
state is not persisted merely to survive a crash; required partial-attempt recovery uses
specified output records and existing recovery rules.

For received events, preserve existing epoch closure, withdrawal and publication ordering.
A revision comparison alone is not an atomic authorization protocol. Existing checks remain;
this does not claim that they reconstruct an event lost before receipt.

When Stop is received, the existing shutdown path closes admission and drains accepted work under current rules. Keep observer closure,
evidence seal, final repair/validation, required cleanup and atomic Complete publication.
An empty channel does not certify completion. Existing normal Stop versus active repair,
suspend/session-end budgets and failure behavior remain.

## 6. Mutex scope

Remove application-level shared mutation when its state is moved completely to one
handler. Its state then becomes ordinary local fields. Do not replace locks mechanically
or share mutable objects behind event messages.

Keep existing lifecycle/native synchronization until an equally simple owner boundary
preserves its behavior. A project-wide mutex purge is not part of this proposal; adding
complex machinery to achieve it requires explicit user approval. Channels and OS APIs
may themselves synchronize internally.

## 7. Short, informative diagnostics

Keep existing useful formats; timing stages follow retained operations, not deleted file mechanisms. Do not emit per-frame success lines.
Log configuration once, state changes, the first technical cause, periodic aggregates
and final owner summaries. Aggregate repeated failures without losing their counts.

Required fields:

- Per channel: capacity, current/peak depth, submitted/received/evicted-oldest counts,
  first/last overflow time and disconnections; distinguish important and ordinary inputs.
  Classify evicted event kinds in bounded counters, without payload dumps or per-drop lines.
  Eviction counts refer to old messages, not the newly admitted message. Never equate
  transport event loss automatically with owner data drops.
- Per owner: current/peak queued and active work, oldest age, accepted/completed/failed
  work and existing data-drop reasons. Label unavailable or approximate values honestly.
- Timings: queue wait versus active processing; authorization/history, encode, verify,
  PNG correction and required output write/flush/replace. Explain nested timers.
- Disk work: output versus retained temporary bytes/files, current/peak temporary usage,
  required sync counts/time and cleanup failures. No per-marker stages after removal.
- Late-event processing: received event count, affected time range, journal records/bytes
  scanned and scan time, affected artifacts, existing correction/deletion outcomes.
  Separate journal lookup time from correction and output I/O; aggregate repeated work.
- Journal correction: readable-prefix boundary, rows scanned/changed/preserved, buffered
  flush time versus disk sync time, rewrite/replace time and error stage. Reuse existing
  summaries; no new diagnostic framework or per-row success messages.
- Shutdown: pending work and the last completed drain/seal/validation phase.

Collect final capture counters after finalization. Use NA/null rather than unmeasured
zero. Keep actual first errors and existing safe reporting. Diagnostic overflow must
have a separate count. Do not claim lossless output when the output device/process fails.
A separate asynchronous diagnostic sink is not introduced implicitly: if required to
remove the existing synchronous sink's stalls, propose that change separately.

## 8. Verification and minimal implementation order

1. Inventory retained output paths against specification clauses and classify every
   temporary path under section 2. Identify necessary data currently held only in removed
   files and map it to required records, the explicitly allowed existing temporary evidence
   journals or bounded runtime state.
2. Connect existing journal readers to existing correction with the readable-prefix and
   owner-serialized replacement rules in 2.3–2.5. Remove file-storage dependencies locally;
   preserve the existing media algorithms and current-operation bounds.
3. Implement FIFO/drop-oldest channels using a simple existing facility; keep owner-local
   data policies unchanged. Do not introduce delivery guarantees.
4. Fix synthetic fixture plumbing with existing APIs, including prepare_capture and
   final counters. Change tests tied to marker files into behavior-contract tests.
5. Replace internal disk bookkeeping with owner-local state and move heavy history work
   off video/PNG call paths. Remove associated I/O, scans and obsolete timing stages.
6. Remove only mutexes whose mutable state now has one owner. Retain the simple existing
   output encoding, verification, temporary publication and final validation mechanisms.

Required synthetic contracts: absence of forbidden auxiliary files throughout execution
(not just after cleanup); bounded RAM/job concurrency over growing history, separately measured growing evidence/journal bytes; old
owner priorities/drop behavior; full channels evict oldest and admit newest, including
important events; FIFO among survivors, bounded capacity, no sender wait/retry/returned
payload, truthful eviction counts and existing resource release; disconnection; received
late events found through existing journals and handled by existing correction; verified
file publication; shared-digest protection; Stop with pending work; preserved errors;
failure at temporary creation/write/verification/replacement with no false Complete.
Check readable-prefix boundaries with buffered/unreceived rows; preserve rows appended
during media correction and sequence numbering after reopen; include old-mapping rows
still queued at the producer/writer when correction starts, and verify installation does
not precede their ordered handling. Repeated correction must
use current mappings. Cover PNG published before its still row, cancellation, shared
digests and failed removal. No tests may require removed markers or obsolete timing phases.
Check unchanged history/state causes no redundant storage operations. Tests assert
observable outcomes, not exact internal phase counts or minimum delays. Keep full final
verification; realistic capture performance remains manual testing.

Expected improvement is elimination of per-dependency filesystem work, unchanged-state
rewrites and their syncs, plus isolation of heavy computation. This does not eliminate
necessary media I/O/repair or prove throughput: compare existing before/after metrics.
Journal-based lookup and drop-oldest behavior are now design decisions, not unresolved
architecture questions. Their integration and performance still require implementation
verification; this document does not claim runtime equivalence or lossless overload.

Static review confirms intended preservation, not runtime equivalence. This revision is
documentation only; the working tree also contains the separately accepted P1 test fixture
changes. No production change, build, test or benchmark was made by this revision. Implementation checks do not authorize adding new generic infrastructure.

### 8.1 Preservation scope

Preserved: capture/GPU affinity, codecs, interval and provenance checks, source distinctions,
owner-side image/data policies, shared-image reuse, actual-timing correction, required
output formats, error causes, final observer closure, full validation and Complete last.
Intentionally changed by the user: channel overflow evicts oldest even for important
events; data and associated rows drop together at each transfer; no transport priorities;
internal marker databases and their I/O are removed, with only the explicitly permitted
existing temporary evidence journals retained until attempt completion.
Do not describe overload behavior as identical to the former delivery/retry scheme.
This document specifies preservation; static review alone does not demonstrate runtime
non-regression. Implementation was authorized separately by the user; build/typecheck/formatter/tests/app/benchmark
execution remains prohibited. This revision does not authorize extra mechanisms.

## 9. Reference basis

- Rust buffered output and explicit flush: https://doc.rust-lang.org/std/io/struct.BufWriter.html
- Rust disk synchronization: https://doc.rust-lang.org/std/fs/struct.File.html#method.sync_all
- Windows file caching: https://learn.microsoft.com/en-us/windows/win32/fileio/file-caching
- Existing Windows replacement operation: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw
- Bounded Rust channels: https://doc.rust-lang.org/std/sync/mpsc/struct.SyncSender.html
- Optional multi-channel selection: https://docs.rs/crossbeam-channel/latest/crossbeam_channel/
- Media queue/thread boundaries: https://gstreamer.freedesktop.org/documentation/coreelements/queue.html
- GPU context ownership: https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro

The journal ordering above is an application-specific design using these documented
primitives, not a guarantee supplied by a library. These references support the
ownership/pipeline pattern, not a selected channel backend.
A bounded channel API alone does not establish drop-oldest semantics. The references do
not prove application-specific authorization, durability or behavior under event loss.

## Subsequent explicit decisions — frame facts and retained media

Source and permission information travels together with the frame from the first
necessary hop, then with the associated operation and all related rows. The proposed
asynchronous source-proof batch query/reply was NOT approved and must not be added.
Reuse existing capture admission, source timestamps/bounds and coverage facts; distinguish
these from the old algorithm's decision after later evidence. Carrying admission facts
is not permission to silently replace historical predicates with an unconditional grant.

During recording, eviction leaves its video files as they are: no per-drop deletion,
registry, acknowledgement or retry. At Stop, after all capture, codec, verifier, PNG,
frames and correction handlers have actually exited, reuse the final Frames journal
scan and existing physical inventory to remove canonical video files without final
journal references, including `.mp4.part`. A deadline is not proof of handler exit.

Read and validate the complete Frames journal and its summary before classifying files.
Scalar mappings and media fragments both count as references. Missing descriptors,
malformed/truncated evidence and missing/corrupt referenced files remain errors; do not
turn them into an empty reference set. The shared physical inventory validates all
referenced extents before removing any proven orphan in its one directory pass. Unknown
names/nonregular entries remain errors and are not deleted. Removal is not an all-files
transaction; a proven orphan removed before another physical error is not restored.

A genuine pre-admission attempt with no Frames, slots, encoded media, segment entries
or physical video has nothing to clean; this exception cannot bypass Recorded validation
or overwrite an earlier failure cause. Existing full final validation and Complete-last
remain. This final orphan cleanup does not cancel the separate existing late-event
privacy correction during recording. No new live sweep, cleaner thread or I/O in Drop.

## Receiver lifetime of delivered prohibitions

Video receives frames, scoped prohibitions and releases through its existing event route. Each frame carries its source and admission facts. Standard WGC capture reads SystemRelativeTime and converts it to session time. The recorder sets source_uncertainty_us to None, which capture_bounds interprets as zero. Use the resulting source timestamp directly with the existing permission predicate and its boundary conventions. Queue latency changes arrival time only. Frame rate supplies no tolerance. Keep existing explicitly supplied bounds for inputs that already carry them.

On a delivered prohibition, retain its effective scope and start and check affected work at each stage, including pending frames, the selected candidate, repeat sources and PNG requests that reuse a source. Release closes the interval at its effective event time. Check later arrivals against retained intervals using their original capture timestamps. Apply existing journal correction to affected published data, including rows published after an earlier correction pass.

Merge overlapping or touching intervals for the same scope and admission when their union preserves the existing predicate. Bridge a gap only when no admissible source can occupy it. A short gap between WGC events can contain a valid frame even when shorter than one nominal frame period.

Discard a closed interval when affected held sources have been excluded and no still-eligible source can fall inside it. In video the advancing slot start rejects older newly arriving frames. Apply the same rule to PNG using the lifetime of pending requests and reusable sources. Permanent admission closure permits retirement once its retained work is released. Use existing owner limits and retirement points to keep storage bounded. A stalled handler uses data progress to determine expiry.

The recorder elevated input FIFO holds 2048 whole packets and the journal writer FIFO holds 256. Elevated input eviction is silent. The journal writer drains available packets into bounded local storage before disk work. On eviction, the journal ingress retains the displaced rows’ overflow counts and attached loss evidence for a subsequent gap row or close.

Ordinary Windows input uses a 2048-slot evidence ring (mapping layout 4). Before dispatch the recorder drains up to one full ring into its local FIFO. The ordinary helper and recorder must use the same mapping layout.

Elevated input egress collects a full 2048-record transport batch before individual scoped pipe writes. The recorder admits up to 2048 records before selector dispatch, including on Stop. Its bounded local FIFO retains the newest 2048 while dispatch is deferred.

A native collection pass can supply 512 Raw Input records plus 512 from each of the keyboard and pointer hooks. The 2048-slot transport covers these 1536 newly collected records in an empty queue. Deferred losses and earlier unconsumed records can still contribute to overflow.

Ordinary WGC frames carry capture identity, admission and original time bounds. They have no approval generation or positive per-frame proof. Ordinary capture proceeds directly in an active ordinary admission and excludes delivered prohibitions by source time. An elevated capture retains its visit and generation. A later prohibition can withdraw an ordinary picture even after publication. Within an admitted ordinary epoch, absence of any policy observation does not itself constitute a prohibition.

A stalled monitor may retain its reachable suffix of closed prohibitions until source progress resumes. For times preceding that suffix, retained video repeat/candidate sources, selectable native stills and live RAM buffers determine whether an interval is still needed. The RAM buffer carries its capture bounds until its existing owner releases it, including FIFO residence and PNG disk work. Keep the grant immediately preceding each still-queryable lower bound so a reordered loss can end before a surviving source. Use the recording clock origin for live comparison, and keep the original QPC in the evidence journal.

Each new raw foreground transition carries prohibited, the boolean returned by the same policy update that applies the notice. This is a transition fact; it has no frame ID or per-frame permission. A false transition leaves previous prohibitions in force. A true transition starts a prohibition and cannot be undone by another observation of the previous grant. Older raw records without the field keep the legacy reconciliation behavior.

Eviction from the Context metadata inbox drops the oldest notice and counts the loss for Context. The foreground observer has already processed that notice. Inbox eviction does not open a media prohibition or interrupt the ordinary foreground observation.

Overflow of the native Windows notice FIFO before observer delivery drops the oldest pending notice and admits the new one. Context accounts for the displaced receipt. Queue overflow alone creates no media prohibition, evidence barrier, or retrospective correction.

### Individual frame withdrawal after cleanup (2026-12-08)

Schedule individual frame-mark cleanup once per minute. At each sweep remove marks captured strictly before current session time minus 60 seconds and retain that cutoff. Ignore an individual withdrawal received afterwards if its capture timestamp is strictly below that cutoff, including a repeat for an identity already removed. At equality the ordinary withdrawal path applies. An ignored withdrawal does not advance the capture revision or wake the media owners. Closed prohibition intervals retain their consumer-lifetime release rule. Final authorization still uses the sealed history.
