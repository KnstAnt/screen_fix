# M1 event-driven capture pipeline: design and implementation plan

Date: 2026-12-02 (Europe/Moscow).
Revision: 2 — clarified staging, exceptional ownership and validation.
Status: E1 probes and corrected E2 tests passed on the user Windows machine.
E3 implemented and independently accepted; user Windows validation passed.
<<<<<<< HEAD
E4 destination/PNG event integration implemented; static review and Windows
acceptance tracked below. E5 integrated tests supplied; runtime closure pending.
=======
E4 entry API gate passed; approval/completion scheduling block implemented.
Remaining E4 GPU/PNG event integration and E5 pending.
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
No assistant-run build or runtime validation is claimed.
Authority: the user's accepted event-dispatcher/worker design; existing M1
specification, algorithms and GPU4/shared-RAM20 amendment retain authority over
selection, evidence, privacy, output and resource limits. Original PDF unchanged.

## 1. Objective and scope

Remove periodic polling and waits for individual conditions from capture
coordination. Dispatch ready work on events; move native calls and substantial
processing to dedicated owners or a bounded CPU executor. Preserve original code
where possible. This is a scheduling/ownership change, not new capture, selection,
encoding, deduplication or publication algorithms.

The dispatcher must perform no WGC dequeue/Close, D3D calls, pixel copies, image
hashing/encoding, disk IO or blocking channel sends. Native driver calls can still
block their executors; the design isolates those calls, not promises to shorten
the driver operation itself. No additional image history or intermediate raw
compression. Existing video codec negotiation, hardware/software selection,
miniature coverage (Observe/settling/changed-late), and single in-flight video
conversion remain intact.

Scope is the capture/still work path and its readiness integration with existing
video/input/context/controller owners. Do not rewrite OS helper acquisition or
encoder/verifier algorithms merely because they have their own time semantics.
Readiness needed by this pipeline must be notified by those owners.

## 2. Concrete ownership

| Owner | Owns and executes | Messages |
| --- | --- | --- |
| One recording pipeline dispatcher | Routing, ready-owner flags, request/completion ids, shutdown barrier, one-shot deadlines | Receives lightweight events; issues ready work; never owns a second copy of domain selection state |
| WGC intake per monitor | Session/pool lifecycle, dequeue, source/dequeue timestamps, format generation | Receives acquisition/reconfigure commands; transfers frame leases |
| Existing capture owner, adapted as GPU executor per monitor | NativeImages, Painter, Converter, Readbacks, Stills/FrameWork, temporal selection, immediate-context submission and Map/Unmap | Receives bounded work/wake messages; reports completions, readiness and next required deadline |
| WGC return executor per monitor | Captured-frame Close and final release | Receives return-ready leases; acknowledges closure |
| Existing PNG owner, adapted as CPU executor (one worker initially) | Existing rate/priority/digest/file/journal behavior | Receives ready jobs/notifications; returns outcomes and freed-capacity notifications |
| Existing controller/input/context/video owners | Their existing authoritative state | Publish state-change and completion notifications |

Windows FrameArrived callbacks only publish/coalesce a readiness notification.
They do not dequeue, copy, close a frame, or wait for a channel. Keep existing
CreateFreeThreaded. The dispatcher is separate from the UI/session controller:
a single session pipeline router suffices; no universal actor framework is needed.

Reuse the existing capture owner for GPU-related selection instead of moving its
Rc/RefCell graph across threads or reproducing it in the dispatcher. Its small
control decisions remain with its authoritative state; the dispatcher distributes
ready work, not per-pixel operations. Existing video-owner context interactions
(including encoder device-manager use) must be audited before describing context
exclusivity; serialize application access to each shared immediate context.

One CPU worker is the initial bounded pool configuration. Reuse Worker::process,
its queue and publication ownership. Do not implement multiple concurrent PNG
publishers in this change. A later increase requires measured benefit and a
separate design for shared digest/rate/publication ownership; it is not a criterion
for completion of this plan. No Tokio/Rayon/Crossbeam dependency is required now.

## 3. Frame lease and resource ledger

