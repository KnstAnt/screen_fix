# screen_fix: migration to the agreed event-driven architecture

Date: 2026-12-07. Revision: 7. Status: P0/P1/P2 statically accepted; P3 correction-input preparation statically accepted; next P4.
Target: SCREEN_FIX_EVENT_DRIVEN_ARCHITECTURE_PROPOSAL_20261206.md, revision 11.
Baseline: screen_fix_joint_diagnostics_full_r4_20261206.zip.
Baseline SHA-256: 5741f489992eefa9290af8bb0fc2caaa5570ac402de95e1033358b66135150ce.
Paths below are relative to the project root. Original PDF is unchanged. P2 prepares local production operations without switching live routes. The working tree includes the separately
statically accepted P1 changes to existing test fixtures; they have not been executed. No build, test, formatter or application run is
permitted without a subsequent user instruction allowing execution.

## 1. Scope and rules

Reuse working algorithms and owners. Change transport, placement and internal storage;
do not rewrite capture, codecs, correction semantics or package formats. The latest user
channel policy intentionally replaces former delivery/retry behavior: FIFO channels of 10 packets each,
drop oldest on Full (including important messages), no returned message, blocking send,
retry or delivery ACK. Channel eviction remains distinct from owner-side data disposal.
IMG-3/IMG-7 and accepted shared-buffer policies remain owner rules, not channel priorities.

Retain only specified result files and individually justified temporary output under
architecture section 2.1. Remove internal file databases, not just their final remnants.
No replacement database, hidden log, persistent dependency index, all-history RAM graph,
WAL, generic storage trait, actor framework, scheduler, recovery protocol or extra worker
beyond the target architecture. The user explicitly permits the existing temporary
approval_native/image_provenance journals until attempt completion;
retain their needed facts without changing result schemas or reviving marker databases. No Tokio. Bounded OS stalls and journal scan time are
accepted; do not add threads or protocols to conceal them.

Current tree v8 replaces the historical separate-critic organization: each stage ends
with a scoped diff reviewed by its point owner and accepted by its plan owner: intended result, preserved
contracts, necessity of changes, no unrelated edits. Static acceptance and runtime
acceptance are separate. A missing runtime check is recorded as not run, never PASS.
Fix review findings before switching the affected production path. If a necessary change
exceeds the agreed architecture, describe that specific issue to the user before adding it.

## 2. Reuse map

