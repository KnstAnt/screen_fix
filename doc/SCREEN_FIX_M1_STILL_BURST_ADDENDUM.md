# M1 still burst: specification amendment and implementation plan

Date: 2026-12-02. Historical checkpoint status: GPU4/shared-RAM20 implemented and statically reviewed; Windows acceptance was pending.
Latest execution evidence (2026-12-05): the user r8 Windows matrix passed 32 stages with zero failures/skips. Its tested PNG cases include 27 isolated peaks saving 20/20 and nine 6-FPS runs saving 60/60. This qualifies those r8 fixtures only, not every PDF hardware scenario, later changes or real-recording performance. See SCREEN_FIX_HISTORY_IO_FIX_20261205.md and SCREEN_FIX_PERFORMANCE_TESTS_20261205.md for scope; untested acceptance remains pending.
Baseline: M1_test fbb7168 plus the delivered adaptive encoder negotiation changes.
The original PDF is unchanged. The latest decisions in §7 supersede conflicting earlier buffer/overflow requirements in this document. The previously delivered GPU3-extra/RAM20 implementation is a baseline, not conformance to the revised contract.

## 1. Requirement and authority

The target is to save **20 distinct, eligible, unique still images in an isolated one-second burst**, subject to the later explicit shared-buffer overflow policy in §7. Saving may finish later, provided the exact selected images, their original capture times and event associations are preserved. Sustained saving at 20 images/s is not required. Losses are allowed if another burst arrives before the pending work has drained, under the existing priority and explicit-loss rules.

This explicit amendment overrides only conflicting burst behavior in PDF IMG-3/IMG-7/T22, specification addendum A7.10, and algorithms §§5.2/8.5. For this accepted burst, the old six-image target must not cause rejection and T22's p95 <=2 s is not a pass/fail deadline. Latency is still measured and reported. Other acceptance checks remain in force; unchanged scenarios retain their existing timing requirements. This is not a claim that the current implementation meets the new requirement.

## 2. Scope and precise admission conditions

- Unit: one selected monitor, as in IMG-3/IMG-7. The requirement applies independently to each selected monitor, including simultaneous bursts; total resources must account for their sum. Video FPS does not set the still rate. Native still resolution is retained.
- An isolated burst begins with the prior still backlog drained. Providing bounded capacity for 20 distinct selected source images is an implementation obligation for an admitted recording configuration, not an optional condition that can exclude an inconvenient burst. It consists of up to 20 such images requested during a one-second interval. Capacity does not reset merely because one second elapsed: the same guarantee is available again when pending work drains. Readiness is restored automatically from the actual drained state; no external announcement or command identifying a burst is required. No fixed recovery interval or sustained 20/s service promise is introduced.
- Count physical images, not input events or JSONL rows. A different before and seen count as two images. Identical pixels may share a file; shared source-frame work remains shared, with every logical observation accounted for. A source-frame reservation can be conservative before its pixel hash is known.
- The guarantee concerns valid, eligible captured images selected by existing trigger/temporal rules. It does not create missing historical frames, bypass approval/calibration/privacy, promise a settled frame on a changing screen, or authorize private evidence. Selection uncertainty remains explicit.
- The target remains an isolated 20-image burst with no rate-limit or ordinary-drain losses. The later user-approved §7 policy permits unresolved candidates to be evicted under shared-buffer pressure; it overrides an unconditional promise to preserve every candidate that might later be confirmed. Repeated/overlapping overload follows the same category-first policy and existing within-category priorities. No unbounded queue is allowed.
- Size resources from actual selected-monitor extents and transient copies, not from assumed PNG compression or a guessed processing speed. Check resource readiness before capture admission and before accepting a new monitor size/topology. If required resources cannot be secured, report an explicit readiness/configuration failure rather than starting a supposedly conforming recording with a reduced guarantee; do not silently claim success, downscale stills, or substitute later frames. Allocation/device/disk failures remain explicit failures, not ordinary successful overload handling.

## 3. Time, delay and lifecycle

Retain the selected pixels (or their existing immutable lease), FrameId, source_t_us, geometry/admission/coverage and the original trigger/event references at selection. A delayed write must neither recapture the screen nor replace source/trigger times with file-publication time. Retain the current JSONL ordering/receipt rules. Publication latency is additional evidence, not a replacement timestamp.