Adapt BorrowedFrame into a private, move-only lease. Its fields carry the WGC
frame, generation, lease id, source time, dequeue QPC and an ownership permit.
Do not implement Clone or expose a raw frame/texture that can escape its lifetime.
Passing it through a channel transfers ownership, not pixel storage. No manual
unsafe Send implementation: use the bindings' supported Send types.

Logical transitions:

1. Acquired: intake owns the lease and stamps receipt at actual dequeue.
2. AwaitingApproval: GPU owner retains the lease and original deadline; no
   unauthorized ordinary-frame pixel copy/publication is introduced.
3. SourceCopySubmitting: GPU owner is executing the immediate copy/Flush calls
   with scoped source aliases; the lease cannot be handed off during those calls.
4. ReturnReady: source was unused, or those CPU API calls have returned and every
   application source alias has been released. No explicit source fence is added.
5. Returning: return executor owns the lease and calls Close.
6. Closed: Close/cleanup is resolved; release the permit exactly once.

Keep the current immediate-copy -> drop source aliases -> Close ordering,
which is also used by Microsoft's ScreenCaptureforHWND example. Channel handoff
preserves that happens-before order; only the thread executing Close changes.
This is not a claim that the GPU copy is already complete. Destination consumers
retain their own existing GPU ordering/readback readiness requirements and never
read WGC source after handoff. No deferred context or later source command is allowed.

Drop cannot unconditionally call Close on the current thread. It transfers the
lease to cleanup with its actual state. Cancellation never hands off a lease while a CPU call or application alias
still accesses its source. Once that scope ends, cancellation follows the same
return path; it does not wait on a new source-completion marker.
Return messages carry the raw lease payload without recursively enqueueing
another return from their own destructor.

Resource accounting:

- Native retained history remains four; the common raw RAM pool remains twenty
  per monitor, including reserved transfers, pending work and active CPU jobs.
- Channel entries and worker-held references do not grant extra image capacity.
- WGC currently has POOL_BUFFERS=3. This is a separately inventoried OS working
  pool, not the native history. Keep its size; at most three acquired leases per
  monitor may be outstanding across intake, forward channel, GPU and return path.
- Keep one still staging texture and existing bounded thumbnail/video/HDR working
  resources. This plan adds no second staging texture or second video conversion.
- Returned capacity becomes available only after actual closure/ownership release.
- Pause/resize never creates a second simultaneous RAM20 or native-history pool.

Acquisition requires an available lease permit and a request consistent with the
existing capture pacing and native destination preparation. Preserve newest-frame
selection among the frames actually obtained in each bounded acquisition; route
superseded/unused leases to the return executor, not inline Close. A partly occupied
permit budget cannot promise the old loop's three immediate dequeue attempts.
Keep FrameArrived readiness pending until an actual empty dequeue is observed,
using the notification revision check to avoid clearing a concurrent arrival.
Reaching a batch limit or running out of permits is not an empty-pool observation.
If acquisition cannot proceed, resume on capacity/pacing notification, never a
timer retry loop. Do not retain an extra candidate outside the lease budget.

## 4. Message contracts and finite queues

Each work/result message carries monitor, generation and request id. Immutable
frame stamps accompany payloads. Queue-entry/worker-start times are diagnostics,
never replacements for source/receipt times. Old-generation results may release
resources but must not publish into a new generation.

Use the existing bounded-channel pattern and small explicit enums. New channel
capacities are derived from permits, not independent image budgets:

| Path | Bound and rule |
| --- | --- |
| Intake -> GPU frame leases | At most three per monitor, shared with the total outstanding-lease permit budget |
| Return-ready leases -> return executor | Three per monitor; one terminal return per outstanding permit; control messages use another path |
| Dispatcher -> each owner | One outstanding run request; owner-ready bits coalesce more notifications until that request completes |
| Owner -> dispatcher completion | One reserved completion cell per outstanding request; terminal faults have an independent sticky state |
| CPU jobs | Existing queue and shared RAM20 accounting, no extra raw-job reserve |
| Wake/control state | Fixed slots per registered owner/monitor plus current session control revision; frame notifications may coalesce, job results may not disappear |

Never synchronously send while holding an owner lock or from a callback. A failed
try_send returns ownership to the sender; it does not silently destroy a lease.
A return queue Full is a violated accounting invariant because capacity was
reserved by the lease permit. Preserve the affected lease, report a terminal fault
and stop new acquisition; never silently enlarge a queue.

