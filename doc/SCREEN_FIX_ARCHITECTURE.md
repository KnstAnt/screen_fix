# screen_fix capture architecture

**R17 v7 · 14 December 2026.** The [controller and hotkeys amendment](SCREEN_FIX_M1_SPEC_ADDENDUM.md#controller-and-hotkeys) and [R12 §29](SCREEN_FIX_ARCHITECTURE_R12.md) govern the persistent controller, direct Stop and dedicated outcome loss reporting. See [M1 operating rules](M1_CURRENT.md).

## M1 ownership

**R6 implementation, 13 December 2026.** Capture and encoder completion release the monitor results. Each video owner returns its bounded negotiation history with its outcome. Merge histories in monitor order using the existing manifest limit and include omitted counts. The diagnostic reporter consumes its channel directly and finishes before the controller provides the final activity report. The PNG result and the end of disk service remain distinct. Closing the service input ends service without an extra exit message.

The journal owner appends merged Stills directly and performs the pause flush in the same writer. IME and UI Automation read their respective request channels directly. The controller handles launch errors and obtains the metadata outcome from the thread handle.

The [current R12 rules](SCREEN_FIX_ARCHITECTURE_R12.md) and [M1 owner boundaries](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md) supersede earlier descriptions of media admission, row assembly and finalization. Capture authenticates sources. Video evaluates capture and presentation separately. PNG processes images and closes handed-off MP4 writers. One journal thread joins Input and Stills, merges Frames and installs prepared corrections. A late prohibition can still change a written reference. The package owner verifies the sealed result before reporting completion.

## M1 ownership update, 13 December 2026

Apply the [M1 decisions of 13 December 2026](SCREEN_FIX_M1_SPEC_ADDENDUM.md#m1-decisions-of-13-december-2026). Existing per-attempt Start binding and Receipt remain in service. History and live-video repair retain local copies from the first successful read. Final uses the controller report or its existing error path. Delivery of power events uses per-owner channels. Registration and history share their own ordered input at each media owner. Direct withdrawals have independent inputs. Inventory, prefix and published withdrawal remain ordered together. The installation reply returns separately.

Under CLK-2/6 keep recv_t_us and reliable source_t_us or null. Order by (recv_t_us, seq). For PNG selection use reliable occurrence time directly. Only without it apply the applicable receiver rule once, including IMG-2 keyboard T8 or mouse T20 p99.9 subtraction from receipt. PRIV-2 compares the cutoff with frame capture and input receipt. Use mapped tick_ms minus 16 ms only for its specified pause cutoff. No added delivery interval, second correction or required third timestamp.

P6/13 connects admission boundaries to the common evidence reducer for live prefixes and closed journals. P6/14 uses those decisions in live and final video and PNG correction. P6/15 removes FrameCoverage. Capture and publication consume immutable policy snapshots. Late evidence is resolved through the same revision checks. No test result for the new version is implied. A completed still can outlive its pixel buffer and a trimmed prohibition snapshot. The pre-submit check alone cannot prove this case. Mixed MP4 parts and changes after segment closure also depend on live and final correction.

The [specification](SCREEN_FIX_SPEC.md) describes the M1 capture scope. Use the [M1 architecture addendum](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md) for detailed ownership and extension boundaries, the [M1 algorithms](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) for capture and ordering, and the [elevated capture specification addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) for protected scope and attachment.

Detailed algorithms are in
[the algorithm addendum](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md).

## 1. Process and owner boundaries

| Owner | State and responsibility |
| --- | --- |
| Recorder UI and controller | The egui/eframe UI submits commands and shows typed status. A dedicated controller owns the attempt, QPC origin, admission epochs, independent pause reasons and final outcome. |
| Standard input helper | Produces Raw Input, hook and supported device evidence. The Recorder launches it with its existing token through restricted inherited IPC with a parent-lifetime job. |
| Elevated collector | Runs on demand for an approved foreground requiring the collector, under one authenticated attachment. Owns scoped native input and context reads, its foreground/desktop witness and independent lifetime enforcement. Its control, input and context transport has separate bounded lanes. |
| Receiver and Context | The Recorder selects one source into shared matching, held-state and privacy logic. The Context owner manages visit and focus revisions, native read routing, geometry and evidence order. Clipboard content is owned by an opt-in worker within the Recorder. |
| Monitor capture and video owners | One WGC/D3D11 capture owner services all monitors with separate history and readback resources. The video owner processes paced samples and owns its encoder, segment finalization and index reconciliation. |
| Image and package owners | Bounded still and cursor asset work, PNG publication, one journal owner for the ordered streams and manifest publication run in the Recorder. Package inspection operates on closed artifacts. |

Use typed value messages across process and owner boundaries. Keep COM objects, GPU resources and writable files with their owners. Place platform calls in the Windows layers and shared time and wire records in the protocol crate. Queues are bounded and ownership of time-sensitive input does not depend on optional native reads or file I/O. The Recorder and collectors use common native observation code. The high process owns neither screen pixels nor recording storage.

## 2. Admission, transition and Stop

1. **Prepare.** Freeze the capture settings, check the Windows environment, storage, selected monitors, encoding profile and standard helper readiness. Identify the actual foreground at the countdown boundary. An approved foreground within the Recorder’s existing access uses the standard source without UAC. The asInvoker Recorder may already run at high integrity after a normal built-in Administrator launch.
2. **Attach when required.** Protected recording verifies the three matching role-bound signed images and installation protection. Both processes verify the live peer and approved target. The collector remains closed through grant preparation and required registration and held readiness. After the controller opens its epoch, exact activation and a fresh held sample precede collector evidence eligibility.
3. **Admit and publish.** Honor the current epoch, approved visit, original QPC and exclusive coverage. The Recorder certifies evidence only as far as its independently received input and context bounds and the safe cutoff allow. Frame, still and journal owners enforce the visit restriction pending publication. Checkpoint context and confirmed Save routing require current scope and original receipt within the same visit's proof.
4. **Pause or hand off.** A detected transition from the standard source to the collector clears frame approval and latches the old epoch closed. The controller preserves the attempt and clock. A configured idle collector can prepare only against the currently selected live foreground. Resume or a source switch requires fresh selected-source readiness and resynchronization. Retire old matching, context and media scope.
5. **Stop and drain.** Cancel unpublished source preparations and close active admission. If already paused, keep its earlier cutoff. Service outstanding source and writer work within the existing bounds. Collector cleanup acknowledgement and data certification advance separately. Only the supported retired prefix can drain. Preserve staging-loss and uncertified-tail evidence, finalize required streams and publish the manifest under the existing deadline and ownership rules.

A required source failure follows the same bounded closure path and retains its first substantive cause. The Recorder presents failure and any confirmed retained package, with a bounded local report in the selected output directory when available. Automatic failure recovery and worker restart remain deferred. Accepted late-event media correction is implemented and is distinct from failure recovery.

## 3. Video, stills and timeline

- One capture thread owns the GPU contexts, source-frame leases and native history of all monitors. Video pacing selects eligible samples on the common session clock and retains native capture time and receipt. Repeats reuse a source identity. Missing slots have explicit dispositions. A segment records its local PTS mapping, geometry and effective encoding mode.
- Startup selects the supported hardware path or the approved software path before admission. Encoding and muxing remain isolated from capture. Keep surfaces alive until the consumer releases them. Reconcile the closed segment with indexed timing before publication.
- Capture packs and unmaps native rows before transfer. CPU selects and retains stills. PNG encodes shared images. Input decides rest and Context handles the matching UIA request.
- Journal receipt, source QPC and encoder PTS describe separate events. Session time continues through pauses. The manifest records the QPC origin and frequency, UTC correlation brackets by admission epoch, and the actual Stop and last-admitted cutoff.

## 4. Package and verification

| Path | Contents |
| --- | --- |
| `manifest.json` | v7 attempt (v6 reader compatibility), clock and boundaries, selected monitors and geometry, inventories, stream summaries and optional selected-source evidence |
| `raw/input.jsonl`, `raw/context.jsonl` | Typed input and context, controls, blind/gap evidence and independent journal order |
| `raw/frames.jsonl`, `raw/video/m<monitor>/seg_<segment>.mp4` | Frame and slot index plus published segment media |
| `raw/stills.jsonl`, `raw/images/`, `raw/cursors/` | Logical still outcomes, durable evidence references and PNG assets |

The read-only package API (v7 publication with v6 compatibility) validates stream, segment and asset relationships when called. The [M1 journal schema](SCREEN_FIX_M1_JOURNAL_SCHEMA.md) describes current v7 rows and legacy v6 compatibility. Stop uses owner-produced indexes and closed summaries, followed by the sealed-evidence correction and strict package validation described below. A complete attempt can include accounted losses. Windows capture, installed trust, hardware profiles, performance and end-to-end operator behavior require verification against the [M1 acceptance criteria](SCREEN_FIX_M1_SPEC_ADDENDUM.md#6-revised-m1-acceptance-mapping).

## 5. Live correction

Ordinary frames enter processing immediately unless a prohibition covers their capture time. A later prohibition can withdraw published media. Queue eviction loses the message. Individual frame marks are swept once a minute using a strict capture-time cutoff. Closed intervals remain available while either Video or PNG can still use them, including repeated frames, sources retained for a later still selection and admitted PNG jobs.

The history owner advances an in-memory cursor through the acknowledged raw evidence prefix. Video and PNG each receive the affected range. Video uses the released segment description and the published Frames mapping. The PNG writer follows committed provenance occurrences and reconciles shared digests. Source ordering for a fragmented history uses operation-scoped files. Stop compares provisional decisions against the sealed evidence before installing and validating the final package.

## 6. Runtime ownership and work delivery

A module is not automatically a thread. Existing owners retain mutable resources;
the dispatcher signals available work and does not become a second publisher.

| Owner or boundary | Responsibility and handoff |
| --- | --- |
| Session controller | Admission, Pause/Resume/Stop, attempt lifecycle and failure arbitration; UI receives status values. |
| Pipeline dispatcher | Coalesced work notifications and routing to existing executors; no ownership of media publication or authorization. |
| Shared capture owner | WGC acquisition and return, per-monitor D3D resources, conversion, packing and release. |
| Per-monitor video owner | Bounded sample input, encoder, segment finalization, frame mapping and released-segment registration. |
| Shared CPU buffer owner, per-monitor state | Select timestamped frames, maintain scroll and settled state, release losing storage and dispatch shared work. |
| Single PNG writer | Still/cursor publication, committed provenance progress, touched-digest reduction, correction of references and handoff for final cleanup. |
| Live-video correction owner | Serial correction of registered closed bundles against the acknowledged history prefix and local updates, immutable verified results for final installation. |
| History and media recipients | History advances the evidence cursor and sends ordered changes. Video and PNG each own the received registration state, pending ranges and withdrawal marks. |
| Journal and package owners | Individual ordered streams, manifest/inventory, final correction orchestration and Complete publication. |

One PNG owner handles incoming pixels and priority updates. Ordinary FIFO pressure silently evicts the oldest waiting delivery. Separate controls, hotkey outcomes and PNG job admission follow their own contracts.

## 7. Stop, final correction and Complete

1. Fix the Stop/admission boundary, cancel unresolved future observations and drain
   the admitted producer prefix within the applicable normal closure budget.
   Stop from Pause preserves its earlier admission cutoff. Finish media and ordered
   streams, retaining explicit loss/failure outcomes.
2. Enter post-capture repair and join the existing live correction chain. Reconcile
   closed media and stage a provisional revision against accepted evidence.
3. Keep the foreground evidence observer through preliminary processing and at least
   one second after the fixed Stop boundary. This extends evidence collection, not
   recording admission. Finish callback delivery, drain and seal accepted evidence.
4. Construct final history. Reuse staged media only when decisions over frozen inputs
   are identical; otherwise correct affected staged content against final history.
   Previously withdrawn samples are not restored from old originals.
5. Validate staged media/journals, install the final revision while the public manifest
   is still Incomplete, reconcile the installed inventory and run strict package gates.
   Remove superseded forbidden content and repair work copies. Required failures leave
   the attempt unexportable; live progress alone cannot authorize Complete.
6. Record the final approval revision and authorize atomic Complete manifest publication
   through the existing lifecycle owner. Multi-file installation is not itself one
   filesystem transaction: the Incomplete manifest remains the publication barrier.

The ordinary Stop deadline bounds normal closure; it does not expire active repair.
Session-end/suspend budgets, cancellation, attempt faults and disk-health constraints
still apply. An authorized manifest replacement keeps its actual OS result; no hidden
retry or worker restart is introduced.

Implementation trace: `core/src/platform/windows.rs` calls
`repair::finish_recording`; `core/src/platform/windows/repair.rs` validates staged and
installed revisions through `MetadataOwner::validate_repair` (method in
`core/src/package/owner.rs`), which invokes `PackageReader::validate_gates_checked`.
Strict package gates are distinct from Windows codec decode verification. This does
not require unconditional re-decoding of every unchanged completed segment.

## 8. Reuse, bounded state and remaining costs

- Closed history retains up to one sort chunk of allowed intervals across epochs during repair. An epoch that exceeds the remaining budget uses the existing ordered stream in full. An unchanged journal keeps its current path through staging, validation and installation.
- Closed segment repair reads interleaved Frames in journal order, selects the current monitor and segment, and validates mapping identities. The main Frames pass retains whole-stream sequence and descriptor checks.
- Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.

- Pause queries use an immutable sorted prefix-max index while preserving original
  pause endpoints and the original pause vector.

The external verifier timing-map optimization remains deferred. The dev-log file writer has a separate lifetime and drains last.

## 9. Diagnostics and validation status

Diagnostics distinguish source age, queue delay, active processing and publication;
synthetic source age is unavailable where no native capture source exists. R2 adds
initial/update/steady phase separation. The current diagnostics cover evidence ingestion, snapshot adoption, PNG writes and synchronization. Correction fast returns are separated from active
work. Shared-clock overlap observations do not by themselves prove causation.

The joint workload exercises real VideoFeed queueing and PNG correction with synthetic
video input and released-file registration. It is not end-to-end WGC/MFT/verifier
coverage. See [measurement contracts](SCREEN_FIX_STALL_MEASUREMENTS_20261206.md). For remaining qualification see [M1 operating rules](M1_CURRENT.md).
