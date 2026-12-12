# Event-driven foreground approval and retroactive media revocation

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

Date: 2026-12-03
Baseline: screen_fix_event_latency_delta_20261203.zip and its prerequisites.
Status: R1–R7 implementation and regression fixtures completed; independent combined
static review accepted (PASS, 2026-12-03). No build, formatter, typecheck, unit test or Windows execution was run by the assistant.
User execution evidence and subsequent test corrections are recorded below.
Execution acceptance remains pending under the project restriction; implementation completion
must not be read as a claim of tested runtime readiness. Q1/C6.1 and Q2/C6.2 are resolved.

## Historical execution feedback — 2026-12-04 01:12

The 01:12:28 Windows matrix failed to compile core tests in both feature
configurations (eight ProbeError/Debug E0277 errors in the new display-gap
fixture). Recorder build and the isolated native foreground-owner test passed.
The fixture now uses the existing CaptureError conversion before unwrap; no
assertions changed. Deprecated atomic calls now use try_update as instructed.
These corrections have not been compiled or executed. L5 remains open for
Windows execution; the previous static review missed the fixture build defect.

## Active follow-up: C6.5 live correction (2026-12-03)

**Implementation and regression source completed; final independent static review accepted (2026-12-03).**
C6.5 now uses live immutable media handoff and accepted-tail repair. The earlier successful test matrix
`event-pipeline-20261203-164900.log` and Complete attempt
`18edc351dead3578-5778-0` qualify that earlier behavior only.

Baseline findings: the foreground callback journals evidence and closes new ordinary admission,
but the video path allows a previously admitted picture to continue repeating without
current display approval. Repair is invoked only after record() and journal closure;
WorkerSession::begin_repair requires Stopping and a completed prefix. A new task flag
alone cannot provide live correction. In the supplied attempt the two post-Stop events
both occurred after the capture cutoff and did not justify rewriting the same media.

Required sequence, preserving old code wherever applicable:

| Item | Required result | Status |
| --- | --- | --- |
| L1 | Apply known time exclusions to pending frames and repeats before encoding; preserve the distinction between capture eligibility and display eligibility | Implemented; execution pending |
| L2 | Give the existing media owners event-driven correction requests with source-time bounds; promptly close/handoff an affected prefix without waiting for normal rotation; begin correction while recording without blocking notification delivery | Implemented; execution pending |
| L3 | Reuse the current whole-frame selector, decoder/encoder, timing checks and mapping. Serialize writes/replacement ownership; account live capture and correction resources together without enlarging established limits. Do not retain raw pixels for the whole attempt | Implemented; execution pending |
| L4 | Stop capture normally. Keep observer until Stop+1 s AND synchronization/postprocessing completion, then close/drain/seal; correct only affected accepted-tail ranges. Reuse verified unchanged output; final validation does not imply full re-encoding | Implemented; execution pending |
| L5 | Add integration checks for correction starting before Stop, closed-display repeats, delayed batches, after-cutoff events, overlap with rotation/publication, minimum observer lifetime, cancellation and coherent final package; obtain Windows execution evidence | Regression source added; Windows execution pending |

L2 does not run the existing finish_recording function concurrently over mutable journals
or capture-owned files. The callback posts work to its proper owner; the owner starts
actual correction promptly after safe handoff. Resource contention and existing OS
abort bounds must remain explicit rather than creating an unbounded repair queue.
The “minimum 1 s” is measured from Stop, not from the last notification. An accepted
close/drain tail can require additional correction after subscription closure; Complete
still waits for it. C6.2 remains the boundary for events never accepted by the application.

### Joint resource decision

The user explicitly permits the combined live capture + repair memory peak while
keeping each pool bounded. One software repair codec chain per attempt is admitted;
GPU4/RAM20 capture limits and the R1 repair envelope remain independently enforced.
The combined peak is larger than the earlier serial peak; no total RSS guarantee is
inferred. The exact approval is recorded in C6.5.

### Implementation sequence and ownership (L1–L5)

The implementation is split by ownership boundaries, not by arbitrary file size.
Existing whole-frame selection and codec/timing validation remain authoritative.
Deleting a mixed segment is not a substitute for preserving its permitted samples.

1. **L4a — accepted-history equivalence and Stop lifetime.** Keep the preliminary
   staged package instead of discarding it. Retain its exact closed domains and
   canonical allowed runs. After Stop+1 s AND completed staging, close/drain the
   observer, seal the journal and rebuild the final index. Compare domain identities,
   sources, endpoints and every allowed run, ignoring only evidence revision numbers.
   Equal histories reuse the already verified staged package; unequal histories
   correct the staged current version through L4b. No
   receipt-time shortcut and no assumption of at most one late notification. This
   is an independently safe prerequisite, not completion of live correction.
2. **L1 — separate source and display eligibility.** Preserve immutable capture
   provenance. Known exclusions govern the whole display interval of fresh/repeated
   samples; source approval alone never licenses repetition through an exclusion.
   Control boundaries retain eligibility of their pre-cutoff payload. Close/handoff
   an affected open prefix promptly using the existing encoder drain/IDR mechanism.
3. **L2 — immutable artifact handoff and event processing.** Closed media are
   handed off with bounded frame provenance, monitor/epoch identity, source-time
   dependency range and a checked evidence prefix. The correction owner physically
   repairs affected files while recording. A stale verifier completion cannot
   overwrite a corrected revision. New events arriving during correction remain
   pending and are reconciled before the artifact is considered current. Appended
   capture journals remain owned by their current writers; corrections use a durable
   overlay consumed by the final package owner, not concurrent journal replacement.
4. **L3 — shared resource and publication ownership.** Reuse the existing decoder,
   encoder scheduler, whole-frame selection, MP4 verifier and timing checks. Before
   enabling concurrent correction, explicitly admit its allocations against the
   existing capture/repair limits; no second unchecked pool or whole-attempt pixel
   history. PNG removal is serialized with digest deduplication/publication, keeping
   a digest if an allowed occurrence still needs it. Replacement must verify before
   superseded sensitive files are removed. A failed operation leaves Incomplete.
5. **L4b — final tail only.** Join live correction and ordinary postprocessing,
   enforce the minimum observer lifetime, close/drain/seal, then reconcile only
   affected accepted-tail dependencies against the live corrected inventory. Reuse
   unchanged files. Final metadata/reference validation remains mandatory even when
   no media work is needed. OS/suspend cancellation remains effective throughout.
6. **L5 — regression source and independent review.** Cover known display gaps,
   pre-cutoff retained payloads, repeated delayed batches, old source times received
   after Stop, events entirely after the captured domain, revision-only differences,
   changed interval endpoints/interior gaps, rotation/publication races, PNG digest
   sharing and failures/cancellation. Run no build or tests without separate user
   authorization; distinguish source review from Windows execution evidence.

Implementation must not mark L2/L3/L4b complete merely because L4a eliminates the
measured redundant second pass. Joint live resource admission and immutable handoff
must be concretely reviewed before enabling the live correction path.

### Live owner algorithm: immutable versions and current domains

The accepted joint-peak decision permits one serial software repair chain alongside
capture. It does not permit a second repair chain per monitor. Notification callbacks
only append evidence and wake owners. They do not perform filesystem or codec work.