### Exceptional ownership (implement and test in E3)

The return executor is the cleanup owner for every acquired WGC lease. Keep its
bounded mailbox and active lease in an outer ownership shell, outside a fallible
per-job handler. A frame permit reserves a terminal return slot from acquisition;
normal return and exceptional return use the same slot, never an extra image queue.
The shell retains the raw frame until Close has returned and the interface has
been released; a handler must not consume the only ownership record before this.

| Failure | Ownership and cleanup |
| --- | --- |
| Intake/GPU handler unwinds | Scope guards end source aliases; the owned lease is returned to its pre-reserved cleanup slot. Queued, unprocessed leases are drained to the same return owner. |
| Frame work send fails | The producer keeps the payload returned by TrySendError/SendError and transfers it to its cleanup slot; dispatcher receives only fault metadata. |
| Return handler unwinds | The outer shell catches unwinding, stops ordinary work/admission, retains the active lease and drains queued leases in terminal cleanup mode on the SAME return thread. No worker restart is introduced. |
| Close returns an HRESULT error | Record error, release interface on return thread, retire its permit and fault the generation; continue terminal ownership cleanup for remaining leases. |
| Return queue reports Full | Treat as a violated permit invariant, not ordinary scheduling. Keep the affected payload in its existing ownership slot, stop admission and let the cleanup owner drain; never allocate another queue. |
| Control/data sender disconnects | The cleanup mailbox stays owned by the outer shell until all producers have stopped and their lease ownership is accounted for. Disconnection is a wake/fault, never permission to destroy frame-bearing messages on the dispatcher. |

Retain source-access and Close-entered state in the outer ownership record.
An unwind before Close permits the cleanup shell to invoke it; after Close was
entered do not blindly retry it. Fault/retire the lease and release the remaining
interface on the return thread. Destructors and fault reporting in this terminal
shell must not panic or perform blocking channel sends. Test injected panics at
both boundaries. The same-thread catch_unwind shell covers Rust unwinding, not
process termination, foreign exceptions, double panic or a native call that has
not returned. No in-process protocol promises recovery from those conditions.

The return mailbox cannot disappear while a lease exists: retain shared ownership
of its storage until outstanding ownership is zero. Thread completion and queue
destruction occur after producer shutdown and drain acknowledgement. The dispatcher
never owns a frame-bearing receiver whose destruction would close its queued frames.
Implementation must demonstrate this invariant before E3 is accepted.

Keep raw buffers within the existing owners; do not send mapped staging pointers
or the Rc/RefCell FrameWork graph to CPU workers. Send only completed, owned RAM
storage under existing ownership rules. The controller's Stop/revocation path
must remain responsive independently of image queues.

## 5. Event sources, waits and deadlines

Use one shared dispatcher wake event with bounded mailboxes/revisions. Native GPU
fence events are forwarded by registered Windows wait callbacks; those callbacks
only publish readiness and signal wake. Registrations are bounded by active GPU
operations and are generation-tagged. A duplicate notification is harmless.
No thread per frame. Two different lifetimes must be resolved separately:

1. Windows wait/callback: disarm the wait, drain in-flight callbacks on an executor,
   then release callback context and the wait object. Never block the dispatcher
   waiting for callbacks, or wait for a callback from inside that same callback.
2. D3D fence event registration: disarming the Windows wait does NOT cancel the
   GPU's obligation to signal the HANDLE. Keep that HANDLE alive independently
   until the registration has resolved. A timeout or stale generation is not proof
   of resolution and does not permit early CloseHandle or reuse for a new job.

E4 starts by specifying and reviewing the exact notification-owner state machine:
preparation, successful GPU Signal, registration, observation, consumer completion,
retirement and destruction. Register after successful Signal; an already-completed
fence must still be handled without a lost wake. Cover registration failure,
timeout and device removal explicitly. Validate the selected API's registration
retirement rules from primary documentation and a narrow probe before replacing
polling. Do not copy the manual probe's process-abort guard into production.
If registration fails, terminate the affected path under existing fault policy;
never install silent periodic polling. The error path must own and retire any
already successful registrations. This is destination-work lifetime, not a new
prerequisite for returning WGC source frames.

