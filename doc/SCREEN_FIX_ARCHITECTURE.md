# screen_fix capture architecture

The [specification](SCREEN_FIX_SPEC.md) describes the M1 capture scope. Use the [M1 architecture addendum](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md) for detailed ownership and extension boundaries, the [M1 algorithms](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) for capture and ordering, and the [elevated capture specification addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) for protected scope and attachment.

Current consolidated description: 2026-12-06. Source baseline:
`screen_fix_stall_diagnostics_full_r2_20261206.zip`.
This document describes the implemented M1 architecture, not proof of runtime acceptance.
The original technical specification PDF is unchanged. Accepted specification addenda
retain their authority; this consolidation introduces no new product requirements.
Dated implementation reports remain historical evidence. Detailed algorithms are in
[the algorithm addendum](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md).

## 1. Process and owner boundaries

| Owner | State and responsibility |
| --- | --- |
| Recorder UI and controller | The egui/eframe UI submits commands and shows typed status. A dedicated controller owns the attempt, QPC origin, admission epochs, independent pause reasons and final outcome. |
| Standard input helper | Produces Raw Input, hook and supported device evidence. The Recorder launches it with its existing token through restricted inherited IPC with a parent-lifetime job. |
| Elevated collector | Runs on demand for an approved foreground requiring the collector, under one authenticated attachment. Owns scoped native input and context reads, its foreground/desktop witness and independent lifetime enforcement. Its control, input and context transport has separate bounded lanes. |
| Receiver and Context | The Recorder selects one source into shared matching, held-state and privacy logic. The Context owner manages visit and focus revisions, native read routing, geometry and evidence order. Clipboard content is owned by an opt-in worker within the Recorder. |
| Monitor capture and video owners | Each monitor has a WGC/D3D11 capture owner, native history and readback resources. The video owner processes paced samples and owns its encoder, segment finalization and index reconciliation. |
| Image and package owners | Bounded still and cursor asset work, PNG publication, individual journal writers and manifest publication run in the Recorder. Package inspection operates on closed artifacts. |

Use typed value messages across process and owner boundaries. Keep COM objects, GPU resources and writable files with their owners. Place platform calls in the Windows layers and shared time and wire records in the protocol crate. Queues are bounded and ownership of time-sensitive input does not depend on optional native reads or file I/O. The Recorder and collectors use common native observation code. The high process owns neither screen pixels nor recording storage.

## 2. Admission, transition and Stop

1. **Prepare.** Freeze the capture settings, check the Windows environment, storage, selected monitors, encoding profile and standard helper readiness. Identify the actual foreground at the countdown boundary. An approved foreground within the Recorder’s existing access uses the standard source without UAC. The asInvoker Recorder may already run at high integrity after a normal built-in Administrator launch.
2. **Attach when required.** Protected recording verifies the three matching role-bound signed images and installation protection. Both processes verify the live peer and approved target. The collector remains closed through grant preparation and required registration and held readiness. After the controller opens its epoch, exact activation and a fresh held sample precede collector evidence eligibility.
3. **Admit and publish.** Honor the current epoch, approved visit, original QPC and exclusive coverage. The Recorder certifies evidence only as far as its independently received input and context bounds and the safe cutoff allow. Frame, still and journal owners enforce the visit restriction pending publication. Checkpoint context and confirmed Save routing require current scope and original receipt within the same visit's proof.
4. **Pause or hand off.** A detected transition from the standard source to the collector clears frame approval and latches the old epoch closed. The controller preserves the attempt and clock. A configured idle collector can prepare only against the currently selected live foreground. Resume or a source switch requires fresh selected-source readiness and resynchronization. Retire old matching, context and media scope.
5. **Stop and drain.** Cancel unpublished source preparations and close active admission. If already paused, keep its earlier cutoff. Service outstanding source and writer work within the existing bounds. Collector cleanup acknowledgement and data certification advance separately. Only the supported retired prefix can drain. Preserve staging-loss and uncertified-tail evidence, finalize required streams and publish the manifest under the existing deadline and ownership rules.