The six-new-image target can remain a soft scheduling/pacing goal for non-exempt jobs; exhaustion waits instead of producing RateLimit for an admitted isolated burst. Existing before exemptions, seen priority, deduplication and priority order remain. Delays alone do not turn retained, authorized work into a loss. Selection timeouts (e.g. waiting for an eligible next/settled frame) are distinct from waiting to save an already selected frame and are not globally removed.

Normal Pause/Stop closes new capture admission as before. Already selected, authorized work drains to its real outcome; retain required owners/resources and journal reservations until then. Normal Stop may take longer for this still backlog and must remain visibly finalizing; it must not report Complete before files and their rows finish. This narrowly supersedes the old normal-stop/3-second still-drain expiry where it would discard the guaranteed backlog, not the video deadline, input-prefix certification, privacy cutoffs or OS shutdown/suspend budgets. Continue existing explicit failure handling if a worker fails or makes no progress; waiting for healthy pending work is not proof of a stalled producer. Revoked authorization still forbids publication. Forced termination, shutdown and real storage/device failures cannot carry a no-loss guarantee.

## 4. Obstacles identified in the pre-change baseline

| Location | Current behavior | Necessary scoped change |
| --- | --- | --- |
| native.rs: EXTRA_HOLDS, PRIVATE_HOLDS, NativeImages pool, Holds | Only 3 additional held frames (2 private); pool sizing also uses these bounds | Derive sufficient bounded pending-image retention from burst capacity; preserve the four-frame temporal history and private/public ownership rules |
| readback.rs: Budget, MAX_BYTES, fits, reserve | 256,000,000-byte budget shared by held frames, CPU pixels and staging | Derive and reserve a per-monitor byte budget for admitted images plus temporary coexistence; update all consumers of the bound together |
| stills/work.rs: FrameWork/start_readback | One readback; existing immutable shared-frame work | Retain queued frames while readback progresses; one readback may remain unless measurements prove otherwise; no duplicate copies per logical observation |
| still_png.rs: JOBS, RateWindow, request/save | Shared queue of 12; non-exempt jobs can be dropped by RateLimit | Ensure end-to-end capacity for each monitor's burst; pace/defer rather than discard admitted work at six; keep bounded overload eviction |
| stills/work.rs attach and still_png Job | A late before upgrades FrameWork but not a queued PNG Job's copied priority/exempt flags | Propagate upgrades to still-waiting shared jobs; retain one physical encode and per-observation coverage checks |
| still_rows.rs: WAIT/slot expiry and producer-stall handling | Ordered slots can expire after 15 s independently of healthy retained work | Distinguish active delayed work from orphaned/stalled slots; preserve ordering, loss accounting and genuine fault detection |
| monitor.rs: STILL_DRAIN_WAIT/finish_stills; stills/work.rs: expire_drain; controller Stop bounds; still_png.rs: expired | 3 s still drain and global Stop expiry can cancel pending saves | Separate healthy accepted still draining from capture closure and other cleanup budgets; preserve explicit failures and final publication authorization |

A numeric PNG queue change alone cannot establish the guarantee: upstream frames can already have been lost. Likewise, increasing RAM alone does not remove RateLimit or ordered/drain cancellation.

For scale, 20 tightly packed 3840x2160 BGRA8 images occupy **663,552,000 bytes** (about 633 MiB), before history, staging, encoding buffers or duplicate representations during readback. The existing 256 MB bound is insufficient for retaining all 20 in this representation without relying on concurrent draining. Derive a conservative peak for the existing ownership flow, reuse allocations shared by reference, and keep byte accounting honest. This is a capacity requirement, not a requirement to allocate 20 CPU images eagerly or to change the storage format.

## 5. Scoped implementation sequence