Readiness sources that must be wired before removing polling:

- WGC FrameArrived and item closure;
- frame-policy publication, revocation and completed write transactions (notify
  after releasing the write lock, even when a reader previously saw contention);
- input/provisional/save/scroll events and certified progress;
- completion needed by destination consumers: video conversion, thumbnail copy
  and still readback; use evidence covering the exact operation;
- return-worker acknowledgement after WGC Close;
- released native/output/RAM capacity, PNG outcomes, cancellation/promotion and
  changed publication permission;
- video timeline/format replies and downstream readiness;
- stop/pause/resume, suspend/resume, topology/geometry and device faults;
- one-shot algorithm deadlines.

### Notification coverage ledger

Maintain this ledger against actual code paths. E2 defines the full inventory,
but only claims wiring that exists; E3/E4 complete their respective producers.
For each implemented row record the publisher location, authoritative state,
consumer, wake-after-publication order and race test. A pending row keeps its
existing wait until the replacement is tested in the same delta.

| Dependency | Publisher | Consumer | Connection stage |
| --- | --- | --- | --- |
| Stop/pause/resume, suspend and generation controls | Existing controller/lifecycle | Dispatcher and affected owners | E2 |
| Approval/revocation, transaction release, input evidence | Existing context/input owners | GPU owner via dispatcher | E2 publication hooks; E4 pending-state consumption |
| Topology/format/video replies | Existing topology/video owners | GPU/intake owners via dispatcher | E2 hooks; E3/E4 final routing |
| Frame arrival and item closure | wgc::intake::Signals, callback revision/closed flag | Intake and Wgc dispatcher reason | E3 implemented; user hardware rerun passed |
| Lease return and native capacity | wgc::returns::Mailbox::release after final interface release | Intake direct wake and Wgc router reason | E3 source permits implemented; E4 destination capacity pending |
| Conversion, thumbnail and still destination readiness | GPU notification owner | GPU executor | E4 |
| PNG job/policy/cancel/publication and released RAM | Existing PNG/row/approval owners | PNG/GPU owners | E4 |
| Pacing, settling, silence and absolute deadlines | Authoritative owner publishes next deadline | Dispatcher one-shot wake to owner | E2 mechanism; E3/E4 per-path wiring |

Existing video fence may be reused only where it actually covers the operation.
Thumbnail/still destination readiness must also work when video is disabled
or a frame is not chosen for video. Arrange appropriate independent notifications;
do not wait for a future frame to flush a marker. A WGC source-return message
is not such a completion notification and requires no new GPU marker. Retain the required
submission Flush behavior and document ordering. Never pass a null event to an
API that would make completion registration block the calling thread.

Main dispatch rule: apply control/generation changes, service ready completions,
then run ready domain work with bounded batches and fair monitor rotation.
An executor services a pending video completion with fresh time/approval before
EVERY possible new conversion path, including timeline-held and staged frames.
Messages are hints to reread authoritative state, not permission to publish.

Before sleeping, drain available mailboxes, arm/reset wake, then recheck revisions
and ready state; sleep only if still idle. Producers publish state/message before
signalling. This ordering must be tested for enqueue-before-wait and reset races.
A state which cannot advance registers its actual dependency and yields; an
already-signalled fence must not create an immediate reschedule busy loop.

Remove 1/5/10 ms readiness polling from the changed capture/PNG path. Approval
catch-up becomes a pending state with the ORIGINAL absolute deadline. Waiting
again never renews it. Settling, scroll silence, capture pacing, PNG not_before,
approval expiry and existing shutdown bounds still need time: schedule the next
real deadline once, cancel/reschedule on relevant state changes. These are not
periodic readiness probes. Preserve suspend-adjusted elapsed-time rules.

## 6. Lifecycle and exceptional completion

Intake alone creates/recreates/closes the session and frame pool. Normal frame
Close runs only in the return executor, including discarded acquisition candidates,
admission failures and cancellation paths. Never hold a shared mutex across Close.

