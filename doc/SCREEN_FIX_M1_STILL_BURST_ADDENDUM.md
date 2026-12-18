# M1 still burst and storage contract

Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.

Use §7 for physical capacity and §8 for Windows acceptance.

**R17 scroll retention, 17 December 2026.** Apply normal history retirement during an active scroll. Cap the retirement threshold at the earliest pending burst end. Next and quiet replay both use sources strictly after that end. Preserve the existing input lookback, permitted predecessor, selected work, quiet candidate, pending save and outstanding PNG protections. An unknown input prefix cannot advance cleanup. The cap only restricts normal retirement. Rotation, pressure and prohibition rules still apply. The test for #248 uses synthetic history with the recorded source and trigger times.

Under CLK-2/6 keep recv_t_us and reliable source_t_us or null. Order by (recv_t_us, seq). For PNG selection use reliable occurrence time directly. Only without it apply the applicable receiver rule once, including IMG-2 keyboard T8 or mouse T20 p99.9 subtraction from receipt. PRIV-2 compares the cutoff with frame capture and input receipt. Use mapped tick_ms minus 16 ms only for its specified pause cutoff. No added delivery interval, second correction or required third timestamp.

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

At selection retain FrameId, source_t_us, geometry, admission, coverage and original trigger references. Selection and readback may finish in either order. The CPU owner associates the selected roles with the same physical work. Once available, the pixels stay with that work through the last PNG read. A later role can use a completed result after the allocation returns. Keep the original capture and trigger times and the current JSONL ordering and receipt rules. Record publication latency separately.

For each monitor, PNG admits six new non-exempt images per rolling second. For each successfully published image count the instant of admission to encoding, after deduplication. Failed or cancelled jobs consume no slot. The limit applies to admissions. Completion times may cluster. When this window fills, the head job waits for the next eligible time or its own Before promotion. Only Before for PreMotion and PreAction is exempt. Seen retains its high eviction priority. Reusing an identical image costs no rate slot. The deadlines for selecting Next and Settled apply to selection. Normal pacing keeps an admitted job in the FIFO.

Normal Pause/Stop closes new capture admission as before. Already selected, authorized work drains to its real outcome; retain required owners/resources and journal reservations until then. Normal Stop may take longer for this still backlog and must remain visibly finalizing; it must not report Complete before files and their rows finish. This narrowly supersedes the old normal-stop/3-second still-drain expiry where it would discard the guaranteed backlog, not the video deadline, input-prefix certification, privacy cutoffs or OS shutdown/suspend budgets. Continue existing explicit failure handling if a worker fails or makes no progress; waiting for healthy pending work is not proof of a stalled producer. Revoked authorization still forbids publication. Forced termination, shutdown and real storage/device failures cannot carry a no-loss guarantee.

## 6. Acceptance

- Starting drained, supply 20 different eligible images over one second with known identities/times and timely confirmation, including non-exempt roles. Save all twenty with correct links and times; no rate or ordinary-drain loss is accepted. Test delayed confirmation and shared-buffer overflow separately under §7; an evicted unresolved image must never be reported as saved or reconstructed from a later frame.
- Pause or Stop immediately after the burst: admission closes, old eligible work completes, and files plus journal rows agree. A still-draining result must not prematurely appear Complete. Verify approval revocation and failure handling separately; they must never publish forbidden data.
- Repeat only after draining: the same guarantee holds. Repeat before draining until capacity pressure occurs: losses may occur, with existing priorities/reasons and no silent omissions. An overlapping burst is not itself a command to discard data when capacity remains.
- Exercise identical-image reuse and several observations sharing one source frame. Verify a late before upgrades a waiting non-exempt shared job. Keep distinct before/seen links even when pixels deduplicate.
- Verify original trigger scenarios, selection boundaries/uncertainty, still journal order and existing gates; include software-video and hardware-video runs. Neither mode may change the promised still behavior. Record actual native resolution, monitor count, resource peaks and drain times; do not claim hardware acceptance from static review.
- Additive timing/diagnostic fields, if needed, must be specified in the journal schema before implementation; this document does not invent a new incompatible package format.

## 7. Revised contract for four GPU textures and 22 RAM buffers per monitor

The physical capacity and retained image count are separate limits.

### 7.1 Ownership and capacities