1. Introduce one bounded still-burst capacity policy derived from selected native extents and monitor count. Thread it through existing native retention, readback budget and PNG admission. Verify that every upstream slot/channel can represent the intended physical and logical workload; do not blindly enlarge unrelated channels. Establish explicit resource-readiness failure reporting.
2. Change only the rate-exhaustion outcome for admitted jobs to deferred scheduling. Do not block the capture thread or the PNG worker's journal servicing while waiting. Eligible exempt/high-priority work remains serviceable; pending deduplication must not consume extra rate tokens. Update waiting shared-job priority/exemption when later observations attach.
3. Carry completion/progress state through existing reservations so healthy deferred jobs retain rows and leases. Adjust only relevant row expiry and normal Pause/Stop draining. Preserve input certification, pause boundaries, immutable source/trigger timing, coverage revalidation, actual-fault handling and video finalization behavior.
4. Extend existing diagnostics and verification with generated/accepted/saved/reused/dropped/pending counts and original-to-publication timing. Define the measurement endpoints explicitly; do not reinterpret historical source_t_us as queue admission. Report new-image latency separately from reused-image results. No mandatory p95<=2 s for this burst.
5. Add focused regression tests and an acceptance fixture using the production still path. Reuse fixture-save for confirmed-save scenarios. Measure before adding parallel PNG workers or changing readback concurrency; neither is an unconditional part of this task.

Do not change event-trigger definitions, frame selection, H.264/video pacing, input collection, privacy/elevated policy, digest naming, lossless PNG, file sync/publication, or unrelated UI. Keep old code and ownership; extend the existing path. Any unavoidable change beyond the explicit amendment must be justified separately before implementation.

## 6. Acceptance

- Starting drained, supply 20 different eligible images over one second with known identities/times and timely confirmation, including non-exempt roles. Save all twenty with correct links and times; no rate or ordinary-drain loss is accepted. Test delayed confirmation and shared-buffer overflow separately under §7; an evicted unresolved image must never be reported as saved or reconstructed from a later frame.
- Pause or Stop immediately after the burst: admission closes, old eligible work completes, and files plus journal rows agree. A still-draining result must not prematurely appear Complete. Verify approval revocation and failure handling separately; they must never publish forbidden data.
- Repeat only after draining: the same guarantee holds. Repeat before draining until capacity pressure occurs: losses may occur, with existing priorities/reasons and no silent omissions. An overlapping burst is not itself a command to discard data when capacity remains.
- Exercise identical-image reuse and several observations sharing one source frame. Verify a late before upgrades a waiting non-exempt shared job. Keep distinct before/seen links even when pixels deduplicate.
- Verify original trigger scenarios, selection boundaries/uncertainty, still journal order and existing gates; include software-video and hardware-video runs. Neither mode may change the promised still behavior. Record actual native resolution, monitor count, resource peaks and drain times; do not claim hardware acceptance from static review.
- Additive timing/diagnostic fields, if needed, must be specified in the journal schema before implementation; this document does not invent a new incompatible package format.


## 7. Revised contract: GPU4 and one shared RAM20 buffer

These are the latest explicit user decisions (2026-12-02). Implementation follows
[the scoped plan](SCREEN_FIX_M1_SHARED_BUFFER_PLAN.md), with actual status in §9. They replace
the earlier design with three extra GPU holds, a separate overflow-history reserve,
and category-blind reclaim. The earlier delivered implementation is superseded by the cumulative implementation delta.

### 7.1 Ownership and capacities

- Retain four frames of history in GPU. Remove the additional three-frame GPU
  retention queue; a still selection must not pin an extra out-of-history texture.
- Maintain **one shared buffer of twenty full-resolution raw images per selected
  monitor in RAM**. Both unresolved candidates/history spill and images selected
  for saving use these same twenty places. There is no separate history queue,
  private reserve, or twenty-place save queue in addition to this buffer.
- Readback destinations, privately held RAM, waiting PNG jobs and an active PNG
  job count against the same twenty raw-image places. Reserve a place before
  starting transfer. Multiple references to one FrameId share one physical image.
- Keep original FrameId, source/receipt times, geometry, admission/coverage and
  causal references. RAM/GPU location does not change temporal selection rules.
- No intermediate compression. At 3000x2000 BGRA8, twenty packed images require
  480,000,000 bytes. Size by actual monitor extents and provision before admission.
- Inventory unavoidable WGC/transfer/video/HDR working resources separately and
  keep them bounded. They must not be used to hide a fifth retained history frame
  or another pending-still queue. The four-frame constraint is the retained capture
  history; the implementation plan must explicitly account for transfer staging
  and safe reuse, rather than silently retaining the old 4+1+3 pool.

### 7.2 Early events and spill before GPU history replacement