**Epoch registry and prefix fences.** The video owners publish the exact admission
opening (epoch, start, source) before handing off media, and publish its actual closing
boundary when known. Multiple monitors must agree on an epoch descriptor; disagreement
fails the attempt. Registry records live on disk, with bounded owner synchronization.
A repair batch captures the registration generation before obtaining a durable raw
accepted-evidence prefix. Only registrations included in that generation are eligible
for the batch. Its time fence is sampled after prefix acknowledgement; frames newer
than the fence must wait, not be classified as unauthorized. Domains are real
admissions intersected with this finite snapshot fence, not fabricated Stop rows.
Each bundle retains a fixed upper decision fence after its first successful evaluation;
closing its epoch can shrink that domain. Merely advancing session time does not extend
old bundle domains or force recoding. Source uncertainty, display intervals and guard
must all be covered; a repeat's source can precede its segment and is not clipped to the
segment's display start. Accepted records are resolved in source order using the
existing normalizer/resolver/index. Arrival time is not a dependency filter.

**Exclusive handoff.** The video owner closes an affected open prefix promptly using
its existing drain and IDR restart. After the verifier's initial publication, it writes
a bounded sidecar with each logical slot's provenance, actual sample timing and segment
summary. A final ready marker transfers ownership. The original verified media moves
into the private bundle; the video owner never touches it again. Capture's append-only
frames journal keeps its sole writer and the original logical identities. Complete
and export remain forbidden. Capture keeps its existing segment allocator. Private
bundle versions have separate paths and local IDs. The exclusive final installer
assigns new canonical per-monitor IDs above all original IDs, with checked exhaustion.
READY is flushed last, after the media move and complete CURRENT/sidecar publication.

**Version transaction.** A bundle's CURRENT descriptor identifies its sole committed
version. Every version contains a complete current frames mapping and its physical
segments, not a patch against deleted originals. Repair builds a new private version
using existing whole-frame selection, decoder, encoder and MP4 checks. For C6.4 each
retained logical slot has one current physical sample; normalize that mapping back to
direct segment/index/timing fields for the next correction. Keep original capture
provenance unchanged. Removed logical slots remain removed even if a later observation
would have permitted them. After all replacement files and the new descriptor have
been flushed, atomically replace CURRENT; only then remove the superseded version.
Cleanup failure is an attempt failure, never successful completion. A failed operation
leaves a detectable unfinished version under Incomplete. There is no old verifier
allowed to publish over a committed version. Subsequent repair always starts from
CURRENT, including its already-repaired physical timing.

**Source proof.** A persisted withdrawal follows FrameId across PNG, video and repeats.
A changed withdrawal revision closes the current video prefix. Old queued or repeated
sources require the existing temporal history unless a bounded cache has a current
proof. The fast current-grant frontier requires two sequential same-grant/native-revision
reads with strictly separated normalized brackets; a first/touching bracket is insufficient.
At Stop an unproved source may be conservatively omitted under C6.4, without creating
a persistent temporal withdrawal merely because the proof was interrupted.

**Scheduling.** Registration and foreground changes wake the single correction owner.
A semantic evidence watermark also marks grant/Unknown changes and the first read after
a native event. Every raw read remains in the journal. Sequential unchanged-grant reads
need not trigger another pass: they cannot narrow permission, although they may expand it;
monotonic false-positive removal is allowed. Changed capture withdrawals trigger both
PNG and video reconsideration.
A batch evaluates the accepted prefix against current bundle decisions, streaming
metadata one bounded segment at a time. Unchanged decisions reuse verified files;
changed decisions physically replace/remove affected samples. Recheck the notification
and registration generations after a batch and service accumulated work before declaring
quiescence. Coalesce wakes, never discard evidence. No unbounded queue of pixel payloads.
A conservative metadata/index scan is permissible; unchanged media must not be decoded.

**PNG serialization and monotonic occurrence withdrawal.** Keep corrections on the
existing sole PNG publication/dedup owner. Its durable provenance covers before, seen,
dedup and unreferenced successful publications. Resolve each occurrence's capture
uncertainty against a bounded accepted prefix. Persist a withdrawal keyed by immutable
FrameId before deleting a digest that no remaining allowed occurrence requires. The
withdrawal remains authoritative if later evidence expands permission; the actual image
was already removed. A new allowed frame may publish the same digest again, without
resurrecting withdrawn old occurrences. Consult withdrawals in queued publication,
final before/seen row rewriting and image-provenance reference accounting. This avoids
both deleting a shared permitted image and leaving a journal reference to an image that
an earlier live correction removed. File mutations and dedup lookups stay serialized.

**Stop ownership.** Capture/video/PNG producers close their handoff registrations and
journals without waiting for the live codec chain. The package owner verifies producer
prefixes and enters the existing post-capture repair state, then joins ongoing live
correction. Thus ordinary capture shutdown bounds do not become an accidental deadline
for already-running correction. Apply CURRENT mappings to the final frames journal and
inventory only after producer closure, using a disk-backed slot lookup with bounded RAM.
The package owner takes final PNG/tombstone authority after its worker exits. Maintain
the observer until postprocessing is done AND the fixed Stop QPC is one second old;
then close/drain/seal. Reconcile accepted tail against the current files, not deleted
originals, and perform final reference/timing/inventory checks before Complete.
PNG snapshot, sort, index and removal work cooperatively yields at Stop; outstanding
sort cleanup transfers to the final owner. Its inventory changes immediately after each
successful removal, before cancellation is checked again. Producer registration closure
is explicit, not inferred from an empty queue. Active repair scopes share a suspend guard;
idle waiting does not retain a stale budget. Shutdown, suspend, disk and codec progress
checks apply during live work and after Stop.

Status: L1–L4 implementation and L5 regression source are present. Final connected
static review was accepted on 2026-12-03. No new build, typecheck, formatter, test or application run
was performed. User Windows execution remains the acceptance gate for runtime behavior.
See review/LIVE_REPAIR_20261203.md for the change map and verification boundaries.

## C6.4 whole-frame correction after real recording failure (2026-12-03)

The supplied attempt `18edc015d51cd890-4df4-0` failed during preliminary video repair:
its MP4 timescale was 30000 and could not represent a requested 330723 x 100 ns
fragment exactly. Independently rounded 30 FPS timestamps/durations also caused
501 runs; draining and reopening the source for every run would decode 800097
pictures instead of the original 1597 in that pass.

The user now authorizes whole-frame removal when capture or display eligibility
is doubtful, including false-positive removal at boundaries. C6.4 supersedes the
older exact-cut/split-neighbor requirements below. Existing v7 fragments and v6
reading remain supported; no schema migration is necessary.

C6.4 correction: independent static review accepted; build/tests and real Windows
recording completion remain pending.

Implementation: whole-frame interval containment with the existing gate-2 error
bound reserved inside authorization; rational MP4 timing verification; actual
output mappings; consecutive-source grouping with checked representation gaps;
one source decode per segment followed by staged-part verification after resource
release. New metadata remains O(N) per source segment and no raw-pixel history is
added. Original PDF unchanged. Static review and native validation are recorded in
`review/WHOLE_FRAME_REPAIR_20261203.md`; the revised native test must be rerun.

## Whole-suite audit after complete 14:10 log (2026-12-03)

The user confirms event-pipeline-20261203-141000.log is complete and the process
exited. Core suites passed (186 without dev-log; 193 with dev-log), and the recorder
build succeeded. The log stops inside E4 after the first mode's successful pixel
check, without an END/RESULT/FINISH. Its cause is not established; it is not treated
as a still-running test or proof of a buffer-overflow defect.