Generation barrier: stop new acquisition -> let owners cancel or finish old work
under existing boundary rules -> end all source-access CPU scopes -> close all old WGC leases
-> acknowledge outstanding=0 -> recreate/release session/pool -> admit the next
generation. Keep the return consumer alive until all lease holders have resolved.
Stale messages are checked by generation and still receive ownership cleanup.

Stop retains existing still-drain/publication requirements. A control transition
must not block the dispatcher while waiting for joins; it tracks acknowledgements.
Actual joins occur only after the workers have reported exit. A native call cannot
be forcibly cancelled safely; existing terminal deadlines/fault reporting must
remain truthful, and Complete must not be announced while required work remains.

E1 correction: do not introduce a source-completion fence as a prerequisite to
WGC Close. The existing immediate-copy submission and scoped source release are
the boundary (see E1 audit for primary evidence). Signal/notification failures for
independent destination work invalidate that work under the existing error policy;
they do not prevent returning its WGC source. No source quarantine, blocking Map
fallback or special source fence is needed. A source CPU call must have returned
before handoff even on error; no deferred source commands may survive the scope.

Return worker attempts Close once and drops the frame interface on that same worker.
It reports both ownership release and any Close error. Failed Close terminates the
capture generation; its permit is retired, never reused for admission. Drain all
other leases, unsubscribe callbacks, close session/pool and release device resources
under the existing fault path. A device-removed generation never publishes pixels.
Neither a diagnostic error nor teardown turns invalid output into successful output.
A native Close that has not returned remains an active native call: report the
existing terminal deadline truthfully; never force a successful acknowledgement.

Frame Agile/Both plus exclusive ownership and channel ordering support thread
transfer. Only intake calls pool methods; return worker only calls frame.Close.
There is no concurrent Recreate/session/pool teardown: wait for generation return
acknowledgements first. The E1 fixture exercises immediate copy, transfer/Close,
owned-destination stability across pool reuse and drained resize. Windows runs
remain validation evidence, not an unresolved design decision.
No automatic worker/device restart is introduced into M1.

## 7. Implementation stages and acceptance

Stages are cohesive deltas; the same independent critic reviews each completed
stage and the integrated result. Preserve compile-time dev-log and existing code.
The assistant performs static work only; Windows builds/tests are user-run.

### E1 — Establish boundaries and close the API obligations

2026-12-02: E1 design/audit and test preparation complete; see
[SCREEN_FIX_M1_EVENT_PIPELINE_E1.md](SCREEN_FIX_M1_EVENT_PIPELINE_E1.md).
The unnecessary source-completion gate is removed with primary-source evidence.
Independent static review accepted the corrected boundary. User-supplied Windows
results on 2026-12-02 passed both GPU and WGC probes (16 returned, two generations,
max outstanding three). Explicit resize assertions remain the E3 entry-test
strengthening below. No broader driver coverage is inferred.

Files: wgc.rs, monitor.rs, native.rs, readback.rs, gpu.rs, video.rs; current spec,
algorithm and architecture addenda. Inventory all existing closes, D3D calls,
resource holders and time/approval decisions. Document the source-return boundary and concrete cleanup
path for copy/Signal failures and concurrent WGC operation rules from §6.
Add narrowly scoped manual Windows fixtures for lease transfer/closure/resize and
GPU completion; static-check Send and both feature configurations.

Exit: exact ownership/message/resource table and API preconditions are verified;
no unresolved lifetime assumption is hidden behind a worker/channel abstraction.
Hardware-dependent validation is explicitly reported pending until supplied.
Separate design completion from empirical validation: static Send/Agile checks
and examples do not replace the required Windows copy/return fixture. Its pending
result blocks E3 integration/shipping, not E2 design/implementation. Do not claim
that the full architecture has been hardware-validated before those results exist.

### E2 — Event dispatcher and complete notification wiring

2026-12-02: implemented and independently accepted by static review. See
[SCREEN_FIX_M1_EVENT_PIPELINE_E2.md](SCREEN_FIX_M1_EVENT_PIPELINE_E2.md) for connected
hooks, remaining producers, diagnostics and seven tests. The initial Windows run
failed two before-park tests and hung during injected-panic cleanup. The test
channel wait could consume the dispatcher unpark token. A test-only Condvar
release gate now preserves that token and the original race boundary. Reruns in
both feature configurations subsequently passed according to the user (2026-12-02).
E2 is closed; the corrected gate is retained.