A required source failure follows the same bounded closure path and retains its first substantive cause. The Recorder presents failure and any confirmed retained package, with a bounded local report in the selected output directory when available. Automatic failure recovery and worker restart remain deferred. Accepted late-event media correction is implemented and is distinct from failure recovery.

## 3. Video, stills and timeline

- A monitor capture thread owns its GPU context, source-frame leases and retained history. Video pacing selects eligible samples on the common session clock and retains native capture time and receipt. Repeats reuse a source identity. Missing slots have explicit dispositions. A segment records its local PTS mapping, geometry and effective encoding mode.
- Startup selects the supported hardware path or the approved software path before admission. Encoding and muxing remain isolated from capture. Keep surfaces alive until the consumer releases them. Reconcile the closed segment with indexed timing before publication.
- The still path reserves native frames for bounded observation work, verifies geometry and admission, and reads back selected native pixels for PNG. The selection and manifest preserve evidence even when no corresponding video slot exists.
- Journal receipt, source QPC and encoder PTS describe separate events. Session time continues through pauses. The manifest records the QPC origin and frequency, UTC correlation brackets by admission epoch, and the actual Stop and last-admitted cutoff.

## 4. Package and verification

| Path | Contents |
| --- | --- |
| `manifest.json` | v7 attempt (v6 reader compatibility), clock and boundaries, selected monitors and geometry, inventories, stream summaries and optional selected-source evidence |
| `raw/input.jsonl`, `raw/context.jsonl` | Typed input and context, controls, blind/gap evidence and independent journal order |
| `raw/frames.jsonl`, `raw/video/m<monitor>/seg_<segment>.mp4` | Frame and slot index plus published segment media |
| `raw/stills.jsonl`, `raw/images/`, `raw/cursors/` | Logical still outcomes, durable evidence references and PNG assets |