The complete source test inventory and static review are recorded in
SCREEN_FIX_TEST_SUITE_AUDIT_20261203.md (248 test declarations, 78 files, 26 ignored).
Corrections are limited to tests and their runner: bounded nonblocking Map retry
in both E1/E4 probes, E4 mode/teardown markers, independently distinguishable codec
pictures and source/cut checks, and workspace plus discovered isolated hardware
execution with aggregate failure reporting. Production algorithms, C6.1/C6.2 and
PDF bytes are unchanged. Revised tests/runner have not been executed here.

Full Windows execution acceptance remains open. Use the complete matrix described
in the audit; neither the prior partial hardware run nor a static review establishes
native repair qualification or full-system recording acceptance.

## User build feedback and correction (2026-12-03)

The first supplied Windows release build (`screen-fix`, `dev-log`) failed with 13
diagnostics: one ambiguous PNG provenance result type and six invalid conversions of
`ProbeError` to `io::Error` (two diagnostics each). The prior static review missed these
compile errors. Corrections explicitly type the IO result and reuse `to_error`/`CaptureError`
at the six boundaries. The local repair error handler reports that nested CaptureError
without dropping its original cause. They do not change repair/admission algorithms. Rebuild confirmation
is pending; no build or tests were run by the assistant. The implementation status above
is not a successful-build claim.

## Successful user build and warning audit (2026-12-03)

The user confirmed `cargo build --release -p screen-fix --features dev-log` succeeded
in 33.34 seconds after the build correction, with 12 dead-code warnings. This supersedes
the earlier pending-rebuild status for that snapshot only. No runtime tests were reported.

The warning audit found test-only convenience wrappers, redundant revision accessors/cache,
and error payloads previously read only through derived Debug. Test helpers now compile
only under cfg(test); the working checked methods remain connected. The index header still
stores and validates the sealed revision; only its unused in-memory copy is removed.
Explicit error matching preserves validation reasons and original output IO errors.
The same independent critic accepted these changes statically. A fresh build is required
to confirm the warning-clean result; the assistant did not run builds or tests.

## User test-build feedback (2026-12-03)

The first core release test build without dev-log stopped before executing tests:
two integration-fixture references still used MAX_APPROVAL_CATCH_UP_US. Both now use
MAX_POLICY_CONTENTION_US, the existing unchanged 20 ms contention bound. The fixtures
exercise policy-lock contention and pending-source cancellation, not ordinary freshness.
A related dev-log manual selection fixture now checks that ordinary generation changes
preserve retained data while a different admission is rejected, matching the accepted
R3 temporal decision. Production code is unchanged. Test rebuild/execution remains pending.

## User core test run and scheduling fixture correction (2026-12-03)

`event-pipeline-20261203-135732.log` confirms core release tests without dev-log compiled:
184 passed, 2 failed, 23 ignored. The script stopped at this stage; later stages did not
run. Both failed scheduling fixtures expected the removed ordinary observation catch-up.
They now verify persistent ordinary admission, actual policy-lock contention through the
original deadline, NewerThanReceipt retry, missing permission, epoch mismatch and clear.
Only scheduling_tests.rs changes; production predicates remain unchanged. The independent
critic accepted this contract-based correction statically. A fresh test result is pending.

## User extended run and E5 correction (2026-12-03)

`event-pipeline-20261203-140453.log` confirms 186 core tests without dev-log and 193
with dev-log passed; recorder release build and all three E4 hardware probes passed.
E5 passed its first five probes, then stopped at e5_capture_service_and_stale_video.
Its ordinary-clear expectation incorrectly discarded already admitted payload before
final temporal repair. The corrected fixture requires one provisional ordinary delivery
with original capture identity, admission, generation, source time/uncertainty and source
kind. Epoch replacement and unavailable video still reject delivery; the same cases also
run with elevated source, whose cleared permission must reject delivery. Production code
is unchanged. The native ProbeGuard deliberately aborted after the assertion, so the
0xc0000409 exit here is not evidence of an independently diagnosed buffer overflow.
Full E5 and later stages remain unconfirmed until rerun.

## Current implementation (supersedes historical checkpoint statuses below)

| Stage | Implemented result | Verification |
| --- | --- | --- |
| R1 | Accepted closure boundary, responsive post-Stop repair, existing OS/resource limits | Static lifecycle/resource review; Windows timing pending |
| R2 | Direct native event/loss invalidation, checked revision/source-bound opening, ordinary permission persists without TTL; input/elevated checks retained | Static owner/control review; native races pending |
| R3 | Durable raw evidence, exact flushed preliminary prefix and final seal, disk source ordering/admission indices, temporal capture/display decisions | Synthetic fixtures passed in supplied core suites; native integration remains pending |
| R4 | Joined media owners, frozen inventory, preliminary staging with live observer, close/drain/seal, full final rescan and revision-bound publication | Static ordering review; failure injection pending |
| R5 | Single-pass software decode/re-encode of whole authorized frames (C6.4), actual container timing checked, unchanged segments preserved | Static resource/codec path review; codec/visual checks pending |
| R6 | Still occurrence/reference repair, durable PNG publication provenance, shared-digest retention, coherent summaries and required cleanup under Incomplete | Static reference/publication review; filesystem fault injection pending |
| R7 | Activation wired through ordinary capture/in-flight work, v7 reader and diagnostics, regression fixtures and current docs | Final combined static critic review: PASS; Windows execution pending |

Implementation entry points are `platform/windows/repair.rs`, `repair_video.rs`, existing
`controller`, `context/frame_policy`, `monitor`, `video`, `still_png` owners, and
`package/revocation`. No new encoder dependency, scheduler, GPU queue or live file registry.
The original PDF is unchanged. The existing context polling remains for enrichment and
independent input/focus proofs; ordinary media permission no longer expires between polls.

## Scope and authority

User authorized replacing periodic ordinary approval renewal with event-driven control
and adding revocation, including exact removal from recorded video. Retain all other
features, elevated certification, source timestamps, source identity, frame selection,
GPU/RAM budgets and hardware/software paths. Prefer existing owners and algorithms.
Do not edit the original PDF. No whole-segment deletion that discards allowed neighbors
as a shortcut, no fake success, no hidden TTL replacing the current 50 ms TTL.

Update A7.8 to replace ordinary observation expiry with event/lifecycle invalidation.
Update A6.2/C2 only for the newly authorized automatic revocation functionality: do not
claim all of M3, content-wide review or export redaction is implemented. Separate input
focus/privacy certification from ordinary media continuity. Elevated permissions remain
bound to the existing visit, certificate and independently observed progress.

## Resolved decision Q1: Stop during repair

User selected option A on 2026-12-03. Specification addendum C6.1 now permits an explicit
responsive Repairing recording state after capture stops, beyond the ordinary Stop
preparation deadline, until required repair, verification and publication complete.
The ordinary deadline alone does not fail that repair. No new fixed repair deadline is
introduced. Windows shutdown/suspend budgets, capture draining and collector cleanup
bounds remain unchanged. Actual failures remain failures and an unrepaired package must
not become Complete or exportable. General automatic crash recovery remains deferred.

This approved contract is implemented by the post-capture repair substate. The final
accepted revision and mandatory cleanup gate Complete; Windows execution remains unverified.

## R1 continuation: final observation and repair ownership

### Resolved Q2: final observation guarantee