| Existing code | Preserve | Adapt/remove |
| --- | --- | --- |
| platform/windows.rs, monitor.rs, stills/work.rs | Native startup, capture ownership, prepare_capture, GPU/readback lifetime and shared-buffer limits | Only endpoint wiring needed by migration |
| platform/windows/video.rs, slots.rs, video/frames.rs | Sampling, timestamps, slot outcomes, actual timing, segment verification, multi-monitor ordered frame merge | Synchronous register_video call, send/retry paths, ownership of mutable queue state |
| platform/windows/repair_video.rs and repair_video/timing.rs | Decoder/encoder and actual-container timing checks | Input/output plumbing only when required |
| platform/windows/repair.rs | Interval predicates, retained-frame logic, stage_run/publish_run, row transformation, shared-PNG rules, cleanup and first-error behavior | Concrete disk-backed History/Mapping/ImageDecisions inputs, whole-package staging and private-path assumptions |
| platform/windows/live_repair.rs and live_repair/* | Late-event interpretation, ordinary/elevated distinctions, Pending versus rejection, current correction sequencing | CURRENT/PROOF/READY/DEPENDENCY, registration descriptors, filesystem claims/links, cached disk snapshots and their I/O |
| package/revocation/{rows,timeline,history,domains,mapping,incremental,journal}.rs | Parsing, timestamp/interval logic, existing decision semantics and required journal reading | Non-required index/spill/mapping storage; evaluate live AND final callers before deletion |
| platform/windows/still_png.rs; stills/{work,slot}.rs | PNG encoder, digest/reuse, burst/rate rules, cancellation, publication outcomes and failed-removal handling | Producer-side shared mutable job queue; intent/state sidecars; move owner policy decisions to owner |
| package/journal.rs; video/frames.rs | Row schemas, sequence and merge ordering, loss/error accounting, Buffered/Os flush distinction | Local readable-prefix and serialized rewrite operations; FIFO endpoint integration |
| package/{manifest,reader,verify}.rs; controller/session code | Required inventories, full final verification, ordinary/elevated lifecycle, Stop and Complete-last rules | References to removed private artifacts; no weakened checks |
| video_diagnostics.rs, devlog.rs and existing perf tests | Concise useful counters, first technical causes, baseline workload and timing measurements | Deleted-file timing assertions and redundant instrumentation; no new logger framework |

File names in this table are locations to inspect, not authorization to rewrite whole
modules. A helper may be deleted only after all production and finalization callers are
removed or locally adapted; being unused after a partial migration is not sufficient.

## 3. Ordered stages

Dependencies: P0 -> P1 -> P2 -> P3 -> P4 -> P5 -> P6.
P2/P3 prepare local capabilities; the live/final switch is coordinated in P4. Do not
publish an intermediate archive as a completed migration while one active caller still
requires files another path stopped writing. No permanent dual backend or runtime switch.

### P0. Record exact boundaries and file decisions

Work: trace one video segment and one PNG from capture through required journal and
final verification. List concrete retained output paths with their specification clauses;
classify each temporary file by size, lifetime, owner and cost of removal. Carry forward
approved exceptions (active/repaired media, corrected required journals, REL-7 manifest).
PNG streaming temp decision is resolved in architecture §2.1 using actual extent budgets;
assess remaining sort files individually. No universal maximum image extent is invented.

Map needed fields to required records, explicitly permitted existing temporary evidence
journals or bounded current-operation state. B1/B2/B3 from the first P0 WIP are resolved
by user decisions, not by removing facts or adding result-schema fields. Include PNG intent/publication, elevated successful
images whose requesting row is lost, failed removal and shared digest decisions. The
agreed journals are the lookup source; do not reopen selection of a dependency database.

Identify the actual ordered path: video::apply_verdict currently calls register_video
before resolve_all; Frames::request_flush(last) waits for merge progress, but queueing a
flush does not prove its completion. Lane marks describe production/enqueue progress,
not durable or necessarily read-visible data. Name the existing progress/flush result
used at each boundary; specify how evicted/unreceived rows cannot be counted as handled.

Use the approved concurrent-queue 2.5.0 direct dependency with existing Wake/local
lifecycle; no generic framework. Map every migrated
route: producer, consumer, capacity, payload ownership/release, current completion/error
handling. Include probe/reconfigure, verifier results, PNG outcomes, journal control,
Stop and error routes, not only media inputs. Ordinary send completion never certifies
handling. Data plus all related rows/metadata form one payload at each later hop too; never
re-split after dequeue. Check source/resource release and published versus unpublished state.

Exit: exact reuse/file/route checklist and bounded per-job mapping scope. Every removed
field has a functional disposition; no new feature or blanket temporary-file exemption.

### P1. Repair and preserve the contract test baseline

Locations: monitor/integration_tests/joint.rs, live_repair/tests.rs and tests/performance.rs,
repair_groups_tests.rs, existing revocation/journal/still tests.

Plan local fixture corrections using existing APIs: prepare_capture, actual resource
release and final counters after owner completion. Keep the existing reproducible load
sizes and generated-event schedule so before/after metrics are comparable. Remove
assertions requiring particular marker files, internal timing stage counts or exactly one
loop iteration. Preserve their functional intent through outcomes and complete mappings.

Add the scenarios in section 4 alongside the stage implementing each behavior; this is
not a separate testing framework. Correct fixture lifecycle before attributing pool
exhaustion or absent media to production performance. Do not rebuild a synthetic recorder.

Exit: reviewable test specifications/fixture diff and baseline metrics marked by origin
(user run versus not run). Test execution remains prohibited until explicitly permitted.

### P2. Prepare local transport and journal operations

Locations: package/journal.rs, video/frames.rs, existing endpoint code.

Use the approved 10-packet capacity on every migrated channel and retain existing
handler queue/active-job limits. No exact old aggregate metadata RAM equality or extra
synchronization is required. Reuse staged
resolved-prefix formation and local Merge at the frames writer; do not retain a second
lossy rows hop. PNG bundles cover the current operation; later attached uses are distinct
reference+row operations and never trigger automatic deletion of a shared published PNG.

Prepare local endpoints using the approved concurrent-queue facility, capacity 10
and eviction counters; retain
survivor order and current resource-release paths. Do not activate them against call
sites that still rely on returned messages, retry or guaranteed receipt. No caller ACK
or resend. Preserve ownership/affinity of native resources when evicting payloads.

Locally extend the existing journal owner to identify a complete readable prefix AFTER
a successful buffered flush. Reuse normal flush scheduling or the existing flush request
for the specific correction; no new per-event sync_all. A command in the important input
does not overtake its required data merely by existing in another channel.

Prepare journal-owner replacement: stop append, flush/close, stream the CURRENT journal
with existing row transformation, preserve unrelated rows/sequence identities, required
flush/replace, reopen append with consistent summaries. No second writer, delta format
or whole-journal RAM buffer. This operation is not activated until P3/P4 provide the
correct bounded mapping and closed-segment prefix prerequisite.

Exit: local operation contracts and reviewed failure paths. Flush visibility, queued
rows and physical durability are distinguished. Existing production behavior remains
connected until the complete bundled path is ready; no long-lived compatibility layer.

### P3. Adapt correction inputs while retaining the algorithms

Locations: repair.rs, repair_groups.rs, live_repair/*, package/revocation/*.

Use existing journal readers to find data affected by a received late event. Read only
complete visible records; maintain bounded working data for the current segment/job.
Reuse existing source/resolved/start/end sort files only for this correction, as explicitly
approved. Normalization feeds the old chunk sorter directly. One source order is shared
by the correction; one admission's resolved order encloses its bounded segment/PNG batches.
Remove the temporary directories at the end of their scope, including errors. No persistent
allowed-run index is built. Keep only complete allowed runs containing bounded job seeds,
not all runs in a time window; original capture/display and post-encode bounds share them.
PNG scans domains in validated increasing order, retains the old two decision bits and
checks expected/covered capture-use counts before deleting any digest. Fixed readable
prefixes and the unchanged bounded current-operation/withdrawal view define that traversal.
Unknown admissions and any failed scan are errors, never evidence to delete.
Reuse capture/display predicates, time conversion, uncertainty and ordinary/elevated
rules. Separate those computations from file-backed History/Mapping storage with local
parameters/fields, not a generic backend abstraction.

Retain stage_run/publish_run, codec/container checks and existing row transformations.
Replace per-job mapping.idx/bin with bounded current-operation data. Avoid all-history
FrameGroups spooling for a scoped correction; preserve segment picture order and the
existing final full verification. No all-history Vec/map is an acceptable substitute.

Adapt PNG affected-use lookup and existing shared-digest reduction/deletion to required
journal records and owner-held unfinished operations. Preserve file reuse across valid
uses and failed-removal/source distinctions. Remove no intent fact merely because its
old sidecar will disappear. Do not recreate per-occurrence state files.

Exit: all computations used by live and final correction have identified file-free inputs
or a specifically justified temporary-output exception. Existing decisions on equivalent
input remain the oracle; no codec/deletion algorithm replacement or new repair service.

### P4. Switch the existing owners as one coherent path

Locations: windows.rs startup/lifecycle, video.rs, video/frames.rs, still_png.rs,
live_repair.rs, context/frame_policy.rs, package/journal.rs, repair.rs.

Wire the agreed handlers and FIFO inputs. Reuse existing capture, video, verifier, PNG
and live-repair threads; move history computation to the already proposed history/
metadata owner, reading the explicitly retained temporary evidence journals. No additional forwarding or logging worker. Move producer-mutated job
state to the actual owner; preserve owner-side IMG rules, dedup and promotion semantics
where required, without prioritizing channel messages. Channels hold at most 10 packets;
handler queue/active-job counts and shared native/GPU/RAM resource pools retain their
existing limits. The frames head becomes the current payload iterator, not an extra
packet queue; preserve ordered bounded abandonment drain (P0 boundaries §10).

Switch journal lookup, video correction, PNG correction and finalization consumers
coherently. Remove synchronous history construction/register_video from video/PNG paths.
Reuse current Pending/readiness handling; no per-frame request/reply or heavy fallback.

Installation ordering is mandatory:

1. Bundled transfer excludes independent data/row loss at every hop. An unpublished
   evicted bundle creates no mapping obligation. For already published data, existing
   local publication/merge accounting establishes that all associated old mapping rows
   are handled by the publication/journal owner; published pending work uses bounded
   current-operation state and existing terminal errors, not a delivery guarantee. Buffered,
   producer-queued and writer-queued are distinct. Full/eviction never certifies receipt.
2. Prepare/verify bounded corrected media through the old algorithms without stopping
   journal appends for decode/encode. Retain old media until safe installation. Reuse
   existing segment ID assignment/renumbering and coordinate with current recording so
   repaired and newly recorded segments cannot acquire the same final identity.
3. Publish the verified replacement media under their non-colliding canonical identities,
   using the existing installation operations. Retain the old referenced media. As in
   repair::install, a rewritten journal must never point to replacement media that has
   not yet been installed.
4. The journal owner applies P2 to the CURRENT journal, including rows appended during
   correction. Only affected references change. No old snapshot replaces the new tail.
5. Only after successful journal replacement and required metadata accounting, remove
   obsolete media through existing cleanup/error handling. Subsequent corrections use
   current media/mappings. No private version tree remains. On partial failure retain
   the existing error/Incomplete behavior; do not reverse this installation order.

A channel-evicted command or result is not replayed or silently treated as completed.
Retain existing handling of unresolved work/errors and truthful final validation; do not
invent a new recovery policy. Do not wait forever on a removed row as if reliable delivery
were promised, and do not bypass the prefix prerequisite to force progress. Any concrete
case without an existing terminal path is raised before switching that route.

PNG file existence alone is not a completed journal outcome. Keep existing pending-job,
cancellation and final inventory paths through the switch, including successful elevated
images whose requesting logical row is lost. No unbounded pending-publication registry.

Exit: one production path for normal capture, late correction, PNG and Stop. No successful
path needs the removed marker database; no dual write. Full final checking and observation
closure still run. WIP checkpoints before this exit must be labelled incomplete.

### P5. Remove obsolete storage and simplify diagnostics

Delete producers AND consumers of internal dependency/link/state/registration/withdrawal
files, private version staging and obsolete derived indexes. Include final correction,
readers, verifier assumptions, cleanup and test fixtures; renaming files is not removal.
Remove associated syncs, replacement helpers, directory traversals and stale branches.
Preserve required journal/output durability and justified temporary output, specifically
the user-authorized existing evidence journals until attempt completion. Do not delete
them at Stop or after each correction while readers/final validation still need them.

Remove mutexes only where their mutable state now belongs to a single handler. Reuse
existing native/lifecycle primitives; do not add complex machinery for a cosmetic purge.
Keep required source checks and final validation even if they look similar to admission.

Update existing diagnostics with FIFO eviction counts, owner backlog/current job,
readable prefix, journal scan/rewrite versus encode/write/sync time, first technical error
and final outcomes. Remove obsolete marker-phase timers. No per-frame/per-row success
lines, fake zero measurements, binary dumps or new telemetry subsystem. Counters after
finalization must describe completed work rather than a pre-finish snapshot.

Exit: exact output/temporary-file allowlist; forbidden files absent throughout execution,
not merely after cleanup; no orphan code or disabled warnings hiding missed integration.
Point/plan owners review all changed files and the cumulative diff against R4 under tree v8.

### P6. Verify, document and deliver

Prepare focused synthetic runs from section 4 and compare with the corrected baseline
using identical inputs/environment. Agent execution remains separately prohibited;
provide the user with the existing run commands and consume their results. Do not add a
new runner solely for this migration. Keep Windows/manual recording as separate acceptance.

Update current architecture, schema/behavior amendments and test instructions to match
actual implementation; keep the original PDF unchanged. Remove stale statements about
priority channels, guaranteed control delivery, marker storage and mandatory internal
phase names. Do not mark the proposal implemented before P4/P5 are complete.

Deliver full source/docs archive and a cumulative delta relative to the named baseline
in the project fixes folder. Include changed/deleted file list, baseline/archive hashes,
owner review result and exact verification status. Preserve unchanged-file metadata; refresh
modified-file timestamps and archive entries. Account for deletions explicitly so overlay
extraction cannot silently retain obsolete source files. No generated build outputs.

Exit: reviewed complete diff and reproducible package. Runtime unverified remains clearly
labelled if the user has not supplied/authorized execution. No claimed performance gain
or non-regression solely from static review.

## 4. Contract and metric checklist

| Check | Required result |
| --- | --- |
| Bundled overflow at every hop, before and after dequeue | Unpublished data and ALL associated rows/metadata lost together; no independent downstream row route; published shared PNG retained; no reliable-delivery/atomic-files promise |
| FIFO/overflow at capacity 10, ordinary/important inputs | Oldest evicted, newest admitted, survivor order retained, bounded memory, no send wait/retry/returned payload; loss counters truthful |
| Buffered and queued journal rows | Reader sees only a completed flushed prefix; evicted/unreceived data is not certified; no per-row disk sync |
| Correction while append continues | New tail preserved; no stale old-mapping rows append after installation; sequence/summary and final file identities agree |
| Received late event with repeated correction | Existing journal lookup selects affected data, existing correction preserves valid neighbors and absolute-time gaps, subsequent pass uses current output |
| PNG shared/unfinished/failed publication | Valid shared use retained; invalid use removed under old rules; no unaccounted loss of owner-held pending work, false publication or changed elevated failed-removal semantics |
| Existing still burst and GPU lifecycle | prepare_capture/release used, old shared GPU/RAM limits and owner disposal rules preserved; no extra copies or unbounded job state |
| Stop/pause/close and errors | Existing normal/repair distinction, accepted-tail handling, source closure, error cause and Complete-last; received versus evicted control messages distinguished |
| Create/write/flush/replace/reopen/remove failure | No false successful correction or Complete; prior valid output preserved as far as existing rules require; explicit actual error |
| Output footprint | Only required result files and specifically justified temporary output, also during live/final correction; no auxiliary database under new names |
| Sustained/long-history synthetic load | Bounded working memory, pending work and temporary concurrency; journal reads attributable to actual events, not per-frame rebuilding |

Keep the original registration/PNG/joint workload scales where meaningful, but measure
observable work instead of requiring a deleted registration phase. Compare offered/
received/evicted events, owner losses, video output, PNG output, peak RAM/GPU retention,
queue age, journal bytes scanned/rewritten, temporary bytes and output sync time. Separate
fixture misses and real owner losses. Distinguish fewer internal writes from unchanged
required output completeness. No hardcoded minimum duration is a contract test.

## 5. Status and review record

P1: existing fixture/test changes statically accepted; no run, no measured performance claim.
P0: the user approved 10 packets per channel and unchanged handler limits, without
additional synchronization. Former equal-total-RAM/capacity-1 proposals are superseded.
Updated routes and bounded current-payload semantics statically accepted by point and plan owners.
P2: local capacity-10 transport and complete-prefix/current-journal rewrite statically accepted by point and plan owners; live call-site activation remains P4.
P3: user permitted existing one-operation source/resolved/start/end temporary sorting. Source-prefix ordering, bounded seeded permissions and per-admission PNG reduction prepared; full P3 statically accepted by point and plan owners. Live/final switch remains P4.
P4: frames handoff and retained-parts checkpoints accepted; final Stop cleanup statically accepted by point and plan owners. Coherent source/history/PNG switch remains incomplete. P5/P6 pending; execution prohibition remains.
Current hierarchy uses point/plan owner reviews, no separate critic.

Historical plan-only critic record (revision 1):

Critic review: accepted after correction, 2026-12-06. The reviewer found that the draft
P4 journal/media installation order differed from existing repair::install. P4 now
explicitly installs verified canonical media first, updates the current journal second,
and removes obsolete files last. The critic rechecked this correction and reported no
remaining blockers in the reviewed plan. This is static plan acceptance only, not a
runtime result or permission to add mechanisms beyond the agreed architecture.

## Subsequent P4 decisions

Carry existing source/permission facts with the frame and associated payload through
every hop; do not implement the proposed async source-proof batch query/reply. Preserve
late-evidence predicates. Eviction itself leaves media on disk. The later explicit user
Stop decision supersedes permanent retention: after all using handlers actually exit,
reuse the final journal scan and physical inventory to remove video files without final
journal references, including canonical `.mp4.part`; never clean on live overflow.
Validate complete reference evidence/descriptors and all referenced extents before any
removal. Preserve failure/cancel semantics and full final validation. Unknown physical
names remain errors, not deletion targets. No registry, cleaner thread, new sync or Drop I/O.
Existing privacy correction during recording is separate and remains required.
The frames checkpoint is accepted PARTIAL WIP; coherent source/history/PNG remains incomplete.

## Remaining P4 sequence and acceptance

Execution is paused by user instruction. Resume only on explicit instruction, from the latest verified checkpoint with one writer.

The 42 route groups define static review coverage. Close a conforming route by inspecting its existing producer, consumer, ordering and overflow behavior. Change code only for a specific unmet r11 contract. Reuse the current owner, thread, event path and algorithms. Go directly to the target handoff; modify an intermediate legacy mechanism only when a verified dependency prevents the direct switch. Preserve accepted work.

Before adding a FIFO, identify the producer, consumer and required ordering or eviction behavior that the existing input cannot provide. Distinguish a replacement for an existing channel or mutex queue from an additional input. A distinct event type alone does not require another channel. For Frames, assess flush and prepared correction delivery against these criteria before changing either. Introduce a thread only for an explicitly approved architectural responsibility. Use the existing review and STATE for findings.

1. Trace the 42 route groups in SCREEN_FIX_CHANNEL_INGRESS_AUDIT_20261207.md. Separate immediate intake and bounded owner admission from selection, ordered release and OS work. Verify Video, Frames, Stills commands/saves and per-slot completions first. Preserve old admission limits, drop outcomes and counters.
2. Carry source and permission facts with each frame. Deliver prohibitions and releases through the existing video event route. Apply revision 11 to Video and PNG. Compare standard WGC frames by their source timestamp, including frames delivered after release. Verify pruning against the video slot start and actual PNG request/source lifetime. Check bounded retention under delayed processing.
3. Add static-reviewable contracts for a queued frame, a repeated source, a PNG reuse request, an old frame arriving after release and a row published after a correction pass. Exercise exact interval boundaries, coalescing of overlapping bans, a permitted WGC frame in a short gap, permanent admission closure and a future frame followed by a prohibition in the same ingress batch. Preserve applicable tests for explicitly supplied uncertainty and the existing overflow policy.
4. Complete coherent live/final switching before P5 removes obsolete paths. The accepted Stop cleanup remains after all handlers exit. P6 retains full final validation. These are implementation and static review tasks. P4 remains partial.

Elevated input decision (supersedes the pending loss-order question): the recorder-side elevated input reader uses 2048 FIFO slots. On overflow, discard the oldest item and admit the new one. No replay, synthetic gap, resync or certificate adjustment is triggered by that eviction. Received native loss records and malformed input retain their existing handling. Other routes keep their current capacities.

The recorder elevated input FIFO holds 2048 whole packets and the journal writer FIFO holds 256. Elevated input eviction is silent. The journal writer drains available packets into bounded local storage before disk work. On eviction, the journal ingress retains the displaced rows’ overflow counts and attached loss evidence for a subsequent gap row or close.

Ordinary Windows input uses a 2048-slot evidence ring (mapping layout 4). Before dispatch the recorder drains up to one full ring into its local FIFO. The ordinary helper and recorder must use the same mapping layout.

Elevated input egress collects a full 2048-record transport batch before individual scoped pipe writes. The recorder admits up to 2048 records before selector dispatch, including on Stop. Its bounded local FIFO retains the newest 2048 while dispatch is deferred.

The journal writer takes one full available FIFO batch (up to 256 packets) before processing it. Packets arriving during that batch wait in the transport for the next intake. Row and byte credits still apply across transport and writer storage. Flush deadlines are checked between packets.

A native collection pass can supply 512 Raw Input records plus 512 from each of the keyboard and pointer hooks. The 2048-slot transport covers these 1536 newly collected records in an empty queue. Deferred losses and earlier unconsumed records can still contribute to overflow.

## Elevated helper input egress

The elevated helper input queue before pipe write retains the newest 2048 complete grant-bound items. Saturation silently displaces the oldest queued item. The grant check before admission and qualification at write still apply.

## Elevated egress permission lifetime

For each intake pass the writer qualifies the current grant, visit and opening mode once on first use and again on scope transition. The existing per-visit abort event guards subsequent writes including blocked IPC. The 256-item service cadence no longer repeats grant qualification. A denied group stays denied until the next intake or scope transition. Input progress and sent callbacks still require completed writes. The context delivery gate retains its operation-specific work. Static inspection only. P4 remains open.

## Elevated Context transport eviction decision

A full helper Context FIFO (1024) or recorder observation FIFO (10) silently displaces its oldest whole item. Recorder observation intake admits a full transport batch and retains the newest ten locally. After visit opening, each producer must advance strictly beyond its last consumed position; a forward jump alone changes neither coverage nor recording state. A delivered explicit native notice gap retains its original coverage boundary. Malformed packets, overlapping ranges, stale visits and the required opening held response keep their existing handling. Explicit loss ranges reserve positions and enqueue under the existing producer lock, directly in FIFO order. No transport retry or synthetic gap. Input and Context now share the same bounded helper writer. Static review only. P4 cumulative review remains open.