Files: monitor.rs, controller lifecycle/worker, context/frame_policy.rs, input
publication/receiver, stills/work, readback/still_png, video pacing/format paths.
Add a focused event module, finite owner mailboxes, fair scheduling and one-shot
deadlines. Inventory every §5 dependency; connect existing control/state producers.
Keep unconverted GPU/PNG/WGC handling on its existing owner until E3/E4. Do not
claim all notifications are connected or dispatcher extraction is complete here.
Implement the first queue/wake timing diagnostics with the infrastructure.

Exit: event routing itself does no heavy work; connected states pass lost-wake,
coalescing, deadline and fairness tests; stop/revocation has an independent route.
The ledger identifies each remaining producer and migration stage. Old waits
remain only on explicitly unconverted paths, never as hidden fallback in a migrated
path. No wholesale rewrite of monitor.rs.

### E3 — Move-only WGC leases and dedicated return execution

2026-12-02: implemented; see [E3 implementation and validation](SCREEN_FIX_M1_EVENT_PIPELINE_E3.md).
Independent critic accepted the final connected slice. User Windows validation
passed: 115 ordinary tests without dev-log (7 ignored), 120 with dev-log
(8 ignored), and both manual WGC tests. The E3 production intake/return/router
fixture verified 16 controlled images, two actual sizes and drained shutdown.
This validates the exercised paths; it is not a measured driver speedup.
Reserved fixed mailbox cells implement the finite return channel without a
fallible terminal send; request/completion transitions share one mutex.

Files: wgc.rs (reuse capture/pool/metadata operations), monitor.rs, video.rs worker
construction, native.rs existing immediate-copy interface. Add small focused intake and
return modules only if needed. Implement permits, state-aware Drop/cleanup,
reserved return capacity, source-access scope handoff and generation acknowledgements.
All inline Close paths move, including newest replacement and error paths.
Implement the §4 ownership shell and its failure protocol, callback/generation
barriers and WGC notification rows. Add handoff, queue, Close and permit diagnostics
in this stage, not only at final integration.

Exit: a deliberately gated Close handler blocks only return execution; dispatcher
and independent GPU work progress before the test gate is released. This proves
application-level isolation, not absence of internal driver locks. Each lease has
one terminal ownership outcome; source aliases end before return; no extra image
allocations; resize/stop waits for the correct generation barrier. Panic/disconnect
fixtures verify that cleanup stays on the return owner.
Depends on E1's lifetime/exception obligations and E2 wake/lifecycle infrastructure.

### E4 — Event-driven GPU and existing CPU executor integration

<<<<<<< HEAD
2026-12-03: the corrected entry API gate passed on Windows (route wait0–6us,
exact pixels); the preceding scheduling block passed127 ordinary tests,9ignored.
The remaining destination registration/retirement, PNG/row/capacity publishers,
exact domain deadlines and removal of capture/PNG readiness polling are now
implemented. Existing conversion, thumbnail, still, rate and publication algorithms
are reused. See [E4 ownership and implementation](SCREEN_FIX_M1_EVENT_PIPELINE_E4.md)
and [Windows acceptance](SCREEN_FIX_M1_EVENT_PIPELINE_ACCEPTANCE.md).
This new code has not been built or executed by the author or critic. E4 runtime
acceptance remains open until the new Windows runs and lifecycle gate pass.
=======
2026-12-03: entry notification-lifetime design and ignored API probe prepared;
see [E4 entry gate](SCREEN_FIX_M1_EVENT_PIPELINE_E4.md). Production polling is
unchanged until the mandatory Windows probe is accepted. The first run passed
GPU/pixel checks but exposed a five-second false-green router wait in the test.
The corrected router suite passed all 11 tests on the user Windows machine.
The corrected manual GPU probe passed (route wait 0–6 us, exact pixels).
The bounded pending-approval/completion-order block is implemented and statically
reviewed, with four regression tests. GPU retirement/notifications and PNG waits
are still pending; see the E4 entry note. E4 remains open.
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c

