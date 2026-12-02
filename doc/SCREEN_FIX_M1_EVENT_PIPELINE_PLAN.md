# M1 event-driven capture pipeline: design and implementation plan

Date: 2026-12-02 (Europe/Moscow).
Status: design; implementation not started. No runtime validation claimed.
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

Keep raw buffers within the existing owners; do not send mapped staging pointers
or the Rc/RefCell FrameWork graph to CPU workers. Send only completed, owned RAM
storage under existing ownership rules. The controller's Stop/revocation path
must remain responsive independently of image queues.

## 5. Event sources, waits and deadlines

Use one shared dispatcher wake event with bounded mailboxes/revisions. Native GPU
fence events are forwarded by registered Windows wait callbacks; those callbacks
only publish readiness and signal wake. Registrations are bounded by active GPU
operations, are generation-tagged, and are cancelled/drained before their handles
or state are destroyed. A duplicate notification is harmless. No thread per frame.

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
Independent static review accepted the corrected boundary. Windows builds/manual
probes remain pending and must pass before integrating/shipping E3. E2 may proceed.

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

Files: monitor.rs, controller lifecycle/worker, context/frame_policy.rs, input
publication/receiver, stills/work, readback/still_png, video pacing/format paths.
Add a focused pipeline event module, not a generic runtime. Register all §5 wake
sources, finite owner mailboxes, fair scheduling and one-shot deadlines. Retain
old domain algorithms while routing readiness. Add deterministic event/race tests.

Exit: dispatcher does no heavy work; every blocked state has a wake dependency;
stop/revocation is independent of data queues; no lost wake or hot reschedule loop.
Do not remove an existing wait until its replacement wake path is implemented.

### E3 — Move-only WGC leases and dedicated return execution

Files: wgc.rs (reuse capture/pool/metadata operations), monitor.rs, video.rs worker
construction, native.rs existing immediate-copy interface. Add small focused intake and
return modules only if needed. Implement permits, state-aware Drop/cleanup,
reserved return capacity, source-access scope handoff and generation acknowledgements.
All inline Close paths move, including newest replacement and error paths.

Exit: injected slow Close runs only on return worker; dispatcher and GPU tasks
continue. Each lease closes/releases once; no pixel access after return; no new
image allocations; resize/stop waits for the correct generation barrier.
Depends on E1's lifetime/exception obligations and E2 wake/lifecycle infrastructure.

### E4 — Event-driven GPU and existing CPU executor integration

Files: monitor.rs, gpu.rs, native.rs, pixels.rs, readback.rs, stills/*,
still_png.rs/still_rows.rs and related outcome publishers.
Replace await_approval with bounded pending state; service completed conversions
before all submission paths. Convert thumbnail/readback polling into notified
readiness while retaining existing Map/layout/copy code. Replace PNG 5 ms probes
with job/policy/row/control events and exact next-deadline waits. Keep one PNG
worker; preserve its digest registry, rate accounting, file publication and journal
ordering. Do not invent a new CPU task pool if the existing owner already supplies
this bounded executor behavior.

Exit: no periodic readiness polling in the migrated path; original input/frame
selection and timestamps, privacy, software pacing and single video conversion
remain unchanged. Real data processing stays outside the dispatcher.

### E5 — Integrated acceptance, diagnostics and documentation closure

Extend existing burst and stress fixtures rather than replacing them. Run the
checks below on Windows; resolve static/runtime findings with the critic. Update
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
- Resource accounting across channels, active jobs and returns; all permits return.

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
pass; artificial Close delay is isolated; resource/temporal/privacy invariants
hold. Compare actual recordings at matching workloads, without inventing a fixed
speedup target or claiming that thread separation accelerates the GPU/driver.

## 9. Sources and continuation

- Microsoft D3D11 threading: https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro
- WGC free-threaded events: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframepool.createfreethreaded
- WGC frame threading: https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe
- Rust windows 0.62.2 frame traits: https://microsoft.github.io/windows-docs-rs/doc/windows/Graphics/Capture/struct.Direct3D11CaptureFrame.html
- D3D11 completion event: https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-seteventoncompletion
- Rust bounded sender: https://doc.rust-lang.org/stable/std/sync/mpsc/struct.SyncSender.html
- Tokio blocking guidance: https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html

Resume at E2 using the completed E1 ownership design. Production threading has
not changed in E1. Run the E1 Windows probes before integrating E3; do not rewrite
the existing domain algorithms. No user reconfirmation of the design is needed.