Q1 permits longer repair, but does not define completeness of the Windows event stream.
There is no documented WinEvent delivery deadline or API proving all physical transitions
before a capture cutoff have already generated and delivered notifications. A private
NotifyWinEvent marker, an empty queue, a timeout and UnhookWinEvent are not treated as
such a proof. The independent critic confirmed this limitation on 2026-12-03.

Finite completion contract accepted by the user on 2026-12-03 (specification C6.2):

1. Stop capture under the existing bounds; retain its final session cutoff.
2. Keep the event observer alive while repairing already known intervals. Continue to
   accept revocations, including a delayed transition concerning earlier capture time.
3. On the observer owner, end its subscription and callback lifetime. Drain every notice
   already accepted by the application, including loss evidence, through the sole policy
   owner. Do not equate this local drain with completeness of the Windows event stream.
4. Seal the accepted-event revision. Perform any final repair triggered by the drain;
   verification/publication must refer to this final revision, not the preceding repair.
5. Publish Complete only after required repairs, checks and file cleanup succeed.

This guarantees handling of accepted events during controlled completion, but not events
Windows has not delivered before subscription closure. The user explicitly accepted that
closing before processing a foreground-change event cannot guarantee exclusion of frames
containing the unauthorized window. This physical/platform limitation cannot be eliminated
with the available means. Known pending events must still be drained and repaired before
Complete; forced termination does not become successful completion by this exception.
Q2 is resolved; concrete codec sample accounting remains required for R1 acceptance.

### Repair resource and lifecycle contract

Repair runs only after capture, GPU readback, PNG writing and video owners have released
image/codec resources. It is serial across monitors and segments, on the existing recording
worker during post-capture finalization. No second recording can start until that worker
finishes (the existing single-attempt lease remains held). No new GPU repair device is
created: repair uses software NV12 decoding and the software H.264 transform with the
existing no-B-frame requirement. Normal capture still uses its negotiated hardware or
software path. Verification reuses software gate 2 after repair resources are released.

Preserve both existing encode::MAX_INPUTS=3 limits: pictures awaiting output AND
tracked input sample leases still held by the transform. Output does not release a lease.
Reuse encode::run and its allocator callbacks rather than introducing a second scheduler.
For software Input::Memory, each active input has both the retained Arc bytes and its
copied MF buffer. Budget at most six such NV12-sized allocations, plus one pending input
and one decoded sample during transfer: eight raw-picture equivalents. Use actual
stride/length with checked arithmetic; packed NV12 gives B=width*height*3/2 bytes.

Reuse the existing 32 MiB caller-allocated compressed output cap without increasing it.
read_output can retain its next allocation while the caller owns the current output;
Segment can additionally retain one pending encoded sample. Bound retained sink samples
conservatively by the existing N-picture segment limit until writer Finalize/release:
the caller-allocated compressed-buffer upper envelope is (N+2)*32 MiB, not one buffer.
No whole-attempt pixel retention follows from this envelope: close and release each
segment/run before the next. Log actual buffer lengths and observed lifetime peaks.

The subtotal for application-created raw buffers and compressed output is therefore
8*B + (N+2)*32 MiB, plus O(N) timing/index metadata. It is an upper accounting envelope,
not a claim that the encoder or sink normally allocates that much. Reader-owned compressed
source samples, decoder internal/reorder buffers and native codec/sink working memory are
additional; no false whole-process bound is claimed. Only one synchronous reader/sample
request and one codec/muxer chain are active. A stalled or incompatible codec follows the
existing progress/failure handling; it does not license increasing input lease capacity.

Frame timing/index and finalized-part metadata is bounded per source segment by the
existing segment picture capacity. Keep its source decoder across sequential runs;
release it once before verifying the staged parts. Encode one retained run at a time; never load the whole
segment's pixels into RAM. Reuse the disk-space checks. Stage replacements for one source
segment at a time and stream journal reconstruction to disk. A low-disk or file error
leaves repair incomplete; do not mark Complete. C6.4 permits whole doubtful-frame removal, not blanket mixed-segment deletion.
Only after all replacement media are verified may the package owner commit a coherent
metadata revision and remove superseded sensitive files. OS shutdown/suspend budgets
remain effective throughout this post-capture phase.

R1 resource/finality contract accepted by the independent critic on 2026-12-03.
The implementation follows this resource contract; native internal allocations still require measurement.

## Invariants

1. One owner orders approval transitions. Wake notifications may coalesce; transition
   payloads may not discard an intermediate A-B-A change.
2. Subscribe before taking the initial foreground snapshot. Reconcile queued events
   and snapshot without claiming that an empty queue is a Windows delivery barrier.
   Any initially provisional admission remains subject to later revocation.
3. An approved process incarnation can retain its generation across its ordinary windows.
   PID/HWND reuse, uncertain identity, foreign process and desktop changes do not inherit it.
4. Admission invalidation, Stop/Pause, lock/sleep, desktop unavailability, notice loss and
   required observer failure close authority. Observer health is distinct from a lease
   that expires merely because no foreground event occurred.
5. Source event time is an uncertainty interval; callback and decision time are separate.
   Use conservative revoke/resume bounds and never manufacture a precise source time.
   Unknown bounds close authority and quarantine affected provisional results from the
   earliest unverified bound; never silently treat callback time as exact change time.
6. Established forbidden intervals are monotonic; duplicates are idempotent. A provisional
   unknown tail is not a final revocation: refining its end does not resurrect forbidden
   data. Generation records provenance; the temporal ledger decides final retention of
   available captured data, including an allowed tail after a delayed A-B-A sequence.
7. Frame capture eligibility and video display intervals both matter. A repeated earlier
   picture must not display through the forbidden interval.
8. Revoke and commit share an ordering protocol. Stale work/verdicts cannot publish as
   current. A commit that wins first must become visible to the repair inventory.
9. Repair preserves original session time and allowed neighbors; removed time becomes a
   gap. No unrestricted raw-frame history or extra GPU queue is introduced.
10. A package awaiting repair is not Complete or exportable. No successful repair leaves
    old forbidden media or inconsistent journal references in the delivered package.
11. Events have no documented maximum delivery latency. A fixed hold or empty queue is
    not proof that all prior transitions arrived. Completion evidence and any residual
    event-delivery assumption must be explicitly stated, not inferred from a timeout.

## R1. Contract, lifecycle and transition inventory

Deliverables: amend A7.8, A6.2/C2 and C6 as necessary under resolved Q1; record ordinary/elevated
boundaries and final event-observer drain semantics. Identify the existing callbacks,
notification queues, context owner, frame policy, environment controller, package owner,
PNG owner, video owner and verifier that participate. Define typed interval/revision
messages and their ownership; no second authoritative approval state.

Acceptance: critic checks the source-to-publication path, lifecycle choice, clock bounds,
privacy scope and no unsupported finality guarantee. Status: accepted statically, including C6.1/C6.2/C6.3 and resource accounting. Runtime checks remain pending.

## R2. Event delivery and ordinary admission owner

Reuse native-observation events/wake and FramePolicy. Provide a foreground authorization
subscription that sees Recorder windows (current WINEVENT_SKIPOWNPROCESS cannot be used
unchanged for this purpose). Keep callbacks short; avoid window enumeration, UIA, encoding
and file IO on the notification path. Separate lightweight authorization from slow context
queries using existing owner/message infrastructure; preserve context output and input
focus handling. Ordinary authorization must no longer depend on a timer-driven read.