The primary event signal requests provisional frame selection promptly; it does
not itself authorize PNG/file publication. Preserve foreground, admission and
privacy checks. Avoid waiting for slow UI interpretation, final classification or
journal publication just to protect a potentially relevant frame.

Before dequeuing the next capture, when three of the four native textures are in use,
start transferring the oldest still-needed source if staging and RAM are available.
Capture can use the fourth texture while this transfer is pending. If all four
textures are in use, apply the existing pressure policy before taking another frame.

Before replacing the oldest GPU history frame:

1. If selected for saving, transfer it into its reserved RAM place promptly.
2. If a not-yet-processed or unresolved event can still require it, transfer it
   into the **same shared RAM buffer** as unresolved history.
3. If certified event progress and the existing temporal selectors prove it can
   no longer be needed, release it without copying.

Delayed events search eligible GPU and RAM records using the same selectors and
original timestamps. Do not select a newer substitute when the required frame
was already evicted. Absence of an event in the queue is not proof of irrelevance:
account for all relevant input producers, pending requests, before/seen selection,
calibration offsets and the preceding frame needed at a time boundary. Reuse the
existing progress mechanism only after establishing these conditions.

Do not overwrite a GPU source until its required transfer is safe with respect
to the capture context's command order and downstream consumers. If RAM admission
fails, apply §7.3 explicitly. A busy GPU transfer is a readiness/performance issue,
not permission to manufacture a successful snapshot or silently add GPU holds.

### 7.3 Overflow: unconfirmed images are discarded first

Category ordering precedes the existing role priorities:

| Incoming image | Shared buffer full | Required action |
| --- | --- | --- |
| Unconfirmed | At least one unconfirmed occupant | Apply existing priority/tie-break rules within unconfirmed candidates, including the incoming candidate; evict a permitted victim or reject the newcomer. Do not evict selected-for-saving images. |
| Unconfirmed | All occupants selected for saving | Reject the incoming image. |
| Selected for saving | At least one unconfirmed occupant | Reclaim an unconfirmed image first, regardless of its role priority relative to confirmed images. |
| Selected for saving | All occupants selected for saving | Apply existing priority/rejection rules among selected images. A selected image may be lost only in this case. |

A physical image is selected for saving if **any live authorized observation**
requires its save. It remains protected even when other observations referring
to it are still unconfirmed. Promotion is an ownership/state change of the same
image, not another allocation or encode. A provisional retention request alone
is not confirmation. Reevaluate the category when authoritative consumers leave
or authorization is revoked; revocation never permits publication.

Within each category preserve existing role priority and newest-first equal-
priority victim ordering; do not introduce new age-based loss rules. Keep explicit
loss evidence for approved observations. Discarding private/unconfirmed material
must not expose sensitive individual events. If it is later approved, resolve
its original observation truthfully as unavailable/dropped, without fake pixels.

In-use memory must never be overwritten to implement eviction: readback/encoder
owners release it first. If an unconfirmed victim exists but cannot be released
immediately, wait/defer within the existing bounded ownership/failure handling or
reject admission; do not instead discard a selected image. GPU-pressure handling
must not throw away RAM images when doing so cannot free the required resource.

### 7.4 Guarantees and lifecycle

One shared twenty-place buffer is not twenty protected saved images plus spare
history. Late-event protection is finite: unresolved history can be evicted under
pressure, including a frame that a later event would have selected. This follows
the user's accepted overflow policy; it is not an unlimited no-loss guarantee.
Once twenty images are selected for saving, unconfirmed arrivals cannot evict
any of them. Sustained saving at twenty images per second is still not required.

Retain deferred non-exempt PNG pacing, deduplication, late-before promotion,
normal Pause/Stop draining of selected work, ordered rows, actual-failure handling
and forced OS budgets from the existing implementation. At a boundary, resolve
unconfirmed work under existing admission/privacy certification rules; do not
publish it merely to empty the buffer. Resource readiness is automatic as actual
owners release places. Hardware transfer speed and event latency still require
measurement; allocation alone does not establish T22 acceptance.

## 8. Verification and Windows acceptance

