# M1 specification addendum and implementation scope

## R17 video and capture health clarification of 18 December 2026

**VID-4.** A slot suppressed by the existing display permission decision ends the video owner's repeat source. After reopening, an empty slot uses the existing missing-source outcome. The first new picture starts the next encoded run with an IDR. An approval revision or same-size geometry change alone leaves the repeat source intact. Existing withdrawal and correction rules still govern recorded uses.

**VID-10.** Keep thumbnail scoring independent of slot publication. A newly selected picture carries `change` if the score was available when handed to Video. A missing value conveys no score. Stills still receives the asynchronous result independently.

**CTX-7.** Read capture health across the attempt. Frames records late slots, Stills records dropped stills, Context carries health reports and the manifest summarizes counters. Count each occurrence at its owning stream. Do not duplicate per-slot or per-still reports in Context.

## R17 clarification of 16 December 2026

**INP-4 and IMG-2.** Determine input eligibility from the foreground process observed at native receipt, subject to the existing approval, privacy and withdrawal rules. A later Context sweep may date the start of a `suppressed_interval` back to the last verification of the previous visit. The interval describes uncertainty about the foreground transition. It can overlap an independently admitted pointer event. Overlap alone neither removes the event nor overrides missing receipt evidence. Count only actually suppressed input.

Apply image prohibitions independently, including the uncertainty of a timed foreground transition. Admitting an action grants no permission to use a frame inside a prohibition. Preserve the existing conservative Before and Seen cutoffs. This clarification changes no time stamps, matching rules or waits.

IMG-2 permits an already admitted ordinary hardware button down with matched Raw Input and receipt proof to use the immediately preceding continuous interval when a timed foreground transition covers the action. This only changes PreAction frame selection. All source prohibitions, late withdrawals, event admission and publication rules still apply. The original action and calibrated thresholds remain unchanged. See [selection rules](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md).

## R17 clarifications of 15 December 2026

Apply IMG-2 to the original action boundary. A subsequent foreground change alone does not disqualify an earlier Before or Seen. Effective prohibitions still apply. Next has a ten-second selection deadline from the original slot time. The one-second scroll-prefix certification limit is independent. See [selection rules](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) and [acceptance](M1_ACCEPTANCE.md).

Keep the selected lossless PNG compression profile for the attempt. Fast remains the default and Fastest remains available. The BLAKE3 implementation choice preserves the full digest and its input format. The live permission shortcut changes neither the withdrawal rules nor the final check against sealed evidence.

## R17 decisions of 14 December 2026

These decisions take precedence over earlier descriptions. See [R12](SCREEN_FIX_ARCHITECTURE_R12.md) and [M1 operating rules](M1_CURRENT.md).

- **Opt-in clipboard, CTX-8.** An elevated read ends when Context withdraws it, including a change away from and back to the same field. Preserve the original focus boundary and visit. Stop a withdrawn read at the next check and suppress its result, including after delayed rendering. Keep ownership, recent input, exclusion formats, password and size requirements. The Recorder alone reads clipboard data. The helper supplies editable-focus evidence before and after the read.

- **Resolution change.** Each monitor has 22 buffers for its active extent. Replacing the pool frees its idle storage. Old buffers held by existing users may temporarily raise the total above 22. Release each at the end of use. Capture continues without waiting for PNG.
- **Complete.** Apply REL-7 and C6–C6.1 through R12 §52. The existing metadata thread handles publication events. Keep one controller decision and the actual Windows replacement outcome. Synchronous requests for reports or authorization are excluded.
- **Capture order.** Use separate frame and control inputs to CPU selection. Timestamp every frame and command under CLK-2/6. Preserve capture time, receipt time and period boundaries independently of dequeue order.
- **Overflow.** Except for the dedicated hotkey outcomes below and other explicit delivery contracts, silently discard the oldest waiting message on overflow. Input, Done and Append require no detection, counting, filtering, retries or notifications on eviction. This overrides earlier REL-2 reporting requirements for these evictions. Keep actual source reports and file failures. Successful sealing covers the records received by the writer. It cannot certify transport completeness.

### Controller and hotkeys