Wire native notification, policy and control wakes; preserve existing observer-health
requirements independently. Cover process termination/identity, explicit admission
changes, ordinary and elevated handoff, desktop/lock/sleep and shutdown paths. Do not
remove unrelated context polling or clock/health mechanisms just because of this task.

Tests: subscribe/snapshot race, no-event long duration, same-process window, A-B-A,
Recorder foreground, unreadable/reused identity, late event, wake race, loss/failure,
Pause/Resume and elevated handoff. Activate no unrevocable persistent authority yet.
Status: implemented and activated with R3–R6; checked source/revision opening and event invalidation reviewed statically. Execution pending.

## R3. Shared revocable ordinary interval and in-flight work

Extend existing metadata and policy ownership with ordinary revocation bounds, separately
from FrameCoverage's elevated visit. Update try_current, for_receipt, contains_source,
awaits_source and all consumers coherently; removing fresh() alone is insufficient.
Preserve source time and generation. Share revocation with GPU/RAM selections, still
jobs, repeated video source, encoder submissions and outputs. Wake waiting owners after
invalidation. Release each resource through its existing owner exactly once.

Tests: revoke in each queue/stage; old/new generations; shared PNG job with allowed and
revoked consumers; duplicate notifications; source vs display time; stop with work pending.
Status: implemented, including in-flight preservation until final temporal repair. Disk history and provenance reviewed statically; execution pending.

## R4. Commit ordering and repair inventory

Reuse mp4::Claim, verifier verdicts, the existing frames/stills journals and package
ownership. The frozen existing inventory is the repair registry; do not introduce a
duplicate live map of files. A live MP4 rename publishes only inside the incomplete
attempt. Ordinary evidence remains provisional until sealing and must not irreversibly
delete originals during capture. Existing elevated revocation remains unchanged.

After video verifiers, PNG writers and journal owners have ended, freeze the inventory.
Reconcile indexed files against actual media, including a successful rename followed by
a journal/summary failure: such an orphan blocks Complete. Keep the foreground observer
alive through preliminary repair, then close/drain it and seal accepted evidence. Rescan
the entire frozen inventory against that final revision, including segments checked in
earlier passes. A final repair/verification receipt must name the sealed revision; the
old pre-observer-close verify_prefixes call cannot authorize final publication.

Thus a rename that precedes a revoke is covered by the final rescan; one after freeze is
impossible because the owner/verifier has joined. No policy lock is held through IO and
no second commit coordinator is needed. Complete requires coherent replacements and
successful cleanup, not merely an old verifier verdict or an existing MP4 filename.

Prevent export/final Complete while repair is outstanding. Preserve independent cleanup
and OS lifecycle bounds. Only the package owner can commit a repaired package revision.
Tests: revoke before authorization, between check and claim, during rename, after verdict,
stale verifier completion and repeated revocation during repair.
Status: implemented, including final sealed-revision binding and mandatory full rescan. Execution pending.

## R5. Whole-frame video repair (C6.4 supersedes exact clipping)

Reuse H.264 inspection, codec negotiation, MP4 writing and gate-2 verification. Finalize
an affected open part under quarantined publication, decode affected segments from their
verified IDR and encode the remaining contiguous allowed runs with verified initial IDRs.
Keep unaffected segments unchanged. Use bounded streaming repair resources outside the
capture history; run heavy repair on an owner that does not block notification/GPU intake.
No external encoder dependency or second live capture pipeline is assumed.

Preserve session-time mapping, source times, local PTS/DTS/durations and gaps; rebuild
frame indices from actual output times. Drop a doubtful boundary frame whole; do not clip it. P pictures can reference removed
pictures, so arbitrary compressed-sample deletion is forbidden. Document lossy re-encode
quality: frame retention does not promise pixel-identical H.264 recompression.

Tests: cuts inside a P chain, exactly at IDR, through repeated-frame duration, first/last
sample, two segments, entire segment, unknown-time bounds, software/hardware decoder and
encoder fallback. Decode replacements and verify allowed frames, gap boundaries and
absence of forbidden visual markers. Status: implementation and regression fixtures completed; execution pending.

## R6. Still references, journals and final package

Reuse still cancellation, digest naming and existing package readers/gates. Remove revoked
references; delete a digest file only when no allowed reference requires it. Distinguish
an excluded temporal occurrence from content-wide redaction. Quiesce affected append-only
writers before rebuilding their files; do not replace files underneath active writers.

Stage a coherent replacement package revision: frames/stills rows, summaries, indices,
counts, checkpoints/final metadata and hashes. Reconcile input/context records required by
the adopted late-switch contract without weakening existing sensitive-field rules. Do not
claim full PRIV-6 content-wide redaction unless all its streams/copies are handled.

Verify replacements, commit the reader-visible revision and remove superseded sensitive
copies before reporting success. Multiple filesystem renames are not a transaction by
themselves. Failure leaves an explicit incomplete/unexportable result; automatic restart
or crash recovery is not introduced. Apply the Q1 lifecycle choice.

Tests: shared PNG reference, renamed/reused path, journal references, checksum/gates,
failed replacement/removal, Stop during repair and subsequent late event.
Status: implementation and regression fixtures completed; execution pending.

## R7. Integration, activation and acceptance

Enable event-driven ordinary admission only after all consumer stages support revoke and
repair. Remove the obsolete ordinary TTL path and corresponding wait deadlines, preserving
elevated TTL/certificates and unrelated health/context work. Check diagnostics for source
latency, decision cause, revoke revision, stage disposition and repair/commit outcome,
without logging provisional private identities or payload.

Run static author+critic conformance audit against the final diff. User Windows campaign:
normal and dev-log builds; existing unit suite and event/WGC hardware tests; 20-frame burst
and selective events; full stress matrix; new delayed-switch tests with notification held
until queued, encoded, verified and published stages. Verify allowed neighbors and accurate
timestamps. Existing AMD/software negotiation and elevated tests remain required.

Each prior stage records static critic acceptance separately from pending Windows execution.
No synthetic result is described as proof of guaranteed Windows callback delivery time.
Status: implementation and regression fixtures completed; execution pending.

## Continuation and delivery

Deliver only a changed-file source/documentation delta against the current user baseline; a full archive requires an explicit new request.
Every entry receives the same current ZIP timestamp (Europe/Moscow, ZIP two-second resolution).
Final review covers the combined result, not merely isolated accepted slices. Required
Windows validation is listed in SCREEN_FIX_EVENT_REVOCATION_ACCEPTANCE.md and is not reported
as executed. No automatic crash recovery or full M3 content-redaction claim is introduced.

## Historical reviews and checkpoints

The following dated records explain decisions and intermediate reviews. Their statements
of unfinished work are historical; the current stage table above is authoritative.

## Critic review of the plan (2026-12-03)

Accepted as the order of work; not an acceptance of completed R1 or runtime readiness.
The initial review confirmed Q1 as a real contract choice; the user has since authorized
the post-Stop repair exception in C6.1. Before R1 acceptance, specify:

- exact capture/observer/notification-drain/Complete ordering and the remaining Windows
  late-delivery assumption; neither timeout nor empty queue proves full delivery;
- numerical/formula application-owned repair memory bounds, codec/D3D ownership, the
  combined capture+repair budget, resource admission and Stop behavior. Reuse resources
  where possible rather than introducing a second unbounded video pipeline.