The previously added Windows unit fixtures exercise the production PNG queue/pacing/hash/
encoder/sync/publication with 20 distinct images, late-before promotion, reuse
under rate exhaustion, private RAM waiting before approval, fixed buffer ownership,
and separation of still finalization from video/input/OS deadlines. They are
component tests, not a substitute for real capture/selection/permission testing.
No project build or tests were executed by the assistant.

Run the T22 acceptance matrix on Windows with known changing imagery and eligible
triggers: isolated 20 images over one second; immediate Pause; immediate Stop;
repeat after actual drain; repeated overload before drain; concurrent selected
monitors; late permission/revocation; and size change with accepted work pending.
Check generated eligible images against original source/trigger/event links,
explicit loss rows, PNG inventory/content, and final pending count. A before/seen
pair can represent two physical images; do not infer twenty images from twenty
input events. Use the existing fixture-save route for confirmed-save scenarios.
Run existing package gates/verify_attempt too; those gates alone do not prove T22.
The added counters and timing endpoints are specified in JOURNAL_SCHEMA.


Windows commands (not executed here):

```powershell
cargo test -p screen-fix-core --lib
cargo test -p screen-fix-core --release twenty_native_frames_reach_private_ram_in_one_second -- --ignored --nocapture
```

The ignored native fixture supplies twenty different 3000x2000 BGRA patterns at
50 ms intervals through the production native texture pool, Holds, readback and
shared-work scheduler, withholding publication permission throughout. It checks
all twenty FrameIds/source times and full raw hashes in RAM, the GPU hold bound,
and return of pool capacity after release. If fixture generation itself exceeds
one second, the throughput run fails as inconclusive rather than claiming a pass.
It uses the default D3D hardware adapter; WGC/real input selection, video contention,
multi-monitor operation and Pause/Stop acceptance still require the matrix above.
The ordinary PNG fixture separately exercises actual PNG publication and reuse.
Resource peak counters include successful old/new pool coexistence at reconfiguration.


The native fixture now asserts exactly four retained texture allocations, exercises
replacement without early events, checks a late spilled frame's original ID/time/
pixels, internal missing-payload records, and real video Arc ownership at reuse.
Additional unit fixtures call production admission on one actual twenty-buffer
pool: category inversion, equal-priority rejection, mixed categories, newest
consumer tie-break, cancellation awaiting its actual owner, shared live permission,
and approved scroll protection before end certification. The earlier baseline's
static acceptance does not certify these changes; see the new review report.


## 9. Implemented ownership and event path (2026-12-02)

### B1/B4: existing owners and early dispatch

The existing input owner consumes the ordinary helper / authenticated elevated
source, validates admission and receipt evidence, and feeds the matcher. Its
provisional callback enqueues `Opening` and unparks the existing per-monitor
capture owner before final correlation/classification/journal publication. Cursor
sampling (which can query window approval and stage an asset) now follows that
callback. Geometry/context proof and the elevated certificate remain prerequisites;
they were not moved behind capture or duplicated in a second reader/thread.
The context sweep remains before ordinary receive because window routing uses its
certified timeline; changing that ordering would require different proof.

Capture services at most eight ready openings per pass, interleaving passes with
readback/PNG scheduling. The existing inbox holds 64 commands; a separate bounded
retry list holds at most 64 small command records, **no images**. Independent
requests can bypass a transient proof wait. Scroll ticks of one device/axis and
rest/quiet dependencies retain ordering. No certified progress crosses either
outstanding list. Existing private/public logical slots remain bounded at 128,
scrolls at 32; these are references, not extra raw capacity.

`opening_queue_max_us` measures monotonic enqueue-to-handle time;
`receipt_to_handle_max_us` uses original receipt and the capture pass's sampled
session time. The existing readback maximum measures submission-to-RAM completion.
These aggregates do not replace original frame/event timestamps. Helper/native
transport and context-sweep cost are still part of the end-to-end Windows timing
exercise; no measured latency improvement is claimed from static inspection.

### B2/B3: physical storage and exact history

`NativeImages` allocates four native BGRA textures, one still readback staging
resource and one preallocated pool of twenty packed CPU buffers. `Holds` and
`FrameWork` remain the common identity/work mechanism. A shared owner-local texture
cell releases all still aliases after the ordered staging copy; actual external
video Arc owners still prevent reuse. A destination must be available **before**
WGC dequeue/copy. If all four are busy, capture services work and retries without
creating a fifth retained texture or blocking on Map.