**R17 v7, 14 December 2026.** This section supersedes earlier M1 descriptions of registration ownership, the command FIFO, the reserved command slot and silent eviction of recorder hotkey outcomes. The original Windows PDF stays unchanged. See [R12 §29](SCREEN_FIX_ARCHITECTURE_R12.md) and [the algorithm](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md#controller-event-loop).

- **Architecture §2 and INP-9.** One persistent controller thread owns registration and native dispatch, including between recordings. Keep RegisterHotKey, MOD_NOREPEAT, checks against duplicate and conflicting assignments, layout and character safety, and explicit registration errors. All four bindings must work before Start. Keep controller operation independent of UI repaint. An active session has one configuration, one clock origin and its own resources. A new Start requires current readiness and fresh per-attempt consent where applicable.
- **Execution.** Apply recognized commands directly in native receipt order. There is no application queue between Windows dispatch and execution. Preserve the first Stop independently of downstream capacity, including during startup and pause. The prior 16 plus one command queue and its proposed enlargement are obsolete. No claim is made about events lost before Windows delivers them.
- **INP-9 and INP-10.** Retain actual command outcomes and original timing in Context. Preserve control-only key and release exclusion, ordinary modifier and AltGr handling, pause restrictions and exclusion from training exports. Keep the existing uncertain-input and real source-failure rules. A missing notification must never certify a chord as ordinary input.
- **REL-2 exception.** For the dedicated recorder hotkey outcome path, reject the newest ordinary notification when capacity is exhausted. Never evict accepted outcomes. Keep the exact rejected count and first and last original receipt times outside the queue at the producing owner. Emit recorder_control_gap at the first opportunity before subsequent retained outcomes, including the final tail without another keypress. Preserve the Stop outcome at the boundary. Never count an omitted progress-only update as a lost command. An executed command remains executed. A full queue alone neither ends the attempt nor starts a retry. A broken route or writer error follows existing failure rules.
- **Scope.** This exception ends at the dedicated control intake. It does not change the transport of ordinary Input, Done, Append, media, environment events or UI Pause/Resume. Do not detect, count or reconstruct silent evictions on those routes.
- **REL-7 and C6–C6.1.** Put all accepted control outcomes and outstanding hotkey loss evidence into the normal final drain before Context closes. Preserve first failure, suspend and shutdown limits, the ordinary Stop budget and its existing correction exception, final status before result and manifest last. Closing a session does not close the persistent controller. Exiting the application does not issue another Start.

## Still image ownership · 14 December 2026

Under VID-12 and IMG-3 the capture thread now packs the rows directly into the final RAM buffer and unmaps staging before moving the complete frame through the frame channel. This supersedes the requirement to copy rows on a separate thread. Preserve FrameId, monitor, geometry, capture time and separate receipt time. CPU selection, PNG scheduling, journal association and late correction remain independent. Keep four GPU textures and one pool of 22 raw buffers per monitor. CPU retains at most 20 distinct images including PNG work and restores two free destinations as it handles arrivals. The isolated burst target remains 20 images. See [R12 §§6, 7 and 39](SCREEN_FIX_ARCHITECTURE_R12.md) and [algorithm §8.5](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md). This decision covers stills. It does not change the video encoder contract.

**User decision, 13 December 2026, A7.** The CPU buffer thread owns selection and tracking of scroll-next and settled candidates. The existing IMG-7 priorities, live consumer rules in STILL_BURST §7, timing and memory limits remain in force.

## M1 decisions of 13 December 2026

Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.

**R4 clarification.** A new foreground revision or visit generation alone cannot interrupt an admitted picture or rotate a segment. Preserve intake authentication, actual capture bounds, CLK-2/6 receipt and the full guarded display interval of each use. A display-only rejection leaves the source available for later permitted slots. For a partially completed pre-action or pre-motion pair, retain the available side in its own role. Journal failure remains an attempt failure. A successful authorization followed by a failed manifest replacement cannot produce Recorded.

These amendments govern the subjects below wherever earlier M1 descriptions differ. The original Windows PDF remains unchanged. The implementation notes describe static inspection through P6/15. Prior Windows results cover their dated versions only. A completed still can outlive its pixel buffer and a trimmed prohibition snapshot. The pre-submit check alone cannot prove this case. Mixed MP4 parts and changes after segment closure also depend on live and final correction.

### Event time, PNG selection and privacy boundaries

**CLK-2 and CLK-6 remain in force.** Keep the actual service receipt recv_t_us and the reliable provider occurrence source_t_us, or null when the provider supplies none. Never copy a receipt or a computed estimate into source_t_us. Preserve stream order by (recv_t_us, seq). A late event retains its actual scope and effective instant. Its delivery delay does not widen a prohibition.

**IMG-2 clarification.** Select PNGs using one effective event time. When the source supplies a reliable occurrence time, use that time directly, even with a calibrated device. Otherwise the first receiver applies the applicable rule once. For keyboard or mouse triggers without a reliable occurrence use recv_t_us minus the device p99.9 receipt delay from T8 or T20 respectively. Retain the existing uncertainty outcome when calibration is missing. Do not invent a tolerance for any event type without a rule. Carry the decision through selection and publication without a second correction. No mandatory third timestamp is added to records.

**PRIV-2.** Compare a privacy cutoff with each frame's capture time and each input record's receipt time. For a qualifying Windows tick use the mapped tick_ms minus 16 ms at the pause cutoff only. Preserve the raw wrapping tick and its uncertainty under CLK-2/3. It does not qualify as precise provider time for PNG selection. The ±16 ms tick uncertainty is no general offset, capture tolerance or delivery allowance. Existing M1 changes to pause versus suppression remain in force.

### Time and delivery

The controller accepts Start once per attempt. Its original QPC and frequency define a single timeline across pauses and source changes. Keep the existing Receipt and local copies. Before Start there may be no origin. A missing value cannot authorize capture. Keep event occurrence, actual receipt, capture, slot, publication and deadline times distinct.

The environment reason FIFO holds 256 changes. On overflow discard the oldest waiting item, including an assertion or release of LockScreen. Process surviving changes in FIFO order. An evicted reason can leave a pause missing or still active. Do not execute, aggregate, reconstruct, acknowledge or resend it. This loss alone triggers neither Stop nor Incomplete. Power events have separate bounded inputs and receiver-local state. Keep the first absolute suspend deadline for an affected operation, including correction and installation. Delay or a new sleep cycle cannot extend it. Preserve unknown timestamps. A lost reason cannot be reconstructed from a power channel.

These rules preserve direct Stop execution under R12 §29, first failure, required resource accounting, output validation and final receipt in force. Check the sealed evidence actually recorded. Do not infer delivery of every offered Append. A dropped prefix request alone does not remove existing evidence. Development diagnostics are optional and cannot establish successful delivery.

### Capture and correction

After admission, apply the same temporal decision to ordinary and elevated media. Within the event's actual scope a prohibition covers every capture from its effective start inclusive to release exclusive. An attempt-wide event and an event limited to a particular admission have different reach. Match using the original capture time and existing uncertainty bounds. Use the event's effective time even when receipt is later. Preserve unknown times and existing conservative handling. Visit identity still serves protected-source authorization and input provenance. It does not decide a media withdrawal.

An individual withdrawal is eligible through 60 seconds inclusive from capture. The periodic cleanup cannot redefine this deadline or cancel accepted work. Reject every affected use, including later reuse and publication. Independently reject display of a repeat inside a prohibited interval while retaining legal uses of a valid source. Apply the same capture decision to each still reference even without video. Remove orphan PNGs at final cleanup using both final references. Keep the output schema, video grid and full sealed verification. Do not introduce a new lookup index, delivery acknowledgements or shared mutable withdrawal state. If closed-journal evidence for cleanup is incomplete, report the existing error instead of treating all candidate files as unused.

**Implementation boundary.** P6/06–08 removed Ticket.cancel, retained immutable capture facts for PNG and separated delivery routes. P6/13 uses Source::Boundary in temporary Raw evidence for precise scoped events. Both prefix and sealed reduction retain actual receipt, effective boundary and affected admission without a synthetic Snapshot. P6/14 applies these runs to both source types in live and sealed video and PNG correction. P6/15 removes FrameCoverage from capture and publication. Only intake requires source authentication by visit. Downstream comparisons use time and scope. The published format is unchanged. See [algorithms](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) and [ownership](SCREEN_FIX_ARCHITECTURE_R12.md).

Baseline: Intercall Recorder technical spec v1 Windows.pdf, especially section 17.

## 1. Authority and status

This document records the accepted M1 scope amendments and the practical implementation contracts that accompany them. It overrides the PDF only where an amendment is explicitly stated below. All other applicable PDF requirements remain in force. The PDF and target.txt are unchanged.

PDF text defines behavior; interface screenshots illustrate appearance and do not override behavior. M0 is treated as completed and is not reopened as a prerequisite to M1. This is a requirements and scope document, not a statement that M1 code or tests are complete. The [project specification](SCREEN_FIX_SPEC.md) and [capture architecture](SCREEN_FIX_ARCHITECTURE.md) summarize the current M1 scope. Read this addendum with the PDF and follow the [elevated capture specification addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) for the approved exception.

Project code, user-facing strings, comments and documentation remain in English. Existing project and critic prompts may remain in Russian.

## 2. Accepted amendments

### A1. Separate implementation completion from hardware acceptance

Track two independent outcomes:
- M1 implementation completion: the scoped functionality exists, is integrated, and available verification is reported accurately.
- M1 hardware acceptance: the required measurements and hardware scenarios have been executed and their results recorded.

A special measurement rig and the two-week input bench are deferred and do not block coding completion. Available equipment consists of a Windows 10 machine, a Windows 11 machine, and a touchscreen with a pen. Exact OS builds, GPUs, resolutions and pen capabilities must be recorded when testing; they are not assumed here.

T8b and the full T20 matrix remain pending until suitable equipment is available. Unsupported or unmeasured device profiles must not receive invented calibration values or a passed status. The available machines do not establish coverage of every GPU vendor, peripheral or security product.

Plan and perform the applicable partial checks on the available Windows 10, Windows 11 and pen equipment separately, subject to execution authorization. Do not postpone those checks merely because the special rig is unavailable. Record their results independently of implementation completion; the full bench remains pending.

### A2. Fault recovery in M1

R17 covers per-monitor encoder recovery under REL-6. A stream failure on one monitor allows one local reactivation of its selected hardware MFT using the same device, format and configuration. The first verified IDR accepted by the next segment completes recovery. If configuration fails or the reactivated hardware stream fails before that IDR, qualify software H.264 at 15 fps. Remain on software for this format. Failure to release the transform, exhaustion of software candidates or failure of the active software stream ends video for that monitor. Retain the interruption in CaptureHealth and record missing slots in Frames. Apply the existing completion criteria to the resulting package.

For M1, terminal failures produce a clear user-facing error and a local diagnostic report suitable for manual submission. Report generation does not imply automatic transmission.

Diagnostic reports are written directly into the selected recording output directory, including preflight failures before an attempt exists. A temporary directory is used only for errors before any output directory has been selected. Failure to write to a selected directory is reported as unavailable; it must not silently redirect the report elsewhere. Report workers handle recording diagnostic file I/O.

Deferred to the next development stage:
- REL-3 startup recovery scan, repair/truncation of damaged journals, segment repair and automatic recovered-prefix reconstruction.
- REL-5 replacement of stalled workers, abandoned-worker generations and automatic process restart.
- Automatic input-helper restart after failure.
- GPU device recreation and retry of a failed software encoder.
- Recovery acceptance criteria attached to those mechanisms.

M1 must not silently continue presenting a failed recording as healthy. Stop the affected activity and report the recording as failed/incomplete when required data can no longer be produced. Do not delete already saved data. Perform ordinary bounded cleanup where possible; do not introduce recovery machinery under the name of cleanup.

Normal startup capability selection is retained: when no usable hardware encoder is available, the PDF software-encoding path may be selected before recording. This is distinct from runtime fault recovery.

Normal operation remains required: segment rotation, ordinary Stop, manual pause/resume, display configuration changes, lock/sleep boundaries, queue accounting and disk-space controls. A normal display topology change is not a reason to defer all VID-9 behavior. Actual device failure is diagnosed rather than automatically recovered.

Diagnostics are best effort when the failing resource prevents report creation. Show the error in the UI when possible and do not claim that a report was saved if writing failed. No in-process diagnostic guarantee is made for power loss or complete process termination.

### A3. Memory is bounded, but 300 MiB GPU usage is a target

The PDF 300 MiB GPU-memory figure per 4K monitor is a measurement target, not a hard M1 acceptance limit. Do not degrade required image quality or introduce complex memory management merely to meet it.

Use simple bounded buffers sized for selected resolutions and monitor count. Account for simultaneous retained frames, not just ring slots. Do not let pending jobs create an unbounded collection of pinned textures.

The overall resource objectives remain relevant and must be measured with the recorded application running. Neither several gigabytes of dedicated VRAM nor a particular memory architecture is a platform guarantee. Buffer calculations are not measurements of total application or driver usage.

### A4. Keep the implementation simple

Use concrete owners, bounded queues, typed values and explicit states. Retain useful existing capture and encoding code. Avoid a generic scheduler, universal worker recovery, generic GPU allocator, or global stream-reordering framework.

Do not implement M2-M4 product features merely because their interfaces are referenced by the capture core. Preserve necessary extension points through small value-based contracts.

### A5. Approved elevated targets (ELC-1–6)

Amend PDF INP-13, the corresponding Start preflight prohibition and the treatment of blind boundaries in gate 3 for a positively identified approved elevated process/window on the Recorder's unlocked interactive desktop. The separate demand-started collector supports the same interactive user, Windows session and logon context, including the linked UAC split-token case. Secure desktop, lock, suspend, the UAC transition, uncertain identity, cross-user elevation, other sessions/desktops, SYSTEM and protected targets remain outside admitted elevated coverage.

The Recorder and its standard input helper use the existing launch token. A normal launch from the built-in Windows Administrator can already have high integrity. The Recorder does not request elevation for itself. An approved foreground within the inherited token’s access scope uses the standard source, with its existing readiness, privacy and publication rules. The [elevated component addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) defines the token checks. Protected preparation is reserved for a positively identified foreground requiring the separate collector and a supported medium-to-high split pair. It requires the matching signed x64 payload in the machine-wide protected installation, verified at launch and attachment. The collector has a finite target-observation contract and lifetime. The Recorder retains the UI, controller, WGC, encoding, stills and all output writers.

Before starting or resuming a collector-backed visit, keep target publication closed while both sides establish exact independent live identity and desktop proof, authenticate the peer, verify required producer readiness and resolve the armed held-state probe. Open the controller epoch on the normal QPC boundary, then require exact activation and fresh same-source resynchronization before collector evidence and the associated media become eligible. A valid typed unknown held result carries no invented edges; unknown required access stays closed. Scoped hooks and text-edit payload copies require fresh witness progress and current attachment and grant QPC leases. Revocation, loss of proof, lease loss, Stop or parent death ends target work under bounded independent cleanup.

Decline, timeout, unsupported deployment or required source failure before admission ends startup without an admitted recording. Stop before admission cancels it. An admitted source failure closes the earliest safely known per-visit prefix and finalizes a failed attempt under the existing bounded failure flow. Transition and uncertified time remain explicit. Relaunch, automatic recovery and retrospective removal of already published evidence are outside this amendment.

### A6. Remediation amendments (user decisions, 2026-11-17)

These amendments override the cited PDF requirement for M1 only.

**A6.1 Registration and hook loss is detected, not repaired (D-2 B; amends INP-1 and INP-12).**
- M1 does not re-register Raw Input collections and does not reinstall low-level hooks.
- A lost required registration, or a required hook confirmed lost by hook health, opens an input blind interval and writes an `input_health` record.
- The loss is a required activity loss of input (L-required): the interval stays open until Stop, and the disposition is `input_unavailable`.
- A lost optional collection (touchpad or multi-axis HID) is recorded as unavailable and does not affect the disposition.

**A6.2 An unapproved foreground is suppressed, not paused (D-3 A; amends CTX-6 and PRIV-2 for M1).**
- M1 does not auto-pause on an unapproved or `always_pause_window` foreground and writes no `late_pause` record. The unified pause-cutoff policy stays in M3.
- Each suppressed interval stays observable:
  - a `foreground` row with `approved:false`;
  - suppression intervals with their reason and bounds;
  - suppressed-input counts per class in the stream summary, without per-key timing.
- Gate 4 has no pause interval for these periods. Gate 3 excludes suppression intervals instead.

**A6.3 Suspend finalization is bounded and continues after wake (D-5 A; amends CLK-7).**
- On `PBT_APMSUSPEND` the controller waits at most 2 s for each monitor to close its open segment, then lets the system sleep.
- A monitor that misses the bound writes a `suspend_finalize_late` health record. It finishes finalization and verification after wake and publishes the segment normally.
- The attempt continues in Paused(Sleep). Sleep never fails the attempt.
- Session end (REL-9) keeps its own budgets and the leave-`.part` rule.

**A6.4 Complete uses the interval rule for selected monitors (D-6 A; clarifies "usable video for each selected monitor").**
- Complete requires usable video for each selected monitor in each interval in which that monitor was present and admitted.
- Slots of an absent monitor are recorded as `monitor_missing` and do not prevent Complete.
- Decide video slots at their end with no additional wait. An admitted interval of a present monitor with no encoded slot affects usability only if it contains a slot starting strictly after the first slot start. For older packages, recovery preserves the original recorded grace. Shorter intervals, for example Resume followed at once by Stop, are counted separately in `short_intervals_without_video` and do not prevent Complete.
- Approval-suppressed slots lie outside admitted intervals.

**A6.5 GPU device loss fails the attempt in M1 (limitation under A2).**
- A capture-thread failure that is not a topology change, for example GPU device loss, is an attempt failure.
- The VID-9 device-loss rebuild is deferred with the other recovery work. The PDF statement that such an event does not end the attempt is therefore not met for device loss in M1.

**A6.6 Checksums and gate 8 start in M2 (clarification of DATA-3).**
- PDF section 17 lists the M1 scope without `checksums.sha256`, and M1 acceptance uses gates 1–4 only. Gate 8 first appears in the M2 acceptance (T18).
- M1 packages carry no `checksums.sha256`. This is not an M1 defect.

### A7. Round-2 amendments (user decisions, 2026-11-18)

These amendments record the decisions taken during the round-2 refactor and the manual recordings that followed it. Where an item overrides the PDF or an earlier project document, it says so.

**A7.1 WGC frame time is the present time (amends CLK-2 for frame receipts; ALG §13.14, plan §6.5).**
- The WGC `SystemRelativeTime` is the DWM present (vblank) time. It is the frame's `source_t_us` and can lead the dequeue by about one refresh interval.
- The frame's capture receipt is max(dequeue, present), so source ≤ receipt holds. A present time more than 42 ms (`MAX_PRESENT_LEAD_US`) after the dequeue is rejected. This overrides PDF CLK-2 ("when the recorder received it") for frame receipts: a capture receipt can lie up to 42 ms after the actual dequeue.
- Frame correction uses the original present time under the current amendment above. The former min(dequeue, present) approval description and ordinary catch-up wait are historical. The collector still requires authorized intake and certification. A later receipt cannot move the frame across a prohibition boundary.

**A7.3 Pending video conversions per monitor.**
- VID-4 applies to both hardware and software encoding. Capture submits each frame for conversion when the converter is available and sends each prepared frame with its source time and period. The video owner selects the newest source time in each slot and assigns its PTS.
- Allow two pending GPU conversions per monitor for hardware encoding and one for software encoding or a format probe. A frame arriving at capacity is counted as video pressure and marks its slot, which gets the reason `conversion_pressure` if it ends without an encoded sample.
- Each hardware conversion has its own NV12 output. Increase only the hardware output pool and conversion registration capacity by one. Keep encoder input limits, channel capacities, four native textures and 22 CPU buffers.

**A7.4 Windows-only workspace.**
- The workspace builds only for Windows. The Recorder, the core, the standard helper, `screen-fix-native-observation` and `screen-fix-elevated` each fail on another target with `compile_error!`. There are no `cfg(not(windows))` stubs and no non-Windows dependencies. `screen-fix-protocol` holds only platform-independent values and has no such guard.
- This supersedes the "unsupported capability" rule for other platforms in the [architecture addendum](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md#13-platform-boundary-and-dependencies). A later port reintroduces its own platform layer.

**A7.5 Development log (`dev-log`).**
- The `dev-log` cargo feature (`ui/Cargo.toml`, forwarded to `screen-fix-core/dev-log`) writes `dev.log` into each attempt directory. It is off by default and enabled explicitly with `--features dev-log` (user decision, 2026-12-02). The file is not listed in the manifest or the attempt inventory, and a failed write never affects the recording.
- The controller creates the bounded FIFO at attempt start. Each producer owns a cloned sender. Early lines queue with the same eviction policy. The directory creator transfers the unique receiver to the writer, or drops it if startup ends before a directory exists. Once the attempt directory exists, a dedicated writer opens the file. Producers timestamp lines at the source and send them through the attempt’s bounded FIFO. The persistent controller releases its own thread-local sender and clock after its last attempt log line on every exit path. The UI sends no close command. The channel signals end of input when all producers release their sending side. The writer accounts for evictions, drains surviving lines after the last producer exits, flushes and closes the file. A Stop timeout can return while a delayed worker still writes diagnostics for that attempt.
- `compile_error!` in `ui/src/main.rs` rejects `dev-log` together with `elevated-release`. Release builds use `--no-default-features --features elevated-release` ([deployment instructions](../deploy/windows/README.md)).
- The log records timing, counters, ids, reasons and error messages only: no window titles, text, key codes or paths. Only the class names of approved-process windows are logged. For a non-approved foreground the log records only the cause (`process_not_approved`, `foreground_unreadable` and so on); its class is never read (PDF CTX-2).
- Logging policy (user decision, 2026-11-27): complete, without filler.
  - **Errors:** every error is described completely: component, operation, stage or kind, native code and the user-facing message.
  - **One-off actions:** every one-off action or state transition is logged once: start, phase change, pause reason change, source and visit lifecycle, encoder selection, format change, segment, helper start/ready/exit, configuration at open.
  - **Frequent repeated events** (per frame, per input, per poll) are logged briefly: the first occurrence of a run in full, then a per-second count, or only the first and the repeats are ignored.
- Rate limits for frequent lines (2026-11-29; the shared `RunLog` is in `core/src/devlog.rs`): input suppression intervals longer than 1 s keep full started/ended lines, shorter ones are written in full for the first of a sequence and then summarized per second (count, slots, total and maximum duration per class and cause), flushed at closing boundaries; dropped still slots are written in full for the first of a run per reason, then counted per second; video pressure uses the same first-plus-count rule.
- Each line carries the session time `t_us` (QPC-based) next to the wall-clock time once the session clock exists, so lines correlate with the journals.
- **Subprocess exit codes.** The input helper and the elevated collector give each early exit its own code. The table is in `protocol/src/exit.rs`: 0 is normal, 2–6 are input-helper stages, 32–61 are collector `SourceFailureReason` values (explicit literals), 63 is shared by the consent reasons the Recorder raises before the collector runs (never a collector exit), and 101 is a Rust panic. Any non-zero code is still a failure. The helper code is also the `native_code` of the helper-exit fault and health row, so journals show the stage instead of a generic 1. This is a change to the value only; the schema is unchanged.
- The `source failure` line prints the typed `SourceFailure` in full, including `token_identity` and `raw_input_registration`. These are enums or codes; the diagnostic report strips them (`without_report_detail`), and dev.log keeps them for diagnosis.

**A7.6 Minimal tests are allowed.**
- The allowed set is golden byte tests of journal rows, `PackageReader::validate_gates` on a synthetic attempt (`core/src/package/tests.rs`) and `FramePolicy` unit tests. The user runs them (`cargo test -p screen-fix-core`).
- Extended (user decision, 2026-11-27): unit tests also cover the pure logic where a regression would silently corrupt data, timing or privacy: time and slot arithmetic, loss privacy rules, the metadata scrubber, IPC and collector frame codecs, collector launch arguments, the H.264 parser, HID scaling, and the input pipeline (normalize, matching, held state, Recorder hotkeys, motion sampling, writer boundary timing). Run with `cargo test -p screen-fix-protocol -p screen-fix-core -p screen-fix-elevated` and `cargo test -p screen-fix-native-observation --features context`.
- Fixture packages and the T4 campaign stay out of scope.

**A7.7 A verified segment is published during a pause.**
- During Pause the PNG owner completes the writer and Frames applies the result without waiting for Resume. The video owner closes its row prefix independently. The controller receives the segment completion time from Frames once pending results for the closed lane have been handled.
- VID-7 governs ordinary finalization. Keep the existing suspend deadline and Stop reserve. A failed or missing result cannot certify a published segment.
- A video-loss report caused by a verification failure during the pause can precede the resume rows in the journals.

**A7.7a Frames admission and publication (R17).**
- Keep one fixed row threshold per monitor for the attempt, using the existing staged slot capacity at the higher of the requested and software frame rates. Count both unwritten rows and rows retained for live registration. Admit the entire next packet only while below the threshold. The threshold replaces the earlier time-derived Frames allowance and the separate two-segment verification limit.
- Continue handling all admitted MP4 outcomes during a journal stall. Apply the usual authorization and publication rules independently of journal order. At capacity, a later packet still in transport may delay publication and Pause. Existing Suspend and Stop deadlines remain in force.
- Eviction applies to queued transport operations only. Dropping an unserved finish job closes its individual reply. Retire the corresponding unfinished packet without publishing its file. A delivered error retains normal failure handling. Closing the rows input alone cannot complete outstanding replies.

**A7.8 Approval is per approved process instance (amends the window binding of ALG §4 and §13.4).**
- An ordinary frame approval belongs to the approved application process instance, not to one window. Another top-level window of the same process continues it: the generation and `since` are kept, video is not cut, and the stills approval interval is kept (`FramePolicy::publish` in `core/src/platform/windows/context/frame_policy.rs`).
- A foreground notice for another process or an unreadable window, a non-approved foreground, a desktop switch, a lost notice, a new admission epoch, observer failure or lifecycle invalidation starts a new generation or clears the approval. Ordinary media approval does not expire solely through observation age; already admitted payload remains provisional until final temporal repair (C6.3). A Ghost window's foreground notice also starts a new generation; a Ghost that verifiably replaced a hung approved window stays approved, an unresolved one does not.
- Elevated approvals stay bound to their visit and window.
- Pointer and other non-key records need only the approved process in the foreground at receipt, also when they combine raw and hook evidence. An ordinary hook-only record still needs one window visit covering its 16 ms uncertainty interval (ALG §13.4). Elevated hook-only records use the certified visit and native receipt strictly after the accepted held snapshot. At a seam where the foreground passed between two ordinary visits of the same approved process instance in one sweep, with no other foreground in between, the record is focus-uncertain: a pointer record is attributed to the later visit's window, and a key is suppressed as `focus_uncertain` or joins the adjacent open redaction. The seam never joins an elevated visit. Keys stay strict: a key needs a known classified focus, password and unresolved fields are redacted, a key with an unknown focus is not published, and key privacy follows the actual focused window. Visits and focus generations stay window-level.
- This matches the PDF's process-level approval (PRIV-1, PRIV-2); it amends only the window-level wording of the project addenda.

**A7.9 Other accepted round-2 points.**
- The `revocation_unknown` guidance states that Windows could not confirm non-revocation from its cached revocation data and asks to retry after Windows refreshes it (`source_failure_guidance` in `core/src/session.rs`).
- Two trust checks became stricter when their copies were merged, accepted as fail-closed: a null security descriptor (DACL) is rejected in `core/capture/elevated/src/trust/permissions.rs`, and an empty process image path is a failure in `core/capture/elevated/src/process.rs`.
- Audit findings H12 (a single integrity-RID check) and C15 (a single `overflow_at` policy) were left unchanged by user decision.
- The M1 user interface stays the minimal M1-01 control window and recording indicator. The PDF's mockup interface (one window and a tray icon with the task list, pre-flight, floating bar, review and upload; PDF p. 2) is the v1 product and is built with the milestones that own its screens (PDF §17 build order: M2 tasks and pre-flight, M3 review and own-window exclusion, M4 upload). M1 does not change the product name, layout or visual style to match the mockups.

**A7.10 Documented M1 narrowings (user decision, 2026-11-18).**
- **Encoder selection (amends the "startup" wording of A2 and M1-04).** The encoder is selected at Start and again at a monitor format change (resolution or size), using the same capability probe. After a format change, the remaining attempt may continue on the software 15 fps path. The same-format hardware reactivation and subsequent software selection in A2 follow ALG §13.10. Terminal loss follows §6.2 row 9.
- **INP-6 stroke tools are deferred to M2.** M1 keeps every motion sample while a button is held. The "configured stroke tool is active" condition depends on app-pack profiles, which arrive in M2.
- **Gate 3 does not check pen continuity.** The reader's gate 3 checks key and button press boundaries only, as the PDF defines it. Pen tip and contact transitions (`pen` rows, `contact_transition`) are not checked for open strokes at a pause or Stop (schema §8).
- **IMG-3.** Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.
- **REL-4 has no duration reserve.** M1 requires at least 20 GB free to start, pauses with `low_disk` below 5 GB, and resumes only on Resume with more than 6 GB free. The contributor frees space first and then presses Resume (REL-4, pp. 55 and 67). A failed check consumes that press. A later successful periodic measurement requires a new Resume command to clear the pause. The duration term of the pre-flight requirement (5 GB plus the task's expected hours × GB per monitor) needs the M2 task model, so the manifest records `disk_preflight.duration_reserve_bytes: null`.
- **No "approved application running" pre-flight check** (user decision, 2026-11-28). M1 previously refused Start with "Open the approved application before starting the recording." when no approved process ran. The PDF has no such M1 requirement: FILE-2 ("Recording cannot start until the start file is open in the approved app", with `load_confirmed_by`) is an M2 task pre-flight check about the task's start file, and M1 has no tasks or start files. Pre-flight now only requires at least one approved executable (`preflight::validate_approved_list`); an application that is not yet running is covered by the start wait below. M2 adds FILE-2.
- **Launcher executables and several approved executables** (user decision, 2026-11-28).
  - *Problem.* Approval is by executable: a window is approved only when its process image is an approved executable (PDF PRIV-1). The executable a user selects can be a launcher that starts the real application as a separate child process. The application's windows then belong to the child, not to the selected executable. With only the launcher selected, pre-flight passes because the launcher is running, but no foreground is ever approved, and the start waits with `reason=exe_not_approved`.
  - *Not adopted: automatic approval by process tree.* A child or descendant may be any program the application starts, for example a web browser for help or sign-in; approving it would record its windows and keys. The PDF approves explicit executables and lists helper processes in the profile (ADB-3); M1 keeps that model.
  - *Adopted.* (1) A *launcher child* is a direct child of a running instance of an approved executable (parent PID with the parent created before the child), whose canonical image lies inside the launcher's directory tree (never when the launcher sits at a drive root) and which has a visible top-level window. It is never approved automatically. On the setup screen, when the approved executables have no visible window but a launcher child does, the UI names the child's file name and offers "Also approve <file>", which adds the child next to the launcher; the launcher stays approved because it may start several programs. During the start wait with `exe_not_approved` and a launcher-child foreground, the status names it and offers "Stop and also approve <file>": Stop cancels the wait (no failed package, no report), the child is added, and the user starts again. Approving it inside the waiting attempt is not offered, because the attempt's resolved configuration, including the approved executables, is immutable once Start is pressed ([architecture addendum](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md)). Once a launcher child has been seen, the offer stays until the wait ends, so switching to the Recorder (through the taskbar, Alt+Tab or another window) to press the button does not withdraw it. The child's path is shown only in the local UI; dev.log records only `launcher_child=true` on the wait-reason line, never a path or file name (A7.5). (2) The UI accepts several approved executables (add and remove), matching the core's list of approved identities.
- **Touchpad reports use their own receipt-time proof** (defect fix, user decision, 2026-11-29). Precision-touchpad HID reports (`Producer::OptionalHid`) carry the same synchronous receipt-time foreground proof as other Raw Input, but the input gate looked for the proof only on `Producer::RawInput` records. Every touchpad report was therefore suppressed as `ApprovalUnknown/NoForegroundProof` and no `touchpad_report` row was ever written (INP-14 unmet); on a 26-minute laptop recording this was 2664 short suppressions, 3.3 % of the session, while the pad was touched. The gate now accepts the proof of any Raw Input producer (`gate.rs` `receipt_proven`), with the same `approve_receipt` check, so privacy is unchanged and a report whose proof is missing is still suppressed. Touchpad rows get a `report_reference` (`hid_reference` byte 3 for `OptionalHid`).
- **Keyboard triggers across displays** (user decision, 2026-12-15, IMG-2 and VID-2). For an eligible keyboard trigger, take the usual observations independently on every selected monitor intersecting the approved focused window at receipt. Determine the result independently for each display. Intersection requires positive area. A shared edge alone does not count. Keep one Input event. Each target uses its own frame history and retains the original event timing. No capture is requested on non-selected displays. Pointer triggers remain local to the event point.
- **Unresolved image targets** (user decision, 2026-12-15). For an eligible confirmed input trigger, keep the input and its actual evidence. If the monitor cannot be established, report `still_dropped` with `monitor_routing_unknown` and a null monitor. If the selected display is identified but its capture geometry cannot be established at receipt, retain its ID and report `capture_geometry_unavailable`. Neither case authorizes a substitute image, a wait or a retry. Other selected targets proceed independently. The existing display events describe reconfiguration, loss and return. Individual routing failures add no UI warning and do not change attempt admission.
- **Approved window on a non-selected monitor** (user decision, 2026-11-28). Moving the approved window between monitors does not change frame approval (it is per process instance, A7.8), so video is not cut. Under VID-2 and INP-5 (clarified 2026-12-15), keep the monitor ID of a uniquely located pointer event even without a capture geometry. Use `unselected_monitor` for the unavailable geometry on a known non-selected display. Approved input remains subject to all normal privacy checks. Such a pointer action, or a key action in a focused approved window wholly on non-selected displays, triggers no image request and no `still_dropped` row. Do not query a pointer element there. Unknown placement remains distinct. See [ALG](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) input-trigger routing. The startup and admission coverage check makes one display enumeration, process snapshot and window pass for all approved identities. During Recording the unselected-monitor warning follows the focused approved window without polling: the context owner updates it when that window's routing (from its `window_location` rows and visit geometry) changes between only non-selected displays and a selected display. It is kept at Pause and logged in dev.log on change.
- **Start waits for the approved application** (user decision, 2026-11-28). PDF §14 enters Recording when the 3-second countdown ends and treats a non-approved app in front as a pause reason, never as a start failure. M1 previously failed the attempt ("Bring the approved application to the foreground during the countdown, then retry.") with a failed package and a diagnostic report. Now the start is held until the approved app is in front and then begins at once; the rule is in [ALG](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) next to the countdown hold. Code: `CountdownWait::Foreground` in `core/src/platform/windows/controller/startup.rs`, `preflight::validate_foreground`.
- **INP-3 IME composition without an observed commit** (user decision, 2026-11-27): one `text_commit` `unknown` per uncommitted composition run, not per key and not by timeout alone; the rule is in [ALG §7.2](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md). This closes the case of a control without the TextEdit pattern or a failed TextEdit subscription without a new signal from native observation.
- **INP-11 pen driver mode is not detected** (user decision, 2026-11-27). The PDF defines `driver_mode` ∈ {`windows_ink`, `wintab`, `unknown`} and `pen_pressure` ∈ {`captured`, `unavailable_wintab`, `unavailable_no_hid_collection`, `unavailable_vm_or_remote`, `unavailable_unknown`}, but no detection method. HID reports show the input path, not the driver mode (INP-8); `wintab32.dll` is installed in both Wacom modes; the Wacom mode is set per application. Inventing a value would break A1. M1 therefore always writes `driver_mode: unknown` and never `unavailable_wintab`; `pen_pressure` is derived from the observed HID evidence (`core/src/session/labels.rs` `pen_capture`). Detection, for example a tester-declared mode, is deferred.

**A7.11 Adaptive hardware encoder negotiation (user decision, 2026-11-29).**
An H.264 media-type rejection does not establish that the GPU cannot encode the required format. At Start and normal monitor-format selection, extend the existing capability check with `full → types_first → minimal_output → encoder_type` at each size before reducing that size. The first strategy preserves the existing setup; every alternative uses a fresh transform and must pass the existing 30-picture self-check. High profile (SPS profile_idc 100), 8-bit 4:2:0, no B-frames, required IDRs, peak-constrained VBR, bitrate/GOP requirements and the converter's color contract remain mandatory. No vendor-specific utility or GPU-name branch is added. The software fallback remains 15 fps. A2 also uses this software path after unsuccessful hardware recovery.

The manifest and development log record negotiation steps and native errors, including a selection that fails before its first segment. Diagnostic storage is bounded and counts omitted entries. Implementation completion does not establish AMD or Intel hardware acceptance: repeat a recording and package verification on the affected machine, checking actual FPS, selected mode and negotiation history (A1).

**A7.12 Isolated still burst (IMG-3, T22).** The [still-burst amendment](SCREEN_FIX_M1_STILL_BURST_ADDENDUM.md) sets the target of saving 20 unique eligible images of an isolated one-second burst with original times and event links, subject to the later explicit shared-buffer overflow policy in §7. Delay is allowed; overlapping bursts may lose images under the existing priority/accounting rules. Sustained 20 images/s is not required. That amendment overrides conflicting six-image rejection, pending-capacity and ordinary still-drain rules, and the 2-second p95 acceptance deadline only for this burst. Privacy, trigger selection, actual-failure handling and video behavior remain in force. Its latest §7 requires four retained GPU history frames and one pool of 22 buffers with 20 retained images and two places for arrivals for unresolved and selected work; unresolved images are evicted first, and an unconfirmed arrival cannot evict a selected image. This supersedes conflicting unconditional retention claims under shared-buffer overflow. Use packed, uncompressed CPU images.

**INP-9 control outcomes (2026-12-11, clarified 2026-12-14).** Preserve the actual outcome and original receipt of each recognized recorder hotkey during an attempt, including repeated Start. For a missing outcome apply the [dedicated REL-2 rule](#controller-and-hotkeys). Input consumes the confirmed control chord even when the command makes no state change.

**REL-2 overflow order (approved R12 amendment).** The channel is the sole delivery queue. Receive messages as they are processed. A separate internal queue requires an independent algorithm specified by the requirements. A full ordinary lossy FIFO evicts the oldest waiting item and accepts the incoming item. The [hotkey outcome rule](#controller-and-hotkeys) and other dedicated contracts take precedence. This supersedes the PDF's drop-newest rule for these routes. Discard the displaced item without performing its work or retrying it. Process survivors in FIFO order. Report independently observed source losses under their own rules. Do not generate a gap from silent channel eviction. Keep dedicated delivery contracts where specified in [R12](SCREEN_FIX_ARCHITECTURE_R12.md). The environment reason FIFO has no guaranteed delivery on overflow.

## 3. Implementation contracts

### C1. Time and observations

Use the PDF single QPC timebase and retain receipt time, source time when available, and frame capture time separately. Missing source time remains unknown.

**CLK-1 session timestamps (user decision, 2026-12-11).** An integer session timestamp `k` denotes the interval `[k, k+1)` microseconds relative to Start. For both QPC and WGC timestamps, round the signed offset down toward negative infinity. This supersedes the PDF rounding-toward-zero rule for session timestamps. At 10 MHz, one QPC tick before Start maps to −1 µs, Start and one tick after Start both map to 0 µs.

Apply the IMG-2 clarification above. Consult device calibration for before/seen only when a reliable provider occurrence is unavailable. A p99.9 correction is statistical, not an absolute guarantee about physical actuation. Missing required calibration or a missing eligible frame is explicitly uncertain. Never substitute a later image and label it a verified pre-action image.

**C1.1 Older permitted seen frame (user decision, 2026-12-04).** For ordinary
capture, retain the latest eligible permitted frame satisfying the existing seen time
boundary even if it predates an intervening disallowed-window interval. An older valid
image is preferable to no image. Age or a changed ordinary approval generation alone
is not a reason to discard it. Keep its original capture time, frame identity and event
link; do not present it as a new capture or as evidence of the intervening forbidden
screen. The frame itself must pass temporal authorization and withdrawal checks. This
does not relax geometry/capture/admission epoch restrictions, elevated visit isolation,
missing-payload handling or the prohibition on displaying repeats through disallowed
video time. No maximum-age cutoff or selector change is introduced.

The PNG publication-delay metric includes the age of the source frame before it was
requested for an event. It is not a measurement of PNG encoding or queue residence alone.

### C2. Capture buffers and pacing

Start with three WGC buffers, a four-frame native BGRA history, one staging readback resource and one PNG worker. Settled candidates share existing frame work within the CPU retention budget in STILL_BURST §7.3. There is no dedicated candidate image allocation.

Pending snapshot requests use a bounded retention capacity with the PDF priorities and explicit dropped-job records. A frame already retained for several reasons is shared as immutable image data rather than copied for each reason. Resources return to the owner only when their actual consumers are finished.

Keep capture/still selection pacing separate from video sampling. Software video at 15 FPS must not silently reduce still-selection timing precision. No second capture pipeline is required.

**R17, 18 December 2026 (IMG-2, IMG-5).** Each Settled starts with the same first qualifying frame as its own Next. A subsequent action, scroll tick, save or input gap alone does not interrupt visual stability. Each request retains its own 10 s deadline. A score of 0.002 or higher restarts the affected unconfirmed runs at that frame. A score below 0.002 preserves each candidate. Require 500 ms of visual stability for each frame and preserve the existing admission, withdrawal and closure rules. Settled alone cannot establish application completion.

Full M3 delayed-publication/privacy processing is deferred. M1 must leave a clear publication boundary but need not preallocate an unused 200 ms full-resolution queue. A stub allow-list is not a claim of production privacy protection.

### C3. Raw Input and hook matching

Use small bounded pending queues and match by event kind, available identifying fields and time. Consume each source event at most once. Ambiguous or expired matches remain unknown with a reason. Clear pending matches across discontinuities.

R17 SequenceMulti (16 December 2026). At the ordered head of the open input stream, use the complete eligible key or button sequence in producer order under [ALG §13.3](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md#133-input-prefix-and-closing-certification). An eligible sequence uses receipt order and the exclusive progress and admission bounds without an additional time filter. Keep Multi for one-sided input and cases outside that rule. A reported loss remains a continuity boundary. Message tick agreement is diagnostic only for pairing. The original timing, origin, foreground and privacy checks remain in force.

R17 Multi (16 December 2026). The Receiver may decide a complete compatible wheel run, including a single pair, as soon as the exclusive progress and admission bounds cover it. Apply [ALG §13.5](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md#135-motion-and-wheel-association-d-7-b-16-december-2026). A later incomplete continuation cannot reopen an issued pair. Keep the 20 ms fallback, closing rules, receipt-based approval, ordered output and 300 ms scroll burst unchanged.

Keep late GetCursorPos observations separate from event coordinates. Do not guess an event position from a later cursor reading. Preserve evidence of origin and matching rather than claiming physical-device provenance without evidence.

One Receiver selects one native source at a time. Match within the same source visit, keep original QPC and producer progress, and require collector input to fall inside both its certified input and context coverage. Keep keyboard/mouse hook health independent and preserve pen/HID provenance and bounded loss/resync.

### C4. UIA and text

Use a dedicated UIA executor with bounded requests and the PDF timeouts. Associate requests with a focus generation; stale results must not affect a newer focus.

Buffer affected keys only for bounded classification time. Apply the PDF conservative redaction when editability/password status cannot be safely established. Distinguish text inferred from key/layout state from text confirmed by an actual commit source.

Each journal has one writer. Preserve its ordering contract without globally merging all streams. Delayed results retain their request/source timing and are not backdated into an already published sequence.

For collector-backed visits, bind native context, UIA, IME and commit results to the authorized process/window, visit, revisions and request deadline. Native password evidence stays authoritative. Check a distinct point target independently. Checkpoint context and fixture Save routing require the current selected foreground and visit at the original control or Save receipt. Protected context or routing is eligible only when that receipt precedes the exact visit's exclusive certificate and the bounded staging and proof checks still pass. The Recorder control row keeps its action, outcome and request ID when context is unavailable. The Recorder owns optional clipboard content. Pre/post fences and the same current focus and clipboard sequence control eligibility.

### C5. Pause and input state

Use one explicit recording state machine. Close known held keys/buttons with marked synthetic boundary events, then enter pause. Do not manufacture real transitions for activity inside a gap.

Resume with the available state synchronization, explicitly marked synthetic. The common clock continues across pauses. Start a new video segment after pause with a documented segment-local PTS mapping to the common clock.

Source switches use the same close and reopen boundary, preserving the attempt and clock. Invalidate the old matching, focus, held and provisional-still scope. Resume with current-source evidence after all independent pause reasons clear. A clean attached elevated collector can stay idle with no target reads. A detected move from the standard source to the collector latches the old epoch closed to new source work, including fixture saves and checkpoint context, even if foreground returns before Pause. A new live preparation with a configured idle collector requires fresh approval of the actual foreground.

### C6. Finalization and quality

Separate file/package finalization status from data-quality gaps. A correctly finalized package may still contain explicitly recorded losses; it must not be described as gap-free solely because Stop succeeded.

Retain bounded queues, accounting for reported gaps, and normal flush and finalization requirements under the R17 decisions above. A flush interval alone does not bound the age of unwritten queued events. Do not claim an absolute loss window that excludes queue backlog or failed writes.

Finalize the minimal manifest last. The metadata owner can begin atomic Complete publication only after required finalization and flushing have succeeded, the admitted prefix is certified, and the owner obtains authorization before the Stop deadline, except for the explicitly authorized post-Stop revocation repair below. Failure or deadline expiry before authorization leaves an incomplete result and diagnostics unless that exception applies.

If Complete publication was authorized before the deadline, the UI stays responsive and reports final publication pending after that deadline. The same owner retains exclusive ownership until Windows returns. Windows success or failure determines the final result, with the native error included in diagnostics on failure. The shorter shutdown and suspend budgets still apply to their respective waits. General automatic recovery remains deferred; the user-authorized revocation repair below is a specific exception.

An admitted protected-source failure retains the first substantive cause and bounded cleanup evidence. Evaluate unpublished images and video by scoped capture time and independently evaluate presentation intervals against the exclusive cutoff. Keep previously verified artifacts in the retained failed package when publication succeeds. The UI identifies that package only after confirmation. Pause and Stop settle only the certified retired prefix under their existing bounds. The terminal collector acknowledgement establishes host cleanup. The independently received input and context progress establishes how far the prefix can extend. Retain any staging loss with its original first-uncovered QPC and producer gap ranges, including on Stop while paused.

**C6.1 Post-Stop revocation repair (user decision, 2026-12-03; implemented, current Windows evidence recorded 2026-12-04).**

- Ordinary Stop ends capture promptly under its existing bounds. If revocation requires correction of recorded data, the recorder may then enter an explicit, responsive `Repairing recording` state. This is post-capture processing, not continued recording.
- Required video re-encoding, correction of still references and affected package metadata, verification and final publication may continue beyond the ordinary Stop deadline. The elapsed ordinary Stop deadline alone must not fail this authorized repair or prevent subsequent Complete authorization. No replacement fixed repair time limit is introduced by this amendment.
- The package must remain incomplete and unavailable for export/upload until repair, consistency checks, required flushing and final publication succeed. Publish the minimal Complete manifest last; elapsed time or completion of re-encoding alone is not success. Actual repair, verification or publication failures remain explicit failures under the existing reporting rules.
- The owner retains exclusive control of the affected files and metadata throughout repair. The UI remains responsive and distinguishes capture stopped, repair pending and final publication pending from successful completion.
- This exception does not extend capture draining, collector cleanup, or the existing Windows shutdown and suspend budgets. If those bounds prevent required repair from completing, do not claim Complete or bypass resource cleanup rules.
- Existing bounded resource requirements remain in force. This amendment authorizes only the lifecycle extension necessary for late-event revocation; it does not authorize unlimited frame retention, automatic crash recovery, or unrelated M3 functionality. Ordinary Stop without required revocation repair keeps its existing behavior.

This amendment overrides the ordinary Stop deadline for the named post-capture preparation and publication only. The original PDF is unchanged.

**C6.2 Closure before foreground-change processing (user decision, 2026-12-03).**

If the recorder closes before a foreground-window change event has been processed, exclusion of frames containing the unauthorized window is not guaranteed. This includes an event not yet delivered by Windows when the notification subscription closes, or an event that cannot be processed because the recorder terminates first. This is a physical/platform limitation that cannot be eliminated with the means available to this project: the recorder cannot act on a change notification it has not received or finish processing after termination. No documented finite delivery deadline or complete event-drain barrier is available. Waiting for a fixed time or observing an empty queue does not remove this limitation.

For normal controlled completion, the implementation must still process every event already accepted into its internal journal, apply required revocations and finish the final repair and verification before reporting Complete. Keep observation active during repair; close the subscription on its owner, finish callback lifetime, drain accepted events, and repair any additional affected data before final publication. This limitation does not authorize discarding known pending events or reporting successful completion with known unfinished repair. Forced termination and shutdown/suspend budget exhaustion retain their existing incomplete-result behavior.

The completion guarantee covers accepted and processed events, not undiscovered physical transitions whose notifications were not delivered before subscription closure. This explicitly qualifies the foreground-exclusion guarantee at closure for the event-driven revocation design. C6.1 and this clause specify required behavior; implementation has undergone static review, while Windows execution acceptance is separate. The original PDF is unchanged.

**C6.3 Implementation scope of event-driven ordinary approval (2026-12-03).**

Ordinary media approval uses event/lifecycle invalidation instead of A7.8's former stale-observation reset. Same-process ordinary window changes preserve the media approval interval; focus-sensitive input rules and elevated visit certificates remain unchanged. Current checked process/access evidence, event revision and active source epoch guard reopening. Polling for context enrichment and input certification is not removed. Captured payload is provisional until the final temporal decision; a changed generation alone cannot erase an allowed tail after delayed A-B-A events.

Late-event corrections may affect unpublished work and already written media. Retain all eligible neighboring frames; do not discard an entire mixed segment as a shortcut. Re-encode affected video, preserve session time as gaps, and verify replacements with gate 2. Repair of related references and metadata is required before Complete. The accepted observation/closure limitation is C6.2. This narrowly brings automatic late-switch media repair into scope despite the earlier A6.2/C2 deferral; it does not claim delivery of all M3 review, content-wide redaction or recovery features.

Use sequential post-capture software repair under C6.1 after the live image owners release their resources. Keep the attempt lease until completion. The repair budget is separate from active capture.

#### Repair resource limits

Process one monitor and segment at a time. Do not start a GPU repair device. Preserve the two independent limits of three pictures awaiting encoder output and three tracked transform input leases. Output does not release a lease. Budget six NV12 allocations for the retained and copied forms of the three active inputs, one pending picture and one decoded transfer picture. Use checked actual strides and lengths. For packed NV12, B = width × height × 3 / 2. With N pictures per segment, allow for retained sink samples, current output and its successor. The application envelope is 8 × B + (N + 2) × 32 MiB plus O(N) timing and index metadata. Codec-internal memory requires separate measurement. Close each run before beginning the next. Preserve OS shutdown and suspension deadlines.

**C6.4 Conservative whole-frame exclusion (user decision, 2026-12-03).**

When a frame is doubtful, remove the whole frame; false-positive removal of an otherwise permitted boundary frame is acceptable. Keep a frame only if its full capture-time uncertainty and full display interval are authorized. Do not retain a frame merely because its start or both endpoints are authorized: an excluded interval may lie inside it. This supersedes exact clipping/splitting and preservation of permitted pieces of a doubtful frame in earlier R5 descriptions. It does not permit discarding an entire mixed segment instead of evaluating its frames.

Preserve absolute session time and explicit gaps; do not concatenate time across removed frames. Container rounding is acceptable only inside the allowed domain. Check actual output timing before committing the package, retain the original capture provenance, and write actual media timing to the frame mapping. Existing C6.1/C6.2 closure, resource and OS limits remain in force. The original PDF is unchanged.

**C6.5 Event-triggered correction during recording (user decision, 2026-12-03; implemented, current Windows evidence recorded 2026-12-04).**

Apply each accepted foreground event promptly. Remove already-known disallowed frames
from pending media work and stop disallowed repeats before further encoding. For media
already written, start correction of the affected time ranges during recording as soon
as their owner can safely hand off the affected files; merely marking them for a full
post-Stop repair does not satisfy this requirement. An affected open segment must
promptly close and hand off its prefix; waiting for its normal rotation is insufficient. Reuse existing owners and codecs;
keep the notification callback and UI responsive and retain bounded resources. The
existing C6.4 whole-frame rejection rule still applies.

**Event/deadline scheduling (user-approved refinement, 2026-12-04).** The existing
PNG and live-video correction owners sleep until relevant state changes or a concrete
proof/lifecycle deadline. Periodic 5 ms correction retries are removed. A new PNG request
starts its normal queue work; an accepted authorization change can also require correction
of an already published PNG. Pending proof is distinct from rejection. Priority
never bypasses proof readiness. A newly sufficient fast source proof may
release pending work without rebuilding history. Cancellation and Stop release blocked
jobs for the existing terminal/permission checks, never grant permission themselves.
Preserve the sole PNG writer, one serial live video repair chain, all existing resource
limits and the Stop contract below. Necessary history/provenance scans remain; this
refinement does not introduce incremental indexing or change authorization decisions.

**Joint resource peak (explicit user approval, 2026-12-03).** Capture and live
correction may coexist with a higher combined memory peak. Preserve the existing
bounds of each pool: capture GPU4/RAM22 and the R1 repair codec/lease/output envelope.
Admit at most one live software decode/encode correction chain per attempt. Account
for capture plus that chain together; do not describe the old post-capture envelope
as an unchanged process peak. Eight packed NV12 equivalents at 3840x2160 are
99,532,800 bytes (about 95 MiB), before compressed/native codec buffers. Disk,
progress, shutdown and suspend checks remain mandatory. No unbounded queue or
whole-attempt pixel retention is authorized.

Stop closes capture at its existing cutoff. Continue accepting foreground events until
both (a) at least one second has elapsed since Stop and (b) synchronization and
postprocessing, including correction already underway, have finished. The user explicitly
selected “until the end of postprocessing, minimum 1 s”; this is not a one-second upper
bound and is not a quiet-period timer restarted by each notification. Normal lifecycle
waits must be interruptible; Windows shutdown/suspend limits retain precedence.
If those limits prevent required closure or correction, preserve the existing
incomplete outcome rather than claiming ordinary Complete.

Then close the subscription on its owner and drain/seal every event accepted before
closure. Correct any additional recorded ranges invalidated by that accepted tail before
Complete. An event proven not to affect the recorded range requires no video correction.
Use source occurrence bounds and dependencies, not receipt time alone; unknown
timing and event loss remain conservative. Previously received
events must not leave unstarted correction work deliberately deferred until Stop;
ongoing work may finish after Stop. Do not perform unconditional preliminary/final full
video rewrites. Revalidate final authorization and package consistency, reusing verified
media whose retention decisions have not changed. The accepted-event limitation in C6.2
remains: one second is an operational observation minimum, not a Windows delivery proof,
and the accepted tail may contain multiple events. This clause supersedes the earlier
post-capture-only repair ordering in C6.3 and the R1/R5 plan. The original PDF is unchanged.

## 4. Frame-memory planning reference

Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.

Packed BGRA8 storage, in MiB rounded to two decimals, excludes WGC, driver padding, HDR, transfer staging, codec surfaces, encoder workspace, PNG workspace and old allocations still held across resize.

| Resource per monitor | 1920×1080 | 2560×1440 | 3840×2160 |
|---|---:|---:|---:|
| One image | 7.91 | 14.06 | 31.64 |
| Four native textures | 31.64 | 56.25 | 126.56 |
| 20 retained CPU images | 158.20 | 281.25 | 632.81 |
| Entire CPU pool, including those 20 | 174.02 | 309.38 | 696.09 |

Two 4K CPU pools require 1,392.19 MiB. Do not add the working set twice. See the [burst contract](SCREEN_FIX_M1_STILL_BURST_ADDENDUM.md) for admission, pressure and timing.
## 5. Required M1 implementation

The following is an implementation checklist, not a list of completed work.

### M1-01. Platform and lifecycle

- Preserve the Rust application, egui/eframe UI and separation of common logic from Windows modules.
- Follow the new PDF Windows baseline; do not infer platform support from merely owning a Windows 10 machine.
- Provide the minimal controls needed to select monitors/output directory, start, pause, resume and stop.
- Show recording state, failures and the diagnostic-report path.
- Use the existing native directory-selection flow.
- Keep callbacks short and nonblocking, and long-running capture, input, UIA, encoding and file work off the UI thread.
- Show consent, readiness, certified enhanced capture, pre-admission unavailability and admitted failure as distinct outcomes. Close requests during capture submit Stop and exit automatically after finalization and any resulting error report, regardless of outcome. Closing a displayed incomplete result requires no acknowledgement. Acknowledgement remains required to start another attempt in the same session.

### M1-02. Common clock and event schemas (CLK)

- QPC origin/frequency and integer timestamp conversion; UTC anchors.
- Separate source and receipt timestamps, stream sequence numbers and uncertainty.
- WGC timestamp conversion and the prescribed handling of coarse Windows timestamps.
- Pause, lock/sleep and display discontinuity records.
- Frame IDs and explicit mapping between capture time, video slot and segment PTS.
- Instrumentation for later timing measurements without fabricated calibration.

### M1-03. Monitor capture and image processing (VID)

- Selected monitor set, stable identifiers, physical geometry and DPI awareness.
- Native-size WGC capture, no aspect-ratio stretching; only the PDF encoder-limit/padding exceptions.
- Cursor-free capture, immediate release of borrowed WGC frames after copying.
- Capture-owner control of GPU context operations and readback.
- GPU thumbnail change scoring rather than full-resolution CPU readback for every frame.
- SDR capture and the specified HDR-to-SDR processing/metadata.
- Ordinary resize, scaling and monitor removal/return handling with geometry versions and segment boundaries.
- Actual device failures follow A2.

### M1-04. Video encoding and segments (VID, REL)

- Hardware H.264 path and startup selection of the software 15 FPS path when hardware encoding is unavailable.
- PDF encoding profile, bitrate policy, no B frames and keyframe policy.
- Video sampling independent of still capture, with repeated-frame provenance and encoded/missing-slot accounting.
- Approximately 60-second independently decodable segments with required IDR/header boundaries. VID-7 governs ordinary closure: finalize, release the writer, flush and rename. Independent decodability is an output requirement; ordinary closure has no decode pass. The closed-package gate before Submit compares each decoded picture with Frames within 1 ms (PDF pp. 68–69). REL-3 separately concerns crash recovery of a remaining .part (PDF p. 55; recovery scope per A2). Actual media correction retains its decode and replacement checks.
- Bounded handoff during rotation, ordinary finalization and temporary-to-final file publication.
- Manual pause/resume segmentation and source-time/PTS mapping.
- One same-configuration hardware reactivation per incident followed, if unsuccessful, by qualified software encoding at 15 fps under A2 and ALG §13.10.

### M1-05. Input helper and raw input (ARCH, INP)

- Separate helper process with the specified restricted IPC/shared ring and parent-lifetime coupling.
- Raw keyboard/mouse input and low-level hooks on their required message-loop threads.
- Device discovery, origin labels and bounded Raw Input/hook matching.
- Normalized key identities, modifiers, repeats, AltGr/dead-key handling and layout changes.
- Mouse buttons, wheels, event coordinates, monitor identity, held state and coalescing/warp evidence.
- Preserve held-motion/stroke samples; apply the PDF background sampling rules.
- Control hotkeys and exclusion of recorder-control input as specified.
- Gap/blind accounting and synthetic state boundaries; helper failure is diagnosed without restart.
- Keep SHOULD/MAY device requirements at their PDF strength; do not silently promote optional MIDI or best-effort device support to mandatory M1 hardware coverage.
- Keep the standard restricted helper and the separately authenticated elevated collector on the shared native producer and core Receiver path. Require actual selected-source registration and visit readiness.

### M1-06. Pen and extended-device evidence (INP-11)

- Implement the specified HID/Windows Ink pen path, device descriptors and report decoding.
- Record available pressure, tilt, buttons and stroke/contact state with timing and origin linkage.
- Explicitly mark unsupported or unavailable measurements; do not synthesize pressure.
- Preserve the PDF limits on Wintab and other device modes.
- Prepare to verify on the available touchscreen/pen; broader vendor/mode coverage remains pending.
- Preserve selected-source device namespaces and supported native HID evidence across switches; only validated device descriptors participate in existing calibration identity.

### M1-07. Context, focus and text (CTX, INP)

- Foreground transitions, approved-window identity/geometry, dialogs and layout context.
- Cursor shape/visibility track and display topology records.
- Focused-element and pointer-target UIA records with request timing, geometry/focus identity and unknown outcomes.
- Dedicated bounded UIA processing, stale-result rejection and hung-app precautions.
- Text/shortcut distinction and text commit handling under the PDF evidence rules.
- Conservative password/unknown-field redaction, including the per-visit aggregated record contract.
- Stub allow-list for M1 scenarios; no full accessibility-tree capture.
- Optional clipboard capture remains opt-in/off by default with the PDF ownership checks and bounded isolation.
- Route exact collector-backed target reads and editable-focus fences through the current grant; keep layout, privacy, cursor, geometry and clipboard decisions in the Recorder.

### M1-08. Native stills (IMG)

- Lossless live PNG extraction from native GPU frames, not decoding screenshots from H.264 after Stop.
- Implement applicable start, pre-motion, pointer-rest, pre-action, next, settled, observe and final triggers.
- Provide a narrow confirmed-save/checkpoint input contract; use a test producer until M2 supplies real application adapters.
- Before/seen selection with calibration evidence or uncertainty.
- Exact pixel-content deduplication including image dimensions/format/color contract, excluding timestamp and cursor metadata.
- Preserve trigger/event references even when several observations reuse one stored image.
- Bound retained images/readbacks/PNG jobs. Apply IMG-7 priorities and explicit dropped-job records under the 18 December amendment.
- M1 uses one PNG worker. Keep the existing priority of runnable image jobs over MP4 finish jobs.
- Link Action, Rest and Save requests from a collector-backed visit to the original certified evidence, visit and geometry. Expired or excluded evidence has an explicit unavailable disposition; durable input references are allocated by the owning journal.

### M1-09. Journals, minimal package and diagnostics (DATA, REL)

- Append-only raw input/context/frame/observation and applicable health/clock records using the PDF schemas.
- One writer per journal, bounded queues and accounting for reported losses under the R17 overflow rule.
- Normal periodic flush, pause/Stop flush and disk-space controls.
- Minimal manifest with selected displays, clock/segment mapping, actual recording modes, output inventory and truthful completion/quality state.
- Bounded ordinary Stop, required segment finalization and manifest publication.
- Clear English error messages and local diagnostic reports with technical cause and affected component.
- No automatic upload of diagnostics; no recovery scan or automatic damaged-file repair.
- Include optional selected-source intervals, protected setup and stop observations, and blind/uncertified reasons in diagnostics and v6 metadata. Retain the standard helper fields alongside the optional selected-source evidence.

### M1-10. Verification support and evidence

- Provide reproducible checks for journal ordering/parsing, frame/segment mapping, input boundary consistency and pause-stream rules (T1 gates 1-4 scope).
- Provide timing and queue instrumentation required for later measurements.
- Keep static review, compilation and runtime results separate.
- Report performed checks, failures and pending scenarios explicitly.
- Do not equate implemented instrumentation with completed hardware tests.
- Existing restrictions on running builds, formatters and tests still apply until separately authorized.
- For the elevated amendment, examine positive identity, trusted deployment, per-source registration, transitions, scoped reads and retained-prefix closure through real entry points. Record runtime, release-signing and hardware evidence separately.
- Gates 1–4 run on a real attempt with the read-only verifier `cargo run --release -p screen-fix-core --example verify_attempt -- <attempt_dir>` (`package::verify_attempt`). It runs `PackageReader::validate_gates` and then the gate 2 decode comparison of each published segment (`verify_segment_decoding`, software decoding), and exits 0 on pass, 1 on a finding and 2 when the package cannot be opened. Under A7.6, `core/src/package/tests.rs` checks a complete synthetic attempt strictly, with one negative test per gate; its segment files are placeholders, so the decode part is not run there.

## 6. Revised M1 acceptance mapping

| PDF test | M1 handling |
| --- | --- |
| T1 | Retain long-session capture and gates 1–4 scope. Gate 3 includes the ELC-1–6 same-session approved elevated exception, actual readiness and blind/uncertified boundaries. Include standard capture with the usual token and with inherited administrator rights, and both handoff directions between the standard source and the collector. Execute when the required configuration is available; record missing coverage. |
| T2 | Recovery assertions outside the encoder scope remain deferred under A2. Ordinary segment/flush behavior, helper parent-lifetime cleanup and independent bounded collector termination remain implementation requirements; do not claim full T2 passed. |
| T3 | Retain normal scaling and display topology transitions. Device-loss fault recovery is deferred. |
| T7 | Retain held pointer sampling and modifiers; derived-action interpretation remains excluded. |
| T8 | Retain software timing instrumentation and test procedure. Execution/measurements are reported separately. |
| T8b | Dedicated hardware timing rig deferred. |
| T11 | Retain layouts, IME, password handling and injected Unicode with the stub allow-list. Untested configurations remain pending. |
| T20 | Full two-week peripheral/security/hardware bench deferred; use available Win10/Win11 and pen equipment for partial evidence. |
| T22 | Retain still triggers, timing provenance, deduplication, priorities and write-delay measurements. M2-dependent signals use test producers, not a premature production adapter. |
| T23 | Retain bounded queue/gap behavior, low-disk control and HDR behavior. Check hardware MFT reactivation and fallback to software under A2. Verify segment boundaries, slot continuity and software mode in the package. Check terminal loss and diagnostics for helper, worker and unrecoverable encoder failures. Include pre-admission cancellation/failure and admitted protected-source failure with the retained prefix. |

M1 implementation completion requires integration of the mandatory scoped paths, with concrete verification status for each. Hardware acceptance requires evidence from the applicable hardware scenarios. Neither a source review nor a successful build proves timing, memory, performance or hardware compatibility.

## 7. Explicitly outside M1

- Automatic fault recovery and repair, now deferred to the next stage.
- Completion of the hardware timing rig and full two-week input bench.
- M2 task/attempt workflows, native file checkpoints/reopen verification, pack registry and production Blender/FreeCAD adapters.
- M3 full privacy enforcement, blackout, own-window exclusion and review cuts/blur. M1 stub testing is not a privacy release.
- M4 derived actions/native effects, full release/eligibility gates, eight export formats, MCAP/training views and upload.
- Additional-platform implementations; keep the code separation without claiming macOS/Linux capture support.

No scope beyond these explicit amendments is removed from the PDF.

## Pointer observations

Apply [ALG §8](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) to IMG-2 and CTX-10. Only hook movement drives pre_motion. Determine the pointer_rest route when the single Input timer expires. The two position fields remain separate under INP-5.

### R17 Input, Context and Stills publication (18 December 2026)

The revocation window is 60 seconds inclusive. The cleanup interval is 10 seconds. At service time T publish only eligible receipts strictly earlier than T − 60 s. Keep an exact-boundary receipt for the next pass. Input and Context use the same cutoff and withdrawal snapshot from the existing pump, including during Pause. Context buffers from its first row even if no UI Automation result arrives. The separate native evidence stream remains readable for live correction. Stills uses the existing PNG sweep and ordered prefix. Keep all existing delivery, revocation and Stop rules. Video segment rotation remains at 60 seconds.

FastControl classifies physical Ctrl+Alt and a configured command key in input order. No fixed wait for a command notification applies. The existing hotkey owner alone executes commands and reports outcomes. Gate removes the mandatory 100 ms delay for keys and certified IME commits. Pending classification, receipt coverage and IME decisions retain their existing bounds.

The Input journal owner assigns the original sequence and resolves EventKey at registration in its single memory buffer. On the existing pump pass every 10 seconds, publish only rows strictly older than 60 seconds. A row exactly 60 seconds old remains revocable. The ordinary retention interval is consequently over 60 and up to 70 seconds under regular service. Pause and rotation synchronize the published prefix only. Resume retains the sequence. Stop processes the remaining tail under the existing deadline. An interrupted attempt can lose its unpublished tail.

**Stills journal, 17 December 2026 (CLK-6, REL-1, REL-7).** The journal owner holds one ordered metadata buffer. The existing PNG cleanup requests publication every 10 seconds. At sweep time T, publish only the contiguous eligible prefix with recv_t_us strictly below T − 60 s. Keep equal receipts in registration order. Preserve the original timestamps and assign consecutive Stills sequence numbers at append. Input numbering and EventKey are unchanged. PNG encoding and image publication continue independently. This amendment limits the Pause and rotation flush to the published prefix as for Input. Resume preserves the tail. Normal Stop drains accepted jobs, writes the remaining tail in order and includes it in final correction. Existing shutdown limits remain in force. Under regular service a ready row normally stays in memory for over 60 and up to 70 s. Earlier unresolved operations or delayed cleanup can extend this interval. A crash can lose unpublished metadata.

**Stills completions, 18 December 2026 (IMG-2, CLK-6).** One CPU owner sends all completed halves of one pass as one Done packet before advancing progress. Send the nonempty packet immediately, including a single result. Never wait for another job, monitor or partner half. The same rule applies to simultaneous terminal results without frame work. The existing FIFO holds ten messages. Each half retains its receipt, EventKey, half index and individual outcome. The journal applies each result to the original registration, including withdrawal and Before/Seen handling. Pause, Resume, Stop and periodic publication retain their existing boundaries. Overflow silently evicts the oldest queued message as a whole.



Use the original admission epoch and half-open receipt range for withdrawal. Elevated restrictions use delivered visit coverage. Ordinary foreground interruptions cover actions. A focus-only interruption in the same approved process covers keyboard and text. Use the existing WinEvent lower bound when available. Without a source time, use the last verification of the ended visit as a conservative bound. This is not a measured UIA switch time. The existing minute limit on retrospective corrections applies.

Keep deleted and redacted distinct internally. On disk both retain only seq, as specified by journal §4.7. This narrows the persisted PRIV-5 visit summary. No password timings or counts are persisted in the visit row. Preserve service records, existing references, numbering and the press_unavailable marker on a surviving release with a withdrawn press. No new stream, thread, synchronization primitive, channel or timer is introduced.

## R17 input clarification · 16 December 2026

D-7 B supersedes D-7 A for motion. Apply [§13.5](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md#135-motion-and-wheel-association-d-7-b-16-december-2026) and §§6.1–6.3 for reporting receipts, stable WinEvent projections, independent motion evidence and unique physical pairing. Preserve the original CLK-2, INP-5/6 and Gate 3 privacy and lifecycle requirements. The existing thread owners, queues and attempt clock remain unchanged.

## R17 · 18 December 2026 · PNG throughput and limits

This decision supersedes the six-image target in PDF IMG-7 and earlier pacing rules in M1. Process selected stills in FIFO order as fast as the existing PNG owner can publish them. Never discard, delay, sample or substitute an image solely because of the number already encoded. Keep selection, shared physical work, BLAKE3 reuse, privacy, withdrawal, priority on actual overflow, resource limits and lifecycle rules. Measure the T22 latency distribution alongside losses.

REL-7 inventory size follows the actual attempt. The writer and reader have no fixed 16 MiB manifest cutoff. Retain the existing v6/v7 schema and validation, atomic replacement and the separate JSONL row limit.

A deferred elevated Checkpoint retains its ID and original receipt in the existing FIFO. The fixture limit does not apply to user requests. Checkpoint has no individual timeout. Preserve source health checks and resolve pending requests against the certified prefix, including the final poll at Pause or Stop. Deferred test Saves also have no individual timeout. Route using the original receipt and current authorized visit. Close unresolved requests at Pause or Stop.

Clipboard eligibility depends on the current visit, focus, sequence, owner and existing withdrawal rules. Notification age alone never disqualifies a change. For an ownerless change retain the CTX-8 one-second input window ending at notification receipt. Preserve individual native operation deadlines.

Track each active scroll burst by interval, device and axis until completion or closure. There is no 32-burst cutoff. CTX-3 accepts custom cursor images up to 2048 × 2048 pixels, inclusive. For monochrome cursors the stacked AND/XOR mask can have twice the image height.

Count asynchronous MF input requests with checked arithmetic. The outstanding picture bound and no-progress handling remain in effect. Keep the 64-type negotiation bound because failed configurations may never reach the cancellable self-check.