These refinements belong to R1 and do not authorize a silent lifecycle change. No source
code was modified as part of this planning stage. Prior diagnostic changes remain intact.

## Current R2 checkpoint (2026-12-03)

Accepted intermediate slice: independent event-only ordinary foreground subscription,
Recorder-process events included, bounded dedicated queue, WakeEvent-backed idle Stop,
shared FramePolicy, fast ordinary invalidation, event revision guarding stale publication,
sticky observer-closed gate, detached callback-ring drain and receiver-preserving producer
stop API. Ordinary Context::start uses the new transport. Collector start/start_scoped
retain their prior subscriptions and progress behavior.

Added but not executed: callback A-B-A/source-tick test, shared invalidation and stale
context publication tests, close-before-revision regression, ignored native owner idle-stop
probe. Critic accepted this slice after correcting the close/republication race.

Still open in R2: event-based opening, full controlled final-drain integration and observer
lifetime through post-capture repair. Ordinary TTL and context polling remain unchanged
until the complete revocation path is ready. R3-R7 are not implemented. Do not describe
this checkpoint as a finished event-control/revocation release.

## Required R3-R6 refinement from independent scenario review

The critic confirmed two counterexamples before implementation of irreversible revocation:

- Delayed A -> unauthorized B -> A: frames captured after the real return to A can still
  carry the original A generation. A permanent cutoff applied to that whole generation
  would remove allowed neighbors. Keep source identity/time/generation as provenance,
  but decide retention through a revisioned temporal-exclusion journal. Distinguish an
  unresolved provisional tail from an established forbidden interval. Do not irreversibly
  delete existing payloads just because the provisional tail is open; quarantine existing
  disk artifacts until the interval is resolved. No unbounded RAM history is introduced.
  Unknown/unproven return time cannot be invented. Preservation applies to available
  captured data, not reconstruction of frames never captured or no longer retained.
- Historical design, superseded by C6.4 whole-frame removal: an exclusion strictly inside one encoded sample's display interval leaves two allowed
  runs. The current reader permits one unique logical slot row and only one segment/index
  mapping. Duplicating the slot, spanning the excluded middle, or discarding an allowed
  edge is incorrect. Preserve one logical row and add ordered media fragments only where
  required. Existing scalar mapping remains unchanged for unaffected rows. Version the
  repaired representation so an old reader cannot silently ignore the fragments; preserve
  reading of current v6 recordings. Reader, decoder verifier, counters and summaries must
  count logical slots separately from physical encoded samples. Every physical sample
  must map exactly once, with positive nonoverlapping session-time ranges, preserved
  capture provenance and no overlap with established exclusions.

This is necessary implementation detail of the accepted exact-cut/neighbor-preservation
requirement, not an additional user decision. It does not claim that R3-R6 are implemented.
Add regression fixtures for both counterexamples before activating persistent approval.

## R2 lifetime slice review (2026-12-03)

Independent critic accepted the source ownership/closure slice statically:

- Native ForegroundNotifications has its own Stop wake, installing thread, bounded inbox
  and outcome. Legacy start/start_scoped subscriptions keep their prior behavior.
- The recording worker owns the foreground subscription before Context starts and through
  capture/input/codec teardown. Context receives an inbox and owns only enrichment hooks.
  Clipboard/UIA/cursor owners are not retained by foreground finalization.
- A typed Unexpected exit cannot be rewritten as successful Stop by a racing Stop flag or
  a successful Rust join. Normal closure is recorded only at the normal native loop exit.
- Unsubscribe and accepted callback-ring delivery precede owner closure; accepted metadata
  receipts remain drainable afterward. The inbox cannot keep a dead owner reported alive
  if the observer panics.

Added (not executed): unexpected clean return including an already-set Stop flag, sticky
failure, accepted receipt/loss tail surviving Context/owner closure, and an extended manual
idle-stop probe that closes real enrichment owners while foreground remains alive.

This is not acceptance of full R2 or C6.2 repair. The current final drain counts the remaining
metadata receipts after direct fast-policy delivery. R3/R4 must persist temporal evidence
and revision; R5/R6 must repair and verify against that final revision. No permanent ordinary
permission is enabled, and no existing media is retroactively edited yet. Event-based
opening, process-evidence replies, control/admission integration and R3-R7 remain open.

## R2a control/evidence acceptance and dependency correction (2026-12-03)

The independent critic accepted the control/evidence slice after a closing-prefix
regression was found and corrected:

- Ordinary Context publication now uses the existing ActiveSourceProof and the controller's
  ordinary phase/epoch facts. Revision equality alone cannot arm a paused or stopped epoch.
- FramePolicy remains the single authoritative state under its existing lock. A short
  mutation takes policy lock then tries the lifecycle lock; it does not wait in the reverse
  lock order. Diagnostic file IO and policy wakes occur after both locks are released.
- Clear and elevated publication invalidate stale ordinary observation revisions.
- Live-source checking applies to new approval publication, not to reading the retained
  policy for an already admitted closing video prefix. Existing TTL, privacy predicates,
  admission/cutoff gates and selected-media drain behavior are preserved.
- The asynchronous Stop latch remains separate from lifecycle facts. This change does not
  claim absolute atomicity with that latch or replace existing admission/cutoff checks.

Added but not executed: stale evidence after clear, ordinary/elevated handoff, Pause/Resume
with a different epoch, Stop between checks, expired controller ownership, busy lifecycle
lock, and the production video approval decision for a final clipped slot at Pause/Stop.
The latter also verifies that TTL expiry and actual policy clearing still deny the slot.
Author and independent critic performed source review only; no build or test run is claimed.

### Execution order refinement

R2 is explicitly split, without declaring the unfinished stage complete:

1. R2a (accepted): foreground transport, fast invalidation, subscription lifetime and
   lifecycle/revision guards.
2. R3-R6: temporal exclusion evidence, in-flight handling, commit inventory, exact media
   repair and coherent package publication.
3. R2b (open): event-based opening from checked process evidence, snapshot/event ordering,
   process/access/Ghost boundaries and no-event lifetime behavior; then R7 activation and
   integration acceptance.

The critic accepted this dependency correction. Opening persistent authority before its
revocation/repair path exists is unsafe; an unused parallel approval implementation is not
introduced merely to mark R2 complete. One serialized State may receive checked evidence
from Context and foreground events from their owner; it must not gain a second authority.
Context retains existing path/token/Ghost checks. A late historical notice must not replace
a newer confirmed current foreground solely because it was handled later. Evidence's
original identity, epoch, revision and temporal bounds must survive cache use.

Next implementation step: R3 temporal-exclusion journal and interval decisions, including
late A-B-A and split display intervals. R2b and R3-R7 remain unimplemented; this checkpoint
must not be described as a completed event-driven approval/revocation release.

## R3 preparation: immutable provenance and temporal evidence (2026-12-03)

Implemented prerequisite: video frames rows now retain the original approval_generation
and optional source_uncertainty_us, as still-frame records already do. Repeated display
slots preserve source identity, generation and timing; withdrawal clears capture provenance.
The streaming reader validates present provenance without requiring new fields in legacy v6
rows. These optional additions do not change playback semantics or constitute the versioned
media-fragment representation required for R5/R6. No PDF changes.

Added (not executed): repeat/withdraw serialization and legacy/current/malformed provenance
reader cases. Temporal journaling, interval decisions and runtime revocation remain open.