Selected/private candidates transfer promptly. Before replacement, unresolved
history spills through that same work and RAM pool. Proven-irrelevant native
frames are released without readback: all relevant input has certified progress,
openings/selection dependencies have drained, and the maximum configured receipt
calibration plus one refresh period has been subtracted. One same-interval
predecessor remains. Unknown refresh or unresolved dependencies disable this
optimization; absence of an event alone never proves irrelevance.

The temporal index retains at most 256 metadata records, including holes; it is
not a raw history reserve. Selectors choose the correct record first, then resolve
its shared work/payload. A lost payload produces truthful loss, never neighboring
pixels. Compaction retains a conservative unknown prefix: next/start requests
intersecting it and preceding requests with no provable retained match report
history loss. This may conservatively reject an old request across scopes rather
than inventing an image. Referenced shared work survives independently for its
existing consumers; metadata history never re-registers a compacted-out record.

The category is recomputed from live public selections and approved scroll-next
references. It is separate from permission to publish PNG: an unfinished approved
scroll is protected but cannot yet publish. Role priority and newest-consumer time
come from live public/private/scroll/quiet references. Unconfirmed images lose
before selected ones; an unconfirmed arrival never evicts selected images. Within
a category the incoming role must strictly outrank its victim, with newest
logical consumer first among equal-priority victims. Ready victims release their
actual buffer. An in-flight victim or an owner still acknowledging cancellation
cannot be bypassed by evicting selected work instead; admission defers/rejects
within the existing explicit-loss policy.

### B5: lifecycle, working resources and accounting

The RAM pool includes reserved readback destinations, private/selected ready
pixels and queued/active PNG. Promotion adds no image or second encode; final PNG
uses the owned buffer in place. Old confirmed work drains before epoch change;
old unconfirmed history is released and actual CPU usage must reach zero before
new pool activation. A retired owner that still holds pixels after fifteen
seconds produces an explicit failure, not an indefinite format-change wait.
Successful old/new idle allocations can briefly coexist and
are counted in allocation peaks, but never form two active queues.

Unchanged bounded working resources are separate: three WGC buffers, one HDR
scratch when applicable, three small thumbnail slots and the existing video
conversion/encoder surfaces (see the specification inventory). The still staging
resource is a transfer destination, not a second retained-history queue. Driver
placement in RAM/VRAM is not asserted. For 3000x2000 BGRA, shared RAM is 480 MB,
native retained textures 96 MB and still staging 24 MB, before WGC/HDR/video and
encoder-owned storage. PNG compression is only the final file format.

Healthy selected-row renewal, deferred six-new-image pacing, deduplication,
normal Pause/Stop drain and forced OS/video/input bounds remain the previous
implementation. Diagnostics are additive and aggregate; suppressed private
requests do not create individual loss rows. Real device, Map, allocation, file
or publication errors retain their existing explicit failure paths.

### B6: acceptance limit

Code and fixtures are implemented; independent review is recorded separately.
No assistant compilation, test execution or Windows hardware run is authorized.
The commands and T22 matrix in §8 remain mandatory for runtime acceptance,
including AMD/software video, multiple monitors, resize, revocation and immediate
Pause/Stop. Neither static review nor buffer arithmetic proves measured throughput.


## 10. Saved-file burst and selective-overflow fixtures

Two additional Windows integration tests now verify actual PNG publication of
a twenty-frame burst and a 64-frame/200 FPS synthetic source with ten approved
events. They check exact files, full decoded pixels, source/receipt/trigger times,
event associations and unconfirmed-only loss under induced RAM pressure. See
[commands, assertions and limitations](SCREEN_FIX_M1_BURST_TESTS.md).
Tests were reviewed statically, not executed. The fixture journal sink does not
replace full WGC/input/journal-merger qualification.


## 11. Diagnostic completion

Development logging is now explicitly opt-in via `--features dev-log`, disabled
by default. Added bounded buffer/readback series, reasoned refusal/cancellation,
phase timing and physical allocation/category peaks. Required manifest evidence
remains enabled without the development log. See `SCREEN_FIX_M1_LOGGING.md` and
the journal schema for exact endpoints, privacy and feature-matrix checks.
No runtime validation is claimed.