Files: monitor.rs, gpu.rs, native.rs, pixels.rs, readback.rs, stills/*,
still_png.rs/still_rows.rs and related outcome publishers.
First resolve the §5 notification-registration lifetime with a reviewed state
machine and API probes. Then complete every remaining notification-ledger row.
Replace await_approval with bounded pending state; service completed conversions
before all submission paths. Convert thumbnail/readback polling into notified
readiness while retaining existing Map/layout/copy code. Replace PNG 5 ms probes
with job/policy/row/control events and exact next-deadline waits. Keep one PNG
worker; preserve its digest registry, rate accounting, file publication and journal
ordering. Do not invent a new CPU task pool if the existing owner already supplies
this bounded executor behavior.

Add GPU-notification, ready-to-service, approval and PNG queue/work diagnostics
as those paths are migrated. Every removed readiness poll has a connected, tested
publisher; use a final call-site inventory to demonstrate coverage.

Exit: all in-scope notification rows complete; no periodic readiness polling in
the migrated path and no ready-state hot loop. Original selection, timestamps,
privacy, software pacing and single video conversion remain unchanged. Real data
processing stays outside the dispatcher; no external helper/verifier rewrite.

### E5 — Integrated acceptance, diagnostics and documentation closure

<<<<<<< HEAD
2026-12-03: added real WGC→destination-event resize coverage and a GPU→RAM→
production PNG worker→journal matrix at three resolutions. The latter verifies20
frames in1s plus5s drain, decoded pixels and original source/receipt/event times.
Deterministic wake, row, rate/finalization and deadline regressions are added.
The existing burst/stress fixtures remain available. A single PowerShell runner
and a complete recorder lifecycle acceptance note accompany the delta. Runtime
results, actual Close overlap measurement and final E5 acceptance are pending;
the synthetic admitted-frame fixture is not claimed to exercise CaptureOwner.

=======
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
Extend existing burst and stress fixtures rather than replacing them. Audit
per-stage diagnostics for completeness; E5 does not defer their initial addition.
Run the checks below on Windows; resolve static/runtime findings with the critic.
Measure actual Close overlap with continued GPU servicing separately from the
deterministic application-isolation test. Shared device/MFT/internal driver
serialization may remain; identify it in the timings rather than promising that
thread separation removes it. Preserve existing multithread protection. Update
architecture/algorithm/logging documents to final behavior, mark this plan's steps
with actual evidence and package only the requested delta, with fresh ZIP times.
Do not mark completion solely because modules build or a synthetic queue drains.

## 8. Required validation and observability

Deterministic tests (fake events/clock/driver gates; no sleep-based assertions):

- Work arriving immediately before/after sleep registration; duplicate/coalesced
  callbacks; no missed wake; no polling when idle or dependency is unsatisfied.
- Pending approval while video/readback completes; original deadline unchanged;
  approval revocation, contention publication and suspend/resume.
- All three video submission routes; one delivery per result; current epoch and
  approval checks; control priority without starving still/thumbnail work.
- Lease normal/unused/cancelled/error transitions, exactly-once Close, reserved
  return capacity, disconnect/panic, failed destination Signal after source submission without blocking source return.
- A deliberately gated Close blocks only return execution, while ready GPU work
  and dispatcher commands complete BEFORE that gate is released.
- Resize/stop with work in every stage; stale callbacks/results clean up without
  publishing; no blocked joins inside dispatcher and no early Complete.
- Resource accounting across channels, active jobs and returns: each permit is
  either returned or explicitly retired after a terminal fault. No orphaned owner;
  outstanding frame ownership is zero before pool teardown or worker exit.
- Strengthen the E1 Windows fixture before E3 integration: assert increasing source
  timestamps/distinct acquired frames and actual changed ContentSize/pool dimensions
  after resize. Where checking image changes, use controlled window content;
  digest stability alone is not proof of expected pixels or new content. This test
  strengthening is an E3 entry check and does not reopen E1's ownership decision.

Retain existing real D3D/PNG fixtures: twenty unique eligible images in one second,
original times/pixels/file links, the existing selective-event checks, peak runs at
all existing resolutions with five seconds for completion after feeding. Add an
integration variant using the real dispatcher/worker handoffs; the old direct
fixture alone does not test the new scheduling. Hardware checks cover normal and
elevated privacy, resize, Pause/Stop, software/hardware video and idle recording.

With dev-log, log source/receipt, enqueue, dispatch, work start/end, GPU completion
observation, return request, Close start/end and capacity return as distinct
stages, correlated by bounded job/lease ids and generation. Measure queue wait,
worker occupancy, wake->dispatch and ready->service separately. Keep costs and
fixed-vocabulary data bounded; never add captured/private content. Emit aggregate
counts/maxima and matched slow samples. Separate CPU intervals, GPU intervals and
completion observation; do not promise an unverified video-engine measurement.

Success criteria: no deliberate polling latency in readiness handling; no
ready_uncollected caused by known submission ordering; original acceptance tests
pass; artificial Close delay is isolated at application level; actual driver
behavior is measured separately; resource/temporal/privacy invariants hold. Compare actual recordings at matching workloads, without inventing a fixed
speedup target or claiming that thread separation accelerates the GPU/driver.

## 9. Sources and continuation

- Microsoft D3D11 threading: https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro
- WGC free-threaded events: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframepool.createfreethreaded
- WGC frame threading: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe
- Rust windows 0.62.2 frame traits: https://microsoft.github.io/windows-docs-rs/doc/windows/Graphics/Capture/struct.Direct3D11CaptureFrame.html
- D3D11 completion event: https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-seteventoncompletion
- Rust bounded sender: https://doc.rust-lang.org/stable/std/sync/mpsc/struct.SyncSender.html
- Tokio blocking guidance: https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html

Continuation: E3 and the E4 entry API checks passed on Windows. The scheduling
<<<<<<< HEAD
block passed127 ordinary tests. Destination GPU/PNG event integration is now
implemented; its Windows results and the E5 lifecycle/overlap evidence are pending.
Use the acceptance note and runner supplied with this delta. Do not rewrite the
existing domain algorithms or request reconfirmation of the accepted design.
=======
block now has pending approval and completion service before submission; validate
its regression tests and continue GPU-notification retirement and PNG event waits
under the reviewed section 5 lifetime design. WGC intake/Close have dedicated owners;
GPU approval/readiness and PNG event conversion are still pending.
Do not rewrite the existing domain algorithms. No user reconfirmation of the design is needed. Revision 2 changes only this plan:
implementation, test strengthening and runtime checks remain in their stated stages.
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c

## Revision 2 review

Independent critic accepted this revision on 2026-12-02. E2/E4 boundaries,
exceptional lease ownership, separate wait/GPU-registration lifetimes and
returned/retired permit accounting were reviewed together. No new contradiction
or architecture change requiring user reconfirmation was found. Acceptance is
of the plan only; no implementation, build or runtime validation is implied.
<<<<<<< HEAD

## Continuation after destination/PNG integration

Use the new event-pipeline acceptance runner and lifecycle scenarios. Do not
repeat the already accepted E1/scheduling work or treat previous green logs as
evidence for this delta. Preserve GPU4/RAM20, registration retirement and all
automatic/private/public capture functions when resolving Windows findings.

Independent critic accepted the complete destination/PNG integration and E5
fixtures/documentation delta by static review on 2026-12-03. Reported blockers
were corrected, including event/fence observation order, retained readiness after
callback cancellation, lifecycle deadline installation before park, ResourceSlot
borrowing and omission-only journal stall scheduling. No new confirmed defect
remained in the reviewed slice. This is acceptance for Windows validation, not
closure of unrun builds, hardware tests or the full CaptureOwner lifecycle gate.

## Synthetic readiness follow-up — 2026-12-03

The user Windows runs now pass the delivered E4/E5 Map retry version: 132 ordinary
core tests without dev-log, 137 with it, recorder build, two E4 and two E5 hardware
checks, and the nine isolated peak cases in the stress matrix. These close the
previously unrun component checks but not section 8 integration coverage.

The final readiness audit found missing synthetic production-method interleavings.
SCREEN_FIX_SYNTHETIC_COMPLETION_PLAN.md records the corrective plan and the new
scenario-to-method matrix. Its additional tests and complete native-output runner
are pending Windows execution. The source change reuses existing algorithms and
keeps the original PDF, resource limits and publication rules intact.
=======
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