### Further temporal-order constraint confirmed by independent review

A closed interval inferred from the absence of an intermediate event is still provisional.
For example, after apparent B-to-C, a later accepted A-return may reveal an allowed island
inside the previously inferred B interval. Neither an open tail nor such a closed inferred
interval authorizes irreversible deletion. Preserve captured payloads in quarantine until
accepted-event sealing and the final decision; established exclusions alone are monotonic.
The capture cutoff is not the event-evidence seal. C6.2 ordering remains mandatory.

Implement separate typed records for source evidence (source-time interval, callback time,
receipt order, admission and checked identity/access scope) and interval decisions (revision,
provisional/final status and evidence references). Callback order is not a sortable exact
source time: overlapping uncertainty bounds cannot manufacture an exact chronology.

Historical allow-list identity can reuse existing checked process-incarnation results, but
cannot independently prove ordinary-access/token state, desktop eligibility or a vanished
Ghost mapping at the event time. Missing applicable proof remains unknown; do not infer a
verified A-return merely from a cached executable identity. This historical evidence cache
is part of R3 and must not open current admission before R2b/R7.

Use an append-only evidence journal as the authoritative history, bounded online state and
bounded outstanding-media tokens. Final processing may use disk-backed ordering/merging;
no unbounded event sort buffer or extra raw-frame history is authorized.

Independent critic accepted the R3 provenance prerequisite statically on 2026-12-03.
This verdict does not accept the temporal ledger or the complete R3 stage.

## R3 working implementation: sealed timeline infrastructure

The independent critic statically accepted this infrastructure slice. It is registered
under cfg(test) in package.rs so the synthetic checks are reachable. It is not connected
to the recording path. The ordinary TTL and existing runtime behavior are unchanged.
No build, formatting or test run was performed by either agent. Full R3-R7 remain open.

Implemented:

- A temporal reducer requires an admission-local initial observation; an earlier global
  Allowed event cannot open a resumed admission. It retains all possible terminal states
  for source uncertainty using three bounded cursors and candidate counters.
- The evidence writer reuses JournalOwner. Sealing checks accepted totals; external merge
  validates original revisions, bounds/scopes and exact count before filtering. Chunk size
  is 1024 records and fan-in is 16. Failed reads never become successful EOF. Producers must
  end before seal; shared failure tracking is only an additional safeguard.
- A fixed-record disk index binds final runs to admission/revision. Capture checks the
  whole inclusive uncertainty interval; display retention intersects half-open runs and
  can produce two fragments of one logical slot. History is not retained in RAM.
- Reconciliation distinguishes foreground transitions, barriers and checked snapshots.
  A snapshot can refine a preceding transition only within an existing finite ordinary
  grant and after the complete accepted set excludes intervening events/barriers.
  An overlapping group retains its unknown individual states; a separate derived state
  constraint preserves its provably allowed completed tail. settled_by names the original
  snapshot revision. Derived records never create an admission's initial observation.
- Unknown observations do not erase the last known state. Contradictory known snapshots
  without a possible intervening transition/barrier prevent successful reconciliation.
  Possible transitions include their full uncertainty, not only their lower bounds.
  This is conservative retention analysis, not a general satisfiability proof.

The inference is conditional on the sealed accepted history and the explicit C6.2 closure
limitation; it is not proof that every physical transition was delivered. Numeric WinEvent
TID/current HWND ownership is not a historical window-identity certificate. No additional
thread-identity subsystem is retained: it cannot establish that missing relationship and
is unnecessary for the accepted history-based inference.

Added, not executed: exhaustive small interval histories, initial unknown, missing resumed
snapshot, late events across admissions, actual JournalOwner round trip, multi-pass merge,
malformed/oversize/truncated/missing/duplicate evidence, output failure, late append, disk
index boundaries/revision checks, isolated A-B-A, same-process continuity, finite-permission
bounds, barrier/intervening-event refusal, overlapping groups with preserved tails, and
conflicting/uncertain snapshot regressions.

Remaining integration is substantial and mandatory:

1. Persist raw transition/snapshot/barrier provenance through the actual owners and final
   callback drain; bind the recording clock and preserve accepted observation brackets.
2. Wire reconciliation into disk processing. Original journals have exactly one record
   per revision; derived streams may contain an additional settled record referring to a
   snapshot revision. Do not feed derived streams to the original sequential validator.
3. Connect final interval decisions to GPU/RAM selections, still jobs, repeated sources,
   encoder results and the frozen media inventory, without irreversible provisional cuts.
4. Implement exact video repair, still/reference rewriting, coherent final verification
   and Complete publication, then activate event-driven permission and remove the old TTL.

R4 direction is accepted statically: existing frozen inventory plus mandatory final sealed
rescan replaces a duplicate live commit registry. See the continuation below for the
closed-media inventory slice. Repair, cleanup and Complete/revision binding remain open.

## Continuation: native evidence integration (2026-12-03)

The independent critic accepted the native evidence slice after requiring cooperative
deadline checks during normalization. No compilation, formatting or tests were run.

- The existing foreground owner writes raw transition timing directly through the
  existing bounded JournalOwner. Context's bounded metadata inbox is not the history.
- Original callback-ring loss carries its receipt span separately from metadata-copy
  delivery loss. Missing source time remains unknown; callback time is not substituted.
- Accepted FramePolicy publications record the original foreground-read QPC bracket,
  admission, generation and finite ordinary permission. Stale/rejected publications do
  not create an accepted snapshot. Current ordinary TTL and elevated admission remain.
- Before Start, record the observer attachment QPC, original receipt QPC and writer revision. The writer keeps a nondecreasing journal QPC while preserving delayed callback receipts.
  Raw QPC/WinEvent timing is retained. After producers end and the foreground subscription
  closes, sealing checks accepted revisions and writer totals, then a streaming pass
  normalizes using the actual session origin. A different snapshot clock is rejected.
- Normalization checks existing Stop and OS shutdown/suspend deadlines before and between
  records and around final flushing. Failure removes the partial normalized file and
  uses the existing attempt-failure path. No new Stop exemption is activated here.
- Added, not run: native-loss versus metadata-loss regression, raw QPC normalization
  through reconciliation/indexing, wrong-clock rejection and interrupted normalization.

The journal is now connected to recording, but it does not yet authorize retrospective
deletion or repair. The final allowed-index/inventory integration, R5/R6 and R2b/R7 remain
mandatory. This is not a completed event-driven approval/revocation release.

## Continuation: closed media inventory (2026-12-03)

The independent critic accepted this limited slice after the auxiliary-image policy
regression was corrected. No compilation, formatting or tests were run.

The existing package owner now checks physical published MP4 files against the frozen
video summaries before Complete publication. Missing files, extent mismatches and a rename
without an inventory handoff cannot silently become Complete. It also checks the extents
of inventoried still/cursor images. No additional live file registry is introduced.

Existing non-Recorded dispositions keep their prior handling. Auxiliary PNG/cursor
temporary files and existing unreferenced elevated PNG policy are not reclassified by
this gate. Full PNG reference/residue reconciliation belongs to R6, which must use the
existing image-owner facts. This read-only check removes no files. The same package-owner
deadline hook covers the scan, including OS shutdown/suspend limits.

Added, not run: published MP4 orphan and extent mismatch; retained auxiliary still/cursor
temporary files and unreferenced PNG; cancellation without media deletion.