**Resolution change · 14 December 2026.** The 22 places apply to the active extent on each monitor. Close the old pool and release idle storage. A held allocation survives until its user releases it. Five occupied old buffers plus 22 new ones is a valid transient total of 27. The old buffers never enter the new stock. Do not wait for them or allocate a second reserve. The isolated 20-image target is unchanged.

- Retain four frames of history in GPU. Remove the additional three-frame GPU
  retention queue; a still selection must not pin an extra out-of-history texture.
- Preallocate one pool of 22 interchangeable packed buffers per monitor. CPU keeps at most 20 distinct images across history, candidates and queued or active PNG. The two remaining places absorb arrivals in the same pool.
- Count a buffer once across capture, channel, CPU and PNG. Moving the allocation
  changes its owner. Multiple uses of a FrameId share one physical image.
- Keep original FrameId, source/receipt times, geometry, admission/coverage and
  causal references. RAM/GPU location does not change temporal selection rules.
- Use packed pixels without intermediate compression. At 3000×2000 BGRA8,
  22 images require 528,000,000 bytes. Size by actual monitor extents before admission.
- Inventory unavoidable WGC/transfer/video/HDR working resources separately and
  keep them bounded. They must not be used to hide a fifth retained history frame
  or another pending-still queue. The four-frame constraint is the retained capture
  history. Account for staging and safe reuse separately.

### 7.2 Early events and transfer to RAM

A provisional input reservation protects journal ordering. Continuous capture proceeds independently of it. Only a confirmed action can publish a still.

Capture follows [R12 §6](SCREEN_FIX_ARCHITECTURE_R12.md) independently of logical demand. Preserve the spare texture for incoming work while an ordered copy is pending. Release the still use of the source after submission and respect independent video use. Capture packs the rows locally, unmaps staging and moves the ready image into the existing channel.

CPU applies the temporal selectors to received frames using their original timestamps. Preserve the predecessor at a time boundary and the existing handling of delayed events. Never substitute a newer frame for a lost one. Apply §7.3 to CPU-owned images. Capture never classifies candidates or requests permission to send. Destination storage is subject to R12 §39.

During Settled tracking, retain each distinct candidate through its existing FrameId and preserve the suffix after the earliest outstanding comparison. Shared references use the same pixels, PNG ticket or completed result. Unconfirmed interest alone never authorizes publication. The existing capacity and priority rules apply unchanged. Release obsolete pixels independently of this wait, preserving all other uses and the predecessor before the processed input boundary minus calibration delay and one display period. Keep frame metadata.

### 7.3 Overflow: unconfirmed images are discarded first

When CPU receives an image with 20 retained, apply the table immediately, including the arrival in the comparison. Release the losing allocation through the existing return path. Process successive arrivals in order even when both spare places are occupied. Two free places are the target after processing pending arrivals. Capture may consume them before CPU runs. An empty checkout follows existing pressure handling without waiting or allocating. No extra queue, timer or credit message.

Category ordering precedes the existing role priorities.

| Incoming image | 20 retained images | Required action |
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
immediately, release the incoming image without waiting. Preserve other selected images. GPU-pressure handling
must not throw away RAM images when doing so cannot free the required resource.

### 7.4 Guarantees and lifecycle

The two extra destinations do not increase retained history. Unresolved
history can be evicted under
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
At reconfiguration the reservation peak records the largest single active stock.
The resize fixture keeps five old PNG jobs across two changes, fills the new
20-image working set and exercises its own victim selection.

The native fixture now asserts exactly four retained texture allocations, exercises
replacement without early events, checks a late spilled frame's original ID/time/
pixels, internal missing-payload records, and real video Arc ownership at reuse.
Additional unit fixtures call production admission on one actual 22-buffer
pool with 20 retained images: category inversion, equal-priority rejection, mixed categories, newest
consumer tie-break, cancellation awaiting its actual owner, shared live permission,
and approved scroll protection before end certification. The earlier baseline's
static acceptance does not certify these changes; see the new review report.

## 9. Current ownership

Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG. Capture owns Map, packing and Unmap. CPU owns temporal matching, scroll and quiet retention. PNG owns encoding and queue promotion. Live public slots, scroll and quiet uses determine the storage rank. No private reservation pins a texture.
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
