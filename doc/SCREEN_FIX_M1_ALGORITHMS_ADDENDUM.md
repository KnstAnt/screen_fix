# M1 algorithms addendum

## R17 execution rules · 14 December 2026

### PNG history and input correction

The PNG owner keeps independent maxima of capture epoch and latest possible
capture time for the processed prefix. With no pending decision or individual
withdrawal, a change can skip that prefix if all registrations and scoped
changes start in later epochs and all attempt-wide cuts start strictly after
the time maximum. Equality requires review. Always process the new suffix.
Commit the cursor and bounds together after successful processing and cleanup.
On failure retain the previous cursor and bounds.

The input journal owner cleans up a failed rewrite only after successful
exclusive creation of its pending file and before successful replacement.
Failure to reopen the replaced journal does not trigger pending-file cleanup.

### Controller event loop

R17 v7 replaces the former recorder-hotkeys pump and claim/return protocol. Apply [INP-9 and REL-2](SCREEN_FIX_M1_SPEC_ADDENDUM.md#controller-and-hotkeys) and [R12 §29](SCREEN_FIX_ARCHITECTURE_R12.md).

1. **Idle.** Register and unregister on the controller thread. Use the existing layout validation and registration lifetime. On a settings change consume the latest whole setup, including loss of readiness. Apply binding changes outside an active attempt. A failed registration is visible to the UI and keeps Start unavailable. Never run registration from a helper, a UI callback or a per-attempt thread.
2. **Dispatch.** Reuse the native message loop and the existing owner wake. Process available work before sleeping. Service both Windows and application sources in bounded turns, with no second collection of messages. In idle use event-driven sleep with no polling deadline. In an attempt use the earliest existing work deadline. Enqueue before signalling. A coalesced wake conveys no data. Check closure, actual OS failure and application exit. A wake failure cannot be reported as a successful start. Never block a sender. No auxiliary relay thread, lock, periodic UI repaint for intake or second wait.
3. **Start.** Apply the current setup, including disabled Start, before deciding a request. One accepted request consumes one ready configuration and enters Starting immediately. Start from the UI and a native Start use the same path. Preserve the native trigger exactly once. Reuse the attempt's handle, status and result paths. The UI attaches the indicator at Starting and handles indicator failure by the existing stop/error path. Neither advancing startup nor taking Stop depends on a UI reply. Preserve the countdown, approved foreground check, existing mandatory readiness, failure and cancellation logic. Do not copy the Start key receipt into the admission clock. Never carry clipboard opt-in across attempts. Sample GetTickCount64 only when the user checks the clipboard box. Clearing the box removes the timestamp. Every replacement setup carries the original optional tick with its configuration. Both Start paths enable clipboard only if this tick is strictly later than the controller's last retirement tick, including after a preparation failure. Equal ticks keep clipboard disabled without rejecting Start. Clear the selection when consuming the start result and before opening a replacement controller.
4. **Hotkeys.** Validate the native id, virtual key and modifiers. Keep the original Windows tick and sample QPC at receipt. Use existing receipt order and the actual outcome of the controller transition. Repeat Start yields AlreadyStartingOrRecording while active. TogglePause respects each pause cause, including the disk recheck. Checkpoint preserves its request identity and does not fabricate a save. Stop acts locally, including during countdown and pause. An already requested Stop wins. Additional commands cannot reopen or extend that attempt.
5. **Progress.** While control matching is active, advance the existing safe control bound only through classified or explicitly missing receipts. Sample it before servicing native work. Never advance past undrained earlier activations on a partial turn. Carry it with an outcome or as the already required progress update during silence. Use the controller's existing service opportunities, including during Pause. No stream of empty packets during Idle or preflight before an origin. Measure gaps against the previous valid observation before replacing it, excluding suspend with existing power evidence. Unknown duration stays unknown. Preserve §13.11 and the existing 200 ms uncertain-input limit. A control progress gap is distinct from a missing notice with a known count.
6. **Single outcome FIFO.** Reuse the existing controller-to-Input path. Each ordinary delivery carries one outcome or required progress, with optional preceding loss evidence. Use non-waiting admission without replacement. Keep the existing final Stop capacity on this same path. The sender alone retains the count and first/last receipt QPC of rejected outcomes in ControlLoss. If an ordinary send fails for capacity, the previous loss remains local and the new outcome is counted exactly once. Discard its payload. Do not count unsent progress as a keypress. Move pending evidence into the next admitted message before its subsequent outcome. Clear the producer's evidence only on successful local enqueue. No reply, delivery counter, resubmission, gap inferred from sequence numbers or cross-thread read of producer memory.
7. **Final tail.** On leaving command processing, use the protected final position in the same FIFO for the Stop outcome and any remaining loss. A button, failure or OS stop with no hotkey may have loss only. With no remaining evidence or outcome, no synthetic key is needed. Publish before making the terminal input boundary observable, including error paths. A closed receiver is a failure path, never a successful delivery. The Stop transition itself remains independent of this publication. Input consumes preceding results, loss and the actual Stop outcome in order before sealing Context. Check that the normal final drain sees the tail even if there is no further keypress. Do not rely on an extra tick after shutdown. Cancellation before an admitted recording preserves the existing cancellation result without inventing timestamps or journals.
8. **Input and Context.** Consume the same delivered data for chord classification and publication, preserving the existing ordering around source handling, Pause, Resume, Checkpoint and Stop. Apply the loss interval before deciding affected ambiguous input. Preserve matching and holding state with a demonstrated semantic lifetime. No second bounded transport, per-key one-element vector, duplicate Stop store or second admission policy in ControlInbox. Keep confirmed chords out of user input and preserve ordinary input and releases. Keep the gap count exact even if a separate stall has unknown count.
9. **Return to idle.** Keep servicing native messages while finalization proceeds. Do not queue a Start for later. Retire the prior Windows interval across tick wrap. Close the controller's per-attempt diagnostic producer on every exit. Keep existing writer ownership, resource leases after a timeout, first cause, deadlines, final status, result and late completion rules. Detached work cannot publish into the next attempt. An exit request prevents rearming. Release registrations on their owning thread. No synchronous shutdown wait in the UI or in Drop.

### Elevated collector cleanup at Stop

When Stop overtakes an environment update, pass the earlier of the available Stop and forced cleanup limits to the collector shutdown path. The forced limit includes the published suspend bound. Keep the collector's own 750 ms maximum and the separate input certification reserve. This applies to limits already received by Input when shutdown begins. See the [elevated component specification, §3.3](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md).

### Clipboard read cancellation

1. After an eligible pre-fence, retain the notice, pre-fence completion and exclusive deadline in Context. Use the earlier of the original request deadline and 100 ms after pre-fence completion. Send Read through grants. Preserve ordinary grant semantics. Notices have no independent expiry. Use the existing 250 ms native budget from each pre- or post-fence request. CTX-8 requires approved input in the same visit at or before receipt of an ownerless notice, within one second of receipt.
2. Before retiring a pending elevated read early, send Invalidate for its original VisitBinding through grants. Forward an actual focus or foreground change with its original QPC. Leave the change absent for other withdrawals, including Pause, Stop or lost eligibility without a focus event. Consume a withdrawal once. A temporary take of the stage, normal completion or deadline expiry needs no cancellation.
3. At the existing read checks, consume available commands without waiting. A matching withdrawal ends the elevated read. A different visit's withdrawal has no effect. A subsequent Read supersedes the active elevated operation and becomes the current work directly. Preserve ordinary FIFO reads. Keep drop-oldest without extra processing and stop on closure. Keep the existing wake and Windows message service.
4. Check eligibility before opening, around exclusion-format reads, before requesting text and on return before copying or forwarding the result. A running Windows call can finish after withdrawal. Release the clipboard on every exit. Preserve the original notice, source, sequence, owner, focus, privacy and time checks. Never publish a withdrawn result. Retain the matching post-fence and the exclusive context_before check before publication. No reference counts or weak-reference lifetime signal govern cancellation.

### Frame and control input

Preserve the immutable Start origin. Timestamp each command at its event and retain any cutoff it carries. Each frame keeps its source and receipt times. Timestamps use the established conversion and equal-time rules. Process each input in FIFO order. Use the existing monitor, period, frame and operation identities. A matching timestamp alone cannot identify an action. Applying Boundary starts the existing drain for that period. It does not change the source time of a later Still result. Check both arrival orders, an equal-time boundary, two monitors and Resume with new geometry. Do not add a merge queue, a barrier or a delivery acknowledgement.

### Journal and publication

1. Associate received halves by operation. Resolve event_ref only from a successfully written matching Input. Preserve the available side of an incomplete pair. Leave the link null when unavailable at ordinary publication. Do not reconstruct evicted messages or use reference counts to infer delivery.
2. Apply each timely individual withdrawal to affected uses even when a pending job, a Saved result or a delayed row reaches its owner after the periodic sweep. At 60,000,000 microseconds accept the withdrawal. At 60,000,001 ignore a new one. Check file and seen_file independently. Delete orphan files only at final cleanup.
3. Keep Append and Prefix in their existing FIFO. Number records at extraction. Seal after draining the accepted tail and checking actual writer results. A silent eviction triggers no action. A closed reply ends that Prefix request without a retry.
   - Live PNG and video repair use one reply slot with the requesting owner's existing Wake. Delivery, disconnection and controller changes wake the owner. Recheck cancellation and the actual repair and disk deadlines after waking. Preserve notifications for the outer pass. Stop interrupts PNG and lets video finish admitted work subject to its existing limits.
   - The final package owner checks repair eligibility before submitting Prefix and after receiving the response. It blocks on the single response without a polling interval. Ordinary Stop has already initiated this phase. A permanently stalled writer retaining the sender can block completion, including seal. No deadline is enforced inside the final receive.
4. Handle the pre-close and post-cleanup reports as separate events. For Complete, prepare and flush the pending manifest, report readiness and return to event processing on the metadata thread. Apply the single controller decision for this attempt under C6–C6.1. Only a successful replacement permits Recorded. Preserve the existing Published path. Do not synchronously wait for a report or decision.

**R17 §5.1 implementation.** CaptureEnded reaches the controller after producer results. It closes its Context health output and sends only the journal bounds, input losses, registration, clock origin and limits. Context closes after the other journals. An admitted closed prefix leads to the repair decision. Local cleanup also runs on failure. CleanupFinished stays on the launch route until the diagnostic writer exits. The controller incorporates the last outcomes before sending the package snapshot. A Published disposition is final. A prepared Complete returns to the same event loop with its two paths until the publication decision arrives. On disconnection no local snapshot or positive decision is inferred. The dev-log markers repair_wait and wait_authorization identify handoffs into event processing.

**R17 §5.2 implementation.** Preserve FIFO order on each input. A capture event keeps its source and receipt times, monitoring period, geometry and FrameId. Readback completion time advances real work only. Opening a period or geometry precedes its own frames. Retire applies to the outgoing geometry. An exclusive prefix excludes either timestamp at or beyond the edge. Stopping during Pause retains the Pause prefix and the later Stop cutoff. CPU selection consumes the delivered frame prefix with its controls before final selection. Repeated exact WGC source bounds in the same period do not require another scan of retained sources.

Input runs on the CPU buffer thread before Stills samples the live selection time. Consume Opening and Rest directly from the monitor FIFO in arrival order. Opening carries the input receipt and Rest carries the observation time after quiet. Save retains its separate handling.

At Pause or Stop, use the existing Input progress mark strictly beyond the input cutoff. Drain remaining commands with receipts strictly before that cutoff, even when the mark arrives first. Capture closure alone does not close Input. If Input exits without that mark or the applicable shared shutdown limit expires, finish the available commands with uncertified coverage. No separate Stills timeout applies to Input. Resume completes a pending Pause before resetting history.

**R17 §5.3 implementation.** Register and join actual results by operation identity in the existing BTreeMap ordered by receipt and registration ordinal. Consume results continuously. The existing Sweep message starts a cleanup pass every 10 seconds. A complete row requires no producer progress. For missing parts only, sample the existing progress markers before consuming results. Until all open producers have passed that receipt a transferred result can still arrive. Keep that row and its successors for a later pass. After resolution preserve each surviving role and omit an empty operation. No journal stall timer or permanent producer exclusion applies. CPU readback and PNG work keep their existing progress limits. Resolve EventKey at output and release unused keys strictly below the retained boundary. Pause syncs the published prefix. Resume retains pending operations. Stop closes the inputs and drains the tail regardless of age.

**R17 §5.3 individual PNG withdrawal.** The source checks the inclusive 60-second limit when issuing a withdrawal. The PNG and Stills owners retain accepted FrameId ranges through their existing lifetime. Their periodic sweep clears the expired capture timestamp in each range. Clearing the timestamp cannot restore the frame. Only the current batch in received schedules a correction of the existing prefix. Consuming that batch, including at an empty prefix, leaves the accepted identities available to late jobs and rows. PNG transfers the ranges to final repair at Stop. Repair checks both file and seen_file by frame identity before deciding whether any allowed use still names each digest. The file remains available to other uses until final cleanup.

**14 December 2026.** [§8.5](#85-readback-hashing-deduplication-and-priority) defines the current still readback order. Earlier revision notes on cross-thread row copying, checkout, retained GPU candidates and replies describe obsolete implementations. Measure row-copy cost and multi-monitor capture latency on Windows.

**User decision, 13 December 2026, A7.** Track the first successor of a scroll burst and the first frame of the quiet run in the CPU buffer thread. Extending a burst supersedes its provisional successor. A completed burst starts its own Settled selection under §8.4. A provisional hold alone cannot publish PNG. Preserve per-device and per-axis grouping, the input prefix, individual settling deadlines and original capture time.

**R17 §6, NV12 copy.** Capture allocates and locks the final Media Foundation system-memory buffer after a successful Map. It retains both guards in PendingCopy. The CPU job receives the source rows and the exclusive write address, copies the active Y and UV bytes once and sends the byte count. The existing GPU wake follows the reply or sender closure. Eviction, cancellation and disconnect retire the writer before releasing either guard. Only successful completion permits Unlock, SetCurrentLength and publication. Local startup conversion uses the same destination. The input bound counts live immutable frame allocations through weak references.

Video attaches a fresh MFCreateMediaBufferWrapper view to a new tracked sample at each PTS. The frame holds one lease marker reference. Only its video owner can add a submission reference, retained by SampleLease through final release of the callback object. If one exists, keep the same repeat in stream.pending under the existing deadline. Continue output processing and admission service, using the existing codec idle wait. No other frame shares that marker. Before ProcessInput the existing withdrawal decision still applies. The software startup check requires an immutable input contract with default alignment and sufficient size. Hardware texture submission and repair from CPU byte arrays retain their original paths. An encoder pressure diagnostic may read the conversion fence, but only the ordinary owner service retires registered completion slots.

**R17 §6, foreground callbacks.** BufferForeground owns the ordinary subscription on the CPU message loop through final delivery. After removing the hooks, it delivers the accepted callback tail before closing the observer. Only an orderly finish with a successful final drain reports Stopped. An unexpected exit still closes the inbox. The native ring records the original receipt bounds and count of overwritten callbacks. A batch supplies one loss span to Context, preserving known bounds if QPC failed for other callbacks. Foreground policy receives the original loss indications, including unknown times. Later receipt FIFO eviction is separate. Accounting of that transport loss and delivery of distinct location loss batches remain open.

**R17 §6, Context health intake.** The journal closes its capture health queue before its final read and before notifying the caller of an early journal failure. A later send returns the undelivered report as disconnected. Development counters attribute each replacement to the displaced category. The 256-message capacity applies to the FIFO. There is no per-attempt limit on capture health rows.

**R17 §6, input shutdown and transport.** For Recorder IPC, the failing lane offers its specific error on the connection's one first-failure channel before cancellation and data-channel closure (R12 §32). The owner keeps the first received cause across later reports, including when a write FIFO closes after its live check. Accepted read data still drains first. Collector-side cancellation remains immediate. Standard helper device logging state exists only with dev-log. During ordinary Stop certification, each existing service pass uses the earlier Stop bound, including a late session end, with the two-second reserve of §13.3.

**R17 §6, UIA TextEdit and video marks.** The four-entry TextEdit FIFO records one Capacity loss at each displaced commit's original QPC receipt under R12 §27. Only surviving entries are sorted by receipt and delivered. This rule is specific to that callback queue. Capture sends a timed video mark with its epoch and source timestamp. The video owner maps it to a slot under §31. Capture counters stay with capture.

**R17 §6 capture contract.** Capture uses the selected source at the frame boundary. Servicing native copies needs the receipt and monotonic time only. The CPU owner computes selection deadlines without consulting a PNG inbox. Closing a geometry preserves already made choices without consulting the old timeline. The R17 resize rule permits outstanding old allocations during the transition.

**R17 §4.8 PNG priority.** Retention uses current CPU interests. For PNG only live public roles are combined before the initial offer. A ticket carries the highest priority already offered. A later assignment can raise that priority without resending pixels. A quiet candidate or pending scroll can influence retention without authorizing a PNG or changing its rank. PNG applies promotions only to its existing queue, in transport order. A promotion cannot restore a lost job or move a job ahead of the FIFO head.

## Capture and correction

**R5 execution order.** Read IME and UIA requests directly from the channel with their original deadlines. Match the result to the original request. Process queued Stills corrections before the next merge. Append gaps and rows directly in the writer, then flush a reached pause boundary there. On failure report the affected component and end that merge. Once all closed segments have returned their mappings, close the job sender. Keep the final evidence check and the independent manifest replacement result.

Apply the [M1 decisions of 13 December 2026](SCREEN_FIX_M1_SPEC_ADDENDUM.md#m1-decisions-of-13-december-2026) in place of earlier shared-marker, private-bundle and live-deletion descriptions.

1. Convert WGC SystemRelativeTime once with the accepted attempt clock. Copy source_t_us through monitor, video slots, still selection, encoding and publication. Keep the capture receipt max(dequeue, present), row ordering time, slot decision, PTS and actual event receipt independent. A later choice or repeat must never redate the source.
2. Apply each delivered prohibition to its actual scope and effective interval [start, end). Keep explicit uncertainty and the existing conservative bounds predicate. A late release closes at its own effective time. Use the affected admission for an admission-scoped event even after a new admission opens. Never invent a read, approval generation or receipt. Visit identity is for intake security. Both media sources use the same time rule.
3. Exclude affected candidates and correct already issued uses. Apply an individual FrameId withdrawal up to and including age 60 seconds measured from capture. The periodic sweep ages active marks independently from previously accepted correction work. Preserve closed intervals until no eligible retained source can use them. Check the entire guarded display interval separately. A prohibited source cannot return after release. A prohibited repeat slot does not invalidate other uses of a permitted source.
4. Evaluate before and seen independently using their own capture evidence, including an implicit shared file and stills without video. Materialize seen_file when removing its original implicit file link. A published or pending PNG with no remaining user is handled by ordinary final cleanup. Reconcile all final references before removing a digest. A dropped FIFO message is never replayed.
5. For a group of ready PNG requests reuse one validated Domain for the same epoch and identical fence bounds. Keep pending requests and their bounds distinct. Do not reuse permissions across groups. At Stop compare preliminary and sealed evidence, re-evaluate affected work, install, validate and recheck the seal before the final repair receipt.

### Publication order

Use the original capture timestamp for every repeat. Convert the half-open display interval to 100 ns units, expand each end by the existing MP4 tolerance plus one tick, round outwards to microseconds and compare through the last included microsecond. Use the slot until mux timing exists, then the planned sample duration and finally the verified container interval. Re-evaluate when timing or evidence changes. A fully excluded part is discarded. A mixed part stays available for correction. Keep final validation against the sealed evidence.

Register the operation before sending its results. The journal thread services Input and Stills in the same loop. The journal assigns the sequence when it registers an Input row in memory and resolves EventKey immediately, before disk publication. If an earlier result arrives first, yield to the other streams. An absent input record leaves event_ref null. Apply changes to the typed halves before joining them. A separate rewrite still covers already submitted rows. When a digest is shared, removing the before reference leaves an explicit seen_file for the surviving use.

A history change or direct withdrawal can affect a previously settled occurrence before first_pending. Restart the occurrence scan in this case. On a fence retry use the first unresolved position. On append alone resume at the previous end. The cost of these passes remains unmeasured.

## 1. Scope and authority

Read with SCREEN_FIX_M1_SPEC_ADDENDUM.md and Intercall Recorder technical spec v1 Windows.pdf. The accepted scope addendum takes precedence where it records an amendment, including the ELC-1–6 exception. The [elevated capture specification addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) records its authorization and source lifecycle. This document resolves implementation mechanics within that scope; it does not replace the PDF schemas or remove other requirements. target.txt and the PDF remain unchanged.

M0 is complete. M1 implements the capture core. Automatic fault recovery, production application adapters, full privacy/review, derived actions and upload are outside this design. The M1 allow-list is a test configuration, not a production privacy claim.

Constants identified as initial engineering settings below are bounded implementation choices, not measured device characteristics. Record the effective settings. Hardware validation may change these settings without changing the algorithm's meaning.

## 2. Owners, values and execution

| Owner | Exclusive mutable state and resources | Input/output |
| --- | --- | --- |
| Session controller | Recording state, pause reasons, session identity, finalization status | Typed UI/control requests; status and bounded stop requests |
| Standard helper and elevated collector | Shared native input producers, device descriptors and producer-local progress. The elevated collector also owns its exact local witness and scoped native reads. | Timestamped typed evidence, readiness, loss and progress |
| Input Receiver and gate in core | Matching, private and published held state, classification and bounded ordered input staging | Selected native source and context evidence; publishable input and observation decisions |
| Context service | Window/display snapshots and context ordering | Windows notifications; context values and UIA requests |
| UIA worker | COM/UIA objects and subscriptions | Requests with IDs/generations; value-only results |
| Shared capture owner, per-monitor resources | WGC, immediate GPU context, native textures, frame history, thumbnail and staging resources | Wake signals, immutable frame metadata and packed pixels |
| Per-monitor video worker | Encoder, muxer, bounded video queue, segment state | Owned samples; segment results and frame outcomes |
| PNG worker | One CPU pixel job at a time, hash/file creation | Packed pixels; image hash and success/error |
| Journal/output owner | Append-only journal files, sequence allocation and pending publication slots | Finalized record values; flush completion |
| Diagnostic writer | Its report file | Bounded error/context snapshot; report path or write error |

These are ownership roles, not a requirement for a separate thread per row. Session control can share the UI event loop because it performs no blocking IO. Input gating and journal ordering may share a core processing thread, but file writes must not block input collection, capture or the UI. Use a dedicated writer where necessary.

Hooks and WinEvent callbacks only copy bounded evidence into preallocated queues and return. WGC callbacks only signal. Do not perform matching, UIA, compression or file work in callbacks. Rust FFI boundaries contain unwinding as prescribed by ARCH-2; unsafe code stays in narrowly documented Windows wrappers.

Use small enums/newtypes for IDs, times, dispositions and errors. A request receives a value result, never a callback into another owner's internal mutable state. No generic executor or scheduler is introduced.

A texture remains mutable only to its capture owner. While retained by an encoder/readback consumer it is not overwritten. The consumer owns an immutable resource lease or transferred sample until completion; releasing that lease returns eligibility for reuse. Encoder input acceptance is not assumed to mean that the encoder has finished reading the resource.

## 3. Time, stream order and references

### 3.1 Timestamp rules

- Use one QPC origin/frequency across core and helper. Convert with i128 intermediates, subtract before scaling, and check narrowing.
- Store provider source time only when available. Raw Input/hook/WinEvent coarse ticks never become an exact source_t_us.
- WGC source time is mapped using CLK-3, not the video PTS. WGC `SystemRelativeTime` is the DWM present (vblank) time of the frame, which can lead the frame's dequeue by up to one refresh interval (§13.14).
- Preserve original receipt timestamps through matching and asynchronous work. A later completion has its own receipt time; never overwrite the original event time with completion time.
- UTC anchors are metadata; UTC changes never reorder session events.
- Record stream-local seq as the tie breaker. Equal times across streams do not prove causality.
- Use explicit observation IDs and event references; never associate records merely by equal timestamps.

### 3.2 Ordered publication with bounded work

Each stream has a small owner-controlled staging sequence. Reserve a private slot when its logical record is received, before matching, motion sampling, hotkey recognition or UIA can delay it; mark it Ready, Suppressed, Dropped or Pending. Assign serialized seq only to actual output rows in receipt order, without persisted placeholders for suppressed slots. Only a contiguous resolved prefix is eligible for append. Requests use private IDs until their published input seq is known; resolve event_ref before appending the dependent observation. If input overflow loses the causal row for an otherwise recordable still, retain the still with event_ref: null. Silent eviction adds no loss row.

Input classification may hold that stream's prefix while UIA is pending. Still encoding may hold the still stream's prefix. Neither stalls capture nor another journal. Queue sizes remain bounded; expiration/drop resolves a slot instead of waiting forever. A suppressed sensitive key produces no per-key persisted placeholder.

Frame rows wait for the corresponding encoder outcome and are published in slot order. Still rows are published only after image persistence succeeds; otherwise resolve to a still_dropped/health outcome. An image filename must never promise a nonexistent successful file.

A stream with several event producers uses a local merge, not a global merger. Each producer publishes records in receipt order and a progress marker only after all earlier records have been enqueued or explicitly resolved as missing. At every processing stage this marker must also stay at or below the earliest unresolved receipt time, including matching, retained last-motion samples and hotkey prefixes. The stream owner releases only records strictly before the minimum of those bounds. Progress markers are internal and carry no personal payload. Idle message loops publish progress on their existing timed wake. If progress fails beyond the configured bounded wait, record the affected blind/gap interval and diagnose the producer; do not silently reorder late data or create replacement workers. Local deadlines resolve withheld slots before advancing the marker; metadata from a late result can never resurrect a closed slot.

Late UIA/PNG/encoder results identify an existing request slot. They do not insert an old-timestamp record into an already written prefix. Context request-completion records use completion receipt time and carry separate request start/end times. Completed redacted visits use completion receipt time with a start/end range, so a long password visit does not hold the journal open indefinitely.

The exact serialized field names follow the PDF; any metadata extensions are versioned and documented in the implementation, rather than silently changing the meaning of an existing timestamp.

For collector-backed visits, the ingress also checks authenticated producer sequence/position, exact visit and exclusive context coverage. The Receiver caps materialization at the minimum of native bounds, unresolved matching/control/health work, context proof and the closing cut. Reserved notices constrain coverage from their conservative native source time. A context completion keeps the child's completion QPC and the Recorder's successful read receipt separately. Optional results materialize in receipt order within certified context coverage or expire. Essential notices and unrelated journals continue independently. A late completion that would precede an already written prefix is resolved through the existing unavailable or ordered loss path.

## 4. Session algorithm

States: Idle, Starting, Recording, Paused, Stopping, Finished, Failed. Pause reasons are a set, not a single overwritten value.

| Transition | Action |
| --- | --- |
| Idle -> Starting | Freeze configuration; allocate session/output identity; create incomplete manifest; initialize workers; check selected encoders/input capabilities |
| Starting -> Recording | All required startup checks succeeded; establish recording boundary; synchronize known input state; arm start observation per available monitor |
| Starting -> Failed | Report specific initialization failure; release successfully initialized resources; no healthy-session claim |
| Recording -> Paused | Close admission at boundary; close published held input; finish admitted work and current segments; publish pause/flush |
| Paused -> Recording | All automatic reasons cleared and user/low-disk resume conditions satisfied; same clock, new segments, state synchronization and start observations |
| Recording/Paused -> Stopping | Establish Stop boundary; cancel future triggers; bounded completion of admitted work |
| Stopping -> Finished | Required finalization/flush succeeded; manifest published last |
| Any active state -> Failed | Record explicit failure; stop affected work and bound ordinary cleanup; preserve files; no automatic restart |

Repeated commands are idempotent for their state: repeated Stop does not close files twice, repeated Pause does not emit duplicate synthetic releases. Resume cannot override an active lock, secure desktop or low-disk reason. Clearing lock does not clear a user pause.

Events before a control boundary that were already admitted remain eligible. Events at/after the boundary are rejected for normal input/still/video publication until resume. Internal boundary messages acknowledge the drained producer prefix only where needed to order pause/Stop; unrelated processing continues.

For manual M1 boundaries use the controller receipt time. When a coarse Windows boundary is available retain its uncertainty. Full retroactive privacy hold/cut processing belongs to M3; do not claim that M1 removes already persisted content preceding detection of an external switch.

Before pause/Stop, release only keys/buttons known to the published stream, with synthetic=true and a boundary reason. Keep physical/private helper state separate from published state. No ordinary input rows are written during pause; permitted control/boundary rows follow the PDF. Accumulate suppressed health counters in memory and report them after resume or in final metadata, without adding prohibited paused-stream activity.

At resume/start, synchronize modifiers/buttons only when desktop and integrity checks make the reads meaningful. Unknown is not released. An ordinary key whose earlier down was hidden by a gap/pause is not given a fabricated physical down; retain a marked boundary/unknown-state context so subsequent up is not treated as an ordinary complete pair.

For foreground source selection, protected preparation and handoff:

1. Classify the actual approved foreground at countdown completion or during recording. Require an exact process incarnation, foreground window/thread, interactive desktop, session, access and approval proof. Suppress stale or uncertain observations. An ordinary approval then belongs to that process instance: another top-level window of the same process continues it under the same generation (section 13.14), while an elevated approval stays bound to its visit's window. An elevated Recorder uses the standard source when the non-SYSTEM target satisfies the shared interactive user and session checks, has integrity at or below the Recorder’s actual integrity, and passes the same-sign-in or reciprocal linked-token check. This direct-access decision also feeds the standard context and point checks. An inaccessible elevated hit away from the foreground cannot launch the collector.
2. If a separate collector is required and the actual Recorder and target form the supported medium-to-high split pair, clear frame approval and close any open standard-source epoch before scheduling Windows consent. A one-flight launch retains the original consent and authentication deadlines. When the selector detects a transition to the collector from an open standard-source epoch, clear frame eligibility immediately and latch the source change against that epoch. The old epoch stays closed to new standard-source work if the foreground returns before the controller processes Pause. An independent pause retires the old authorization and cancels an undispatched request. A dispatched consent dialog can finish while capture stays closed. Stop cancels the ticket even if Windows still shows the dialog. A stale shell result or late readiness reply cannot admit work. Reuse a healthy authenticated attached collector for a freshly authorized grant when possible. Startup consent remains tied to the original foreground candidate. Once the host is configured and idle, a newer live preparation independently selects and approves its actual foreground.
3. Both sides verify the exact live target after consent. Prepare the grant closed, confirm required producer registration and the armed held-state probe, and establish the ordinary Start or Resume boundary only after independent pause reasons clear. Activate the exact admission epoch and verify it on the high side.
4. Sample held state again after activation on the selected source. Bind the actual sample, request, grant, access proof and QPC to that boundary. Required authority or access failure closes capture. A valid typed unknown supplies no released bits or synthetic physical edges. The initial collector coverage stays suppressed or uncertified through the fresh resync and eligible progress; the controller retains the actual Start/Resume time.
5. On a switch between the standard source and the collector, or on collector-backed target replacement or invalidation, revoke the old scope, bound the retired prefix, discard cross-visit state and reopen on fresh source readiness and resync. Inactive standard records are drained without feeding the Receiver. An idle collector has no active target producers or subscriptions. Lock, sleep, unavailable desktop, manual pause and low disk retain independent reasons. Unknown or unapproved foreground stays suppressed; a confirmed required source fault takes the failure path.

## 5. Capture and frame retention

### 5.1 Shared capture loop, per-monitor work

1. Wake on frame availability, pacing/readback timer, configuration/control request.
2. Before dequeue, obtain a free slot in the four-texture pool: release proven-irrelevant history or submit its shared-RAM spill. If transfer/video owners still occupy all four, service work and retry without an extra retained texture. Read available WGC frames. Check ContentSize and geometry version. Close each borrowed frame after copying; never retain its surface across pool recreation.
3. For matching dimensions, skip native copy and tone mapping when the fixed source boundary rejects the frame, a closed prohibition covers it or Stop requires refusal. A still-open interval can end before a queued frame's source time. Recheck permissions before publication, including changes during the copy. Preserve the source and cadence bookkeeping of a copied rejection. For a valid frame, obtain an available recorder-owned native texture. Apply fixed HDR-to-SDR conversion when required; history and PNG pixels are native-size SDR BGRA8.
4. Attach monotonically assigned frame ID, source/receipt time, geometry version, dimensions and color contract.
5. Produce the 256x144 luma thumbnail. Score is mean absolute luma difference normalized to [0,1]; 0.002 refers to this normalized scale.
6. Send metadata to the CPU owner for the bounded temporal index (256 records, including holes) and selection. Only four native textures retain pixels; metadata records are not additional raw buffers.
7. Submit eligible video-slot work and nonblocking staging-copy work. For a thumbnail or full-size still with a prepared completion registration, use the completion Flush after Signal and the registration attempt. Keep the standalone copy Flush when no registration is prepared and preserve the native Flush before WGC return. See [GPU copy acceptance](SCREEN_FIX_M1_EVENT_PIPELINE_ACCEPTANCE.md#gpu-copy-submission).
8. Poll staging readiness without waiting. Return quickly to collection.

Capture pacing follows the selected capture profile (normally 30 FPS; supported 60 FPS profiles retain their PDF qualification). Encoding may consume a subset at 15 FPS. A repeated video frame does not create a new captured frame or satisfy a first-new-frame request.

No-image availability is a normal wait, not a capture error. A healthy unchanged desktop may deliver no new WGC frames. Do not repeatedly copy an unchanged image solely to create new capture timestamps.

### 5.2 Retention accounting

The current amendment replaces the old 256 MB / extra-GPU-hold design with
four retained native textures and one pool of 22 raw images per monitor, including two places for arrivals.

This limit covers the active extent. On resize release the idle stock and let outstanding old buffers expire on release. The transient byte budget includes each old allocation at its own extent in addition to the current pool. No wait or extra active reserve is needed.

Within one monitor, the capture epoch in FrameId identifies the stock used by the frame. Count Ready and Encoding against the incoming frame's stock and select a victim from the same stock. A position, DPI or refresh-only change keeps the stock. A replacement gets a distinct capture epoch even if the display later returns to its former dimensions. Continue processing pending jobs and their original references across that transition.

Private history spill, selected work, reserved readback and active PNG all use the
same pool. Extents determine pre-admission allocation; no intermediate compression.
A settled candidate is a reference to shared work, not an additional native copy.
One staging transfer may be pending. Original WGC/HDR/video working resources
remain separately bounded and accounted (amendment §9).

Metadata-first selectors preserve internal holes; missing pixels are explicit
loss, not a neighboring replacement. On pressure, live authorized references
(including approved scroll-next) protect the shared image. Unconfirmed work loses
first and never evicts selected work. Within a category preserve IMG-7 priorities,
strictly higher incoming priority and newest logical-consumer victim ordering.
Do not reclaim bytes still owned by readback/PNG or substitute a selected victim
for an unreleased unconfirmed one. The final PNG queue processes accepted
work without a frequency cap. See the amendment for
conservative certified-progress retirement and metadata-prefix compaction.

## 6. Input collection, matching and state

### 6.1 Collection and matching

**R17 receipt rules, 16 December 2026.** A paired key, button or wheel uses the Raw receipt for merge order, row time and triggers. Motion uses the hook receipt. A standalone sample keeps its own time. Retain all partner receipts for the existing approval and focus checks. A tick supplies coarse evidence only. Preserve HID Scan Time handling.

For foreground and desktop events carry the first recorder anchor and unclipped QPC interval in the same FIFO item. Policy and evidence clip the upper bound to callback receipt. Use the original anchor for lateness. Other notices, including collector IPC observations, are bound at first recorder interpretation. Preserve failed projections as unknown through deferral. No recorder binding crosses IPC. Sealed replay keeps the recorded bounds.


Raw Input and hook evidence are timestamped at collection and retain producer sequence. Raw Input processing follows INP-1, including buffered drain; each HID report is length-checked. Callback queues never grow dynamically.

Normalize matching fields before comparison (scan/E0/E1, transition, logical swapped button, wheel direction/value), keeping original fields. Split compound raw mouse packets into logical transitions/movement as necessary, all retaining their packet identity.

For keys and buttons apply SequenceMulti (§13.3) at the head of the ordered input stream. Use the existing 20 ms candidate radius only in the Multi fallback. The radius is an engineering setting independent of device calibration. Wheel transitions retain §13.5. Each logical source part is consumed once. Keep original receipts throughout. At expiry use the defined unavailable fields and origin rules.

Motion is not assumed to be one raw packet per hook. Preserve hook samples during held motion; group unambiguously associated raw deltas into a sample with a coalesced count. If coalescing/device ambiguity prevents association, preserve the raw evidence and hook evidence as unpaired observations, without copying the same delta onto several samples. A raw-only observation is not counted as an additional confirmed cursor move. Keep sampling and matching counts separate.

Unmatched injected hooks and VK_PACKET can be legitimate input, not automatically duplicate/lost records. Origin classification follows INP-7 precedence: promotion signature, injection flags, then qualified device evidence. Unknown remains unknown. Missing calibration leaves warp classification unknown rather than inventing a threshold.

Detect helper/hook/registration failure and record diagnostics/blind evidence. Automatic hook reinstallation, registration repair after loss and helper restart are not implemented as hidden M1 recovery. Initial registration and normal arrival/removal handling remain required.

Correlation quality, closing certification, hook-only attribution, motion and wheel association and boundary key state are specified in section 13.

### 6.2 Sampling and foreground evidence

Keep all key/button transitions except PDF control/password exclusions. Keep all motion samples while a button is held or a configured stroke is active (configured stroke tools come from app packs in M2; M1 applies the held-button rule, spec addendum A7.10). Otherwise emit the first sample immediately, retain the latest sample in each 1/60 s sampling window, and flush the last pending sample on idle, transition or boundary. Report thinning/coalescing counts.

Foreground approval must be established for the event's receipt context, not from a later UIA result. Capture a lightweight foreground identity with normal input receipt processing; hook callbacks remain copy-only. If a hook-only event's receipt-time foreground cannot be established from available ordered context evidence, conservatively suppress it as approval-unknown rather than attribute it to a later foreground. A pointer or other non-key record needs only the approved process instance in the foreground at its receipt. A key also needs a known, classified focus, and its privacy follows the actual focused window (section 13.4). Do not log unapproved window details.

Pointer events retain their own hook position where matched, separate pos_recv, monitor and geometry identity. An unselected monitor produces no still or pointer UIA query. Ambiguous monitor attribution must not default to the primary display. Raw-only movement during hook loss remains Input evidence and cannot initiate pre_motion.

Elevated low-level hooks copy bounded source evidence and a cheap foreground tuple. The copy gates require an active grant with an unchanged scope serial and witness revision, fresh witness progress and current attachment and grant QPC leases. The collector owner compares the tuple and source timing with the pinned live process and witness. Native detailed reads and egress check the grant before and after work. A changed revision, uncertain source interval, expired lease or stale grant suppresses payload. The Recorder independently verifies its live scope and certified coverage before materialization. Scope loss can precede delivery of its notification; use the conservative lower QPC or the last proven prefix when needed. Device identities are translated through a bounded source-instance/native-lifetime inventory.

### 6.3 Private and published held state

**R17 pairing, 16 December 2026.** Held state, Gate 3 and late withdrawal share one compatible-identity lookup. Known devices must agree. Keys match by VK and by folded scan when both scans exist. Buttons use both physical numbers when available, otherwise logical identity. Use the reporting device for touchpad attribution. Promoted pen pointers retain their cursor identity. Only one compatible press can close. Unknown evidence cannot choose among several devices. Withdrawal tracks retained and removed candidates together. Mark a surviving ordinary up `press_unavailable` only when its sole partner was removed. Preserve explicit unavailability, repeats and the existing synthetic boundaries.


Maintain:
- Physical/private state used for repeats, normalization and resynchronization.
- Published held state used to form valid journal boundaries.
- Control-chord consumption state.
- Redacted-visit state that never emits key identities.

Update physical state from evidence even when a record is excluded from output. A key release changes the corresponding state once. Auto-repeat does not create another held instance. Device disappearance/gaps invalidate the relevant knowledge.

When Gate consumes a NotApproved release in receipt order, mark only the uniquely compatible published key or mouse button pending closure. Ignore ambiguous evidence and redacted input. Preserve the existing suppression counts and modifier privacy. Pending holdings cannot qualify a repeat or a Next. Before publishing the next visible input or confirmed synchronization, emit one synthetic up per pending holding at that public receipt (suppression_end). An earlier applicable boundary consumes the holding once. Hidden presses never reopen a public pair. Synthetic edges produce no text or still requests.

Ending a keyboard visit preserves ordinary mouse buttons for continued dragging. Full lifecycle and loss boundaries keep their existing scope.

Register and validate hotkeys as in INP-9. FastControl holds a candidate modifier prefix until the next non-prefix action. A configured physical down with exactly one Ctrl and one Alt and no AltGr consumes the chord and corresponding releases. Any other use, including motion, resolves the prefix for the application. An unresolved modifier at closure is uncertain. A lone modifier can therefore remain pending until use or closure. No fixed confirmation interval applies. Command execution remains with the hotkey owner. A previously published modifier is closed synthetically at a control boundary when needed.

M1 checkpoint control is recorded as a request; it is not a confirmed save. Only a confirmation from the narrow checkpoint input (test producer in M1) triggers checkpoint observations.

Keep deferred elevated Checkpoints until the certified prefix extends strictly beyond the original receipt or the final Pause or Stop poll runs. Resolve against the original receipt and current visit. Report `admission_closed` if no eligible context is available at resolution. Keep source health monitoring independent. For a deferred test Save, preserve its original receipt and wait for exclusive prefix coverage in the existing polling loop. Elapsed time alone cannot reject a request. A changed admission boundary, a stop request or missing coverage at the final poll returns `AdmissionClosed`.

### 6.4 Gaps

For dedicated hotkey outcomes apply [Controller event loop](#controller-event-loop). On overflow of any ordinary loss-tolerant FIFO, discard the oldest waiting record and retain the new arrival under the [REL-2 amendment](SCREEN_FIX_M1_SPEC_ADDENDUM.md). Process records directly from the channel. Do not copy the waiting FIFO into a local queue. Keep the existing rules for required algorithmic state. For separately reported source losses, keep counts and first and last missing times where permitted. Do not count or inspect silently evicted channel payloads. Emit the gap marker before the first retained post-gap data once capacity returns. Marker receipt time is its publication/admission time; its range preserves the earlier loss times.

Close or invalidate known held interactions at the gap boundary and clear pending matches. When desktop checks permit, synchronize modifiers/buttons with marked synthetic changes. Do not infer missing ordinary key presses, motion paths or pen pressure.

On the collector path, explicit producer gaps retain their conservative missing bounds and require fresh resync. Confirmed required hook loss closes the exact visit at the first missed QPC in the confirming streak. Further unpublished work cannot extend that prefix. A persistent required-path coverage stall is a source failure.

## 7. Focus, UIA, text and pen

### 7.1 Focus generation and bounded classification

On focus/layout/approval change, increment focus generation and immediately invalidate old text evidence. Enqueue a focus request carrying generation, HWND/process identity and request time. New generation supersedes queued obsolete requests. One active UIA call is allowed; no new worker is spawned to evade a stuck call.

Ready keys and certified commits have no 100 ms minimum wait. Use the PDF UIA timeouts. Per input batch, classification waiting is bounded by a 500 ms engineering deadline from first unresolved key; a queue wait is included, not followed by another unbounded call wait. A later result cannot retroactively reveal a batch already conservatively redacted.

On result:
- Wrong generation/window or stale evidence: do not apply to current keys.
- Password or unresolved possibly editable field: aggregate one redacted visit; discard key/text payload from output candidates.
- Known non-password editable field: apply text-entry rules.
- Known non-editable field: preserve keys as non-typing.
- Conflicting non-sensitive evidence: typing unknown; do not guess a shortcut.

A failed call resolves waiting classification conservatively. If the API call itself remains blocked beyond its expected bound, diagnose the worker; UI/capture remain responsive and no replacement worker is created in M1.

Section 13.8 records how undetermined editability is classified (D-4).

While classification waits, raw collection and bounded private state updates continue. Resolve the input journal prefix on result/deadline. Never dump buffered sensitive events into diagnostics.

### 7.2 Text and delayed evidence

Use INP-3 layout/dead-key/AltGr processing and explicit IME state. Do not label a layout-derived character as proof that the application committed it. Under IME, use finalized composition evidence or unknown; never generate independent text from composing keys as though committed. Under IME without an observed commit (user decision, 2026-11-27): one `text_commit` with `text:null, status:"unknown"` is written per IME composition run that no TextEdit commit resolved. A run is a series of composing text keys in an approved, non-sensitive Editable field. It ends on a non-composing key or an IME state change, a field or focus change, a sensitive target, a gap, loss or other input boundary, Pause or Stop, or after `MAX_WAIT_US` of silence. A commit of the same field resolves the oldest unresolved run whose interval, extended by the late-commit window `MAX_WAIT_US`, contains its receipt; a commit lost after reaching the gate also resolves it (its loss row represents the text). Otherwise the unknown is timed at the run's last composing key, raised to the published prefix, never inserted behind written rows. At most 4 runs are pending (`MAX_IME_RUNS`); overflow resolves the oldest as unknown. A closing boundary resolves all runs before its rows. A cancelled composition also gives unknown. Code: `ImeRuns` in `core/src/platform/windows/input/text.rs`, used by the shared gate (standard and elevated).

Keep confirmed/inferred origin as metadata under a versioned schema if the baseline lacks that distinction. A text record is its own event; Ctrl+S and viewport keys are not text solely because they map to characters.

Password visits produce one aggregate with start/end and count, no per-key timing/identity. On focus end/pause/Stop resolve the visit once. Unresolved buffered keys in a potentially sensitive field are counted into that aggregate. Old evidence cannot reopen a closed visit.

Snapshot reservations for unresolved keys remain private. If classified as password/redacted, release per-key reservations without emitting per-key observation/drop records that would leak timing. Aggregated health may count suppressed work without identifying keys. Full visual blackout remains M3.

The Recorder’s Context owner selects standard native workers or collector reads scoped to a grant. Each collector request identifies the expected process/window, active visit and revisions, original request ID and absolute deadline. Focus and ancestor extraction use approved membership and native password precedence. Focus revisions invalidate subscriptions, scheduled IME, per-key IME and confirmed commits. The collector text-edit callback performs sender proof under its provider deadline and rechecks the exact visit and edit revision at its copy gate using the same live grant, witness and lease checks. The independent supervisor still owns timeout and teardown. Keep key staging deadlines and original callback/source times. For opt-in clipboard, the high collector supplies typed editable-focus fences only. The Recorder’s clipboard owner checks visit, focus, owner, format and sequence, and publishes only after an eligible post-read fence on the same visit.

### 7.3 Pointer element and pen

UIA pointer queries use physical point, geometry version, approved-window identity and start/end times. A cached result is reused only for the same valid context/point and the PDF age bound. Queries started after the click stay post_action. Do not relabel them as pre-action targets. Hung applications are not queried.

Pen collection parses every validated HID report by report ID/link collection and sub_index. Missing fields are absent, null states are null, signed values/ranges follow INP-11. Retain all contact/stroke samples. Source Scan Time mapping starts a new base after the PDF discontinuity condition; absent scan time remains null.

Link promoted pointer events only when stroke/time evidence is unambiguous. Pen and mouse observations retain separate provenance; do not count a linked promotion as a second physical press or discard pen measurements. No Wintab context is introduced.

Pointer requests preserve the original physical hit and root in addition to foreground scope and geometry. Approved hits within the Recorder’s access scope use the local backend. A point hit or separately observed window that requires the collector needs its own exact approved claim within the active grant. Inaccessible or changed targets produce unavailable evidence. Pen evidence follows the same selected input visit and existing decoder, without cross-source matching.

## 8. Observation algorithm

### 8.1 Trigger lifecycle

A trigger has a private request ID, monitor, geometry/continuity interval, event reference when publishable, role and timestamp. The CPU owner selects a FrameId for each eligible role. Selection and readback may finish in either order. The first public use with ready pixels submits one PNG job. A later use of the same source joins the pending operation, shares the job during Encoding or uses its recorded outcome in Done. Each logical use keeps its own approval and result.

Select from bounded frame history when input classification identifies a still trigger. Use its reliable source time directly or the single receipt-based adjustment in §8.2. Raw input candidates reserve journal order only and hold no frame payload. Suppressed input creates no still job. PNG owns the allocation through its last read. A completed result can outlive that allocation.

If a delayed request arrives after its eligible frame left bounded history, return unavailable/uncertain; do not select a later frame. Matching/UIA delay is not a reason to fabricate the before image.

Input-trigger monitor routing: pointer actions use the event's selected monitor; keyboard actions use all selected physical displays intersecting the approved focused window at receipt. Use the existing visit bounds and receipt proof. For a hook key, use Context's visit proof only for routing at the hook timestamp. Never infer permission from placement. A matched key uses the display set at its Raw Input receipt. An earlier hook cannot replace that set. Reserve independent operations per target. Publish Before and Seen together for each PreAction, and Next and Settled separately per target on release. No monitor waits for another monitor's image. All operations for the same published event use its Input reference. Resolve capture geometry independently after establishing physical membership. Finish the original reservation directly for an unknown monitor (`monitor_routing_unknown`) or a selected monitor without proven capture geometry (`capture_geometry_unavailable`). Keep geometry null in both cases. A paired registration carries a complete result with no frame slots. Deliver it once through the Before handle. Absence of a message is never a routing result. A point or focused window known to lie only on non-selected displays has unavailable capture geometry with reason `unselected_monitor`. It opens no still reservation. If final matching establishes this later, release the private request without a result, loss or retry. Without a capture route there is no CPU interval for a scroll burst. Report PreAction only at the first eligible tick per monitor evidence, device and axis after a gap of at least 300 ms. The Input owner retains only the last tick time for each such stream. A routed tick returns that stream to normal CPU handling. No deferred end observation is armed without a capture interval. A pointer event retains the unique display ID even if the selected capture is being reconfigured. Match both fields at the original packet time. Prefer the hook point. A receipt-only point gives at most uncertain monitor evidence. Seed the attempt from the UI display IDs. Context retains device paths across disconnection and pause, assigns unused IDs on discovery and dates changes of identity even at unchanged bounds. Do not attribute an earlier point to a later display. The display bounds come from the topology snapshot behind the `display` rows; nothing is captured from a non-selected display. Global start/final/idle observation operate independently on each selected available monitor. A confirmed-save signal identifies its affected monitor(s); absent application geometry, use selected monitors containing the approved window and record that routing basis.

### 8.2 Temporal selectors

CLK-2/6 retain the actual receipt and a reliable provider stamp or null, with stream order (recv_t_us, seq). PRIV-2 compares the applicable cutoff to frame capture and input receipt. Only the applicable Windows tick cutoff uses mapped tick_ms minus 16 ms. Do not use that offset for other external events. The first receiver must preserve uncertainty where no valid rule exists. A delayed notice never expands a source prohibition through receipt.

The current IMG-2 clarification uses one event boundary, independent of delivery delay.
- With reliable source_t_us, adjusted = source_t_us. Never subtract device latency from this value.
- Otherwise use the original recv_t_us minus the matched keyboard T8 or mouse T20 p99.9 delay exactly once. The receiver derives this boundary for the operation. Do not adjust again for a repeat, handoff, retry or write.
- before = newest frame with source time strictly less than adjusted.
- seen = newest frame with source time <= adjusted - refresh_interval.
- In the receipt fallback only, missing calibration leaves the provisional receipt boundary explicitly uncertain. No zero delay is implied.
- Without known refresh interval, seen is unavailable/uncertain.
- Choose within the same geometry/recording interval. Do not bridge pauses or monitor removal.
- For pre_action, resolve the foreground interval at the action boundary. A switch or loss of foreground strictly after the action cannot by itself invalidate Before or Seen. If ordinary selection fails at the action, apply the following narrowly scoped exception.
- Only a matched hardware pointer button down with approved Raw Input receipt proof, observed matching geometry, matching admission and no elevated visit may search before a timed foreground change covering the action. Exclude notification loss, unresolved timing, desktop changes and mixed runs. No admission prohibition may separate the predecessor from the action.
- For a covering run [start, end), stop at start − 1 µs inclusive. Stop the backward search at the end of the preceding foreground or admission prohibition. Require the complete source bounds inside this range and strictly before the adjusted action. Use the existing Before and Seen comparisons independently, with the original refresh period. Never subtract calibration or refresh from the prohibition boundary.
- Select by metadata first. Missing pixels yield HistoryLost when the selected work is absent. A subsequent source prohibition can still withdraw either half.
- A later eligible frame must not replace a missing earlier one.

Store logical before and seen references even when their image bytes deduplicate to one file. Missing seen must not cause a valid before to be discarded.

The published trigger and its fallback keep the same original receipt. The optional adjustment describes the selection boundary. A valid mapped HID Scan Time supplies the action boundary directly. An initial or reset scan clock has no precise provider time. Coarse Windows ticks alone never enter this branch.

For next use a reliable action-end time when available, otherwise the existing release receipt. Do not subtract the action-start calibration at release. A scroll burst ends 300 ms after its last tick. Keep the end boundary across a deferred selection and retain the independent owner deadline.

Next waits up to 10 seconds from the original slot time, matching Settled. A delayed poll checks already delivered frames before expiring an empty selection. The separate one-second limit for certifying the scroll input prefix stays unchanged.

For next after end time e, first search retained history for the earliest distinct captured frame whose source time is > e; only if no such frame has arrived yet, arm a future selector. Check the frame sequence/eviction boundary: if intervening eligible frames may already have been evicted, the first-frame result is unavailable/uncertain, not a later frame asserted as first. It need not have different pixels. A duplicate image still supplies a distinct observation time. No new frame is unavailable/pending, not a fabricated refreshed capture. A classified release carries the original end time even when normalization completes later.

### Motion and rest (IMG-2, INP-5, CTX-10)

Only after Input admits the action, supply its confirmed foreground to the matching still request. A missing hook stamp grants no permission. Preserve the original geometry, admission epoch and independent frame eligibility checks.

Only a low-level mouse move opens a pre_motion candidate. Before matching, compare the hook receipt with the preceding hook motion receipt using the existing 300,000 µs inclusive threshold. A first hook move qualifies. Update the receipt on every hook move. A Raw Input packet cannot reserve the pair, reset the interval or veto it through its receipt time. The matched row keeps the hook route even when Raw Input arrived first. Keep the existing approval, visit, geometry, sampling and Before/Seen selectors. This does not change button, wheel, pen or keyboard triggers.

For pointer_rest, Input records the observed hook point, approved foreground proof, focus generation, admission epoch and time of the last cursor movement. A move without a proven point cancels a stale target. Missing capture geometry alone does not cancel the timer. At 500,000 µs or later consume the due decision once, check the same focus, visit and epoch, then resolve the point against the display and capture maps at the decision tick. A new move restarts the interval. Use the certified tick for elevated input.

A non-selected monitor yields no still and no pointer UIA query. A known selected monitor without geometry yields capture_geometry_unavailable with its monitor ID. Unknown placement yields monitor_routing_unknown with a null monitor. For an eligible route use the latest eligible frame at decision time and request UIA for the same point and geometry. If the route changes after dispatch, the CPU still checks the original decision geometry. There is no wait for geometry or UIA and no second rest poll in Context.

Context first checks approval, window and root. Reuse an eligible cached read younger than 500 ms or link a pending request for the same point, geometry, window and root in the same foreground window instance and admission. An unrelated pending request gives pointer_query_busy without its ID. A new request returns its own ID immediately. The still carries the link when available. Preserve normal cursor appearance sampling, focus reads and pointer-down queries.

For CTX-10 button down, use the same Pointer scope at dispatch as for a pending read or cached result. A historical receipt visit remains eligible when the current visit has the same foreground window and process instance within the admission. For elevated visits only the focus generation and focus revision may differ in the binding. An unknown visit or a different target does not authorize dispatch. Use the original point, geometry and action time with the existing approval and hit checks.

Focus reads and text subscriptions follow the current focus generation. A focus-only change leaves the Pointer request, its deadline, original generation, action timestamp and cache intact. A point reply completes only the matching outstanding request. Real Pause clears the slot. Resume starts a new scope. Stop terminates reads without waiting for UIA.

From its first row the Context writer retains the unpublished FIFO suffix in memory. The existing 10-second Input cleanup pass submits the same cut snapshot to both writers. Publish receipts strictly older than 60 seconds. Keep the exact boundary until the next pass or Stop. Pause flushes the written prefix. Stop corrects and drains the tail before final health records. For UIA, intersect the inclusive read span with the half-open cut in the same admission epoch, using the row receipt for missing bounds. A focus-only cut applies to Focus and keyboard data. A full cut also applies to Pointer. Correct each read independently of the actions referring to it.

### 8.3 Trigger rules and overlapping actions

| Trigger | Algorithm |
| --- | --- |
| start | Arm per monitor at start/resume; select first valid frame after boundary |
| pre_motion | First hook movement after at least 300 ms without hook motion. Reserve Before and Seen once. |
| pointer_rest | Input waits for 500 ms of stillness in the same approved context. Resolve the route and initiate the observation and UIA together. |
| pre_action | Button down, first scroll tick, non-repeat key down outside text, or first key of text burst after >=500 ms gap |
| next | Arm on each matching button/key release; scroll ends at last tick +300 ms |
| settled | Start per-monitor stability watcher after action end; retain candidate and confirm 500 ms below threshold; give up at 10 s |
| observe | After last input +2 s, then every 2 s while changing; reset schedule on input |
| checkpoint | Confirmed save/checkpoint only; no inference from Ctrl+S |
| final | Retain newest frame before Stop; final-save settled only when a confirmed final-save signal actually exists |

Key/button pairing is per identity/device where available. Repeats do not open extra actions. Multiple overlapping controls keep independent end references. One arriving frame may satisfy several next requests; store separate logical references but one physical image. A held key/button need not wait for unrelated keys/buttons to release.

Scroll bursts are per device/monitor/axis and end after 300 ms idle; later ticks reset only that burst. If exact device attribution is unknown, preserve that ambiguity rather than falsely merge two known devices.

The CPU owner evaluates adjacent-frame scores once per monitor pass. Each existing Settled slot holds its own candidate and last examined frame ID. New actions leave earlier slots unchanged. The deadline is 10 s from the original trigger receipt, checked before confirmation.

### 8.4 Settled details

Use the Next frame strictly after the action occurrence, falling back to receipt when occurrence is unavailable. Use the burst end for scrolling and the save receipt for FinalSaveSettled. Reuse an existing FrameId and its work when available. For a pending selection use the same first-successor selector as Next. The source timestamp of the chosen frame starts its own quiet interval. For each following frame, compare the normalized adjacent-frame change score:
- score >=0.002: replace the candidate, reset quiet start;
- score <0.002: keep the original candidate;
- quiet duration >=500 ms with healthy active capture: resolve settled to the retained candidate.

A healthy desktop with no new WGC frame after a valid candidate contributes elapsed quiet time. The existing CPU deadline calculation uses the earliest pending confirmation. A pending score only affects runs crossing that comparison. A sequence discontinuity or a completed comparison without a score starts a fresh run. If no post-end candidate ever arrives, do not invent one. Pause, missing monitor or capture failure cancels the watcher. An app-hung flag does not establish completion even if its picture settles.

A foreground or admission prohibition interrupts an unconfirmed quiet run, even if it opens and closes between polls. Use the latest completed prohibition end for this admission and each slot’s own action cutoff. A candidate must follow the action strictly and may start exactly at reopening. Keep the prohibition history back to any retained candidate during metadata rotation. Wait for a new frame if necessary. Keep each original 10 s deadline and the exclusive input certification rule. This selection rule applies before confirmation.

The existing cleanup runs every 10 s and checks saved Settled and FinalSaveSettled occurrences for prohibitions in [source, source + 500 ms). A row becomes final for this check only when the interval end is more than 60 s old. Equality remains eligible for correction. The Stills writer checks the typed row in memory before append. A quiet end at or after the cutoff retains that row and its successors. Only the last checked prefix sequence is needed for Stop. The cleanup pass does not reopen or rewrite the file. An interruption drops just the affected occurrence with capture_interval_changed. Other references to the same image survive. Existing orphan cleanup handles unreferenced files.

The policy snapshot retains three cleanup periods plus 500 ms for maturity, scheduling and one missed sweep. If pruning overlaps a candidate, the checked prefix stops before it. The existing Stop correction checks quiet intervals only in the remaining suffix, including an early Stop. Capture authorization still applies to all references. There is no separate final traversal, timer or persisted cursor.

This implements the PDF adjacent-frame threshold, not exact equality to the first candidate. Slow visible change may satisfy settled. Actual completion stays unknown without separate application evidence.

pointer_rest and observe use their timer decision time and current eligible frame, not a fabricated input timestamp. They do not recursively generate before/seen pairs. Actual input-triggered pre_action/pre_motion use the two selectors above.

### 8.5 Readback, hashing, deduplication and priority

1. Capture submits CopyResource to the monitor’s staging texture in capture order. Release the still use of the source after ordered submission. Respect independent video use. Capture does not consult candidate roles, consumer progress or RAM occupancy.
2. Capture calls Map with D3D11_MAP_FLAG_DO_NOT_WAIT. For BGRA readback, thumbnail staging and software NV12 after a ready completion ticket, retry DXGI_ERROR_WAS_STILL_DRAWING once immediately with the same flags and resource. Do not wait, flush, signal or register between these two calls. A second busy result uses the existing one-shot rearm and resumes other work under the original operation deadline. No immediate retry without a ready ticket. Propagate any other error immediately. A failed Map supplies no rows and requires no Unmap.
3. On the same thread copy width × 4 bytes per BGRA row using the source RowPitch and the packed destination stride. Use the existing nonblocking checkout once for the final allocation from the 22-buffer pool. If empty, follow the existing pressure outcome and unmap without writing or retrying. Do not inspect occupancy first. Keep all mapped views local.
4. Unmap exactly once after the final read, including early exit after a successful Map. Never send partial data. Move the complete allocation and original metadata through the existing channel. Capture retains no still reference or completion state. On closure or cancellation release the allocation once under R12 §39. CPU matches frames and events in either arrival order and dispatches selected pixels to PNG independently of journal writes. When an arrival would exceed 20 retained images, CPU immediately releases the losing image under STILL_BURST §7.3. Process each arrival in order to restore two free places without waiting. The following steps run in PNG.
5. Hash versioned dimensions/format/color header and packed rows with full BLAKE3. Core and native-observation use the default BLAKE3 implementation selected for the build and CPU. The PNG owner hashes synchronously once per processed job. The input format and image filenames remain independent of the selected implementation.
6. Reuse an existing successfully saved image with the same digest.
7. Process each FIFO head once. Persist a new PNG through a temporary file and publish its hash path only after success. The journal owner continues independently.
8. Resolve all corresponding ordered observation slots and release buffers.

One PNG worker serializes deduplication and file publication. The start profile fixes the lossless screenshot compression mode (Fast by default or Fastest) for the entire attempt. The opening dev-log entry records png_compression. Pixel hashing and deduplication are independent of this choice. Still encoding uses a 256 KiB BufWriter around ProgressWriter. Only positive writes to the underlying temporary file report progress. The encoder finishes the PNG and flushes the buffer before sync_all and publication. A failed write, finish or flush prevents publication and follows the existing temporary file cleanup path. Only completed files enter the successful-image index. Hash naming is session-local. A completed outcome needs no retained pixels.

A ready job needs no rate token, timer or resubmission. Record queue age at processing start and measure source-to-publication delay separately. Keep the original frame and event times for all roles.

PNG executes jobs in FIFO order under R12 §37. On overflow of its local job queue, the priority order from highest to lowest is pre_motion/pre_action Before and Seen, Next, Settled, Checkpoint, Start, Final, then PointerRest and Observe. A new job displaces only a strictly lower priority. Among the lowest-ranked jobs the newest leaves first. A promotion changes the priority of the specified queued job without changing its position. The transport FIFO silently drops its oldest packet on overflow. CPU memory admission follows STILL_BURST §7.3 independently.

For a nonsensitive observation resolved as dropped, retain the reason and the available references. Apply the journal rules of R12 §36 to the parts received. Deduplication preserves every logical use. Hash only the versioned header and pixels. A change to visible clock text in the captured application changes the pixels.

An Action, Rest or confirmed Save during a collector-backed visit carries its exact visit, original time and geometry to CPU selection. Open only after healthy certified coverage from the shared Receiver/Context path. The CPU owner applies the temporal selector and calibration once. Private candidates share the CPU memory budget under STILL_BURST §7.3. GPU releases the still use of a native texture after the ordered copy under R12 §6, independently of visit certification. Readback, PNG/deduplication and the still journal check each capture against the scoped prohibitions available before publishing. Allocate a durable input reference only after input-journal sequence allocation. Allocate checkpoint context and route confirmed fixture Save only while the selected foreground and visit remain current. Compare the original control activation or fixture receipt QPC against the exact visit's exclusive certificate and the existing context and geometry proof. Await proof within the bounded staging window and resolve expiry or closure through the unavailable path. The Recorder control row retains the action, outcome and request ID. Any later checkpoint-context row keeps the original control receipt separately from the publication receipt. The standard routes also respect the source-change latch. A suppressed sensitive trigger leaves no individual observation trace.

## 9. Video slots and segment rotation

### 9.1 Slot selection

For each monitor and active segment epoch:
- Maintain integer slot boundaries from the configured encoding FPS; avoid cumulative floating-point drift.
- Decide a slot under the source-time watermark of section 13.9, which amends the earlier rule "when its interval closes". Select the newest eligible converted frame for that slot, or repeat the previous selected frame if none arrived. Allow two conversions per monitor for hardware encoding, one for software with shared staging and one for a format probe. At capacity mark the incoming slot with `conversion_pressure`. Keep active work in submission order. Each operation owns its output, frame metadata, matching thumbnail change, completion ticket and three-second deadline. Signal successive values on the same converter fence. Resume adjusts all occupied deadlines once. Deliver the ready prefix in order after applying epoch and prohibition checks to each source. The same newest-frame rule applies to hardware and software encoding. Capture supplies the originating period and source time for conversion pressure and queue displacement. The video owner maps them to slots.
- Use local segment PTS derived from slot start and a recorded common-clock offset.
- Preserve selected frame ID/source time on repetition.
- Before the first valid frame, during monitor absence or when queue admission fails, record encoded=false with a reason, no invented segment/frame index.
- Paused intervals have no frame rows. The clock gap is represented by pause/discontinuity metadata.
- Encoding outcome, not mere queue admission, determines encoded=true.

Keep capture source time, processing receipt time and slot PTS separate. Compute lateness using the PDF changed-frame evidence, not from duplicate pixels alone.

During a collector-backed visit, a closed slot can wait within the bounded staging window for its original capture receipt to qualify. Preserve the original slot PTS and record actual conversion availability. Check the selected capture and each full presentation interval separately. Expiry or a cutoff yields an explicit missing disposition. Suppress an entirely disallowed part. Preserve dependencies in a mixed part for the ordinary per-use correction pass. Standard-source scheduling keeps its existing timing. A late cutoff reaches already published media through revision-based correction.

### 9.2 Rotation

Video owns encoding and rotation. The PNG worker services the existing Finish handoff. Frames owns publication.

1. Request an IDR for the first submitted picture due for rotation. Route earlier outputs in order to the open segment.
2. Verify the boundary IDR and its SPS/PPS. Close the preceding segment with its last usable sample and resolve the corresponding slot rows.
3. For a nonempty part, Video sends Frames the rows, segment mapping and Finish reply endpoint in the same packet. It hands the writer to Finish and opens the new part with the verified IDR at local PTS zero.
4. Continue servicing the same encoder when the format is unchanged. Capture and Video continue independently of MP4 finalization.
5. Finish finalizes the part, releases the writer and flushes the file. Frames consumes the result, applies the publication and correction rules in §13.10 and releases journal rows in merge order.

The muxer receives already encoded H.264 samples and must not create a hidden second encoder. Its finalization must not depend on future input to the retained upstream encoder. Start with at most three outstanding owner-supplied video samples per monitor (including queued/in-flight leases); encoder-internal allocations are separate and measured. Pressure marks slots skipped rather than expanding this queue. If an encoder cannot operate under these ownership/readiness constraints, reject it in the startup capability check rather than add an unbounded handoff.

Capture does not wait for file finalization. The video queue is bounded; pressure marks skipped slots rather than growing indefinitely. Encoder delay, video input queue occupancy during rotation and the retained boundary IDR are accounted for. If a requested IDR never appears within the configured bounded rotation allowance, diagnose video failure and preserve the unfinished part; do not start an undecodable segment.

Use the PDF fixed VBR path initially; optional quality-mode switching is unnecessary complexity for M1. Startup capability checks select HW or SW before recording. During recording, §13.10 permits one reactivation of the same hardware configuration. The video owner closes the usable segment through the ordinary finish path. Resolve outstanding slots without output, including the refused input, as encoder_unavailable subject to the existing withdrawal rules. During hardware reactivation keep the same slot timeline, admission, geometry, capture source, numbering and publication prefix. Slots completed during the interruption retain their real times and the applicable display restrictions. Never resubmit the refused PTS. The next segment requires a fresh IDR with verified SPS/PPS and starts at local PTS zero.

When switching to software, account for completed slots up to the handover on the previous grid. Anchor the 15 fps grid at the start of the next unresolved slot and keep its index. Apply capture marks before this boundary on the old grid and retain later marks for the new grid. Set the encoded dimensions and staging bound for the new mode. Clear previous and candidate pictures. A residual hardware texture selected from the existing FIFO cannot supply software NV12. Resolve that slot as encoder_unavailable unless an existing higher-priority reason applies. Preserve the metadata of earlier segments.

### 9.3 Display transitions

DPI/desktop-position changes update geometry metadata without recreating the pool or segment when pixel format/size is unchanged. Size/rotation/HDR changes close the old epoch, resolve/drop old pending selectors explicitly, then create new format resources and segment. Old frames/jobs retain old geometry identity until released.

Monitor disappearance ends that monitor's capture epoch; other monitors continue. Active nonpaused slots for the missing selected monitor are recorded unavailable. Return creates a new capture item and epoch under the same stable monitor identity. First-frame and observation logic must not use a stale HMONITOR.

A true GPU device failure is diagnosed under the scope addendum, with no automatic device rebuild. Do not confuse expected topology reconfiguration with fault recovery.

## 10. Journals, disk, errors and Stop

### 10.1 Journals and pressure

Journal writes are append-only with one owner. Normal buffered flush every second; OS flush every ten seconds and on the PDF boundaries. Check and propagate each write/flush result. Never report a successful boundary flush when it failed.

Input/context/app queue targets remain 65,536/8,192/8,192 entries. Metadata and pixel queues have separate byte limits. Counter storage outside a full queue allows later gap publication. The inability to write the health journal must not recursively generate an unbounded sequence of health errors.

Check disk availability before Start and periodically; use the PDF minimum/reserve where expected duration is available. Without M2 task duration, use the PDF minimum and record duration-based reserve as unavailable rather than inventing hours. Low disk opens a pause reason. Resume requires explicit user action and more than the PDF resume threshold.

Reports use a bounded diagnostic snapshot: component, operation, error/code, times, configuration and queue counters. Never include buffered password text, arbitrary captured pixels or clipboard contents merely for diagnostics. Write the report into the selected output directory; if writing fails, display report-unavailable and the original error without redirecting it elsewhere. Use a temporary directory only before an output directory has been selected. No retry loop and no automatic transmission.

### 10.2 Stop sequence

Current integration (2026-12-06): normal closure and active post-capture repair have
separate lifetime rules. See §14 and the consolidated
[architecture §7](SCREEN_FIX_ARCHITECTURE.md#7-stop-final-correction-and-complete).

1. Fix Stop and the normal drain deadline (up to 10 s); close admission and retain the admitted prefix.
2. Close held inputs/visits, cancel unresolved future observations, finish producers,
   drain accepted image/video work, finalize segments and ordered journals within applicable closure bounds.
3. Enter active repair, join live correction, reconcile closed inventory and stage provisional media.
4. Finish the foreground observer after preliminary processing and its minimum post-Stop interval;
   drain callbacks and seal accepted evidence. A successful seal of the same append-only writer,
   path, row count and byte length identifies the preliminary input. Reuse its validated stage.
   Otherwise compare the sealed decisions and restage only when they differ.
   Keep the closed allowed runs for this correction within one shared 1024-record budget.
   If a period does not fit, read that whole period from the existing ordered evidence.
   For Frames and Stills independently, create a replacement only on the first changed row.
   Copy its original byte prefix and stream the rest through the existing writer.
   A second pass starts from each journal's latest validated path.
5. Validate staged content, install under Incomplete, validate installed inventory and strict package
   gates, and remove required superseded/work copies. Record the final approval revision.
6. Authorize atomic Complete publication under lifecycle arbitration only after those gates succeed.
   The ordinary Stop deadline does not expire active repair; session-end/suspend, failure,
   cancellation and disk-health restrictions still apply. Live cache state is insufficient authority.

A final-save settled observation is drained only if its quiet interval was already confirmed before the Stop boundary. Its image may finish encoding during drain. An unconfirmed watcher is cancelled at Stop with an explicit reason; no post-Stop capture window is introduced, and Stop itself does not initiate an application save.

If the applicable closure deadline expires before entering active repair, the controller reports timeout and the metadata owner never submits the Complete replacement. The ordinary Stop deadline does not impose that timeout on active repair. Preserve the incomplete manifest and diagnose the failure. Owners of blocking IO keep their resources until they return.

If Complete publication is authorized, keep the attempt active and show final publication pending when the waiting budget expires. Use the Windows outcome for the final status. The UI remains responsive and the recording lease stays with the existing owner through its exit. Pending publication uses the same single replacement call, with no retry, compensating manifest or automatic repair.

Shutdown and suspend retain the shorter PDF budgets for their existing operations. Apply a shortened Stop deadline to admission when the session-end timestamp is visible, even before the controller processes its wake. An already authorized Complete replacement retains its Windows outcome. The native session-end handler continues to use its bounded wait and can return while the recording owner still holds the attempt. Preserve unfinished parts when required work cannot finish. Ordinary rotation/sharing-violation publication retries must be bounded by the relevant finish deadline, never an infinite retry.

Stop before admission cancels pending consent, preparation and startup. Once admitted, Stop closes the current source and cancels any outstanding handoff. Stop from pause keeps the earlier admitted cutoff. For the Final image, use this cutoff as trigger_t_us for both saved and dropped rows. The actual Stop receipt still drives journal reservation and completion. When pausing a collector-backed visit, service the grant close handshake within its 750 ms closing deadline. The subsequent input/context catch-up to the retired cutoff has a separate 250 ms bound and ends sooner if the prefix arrives or Stop interrupts Pause. On Stop, the collector cleanup limit is 750 ms shortened by the session Stop deadline. Service the control and data lanes within that bound. A terminal host acknowledgement confirms cleanup after the active grant has reported closed. Continue independently receiving lane progress until the effective cutoff is received, both lanes exit, or the deadline arrives. Lane exit or the deadline can leave a shorter certified prefix. Settle only the exact retired visit below the earliest safe exclusive boundary and account for an uncertified remainder. If the required collector fails, retain the first cause, bound source shutdown and finalize the provable failed prefix through the existing owners. The operator sees a retained package path/count only after failed-manifest publication is confirmed. Reader-side input staging pressure tightens the retired visit cutoff at the original first-uncovered QPC. At Pause or Stop, publish the retained loss through the context boundary path using a monotonic journal receipt while keeping the original QPC, exact visit and per-producer native gap ranges in the payload. Stop while paused retains the earlier admission cutoff and uses the Stop receipt for newly reported loss. Optional source evidence describes actual launch, attachment, readiness/registration, selected coverage, blind and excluded tails, and observed stop. The standard helper retains its own evidence fields.

## 11. Concrete scenarios and expected results

| Scenario | Required result |
| --- | --- |
| Single click, unchanged pixels | Before/seen selected by time; next may reference a later capture with identical pixels; one file reused, multiple logical observations allowed |
| Cursor movement only | No cursor baked into captured pixels; no duplicate image files solely from cursor position metadata |
| Click changes a panel | Keep eligible pre-action frame and first post-release capture; settled references the beginning of the confirmed quiet period |
| Fast down/up before another frame | Preserve pre-action reservation; next waits for first eligible new frame, no later frame used as before |
| Drag with held Shift | Preserve held motion and modifiers; no still per motion sample; independent key/button release references |
| Rapid overlapping keys | Independent key lifetimes; share physical images when selectors coincide; bounded waiting and explicit drops |
| UIA completes after focus changed | Result cannot classify new-focus keys; old unresolved sensitive keys remain conservative |
| Password visit | One aggregate, no per-key input/observation/drop timing leaks |
| IME composition | Composing keys not emitted as invented committed text; use finalized commit evidence or unknown |
| Equal before/seen bytes, different frame IDs | Distinct provenance can refer to one image hash |
| No new WGC frame on static desktop | Not a failure; video repeats with original provenance; no invented next capture |
| More than 256 pending jobs / pixel limit | Apply priority/drop rules; capture and input remain responsive |
| Software encoder selected at startup | Video 15 FPS, capture/still timing unchanged |
| Pause while key/button held | Synthetic closure before pause; no ordinary input inside pause; resume is a new video epoch |
| Monitor changes during readback | Old job retains old size/version; new requests cannot select old-geometry history |
| Stop with pending PNG | Finish admitted work within budget or explicitly drop; manifest does not reference an unsaved successful image |
| Helper/encoder fails | Apply §13.10 for hardware stream errors. Report terminal losses and the actual data status. |
| Output disk write fails | Original failure remains visible even if diagnostic output also fails |

## 12. Verification

Static verification must trace each producer to its consumer, each retained resource to its release and each request to a terminal result. Review the scenarios above, especially queue saturation, asynchronous completion ordering and pause/Stop interactions.

Compilation and runtime tests require the separately established execution authorization. When run, distinguish source review, compilation, functional results and measured hardware results. Use supported Windows versions and pen hardware for their applicable scenarios. Timing and full T20 acceptance require the corresponding measurement setup.

Verify timing, GPU-memory budgets and Windows scenarios against the [M1 acceptance criteria](SCREEN_FIX_M1_SPEC_ADDENDUM.md#6-revised-m1-acceptance-mapping).

## 13. Detailed M1 algorithms

Apply the current M1 specification and journal schema. Sections 13.5 and 13.12 share the trigger rules in §8.

### 13.1 Terminal outcomes and the loss ledger

Every item an owner accepts reaches exactly one terminal outcome:
- Persisted: the row or file was written.
- Suppressed: withheld by approval, privacy, control or pause policy. It is counted per class only.
- Dropped: lost to capacity, malformation, deadline or source loss. It becomes a ledger entry and a typed `gap` row in the same stream.
- Unavailable: a required observation could not be made. It is an explicit row where the stream defines one (still, element, focus), otherwise a ledger entry.

Correlation quality is never a terminal outcome. It is metadata on a persisted row.

Ledger:
- Each stream ingress owns the ledger. Its key is (reason, producer); reasons and producers are closed typed enums. At most one entry per key is pending, outside the data queue.
- An entry holds a count (known, or unknown; unknown stays unknown when merged), the first and last receipt of the lost items, and optional native sequence and QPC ranges. Merging sums counts and widens ranges.
- A loss of a password, possibly sensitive or approval-unknown item is Sensitive, and so is a key record lost before its visit is classified (pointer and HID records keep their ranges). It is counted only, carries no time or sequence range and never becomes a gap row.

Emission:
- Pending entries are written as gap rows before the next row of the same stream, in ascending first receipt.
- A gap row's `recv_t_us` is its admission receipt: the maximum of the triggering receipt and the stream's last receipt. Its range fields keep the original loss times.
- At a pause boundary pending entries precede the pause row. Losses noticed while paused follow the resume row with their original ranges. At close they precede the final health rows.
- Capacity: before a data row, pending gap rows use the normal data capacity. If it is full they stay pending in the ledger (a silent channel eviction does not create a gap), and an idle producer wake offers them again. Gap rows are emitted in reserved capacity before boundary rows and before a health row, by a blocking priority send when a waited flush finds the queue full, and at close in the ingress tail. Health rows always use the reserve. The reserve (24 entries above the data limit) is shared by gap batches, boundary rows and health rows. When it is full, a gap batch stays pending in the ledger, and a boundary or health row fails with a distinct `reserve` journal failure (F). Failure to append one is a journal failure (F) and produces no further health row.
- The frames stream never records a loss. Video losses are slot rows with a reason (13.14).

Health rows:
- They are written when the condition occurs, never with a null `recv_t_us`. A condition before the session clock exists goes to diagnostics and the manifest only.
- While paused they are counted and reported with the resume row, or at Stop in a `paused_summary` row.
- The Context journal owns capture diagnostics through the final flush, including when input exits without handing off a prefix. It accounts for each report it receives exactly once. A condition detected during a pause contributes only to that pause's counts, including on Stop. A PNG write failure detected during the Stop drain is recorded with its original detection time. A failed send because the capture health sender is unavailable or the queue is closed increments `omitted_health`.
- The capture health FIFO holds up to 256 waiting reports. On overflow the newest report replaces the oldest waiting report. The send succeeds. Only dev-log tracks replacements, separately from `omitted_health`. Draining the FIFO frees capacity for further reports throughout the attempt.

The manifest `health` block holds pauses, gap rows, blind intervals, dropped stills, `recovered_prefix: false`, per-stream dropped totals by reason and suppressed totals by class, the activity losses (13.2) and `omitted_health`. The reader reconciles it with the stream summaries.

### 13.2 Fault classes

The controller owns the classification. Owners report typed `FaultReport` values; none decides the attempt outcome.
- F, attempt failure: the Stop path runs and the first cause is retained.
- L, activity loss: the activity stops for the rest of the attempt, a health row and blind or unavailable intervals are recorded, and the UI shows "Recording degraded". L-required covers input and the video of one monitor. L-auxiliary covers stills/PNG, UIA, clipboard, cursor assets and identity resolution.
- G, recorded loss: a ledger entry, an unavailable row or a bounded blind interval.

| # | Condition | Class |
| --- | --- | --- |
| 1 | Journal append, flush or close failure | F |
| 2 | Manifest publication failure; a required segment unfinalized or unverified at the Stop deadline (including a segment interrupted during IDR rotation, once the Stop deadline has expired) | F |
| 3 | Clock or controller failure | F |
| 4 | Capture-thread failure that is not a topology change (for example GPU device loss) | F |
| 5 | Admitted collector source failure (host, transport, authentication, protocol, lease, witness regression, readiness deadline, required access on the current grant, failed standard-helper check on return) | F |
| 6 | Collector provider call still running at request deadline + 750 ms | F |
| 7 | Collector input-lane write outstanding beyond the 500 ms coverage stall, or control-lane write beyond the lease | F |
| 8 | Collector request deadline expiry where the call returns before deadline + 750 ms | G |
| 9 | Terminal encoder failure after applying §13.10 or failed segment preparation on a monitor; a segment close or rotation part failing before the Stop deadline expired; encoder release failure at a format change or at Stop | L-required (that monitor's video) |
| 10 | Helper exit or transport break | L-required (input) |
| 11 | Input producer progress stall | G (blind interval) from 250 ms; L-required (input) from 5 s |
| 12 | Required Raw Input registration loss or required hook loss (D-2 B) | L-required (input), blind until Stop |
| 13 | Opening or resume resync not possible; non-ordinary foreground | G (bounded blind interval) |
| 14 | UIA client open failure, or one UIA call blocked longer than 1 s | L-auxiliary (UIA) |
| 15 | After consuming ready identity replies, the oldest unanswered request is at least 2 s old from submission. Approval takes effect only at receipt by Context. | L-auxiliary (identity resolution) |
| 16 | PNG encoder exit | L-auxiliary (stills) |
| 17 | Clipboard worker exit | L-auxiliary (clipboard) |
| 18 | Queue overflow, malformed packet, unknown device, optional device failure, display enumeration race, identity failure for one spelling, hotkey stall, late suspend finalization, per-request UIA, IME or element timeout | G |
| 19 | Historical verifier timeout | Retired for ordinary recording (VID-7) |
| 20 | Frames staging overflow after one slot interval of waiting | F |
| 21 | A video worker's frames mark does not advance for T while Recording | F |

Rules:
- A condition escalates only at the boundary listed in the table.
- The result message of a failed attempt names the first F. The primary cause in diagnostics is the first F or L; later reports are attached as secondary causes. F reports beyond 32 are counted, and identical F causes are reported once. A Stop-deadline timeout never replaces a recorded cause.
- The disposition takes the first matching line: any F gives `failed`; L-required video or the selected-monitor rule (13.11) gives `video_unavailable`; L-required input or an input-certification shortfall at Stop gives `input_unavailable`; otherwise `recorded`. L-auxiliary and G never change the disposition; they appear only in `health`.
- The component is the reporting owner: COM/MF initialization and monitor preflight report video; topology, display enumeration and OS capability report capture; approved-application preflight reports context; hotkeys, disk, environment and clock report the controller; the indicator and window tracking report the interface; the input worker reports the receiver; helper errors report the input helper.

Implementation notes:
- Row 16: the journal thread owns Stills and the PNG worker owns encoding. An encoder panic is caught; it is reported once as an L-auxiliary loss with a health row, and this and every later job resolves as `still_dropped` with reason `png_worker_unavailable`. The still journal and the recording continue. A still journal failure, or an exit of the worker outside the encoder, stays F (row 1) with no extra L report.
- Cursor assets: a panic of the cursor asset owner is caught. The assets it already published keep their inventory entries; later assets are unavailable, and the context owner reports one L-auxiliary loss on its next health poll. A panic after the context loop's last poll keeps the inventory but is not reported.
- Row 7: the collector writes status records on its owner thread with the 750 ms cleanup bound as their write deadline, the same bound within which the collector supervisor requires that thread's progress outside cleanup; a write still incomplete then fails the lane. A stalled Recorder command or query write is a transport failure, not a readiness-deadline expiry.
- Row 17: a clipboard worker exit is reported once as an L-auxiliary loss with a context health row. No replacement worker is started, so no later clipboard events are produced.
- Rows 20 and 21 belong to the per-monitor frames lanes (13.14).

### 13.3 Input prefix and closing certification

While open, the exclusive bound is the minimum of all five producer progress marks and the Receiver admission bound. At the FIFO head apply SequenceMulti to the pending family (keys or buttons) in the existing ordered slots. Use all records in that family, including queued competitors beyond the bound. Never consume a partial sequence during validation.

1. Require every member strictly below the bound and in the same admission epoch. Require one known Raw device, complete scans for keys, and ordinary compatible records. Defer to Multi for pending synchronization, removal, reported gap, a head crossing a continuity boundary, injected or promoted observations, VK_PACKET, an AltGr companion for keys or pending wheel data for buttons.
2. With both sources present and equal counts, validate every corresponding pair in provider order before deciding any pair. A complete compatible sequence is decided immediately. No additional distance cutoff or message tick comparison applies. Keep Raw receipt order for the resulting transitions.
3. With unequal nonzero counts, if every record describes the same compatible transition across sources, apply the existing ambiguous cluster decision to the group. Otherwise defer to Multi. Never resolve a repeated transition by nearest time alone.
4. For one-sided input and all other refusals, leave the original slots intact for Multi. The existing component rule can release a certified unique pair immediately with consistent order and no continuity or promotion conflict. Retain the existing guard for unresolved components. Reported loss, barrier and removal checks still apply. Neither a later competitor nor a subsequent poll reopens a decided pair.

Only the contiguous resolved prefix advances held state, Gate, Stills and journal publication. No new timer or progress message is needed. The dev-log summary `sequence_multi` reports decided sequence runs and equal, unequal and missing ticks of matched key/button pairs across both paths at discard. No event values are logged. Tick use for admission and late evidence is unchanged.

At closure use the following rules for pending records.


- An item with receipt t below the cutoff is decidable when every producer's progress is at or beyond min(t + window, cutoff), or the producer has delivered its final progress. At a closing boundary every item below the cutoff is decided with the candidates present; missing partners are treated as at expiry.
- `Discontinuous` marks only items whose window crosses a recorded gap, barrier or device removal. It is metadata, not a reason to suppress.
- Waits for final progress: the existing 250 ms at Pause; at Stop, the Stop deadline minus a finalization reserve (`STOP_FINALIZATION_RESERVE` = 2 s). Under the 10 s Stop deadline about 8 s remain for certification; under the 3.75 s session-end budget about 1.75 s.
- Items after the last progress of a producer that did not deliver final progress are Dropped with reason `producer_stall` over [last progress, cutoff). At Pause this range becomes a blind interval before the pause row (G). At Stop it is recorded as `uncertified_closing_tail`, an input-certification shortfall (`input_unavailable`).

Multi fallback and closing outcomes (keys and buttons): a cluster is a connected component of compatible raw and hook records within ±20 ms, in one admission epoch and not separated by a gap, barrier or device removal. One raw and one hook, mutually unique, give one paired row (`matched`, or `missing_scan`). Hooks alone are hook-only (13.4). Raw alone gives one row per raw record (`unmatched`). Otherwise the component gives exactly one row per raw record with `correlation: "ambiguous"`, hook-only fields null with reason `ambiguous`, and cluster sizes; excess hooks are suppressed as `cluster_excess_hook`. Ambiguity does not spread beyond its component. Every record ends in exactly one row or one count.

#### 13.3.1 Comparison controls and limits

Multi, Separate, Timeline and the immediate one-sided Sequence variant are test controls. Production uses SequenceMulti. A poll can expose different pending competitors. Reported gaps participate in continuity checks. Silent loss can make two physical histories indistinguishable when one copy of each action survives. Equal ticks alone cannot establish identity, and a tick can be missing on buffered input.

**Rejected shortcut under test.** Timeline replays each certified microsecond separately, ignoring already queued later receipts. Suppose the first Hook was silently lost. Raw A arrives at 0 µs, Hook B at 18,750 µs and Raw B at 18,850 µs. A single update covering all three exposes two compatible Raw candidates. Timeline would associate Raw A with Hook B, misattributing B's position for a button. With a real update between the last two receipts even Multi can make this mistake. Test identities in addition to row counts, origin, held state, Gate 3 and PreAction. The failure count in this constructed example is not an estimate of field incidence.

**Separate also has a counterexample.** If the early certificate arrives while an incompatible wheel run blocks publication, Separate can decide the false pair before Raw B arrives. Multi may see both candidates by the time the wheel clears. A similar difference is possible when several certificates arrive within one poll. A speedup associated with an incorrect pair is a failure. Compare the same surviving Raw IDs across policies, since hook-only and absorbed rows can change the number of outputs. Treat Separate as experimental.

Run `cargo test -p screen-fix-core --release --lib --features dev-log -- r17_joint_origin --nocapture --test-threads=1` on Windows. The synthetic comparisons include the production constructor and the earlier controls. Use the SequenceMulti run for production results. Each loss schedule covers key and button, silent loss of Raw A or Hook A, and three relative receipt orders for B. Sparse has no intermediate progress, dense has separate polls, batch has the dense marks in one poll, and wheel retains an earlier unresolved scroll. The loss tests assert expected counterexamples by identity. A passing test does not imply zero misassociations.

`sequence_loss` reports pair identity outcomes and modeled issue delays per surviving non-wheel Raw receipt in microseconds. `sequence_loss_summary` groups the outcomes by policy and delivery schedule. `origin_loss_elapsed` measures elapsed time from the first surviving scheduled non-wheel Raw receipt to matcher output, including wake jitter. The batch replay models availability at intermediate updates. These tests do not measure native helper, IPC or journal latency. Only complete histories use the non-text Gate fixture.

### 13.4 Hook-only foreground attribution

There is no separate Receiver-owned timeline. The Context owner's visit history plays that role (`Context::hook_receipt`). It holds the current approved visit and up to 32 ended visits, each with its start and the receipt through which a context sweep verified it unchanged. `Context::prune_visits` drops ended visits whose end lies more than the 16 ms uncertainty before the published input prefix, except the visit of the active key focus.

For elevated input use the certified visit with receipt r strictly after the accepted held sample. Apply no 16 ms opening offset. The ordinary sweep and seam rules below do not apply to that visit.

An ordinary hook-only record with receipt r is approved when:
1. one approved visit started at or before r − 16 ms and was verified unchanged through r, so no change lies in [r − 16 ms, r];
2. that visit has ordinary access;
3. a context sweep has processed notices through r. Until then the receipt is pending.

If condition 3 is not yet met, the record waits within the existing classification wait. Otherwise a failed condition suppresses it as `approval_unknown` (Sensitive).

Visits and focus generations stay window-level. For a pointer record, a focus change inside [r − 16 ms, r] is attributed to the later visit when both visits are ordinary visits of the same approved process instance and the later one replaced the earlier in the same sweep, with no other foreground in between (rule 6); this includes a switch to another top-level window of that process. Any other switch inside the interval, or a seam with an elevated visit, leaves a hook-only record `approval_unknown`. A record with Raw Input evidence (raw only or raw plus hook) is checked against the approved process instance at its raw receipt instead (`approved_receipt` in `input/gate.rs`). For a pointer or other non-key record that is enough, including a record whose focus is historical or unknown. A key with a hook part additionally needs the current visit's focus; a historical or unknown focus makes it `approval_unknown`.

Keyboard records (keys and VK_PACKET) also require:
4. one visit and one focus generation covering [r − 16 ms, r];
5. that generation's classification resolved within the 500 ms classification deadline. Non-text keeps keys, editable follows text rules, and password, possibly sensitive, unresolved or expired goes to the redacted aggregate.
6. If condition 4 fails because the focus changed inside the interval while the foreground stayed in the same approved process instance (two ordinary visits, the later replacing the earlier in the same sweep, with no other foreground in between), the record is counted into an adjacent open redacted aggregate, or else as a Sensitive `focus_uncertain` suppression. Any other change inside the interval makes the receipt unknown (`approval_unknown`).

Origin follows INP-7 precedence: promotion signature, then hook injection flags (`injected`), then device evidence. An injected hook may pair only with a NULL-handle raw packet of the same kind and identity. Injector hints are serialized by hint name. `late` is null for injected hooks.

### 13.5 Motion and wheel association (D-7 B, 16 December 2026)

- Each approved hook movement supplies one cursor sample before §6.2 thinning. Keep producer QPC, sequence and the separate hook and Raw position receipts. While open, a key, button or wheel transition within the motion window seals the preceding movement once its receipt is strictly below the exclusive bound. Check both pending records (slots) and the next decided row (decided). Keep the movement before the transition, including Hook → movement → Raw. Without such a boundary use the original 20 ms window from the first movement, capped at closure.
- Within that window use one Raw receipt group (equal QPC, ordered by sequence). Stop at a transition, a pending boundary, removal, continuity loss or change of admission. If hooks arrive first, use the leading hook run. Otherwise take at most one hook per packet. Pair equal counts in provider order only for one observed device and compatible samples. A competing adjacent same-side observation at equal or shorter distance vetoes a singleton association. Distance alone never establishes a pair.
- Sum only a leading group of simultaneous relative packets from one device with one compatible hook. Keep absolute observations separate. Unresolved observations follow the independent hook and Raw paths. Approved residual Raw motion contributes to per-second `input_health.raw_motion` with its original receipt and does not create an extra cursor event while the hook is healthy. Each packet contributes once.
- While the pointer hook is missing or lost, raw packets drive Input sampling only. Keep pos null with its reason and preserve pos_recv independently.
- Wheel (Multi). Use the existing run of pending wheel records on one axis in the same admission epoch and continuity interval. Consecutive members are at most 20 ms apart. At the 32-record cap keep the last balanced cut if one exists. Otherwise retain all 32 records. Never shorten a smaller run to exclude an unmatched or uncertified tail.
- While open, decide the whole run early only when all five progress marks and Receiver admission strictly exceed its last receipt. Require equal nonzero Raw and hook counts, one known Raw device and no known continuity gap, barrier or removal in any member’s candidate window. In receipt order within each source, each ordinal pair must be compatible (including axis, signed value and injection rules) and at most 20 ms apart. This applies to one pair and to multiple pairs. Preserve Raw reporting time, both receipts for approval and ordered delivery of interleaved rows.
- If the early conditions fail, retain the guard through the last receipt plus 20 ms. At closure use §13.3. In both paths use the existing ordinal decision. With equal counts and a common Raw device field, pair by ordinal. Early eligibility checks do not change the expiry rule. With both sources present but no such pairing, emit each hook with unavailable Raw values and `ambiguous` correlation. Absorb the Raw records into the first hook row. One source alone stays unpaired.
- An already decided run is final. A later one-sided tail is handled separately, even if waiting for it would have made the combined run ambiguous. The 300 ms scroll burst in §8 is independent of these matching decisions.

### 13.6 Ordinary-key state across boundaries (I4)

- Each resync reads the state of all virtual keys into private state only (`KnownUp`, `KnownDown` or `Unknown`). Ordinary keys get no synthetic edges.
- The first down of a `KnownDown` or `Unknown` key after a boundary, and its later autorepeats, are published with `repeat: null` and `held_across_boundary: true`. It is not a press, does not open a `pre_action` trigger and does not enter the published held state.
- A key up without a published down is published with `press_unavailable: true`.
- Text inference ignores `repeat: null` downs.

### 13.7 Liveness and blind intervals (I5)

Sample Instant before the power callback reads QPC. Limit the first suspend deadline to the original two seconds. An unknown suspend QPC makes the deadline immediate. An unknown resume stays unknown. The four correction inputs receive their events before the sender takes the registered watch. Register before reading the local queue. A cycle number prevents an earlier cycle from overwriting a newer one. A late same-cycle suspend preserves an observed resume. No total order is guaranteed among concurrent callbacks. The first callback taking the watch supplies the deadline. Eviction before registration may lose evidence.

- An input producer stall opens a blind interval after 250 ms of awake time and becomes L-required input at 5 s. Only records of the stalled producers are dropped; hook-health transitions inside the stall interval are not counted.
- A malformed packet is skipped and counted (G), not fatal to the helper.
- `input_health` rows report per-second coalesced, thinned and suppressed counts. The per-second suppressed counts exclude the privacy-adjacent classes (approval unknown, not approved, control uncertain, cluster excess) and the AltGr companion key, which is counted only in the stream summary.
- A helper failure noticed after the pause prefix is published writes no runtime input health row; the final activity-loss row remains.
- Suspend-excluded elapsed time comes from each receiver’s local power marks for this attempt. A mark without a QPC gives an unknown interval, never zero, and an unknown interval never produces a fault.

### 13.8 Focus classification (D-4; clarifies CTX-9 against section 7.1)

- D-4a: a successful read with IsKeyboardFocusable true and neither Value nor Text pattern gives `editable: false` (non-text, keys kept) for every control type.
- D-4b: a present pattern whose read-only attribute is unavailable gives `editable: null` and a redacted visit. This includes the case where Value pattern presence itself is unavailable and `ValueIsReadOnly` is unreadable.
- D-4c: a mixed Text read-only attribute with IsPassword known false gives `editable: null`; keys are published with `typing: "unknown"` and no text is inferred.
- D-4b and D-4c have no journal sub-reason. Both give `editable: null`; the distinction is the text target class: possibly sensitive (redacted) for D-4b, typing unknown for D-4c.
- D-4d: `HasKeyboardFocus` false marks the read stale; it is reissued once within the classification wait and redacted if the wait expires. `HasKeyboardFocus` unsupported is resolved when the element came from the focused-element query and a native focus snapshot taken from `hwndFocus` confirms the same window.
- Unchanged: read failure or timeout, IsPassword unknown and password give a redacted visit.

Read corrections (C1):
- Value read-only with Text writable gives `editable: true` (CTX-9 "either … is false"). Value read-only with Text undetermined gives `editable: null`, redacted. A present Value pattern with its attribute unavailable and Text read-only or absent gives `editable: null`, redacted.
- `UIA_E_TIMEOUT` and an exhausted call budget are reported as `timeout`, not `unavailable`. Each provider call gets the remaining budget, with a 10 ms minimum.
- When no `hwndFocus` exists, the `hwndActive` fallback serves keyboard layout and focus identity only. Its password evidence is unknown, the UIA read is treated as stale, and the target is possibly sensitive. Clipboard focus checks exclude it.
- Invariant for every consumer of `FocusAtReceipt.password_style`: `None` never means "not a password". Only `Some(false)` is password-safe.
- An IME state without a focus snapshot is unknown.

### 13.9 Video slot decision and encoder service (VID-4, supersedes D-10 A)

- Decide [start, end) at the first opportunity at or after end. Use the newest eligible ready source in that slot. A future source stays at the head for its slot. Do not wait for a later source or for conversion after the boundary. Preserve the existing repeat, missing-source and late-frame rules. An arrival for a decided slot increments arrived_after_decision.
- Pause and Stop shorten the last slot at the exclusive cutoff. Preserve the slot grid, PTS, geometry, elevated source restrictions, withdrawal and the independent GPU timeout. For ordinary QueuePressure the lateness threshold is one slot duration after the end. There is no added grace.
- New segment and frame records write zero for slot_decision_grace_us and decision_grace_us. Recovery uses the value in each original row.
- The video owner waits on its existing Wake until a slot, lifecycle deadline or the existing five-second codec progress limit becomes due. A resolved missing slot advances immediately. When the input is busy, release of the tracked sample wakes the owner after releasing its lease.
- At the end of an asynchronous stream, send END_OF_STREAM and use the existing Drain through METransformDrainComplete even when no picture was submitted. Start can already have issued NeedInput. During Drain these events grant no input requests for this or the next stream. Only an empty synchronous stream skips Drain.
- Determine the hardware MFT mode once per instance during configuration. A missing MF_TRANSFORM_ASYNC attribute (MF_E_ATTRIBUTENOTFOUND) or zero selects synchronous operation. Propagate other attribute read failures with their HRESULT through configuration. Unlock asynchronous transforms at configuration. The Microsoft software encoder uses synchronous operation. Reuse the configured mode for qualification, Start, prefix restart and Drain. A fresh activation determines its own mode.
- For asynchronous transforms issue one BeginGetEvent at a time. The callback completes EndGetEvent and sends the event type or error to the owner through one reply slot with the same Wake. Only the owner requests the next event and performs input, output and drain. For synchronous transforms read output after submission and during drain until MF_E_TRANSFORM_NEED_MORE_INPUT. No periodic codec poll.
- Same-size geometry changes (DPI or position) keep the repeat source. Capture forwards source timing and epoch identity without waiting for a timeline. The video thread constructs its own slot timeline from the epoch origin, effective frame rate and next slot index, then applies the received marks. The `timeline_pending` counter and slot label remain readable for historical manifests only.
- Video uses capacity_for(effective FPS) for the segment index and the two-segment staging limit. A format transition with retained rows keeps the larger staging limit until they drain. Capture evidence and the Frames merge budget use capacity_for(max(requested FPS, 15)) throughout the attempt. The monitor FIFO capacity is independent of these row limits.

### 13.10 Segment verification, encoder selection and encoder recovery (V3, V4, REL-6)

- The video owner handles a failed MFT stream call (events, input, output or stream control) or expiration of its existing progress watchdog. Input preparation, owner callbacks, segment preparation, interrupted IDR rotation, journal and publication errors keep their existing outcomes.
- Retain the native error in video_failure health with ongoing=false. Use the existing error teardown, close the segment under §9, release the failed MFT through ShutdownObject and call configure once with the same activation, device, video format, strategy and advertised type index. Record the attempt in encoder_negotiation. Its qualification field describes configuration success. Only the first verified IDR accepted into the new segment establishes recovery. A failed release ends video on this monitor. If configuration fails or the reactivated stream fails before that IDR, including failure of initial header or IDR verification, proceed to software selection.
- Check the current admission and format request before and after the native reactivation. A closed admission ends the prefix at the existing cutoff. Defer pending activation to Resume, and start no further stream on Stop. A real format request follows §9.3. Keep the original deadlines, converter, capture pipeline and probe route. Same-configuration hardware reactivation skips capability selection.
- For software use the existing VID-6 selection at 15 fps, starting at native size and using the ordinary reduced-size search if needed. Each 30-picture check schedules the last input 29/15 seconds after its origin. Include elapsed time in slot accounting under §9. Observe the existing admission and format signals during selection. Pause defers interrupted selection to Resume, Stop ends it and a format change takes precedence.
- Send the probe picture request through the existing probes channel. Capture retains the converter that produced the successful NV12 input. After qualification Video sends InstallSoftware on that channel without an acknowledgement. Capture discards pending hardware conversions and installs the retained converter. Preserve WGC, capture epoch, source geometry version, image and still delivery. Report the new mode as ready only after the first verified IDR enters the new segment. Exhausted selection or a failed active software stream ends video on this monitor. Keep the software mode until a real format change.

- At rotation, finalize the MP4, release the sink writer and flush the part. Each journal timing pair comes from a successfully written sample. Frames receives the finalized media with its resolved rows and checks authorization and the deadline before renaming the part. An unpublished part contributes no published segment.
- Full decoding remains applicable to actual media correction, REL-3 recovery of a remaining part, and the closed-package gate before Submit. Gate 2 compares each decoded picture with its journal timing within 1 ms.
- Finalization and publication errors follow the existing failure paths. An unfinished required segment at the Stop deadline remains a required finalization failure.
- Display read failures give unavailable fields instead of failing. An output whose color mode or rectangle cannot be read affects only that monitor; another selected monitor still resolves. HDR without an SDR white level uses the system BGRA8 conversion with a health row. Encoder selection failure at reconfigure is L-required for that monitor (capability selection, not recovery). Rejected hardware candidates are recorded with their causes (`encoder_candidate_rejected`), also when the selection fails because no encoder qualifies.
- During initial selection the video worker alone holds the device. Before capture starts it calls `encoder::probe_input` and polls the conversion locally. For software input the converter copies active mapped rows locally into the final MF buffer and releases the mapping under R17 §6.
- During a format change the video worker requests a picture from the capture owner. In `serve_reconfiguring` that owner starts and polls `ProbeInput` on the probe device with its completion service. When the download service is attached it copies software input through `download_video`. The owner returns the picture or conversion error to the video worker, which performs the encoder check. The conversion deadline applies on both paths.
- On a failed or interrupted Capture probe, return the outcome to Video immediately. The same probe slot retains the conversion while the CPU owns a copy. Service its release through release_discarded_copy on ordinary Capture passes and during Pause. The existing GPU wake signals CPU completion or cancellation. The expired probe deadline no longer schedules work. Keep both memory guards through the final CPU access, including terminal teardown under R17 §6.
- At Pause, publish the resolved prefix and close the lane mark once all staged rows have drained.
- Hardware format negotiation (A7.11) extends the existing native-first/binary size search. For each size, try `full` (codec controls, full H.264 output, full NV12 input), `types_first` (same media types, then codec controls), `minimal_output` (output without optional color attributes, full NV12 input, then controls), and `encoder_type` (clone each driver-advertised H.264 output, supply required shape/profile/bitrate, then controls). In every strategy the supported B-picture-count control is set to zero before setting the output type (VID-5); the deferred controls above are latency/VBR/peak/GOP. The last strategy sets NV12 input first where accepted; an output-first MFT returning `MF_E_TRANSFORM_TYPE_NOT_SET` may advertise its output without input, which is set after output. Advertised types are tried in driver order on separate transforms, up to 64; an activation/device/input failure before reading a type ends that strategy without advancing its index; enumeration errors and limit exhaustion are explicit diagnostic outcomes. A driver-provided type is never accepted merely because it was advertised.
- During capability selection every successfully configured attempt runs the existing 30-picture check, including SPS/VUI, dimensions, FPS, PTS order, no B-slices and initial/forced IDR. Existing B-frame rejection ends that hardware candidate; an admission interruption ends selection. ShutdownObject releases the activation's cached object before another attempt. A shutdown failure ends selection rather than risking instance reuse. Remember both the size and negotiation strategy/type index for the final re-creation of the best size, and repeat its self-check. Software keeps the original `full` configuration.
- NV12 conversion remains studio-range BT.709 gamma 2.2. Minimal output negotiation omits optional output color attributes only; the input retains them. The existing SPS parser rejects explicit conflicting VUI. The MP4 output media type is labelled with the converter's color attributes, including when VUI is absent, without renegotiating the encoder after a successful probe.
- Each attempt reports monitor, encoder name/mode, source and encoded sizes, FPS, strategy, advertised type index, qualification result, failing operation and HRESULT (null for non-native failures). The controller retains the first 4096 entries across all selections and counts omissions independently of loss/health queues; finalization places the history in `manifest.encoder_negotiation`, even on failed startup or an interrupted format selection. Development logging emits one line per attempt. A process crash before final manifest publication can still leave the pending manifest without this history.

- Suspend: a monitor that has not closed its open segment within 2 s of `PBT_APMSUSPEND` writes `suspend_finalize_late` and finishes after wake (D-5 A). The encoder watchdog, the elevated prefix wait and the conversion deadline restart on a suspend.

### 13.11 Session and completion rules

- D-6 A: complete requires usable video for each selected monitor in each interval in which it was present and admitted. An admitted interval of a present monitor counts as without video only if it has no encoded slot and contains a slot that starts later than the interval start plus G; shorter intervals are counted in `short_intervals_without_video` and do not affect Complete. Approval-suppressed slots lie outside admitted intervals.
- Hotkeys under R17 v7. While serving control input the controller renews its progress mark at least every 50 ms, also without messages. An observed progress gap over 250 ms of known awake time records a control loss. Keep processing later activations. Registration belongs to the controller. An actual registration or dispatch failure is reported separately. Never advance this bound on a heartbeat alone.

- The countdown is held during lock, secure desktop and sleep. When the countdown ends with a non-approved foreground, or no readable foreground window, the start is held, not failed (user decision, 2026-11-28): nothing is admitted, the UI shows "Waiting for the approved application. Bring it to the foreground.", and the foreground is re-read on the controller cadence (25 ms) with no timeout. As soon as an approved foreground is observed, the full admission check (window coverage, processes, foreground) runs and recording starts at once, without a new countdown; the source (standard or elevated collector) is selected for that foreground, and an elevated target takes its consent and readiness path. A lock, secure desktop, sleep or pause during the wait discards any pending admission check and restarts the countdown when it clears. Stop during the wait is a cancellation: no failed package and no diagnostic report. An unverifiable foreground process (open, image path or access failure) still fails startup. An admitted failure is reported as a retained recording with its package path when the failed manifest is confirmed.

### 13.12 Stills

- The PNG transport FIFO drops the oldest waiting operation when full. After receipt apply the PNG owner’s local capacity and admission rules. Never release in-use pixels because a waiting slot detached.
- Save failures distinguish admission_closed from save_interval_changed. For rest apply §8 routing outcomes before dispatch. Later failures include admission_changed, geometry_changed and frame_not_approved. Private selections can fail with no_approved_interval or adjustment_failed.
- A PNG write failure gives one context health row (`still_write_failure`) per episode of the same failing operation; each still row keeps its operation and native code.
- A slot that stops waiting detaches its receiver. The PNG owner retains the job and pixels until its own outcome. It checks its finalization deadline at save entry and before publishing a completed temporary file. It also checks delivered withdrawals around publication. A completed result is preserved. If the last consumer detaches, a published image remains eligible for ordinary final cleanup using file and seen_file. A successfully installed and validated repair has zero unreferenced images.
- Only hook moves enter the Receiver’s single 300 ms idle decision in §8. A later move within the interval reserves no rows.
- Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG. CPU considers public slots, scroll successors and their active quiet candidates. A private reservation alone gives no rank. Apply the selected category before role and recency under the still-burst contract §7.3.
- `start` returns `history_lost` when an eligible frame after the boundary was already evicted, instead of a later frame.
- Scroll ticks without device attribution form one unknown-device burst per monitor and axis; known devices are never merged.
- Keep a single physical copy and PNG job for shared uses of a FrameId. Promote queued work when a live consumer raises its priority. Check each published use against its own coverage. Retire native resources with their owner. Packed pixels can outlive that native generation.

### 13.13 Output inventory (P4)

- The PNG owner and the cursor asset owner report each file they publish (attempt-relative path named by its digest, byte length, width, height). The manifest lists them as `images` and `cursors`.
- The reader resolves a still or cursor image only if it is listed, and checks the listed size and dimensions against the file.
- A complete package requires both lists. Complete packages recorded before this change, without the lists, fail validation; this follows the v6-only reader decision (D-1 A).

### 13.14 Frames stream order and receipts

Receipt rule (amended, accepted by the user 2026-11-17). Rows are per monitor, in slot order across all epochs of the attempt. For row k, d_k is the slot decision receipt (kept as `slot_decided_t_us`) and e_k is the slot end, limited by the epoch cutoff when the epoch closes inside the slot.
- A row that newly selects frame f has `recv_t_us` = the capture receipt of f. If that receipt is below the previous row's `recv_t_us`, f is not selected: it is counted in `frames_rejected` and the slot repeats. This replaces the former attempt failure on a frames order violation. (`frames_rejected` also counts frames that were not available before the decision or not accepted.)
- A repeat or a row without a frame has the ordering receipt `recv_t_us` = max(previous row's `recv_t_us`, e_k); the first row of the attempt uses e_k. It advances on a static screen and during absence. A repeat keeps the repeated frame's identity and source time.
- Frame times (amended 2026-11-18 after manual tests). The WGC `SystemRelativeTime` is converted to session time with a single rounding from the exact QPC-scale difference (`ClockOrigin::wgc_time` in `protocol/src/time.rs`), as receipts are. It is the DWM present (vblank) time and in practice leads the dequeue by about one refresh interval (14–15 ms at 60 Hz), so it cannot be bounded by the dequeue QPC.
  - `source_t_us` is the present time. It is monotonic per monitor and is what the user saw, so it places the frame in its video slot and bounds a preceding still from above (the content was composed no later).
  - The frame's capture receipt (`capture_recv_t_us`, and `recv_t_us` of a row that newly selects it) is max(dequeue, present). Source ≤ receipt therefore holds by construction.
  - A present time more than 42 ms (`MAX_PRESENT_LEAD_US`) after the dequeue is not a present time; the frame is rejected and counted as `rejected_time_or_epoch`.
- Frame approval (amended 2026-12-03). An ordinary approval belongs to the checked process incarnation and current source admission. Native foreground/desktop/loss notices invalidate it directly before slow enrichment. A checked current snapshot can reopen only against the same event revision and active source proof. Same-process ordinary windows continue the interval. Silence is not expiry; a new frame does not wait for a later poll to cover its source time. Polling still supplies context and independent input/focus certification. Already admitted ordinary payloads retain source time, uncertainty, source kind and generation until final temporal reconciliation; a later generation does not permanently invalidate their allowed portions. New intake still requires current authority. Elevated visit/window/certificate freshness and present-time coverage checks are unchanged.

- A transient approval read (`Contended`, or an approval observed after the reader's own clock sample, `NewerThanReceipt`) is retried for every source, not only for elevated visits: frames within the same 20 ms bound, still openings and saves within `ELEVATED_FRAME_WAIT_US` (250 ms) of their receipt. Before, an ordinary still opening that hit this race was dropped as `no_approved_interval`.
- So every monitor's receipts are non-decreasing by construction. In normal operation no frame is rejected: WGC delivers a monitor's frames in source order and receipts are stamped in processing order, and every later slot's frame has source time, and so receipt, at or after e_k.

Frames merge (R17)
- Video decides each non-paused slot, including absence and monitor-local failures. After sending a contiguous prefix to the monitor FIFO it advances the progress mark. The mark bounds future rows and cannot prove delivery.
- Fix B = 2 × (61 × max(requested FPS, 15) + 6) for the attempt using Video's capacity function. Count pending rows plus the encoded rows retained in the head's correction index. Receive a whole packet of at most B rows if the current count is below B. The last admitted packet can bring the count to 2B − 1. The ten queued packets are separate transport capacity. A format change leaves B unchanged.
- Process every available individual PNG reply independently of admission. A ready segment may publish behind a blocked head. Keep its mappings until written and registered. A dropped finish sender with no queued value retires only that unfinished packet. Treat an actual error or revocation through the existing outcome paths. Recheck eligible backlog before sleeping, using the shared journal wake.
- The merge thread releases the smallest lane head by (`recv_t_us`, monitor, slot) while every other monitor's constraint admits it: the monitor's mark for the current epoch, the opening floor R until that monitor publishes a mark of the new epoch, and no constraint after its closing mark until the next opening. A row the writer cannot take stays at the lane head.
- At Start and Resume the journal owner uses the opening floor until the corresponding mark arrives. During Pause it reports completion when the closed lane is empty and no admitted result is outstanding. Stop drains the surviving rows and replies under the existing deadlines.
- On actual MP4 rotation the monitor worker notifies the journal owner directly. It services Input, Context and Stills in stream order and synchronizes their published prefixes under REL-1. Pending Input and Stills rows stay in memory until mature or Stop.
- Frames receives a transient flush marker on the last row of each closed segment, including a withdrawn row. After appending that row in journal order, Frames synchronizes the written prefix to disk before releasing the next row. Packet eviction drops its markers. An empty segment requests an immediate sync of the written prefix. Periodic and final syncs also cover surviving unmarked rows.
- Row 20 (F): Video staging overflow. The Frames threshold never blocks the producer.
- Row 21 (F): the merge thread's watchdog reports a worker whose mark does not advance for T = segment duration + IDR allowance + verification allowance + one slot, measured as suspend-excluded elapsed time; an unknown interval restarts the measurement. It applies only while the controller is Recording. The nonblocking producer can advance its mark even with a full FIFO. The Frames admission threshold does not suspend this watchdog. It also watches an older epoch's mark that was never closed: at a pause a worker publishes its closing mark only when no staged row remains, so while rows of that epoch still await publication its last mark keeps constraining. On a report the lane is closed at its last mark, later rows of that worker are discarded and the undelivered slot range is recorded in diagnostics and the manifest.
- Each row also keeps its publication time as `published_t_us`; `recv_t_us` is never taken from publication time.

## Event scheduling clarification — 2026-12-03

E4 changes readiness scheduling, not frame selection or timestamp meaning. GPU
completion, input permission/disconnection, policy, PNG outcome and buffer release
publish readiness. The capture owner then rechecks authoritative state. Its next
wait is bounded by the existing selection, quiet, scroll, Observe, approval,
readback, conversion and lifecycle deadlines. A batch limited by its service quota
continues without waiting for a new external event. A missing/reconfiguring monitor
retains selected-work bounds but does not schedule an Observe
operation that cannot run in that state.

The PNG owner services the next queued job without a pacing delay. Finalization
and withdrawal checks still apply to every job. Delayed writes
preserve source/receipt/event times. Publication still requires current approval;
a completion notification is never approval. PDF, privacy rules, automatic stills,
thumbnail change detection, video pacing and buffer limits remain unchanged.

## 14. Live correction and completion

Use the [architecture](SCREEN_FIX_ARCHITECTURE.md) §§5–8 and the [current correction rules](M1_CURRENT.md). The delivery and completion contracts apply to the actual surviving journal prefix.
## 15. Older ordinary seen frames and latency interpretation (2026-12-04)

Apply C1.1 using the effective event boundary from §8.2, subtract one ceiling-rounded display period
for seen, then select the latest eligible source timestamp at or before that boundary.
An intervening disallowed-window interval does not itself invalidate an earlier permitted
ordinary frame. Preserve the existing capture/admission/geometry checks and the separate
elevated-visit rules. Verify the selected source against accepted temporal evidence before
publication; a withdrawal still forbids its reuse. Never substitute a later frame or invent
continuity through the disallowed interval. Missing retained payload keeps its explicit
unavailable outcome. The user accepts the age of this otherwise valid historical image.

In still_png::Worker::process, publication delay is session time after successful save
minus the source frame timestamp. It includes historical age before the event, selection,
readback, queue/proof waits and saving. Queue wait starts at job.offered_at; processing time
measures one processing invocation. Their aggregate maxima need not belong to the same
job and must not be added as an exact per-frame breakdown. Current maximum-delay counters
do not identify the frame; NTFS timestamps may corroborate attribution but are not the
QPC publication measurement.

### Query-bound positive capture reuse — P2, 2026-12-05

A PositiveOnly retained-index lookup may return its successful capture predicate
with the same owned immutable History. The proof names the exact admission epoch,
selected source and inclusive capture bounds; it cannot be detached or assigned to
another History. PNG permission and occurrence correction can consume that result
instead of querying the same interval again, after their current lifecycle/health
check. Different query identity uses the existing History predicate and errors.
Exact or newly rebuilt history has no precomputed positive decision; a failed
PositiveOnly predicate follows the existing rebuild/fallback path. Bundle repair
consumes the wrapper into its ordinary History, discarding any proof, and keeps all
source/display checks. Snapshot refresh, authority publication, withdrawal markers,
PNG pre/post-IO authorization and full sealed verification are unchanged.

This describes the P2 implementation under static review. Compilation, authored
regressions and real-recording qualification remain pending; no timing improvement
is claimed from source inspection.

P3a resident metadata reuse (2026-12-05; static implementation, runtime qualification pending):

The existing bounded resident index entry also owns its immutable Head descriptor,
keyed by ROOT transaction, durable raw revision, registration generation and clock.
Epoch/source/domain and artifact revision remain checked before use. A matching
resident history request bypasses the Head file read; the current ROOT/failure
recheck still precedes the interval decision. Replacement and eviction retain the
existing artifact leases and perform filesystem cleanup outside the state mutex.

An exact registered Epoch, including its original optional end, can accompany
that same resident entry after a validated epoch-file read. Metadata reuse requires
a matching published registration generation/clock and two short registration
observations around lookup, both open and without an in-flight transfer. Failed
ownership and cancellation remain errors. A ROOT/raw advance at the same registration
generation cannot change Epoch metadata: only a registration transfer can do that.
Epoch metadata is not a permission proof. The image caller uses it for readiness,
then Snapshot::history checks its acknowledged raw prefix and current ROOT before
using the immutable interval history. Registration-only changes, closure and
in-flight publication take the original complete-file read path. No mutex is held
during filesystem IO and the registration/history mutexes are never nested.

The cache stores the exact `Option<SessionTimeUs>` end; a closed `Some(MAX)` is not
reconstructed as an open epoch. A metadata hit cannot acknowledge new raw evidence,
remove withdrawal/publication checks, or replace complete final sealed verification.
P3a alone still creates temporary snapshot directories; the separately reviewed
P3b transition below changes only their materialization and cleanup ownership.

P3b lazy snapshot work directory (2026-12-05; static implementation):

Snapshot acquisition reserves a unique sequence/path and the existing media lease,
registration generation, clock, finite fence and acknowledged raw prefix without
creating a filesystem directory. Permission, history preparation/refresh and bundle
correction do not use that path. PNG occurrence reduction creates it immediately
before its existing ImageDecisions stores, with cancellation checks before and after.
Only successful creation establishes cleanup ownership; an AlreadyExists error
never grants permission to delete the foreign path. On ordinary exit/error the
Snapshot removes its owned directory after its local stores have dropped. Existing
Stop-sensitive deferred cleanup remains unchanged. No directory IO is introduced
under a common state mutex, and no authority or durability check is skipped.

`history_snapshot_directory` measures actual create attempts, including failures;
its absence means no attempt was made, not zero-duration filesystem work. The test
counter counts successful creates and the warm-history fixture reports that count
separately from metadata reads. The unchanged read-only path has no private create
or remove operation by control-flow inspection. Compilation and execution remain
prohibited; numerical latency improvements are not claimed.

P5 read-only package pause lookup (2026-12-05; static implementation):

After the Context journal finishes, package gate validation builds a separate
sorted pause descriptor array with prefix maximum resume endpoints. A binary
lookup preserves strict membership (`cutoff < time < resume`), including open
ends without substituting a finite maximum timestamp. Query order is unrestricted.
The original pause list remains unchanged for synthetic-release and exclusion
consumers. Preparation is O(P log P), lookup O(log P), and additional storage O(P)
for P pauses. This is not a constant-memory claim or a measured speedup.

The external decode verifier still retains all expected timing, including fragment
mappings. Its conditional bounded-memory replacement is explicitly deferred because
the writable repair workspace cannot supply scratch space to a read-only verifier. Preserve the full comparison.

### R17 review of focus reads and fixture saves

A stale focus read may be reissued once under D-4d. The second request inherits
the first request's absolute expiry at construction. The native hung-window
check covers both the target and its root, once when the handles are equal.
Focus and subscription validity are still rechecked across provider calls.

Fixture saves keep the attempt's admission epoch and original time. Routing
validates membership and uniqueness before iterating the selected monitors in
their original order. Missing geometry or endpoints still affect the actual
admission result, including partial admission. The fixture UI discards the
previous attempt's message and reply receiver when another attempt starts.


### R17 journal cleanup

Use CLEANUP_INTERVAL (10 s) for the existing cleanup schedule and REVOCATION_WINDOW (60 s) for the age cutoff. Input and Context share one pass. On late service, use the actual session time and advance to the next 10-second boundary without replaying missed passes. PNG requests the Stills sweep on its existing deadline. Keep the 60-second revocation window plus two cleanup intervals and the 500 ms stability interval for the existing Settled history rule. The video segment duration stays at 60 s.

Use the existing session clock and active or paused input pump. The existing Input FIFO delivers the exclusive cutoff and the applicable cuts to the journal. A later snapshot includes earlier cuts so loss of a cleanup request delays disk publication without authorizing withdrawn data. The reserved closing tail carries the final cuts. Consume the eligible prefix once, retaining press pairing across writes. Skip ID-only slots when comparing timestamps. Gate 3 cannot infer a missing release across a removed slot, but still rejects unmatched new presses after that slot and orphan releases lacking press_unavailable. No timestamp is interpolated.