Remaining order: finish R3 final interval/index consumption and R4 sealed-revision binding;
implement exact R5 video repair and R6 reference/journal/package repair; integrate R2b
event-based opening; perform R7 activation and final independent conformance review.

## Continuation: complete history and source provenance (2026-12-03)

The bounded diagnostic SourceEvidence.intervals is not an authoritative admission history:
MAX_SOURCE_TRACE can truncate it without ending the recording. Do not construct the full
repair domain from that diagnostic vector or silently skip admissions absent from it.
The existing context journal's reserved pause/discontinuity/resume rows retain the exact
boundaries. A streaming reconstruction uses the initial AttemptClock admission at time 0,
pause.cutoff_t_us, discontinuity.previous_admission_epoch/start_t_us/end_t_us and the
resume envelope's epoch/recv_t_us. The final bound is last_admitted_boundary, not the later
Stop time when Stop occurs during a pause. Missing required boundaries block completion.
This reconstruction is the next integration work, not an already implemented reader.

Video and still capture provenance now retain capture_source using the existing
SelectedSourceKind, derived from FrameMetadata's ordinary/elevated coverage. Repeated video
slots and both halves of a paired still preserve it; video withdrawal removes it with the
capture identity. The streaming reader accepts its absence in legacy v6 recordings, but
does not infer a source from an absent value. Repair of new recordings must require the
explicit type and must retain the existing elevated path. Added source-kind serialization
and reader checks have not been executed.

An index over [0, final cutoff) for one admission may be used only as a query domain for
already admitted media carrying that admission identity. The reducer still requires that
admission's own initial checked snapshot. This domain cannot replace actual lifecycle
intervals when repairing input/context records. No extra live admission map is required.

The independent critic accepted the source-kind change and reviewed the combined native
evidence/normalization/inventory/provenance slice against the starting implementation.
No new static blocker was found in that slice. Full R3-R7 acceptance is explicitly open;
no build, formatter, test or hardware execution is claimed.

Independent critic accepted the combined test-only changes statically on 2026-12-03. No mandatory findings remain from this review; revised execution is still pending.

## Full user matrix 14:29–14:35 and WGC fixture correction

`event-pipeline-20261203-142956.log` completes 31 stages, no skips/timeouts:
workspace suites passed (214 tests without dev-log, 221 with it), recorder build
passed, and 23/26 ignored tests passed, including native codec repair and stress.
Three WGC probes failed the same strict raw-timestamp assertion (E1/E3/E5).
E1's 0xC0000409 follows its explicit ProbeGuard abort after the assertion; this
is not independent evidence of a buffer overflow. The log lacks the rejected
values and cannot distinguish equal from decreasing source time.

The probes bypass the existing CaptureOwner admission filter, which rejects
source <= previous and resets the boundary on capture geometry replacement.
All three fixtures now follow that policy with Close/return_ready, an unchanged
per-frame deadline, and rejection diagnostics retaining both original values.
The sixteen-frame, exact pixel, source/receipt preservation and resize checks
remain. Production is unchanged. The prior static audit missed this unsupported
raw-order expectation. This correction has not been built or executed here.
Microsoft documents SystemRelativeTime as compositor QPC time, not a unique frame
sequence number: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime

The independent critic accepted the combined WGC test/documentation correction statically. Execution of these three corrected fixtures remains pending.

## Windows execution follow-up — 2026-12-04 01:23 MSK

`event-pipeline-20261204-012333.log`: recorder/test compilation succeeded with
no compiler warnings. Core tests: 197 passed / 1 failed without dev-log;
204 passed / 1 failed with dev-log. All 26 separately invoked native tests,
including whole-frame codec repair and the large-frame stress matrix, passed.
The script reports 31 stages, 2 failed, 0 skipped.

Both failed stages contain the same failing test:
`stop_transfers_png_work_without_marking_an_unexamined_source`. Its boundary
fixture sets Stopping and cutoff fields but does not latch the separate Stop
request read by live PNG cancellation. Thus History returned Ok before the
assertion attempted to unwrap an absent error. The test now invokes the existing
request_stop() and asserts the request is visible before setting the boundary.
All original Interrupted, omission, no-withdrawal, no-fault and cleanup-transfer
assertions remain unchanged. Production code and the shared boundary fixture
are unchanged. Earlier static acceptance missed this fixture setup defect.

This corrected fixture has not been run. The matrix remains failed until a new
execution confirms it; passing codec/stress fixtures do not establish full
interactive window-switching behavior, actual Stop latency or live joint peak.

## Startup regression correction — 2026-12-04

The user's `event-pipeline-20261204-015439.log` confirms the preceding test-fix
revision passed all 31 script stages (198 core tests without dev-log, 205 with it,
26 isolated native tests including codec repair and stress; no failed/skipped
stages). This evidence does not qualify subsequent changes or interactive startup.

Two real startup reports (`screen-fix-report-21528-1796339136283254500-0.json`
and `screen-fix-report-21528-1796339154032796300-1.json`) show a pre-admission
failure: video / Maintain live correction ownership, secondary stills failure,
no session time and zero captured frames or journal data rows. The real PNG
worker starts before foreground admission. Its first drain iteration entered live
correction, whose active-session guard correctly rejected Starting. Previous
fixtures did not cover that connected startup path; its prior acceptance is withdrawn.

Correction: the PNG owner skips live correction until the existing started()
predicate confirms an admitted clock. Stop handoff remains first; correction
revisions are not consumed while waiting. The normal Control notification wakes
the owner after admission; disk, lifecycle and cancellation checks remain unchanged.
No capture, permission, codec, file-publication or resource-limit rule is relaxed.

Regression source now exercises the actual PNG run/drain with a real dispatcher
and journal, including Starting without a repair fault, correction and physical
removal after admission, and cancellation before admission. Channel barriers
synchronize the checks and release on unwind. This new regression has not been
compiled or executed. Actual startup and recording still need Windows confirmation.

Separate observation: normal PNG idle waiting is event/deadline driven, but
pending live correction retries at 5 ms and rescans provenance; the video live
owner also wakes every 5 ms while idle. These scheduling paths are unchanged by
this startup fix. Their runtime cost has not been measured; no performance fix
or new event-only scheduling design is claimed here.


## Event-driven scheduling follow-up — 2026-12-04

The approved implementation plan is [SCREEN_FIX_EVENT_REPAIR_PLAN.md](SCREEN_FIX_EVENT_REPAIR_PLAN.md).
E1–E4 cover persistent notification delivery, typed pending proof, event/deadline scheduling
and focused regressions. C6.5 ownership, resource bounds, whole-frame decisions and accepted-tail
Stop closure remain unchanged. No new builds or tests have been run for this follow-up;
the earlier successful user matrix does not qualify the new scheduling code. E5 records the
integrated static review and delivery status in that plan.

## Audit P4 incremental follow-up — 2026-12-04

The historical startup/scheduling observations above describe their respective slices. The audit follow-up now retains accepted raw/source-order progress, shared bounded immutable index reuse and disk-backed affected bundle/PNG occurrence dependencies. Routine unchanged wakeups do not rebuild history; new data enters through committed suffix/READY progress. Pending readiness is retained across passes. Conservative global invalidation and the complete accepted sealed-evidence verification remain. See `SCREEN_FIX_AUDIT_P4_DESIGN_20261204.md` and ALG §14. This supersedes the earlier live full-scan limitation for ordinary updates, without claiming native execution or measured speedups.