The read-only package API (v7 publication with v6 compatibility) validates stream, segment and asset relationships when called. The [M1 journal schema](SCREEN_FIX_M1_JOURNAL_SCHEMA.md) describes current v7 rows and legacy v6 compatibility. Stop uses owner-produced indexes and closed summaries, followed by the sealed-evidence correction and strict package validation described below. A complete attempt can include accounted losses. Windows capture, installed trust, hardware profiles, performance and end-to-end operator behavior require verification against the [M1 acceptance criteria](SCREEN_FIX_M1_SPEC_ADDENDUM.md#6-revised-m1-acceptance-mapping).

## 5. Incremental live correction (2026-12-04)

Existing video and PNG owners use one shared history store, with append progress, source ordering and affected-domain reconciliation on disk. A bounded immutable index cache reuses equivalent finite epoch/fence proofs; independent readers pin artifacts, and eviction does not revoke a proof or generate authority changes. Dependencies and dirty/pending claims are disk-backed. Resident readiness state is scalar; normal new-bundle/new-occurrence work does not revisit all old pending records. The PNG writer alone advances its committed provenance cursor, reduces touched shared digests and deletes images. Actual deletion facts reconcile inventory even when Stop interrupts a batch. No extra publisher, codec chain or thread is introduced.

Registration retains the short shared control lock and the private writer reservation protocol: prepare durable descriptors outside the observer mutex, publish complete READY/epoch files atomically, then commit prechecked generation counters. Finish closes reservations and joins the existing owner. The final owner still closes/drains/seals accepted evidence and performs complete authorization and package checks. Live progress/caches never certify Complete. See [ALG §14](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) and [the incremental correction design](SCREEN_FIX_ALGORITHM_RESULT_20261205.md) for keys, bounds, artifact lifetime and conservative invalidation. Authored regression and operation counters are not evidence of executed Windows validation.

## 6. Runtime ownership and work delivery

A module is not automatically a thread. Existing owners retain mutable resources;
the dispatcher signals available work and does not become a second publisher.

| Owner or boundary | Responsibility and handoff |
| --- | --- |
| Session controller | Admission, Pause/Resume/Stop, attempt lifecycle and failure arbitration; UI receives status values. |
| Pipeline dispatcher | Coalesced work notifications and routing to existing executors; no ownership of media publication or authorization. |
| WGC intake/return executors | Native frame acquisition and return lifetime; generation retirement and callback drain on replacement/shutdown. |
| Monitor capture / GPU owner | D3D resources, bounded retained native history, conversion/readback and completion delivery. |
| Per-monitor video owner | Bounded sample input, encoder, segment closure/verification, frame mapping and released-segment registration. |
| Single PNG writer | Still/cursor publication, committed provenance progress, touched-digest reduction, correction and deletion facts. |
| Live-video correction owner | Serial correction of registered closed bundles against shared history; immutable verified results for final installation. |
| Shared history / immutable leases | Incremental accepted evidence, disk-backed dependencies and bounded resident indexes; readers pin immutable artifacts. This is not a new independent service thread. |
| Journal and package owners | Individual ordered streams, manifest/inventory, final correction orchestration and Complete publication. |

Event integration uses existing GPU execution destinations and the existing single
PNG worker. It does not introduce a general CPU worker pool. See
[event integration](SCREEN_FIX_M1_EVENT_PIPELINE_E4.md) for concrete routing.
Bounded queues isolate owners but do not guarantee loss-free capture under arbitrary
consumer or disk stalls. Accounted overflow, queue age and producer/consumer timing
must remain observable. Synchronous downstream work can exhaust queue capacity even
when it does not execute on the capture callback thread.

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

- Same-epoch incremental updates share a working Head. Epoch changes spill privately;
  required history/dependency data is synced before publishing authoritative ROOT.
- Immutable Head/Epoch metadata is reused in the bounded resident index. Current
  ROOT/raw-prefix/registration/clock and lifecycle checks remain mandatory.
- A positive capture proof is reusable only for the same immutable History and exact
  source/epoch/query bounds. Other consumers retain the predicate; a proof cannot
  authorize a different frame or replace final sealed validation.
- Snapshot work directories are created only when needed. Cleanup ownership begins
  only after successful creation; leases and cancellation checks remain independent.
- Each video staging pass ingests its original frame journal once, using bounded
  external sorting and a disk group index. Sort/merge passes still perform I/O.
- Pause queries use an immutable sorted prefix-max index while preserving original
  pause endpoints and the original pause vector.

External verifier memory reduction and changing the synchronous diagnostic sink remain
explicitly deferred. No constant total memory, negligible logging cost or measured
speedup is implied. See [implementation dispositions](SCREEN_FIX_ALGORITHM_RESULT_20261205.md).

## 9. Diagnostics and validation status

Diagnostics distinguish source age, queue delay, active processing and publication;
synthetic source age is unavailable where no native capture source exists. R2 adds
initial/update/steady phase separation and state/dependency/repair I/O timings,
including create/write/sync/replace. Correction fast returns are separated from active
work. Shared-clock overlap observations do not by themselves prove causation.

The joint workload exercises real VideoFeed queueing and PNG correction with synthetic
video input and released-file registration. It is not end-to-end WGC/MFT/verifier
coverage. See [measurement contracts](SCREEN_FIX_STALL_MEASUREMENTS_20261206.md).
The supplied prior diagnostic run reports 35 successful stages; it does not validate
R2. R2 execution remains pending. Documentation consolidation runs no build, test,
benchmark or application and makes no new runtime-correctness claim.

For exact continuation and evidence scope use
[project context](SCREEN_FIX_PROJECT_CONTEXT.md). Earlier dated acceptance reports
apply only to their identified source versions and scenarios. Future catalog/redb,
Hub, postprocessing and upload seams are not evidence of implemented M1 services.
