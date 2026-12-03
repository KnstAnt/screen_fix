# E4: destination GPU notification lifetime

<<<<<<< HEAD
Status: entry API gate and preceding scheduling tests passed on Windows.
Destination/PNG integration implemented; new Windows acceptance pending.
Historical entries below retain the evidence available at their stated step.
=======
Status: entry API gate passed; approval/completion scheduling block implemented;
GPU notification retirement and PNG event migration pending. E4 remains open.
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
Date: 2026-12-03 (Europe/Moscow).
Authority: event-pipeline plan revision 2, especially sections 5–8. This note
specifies its first mandatory gate; it does not change capture/output contracts.
The original PDF is unchanged. No assistant build or execution is claimed.

## Ownership and retirement decision

Retain the existing capture executor and immediate context. Each active destination
operation owns one notification record: manual-reset event, threadpool wait,
stable callback context, fence/value, monitor/generation/request identity and,
with dev-log, submission/notification/service timestamps. No raw image or executor
borrow enters the callback. Existing domain state remains authoritative.

The bound is one video conversion, three existing thumbnail staging slots and one
still staging slot per monitor. Cancelled or retiring registrations consume those
SAME slots. Pause/resize cannot allocate replacement notification records until
the old records retire. Neither events nor callbacks add image capacity.

| State | Operation and lifetime rule |
| --- | --- |
| Prepared | Create event, stable callback context and initially disarmed wait before GPU work. Preparation failure creates no GPU registration. |
| Submitted | Submit existing destination work, then successful context4.Signal(fence, value). Never register a value whose Signal failed. |
| Registered | Call SetEventOnCompletion with a non-null owned event. Flush successful submissions even if registration fails: save its Result, Flush, then propagate it. |
| Waiting | Arm the one-shot Windows wait. An already-signalled manual-reset event remains observable. Callback publishes ready state before router wake; it does not reset/rearm the event. |
| Observed | Executor observes the actual event and validates GetCompletedValue: MAX is device failure; a smaller value is not completed work. Read pixels only after independent current generation/privacy checks. |
| Consumer completed | Retain existing Map/layout/copy and publication algorithms. Completion observation never authorizes publication by itself. |
| Retiring | Disarm with SetThreadpoolWait(NULL), drain callbacks with WaitForThreadpoolWaitCallbacks(TRUE), then CloseThreadpoolWait. No callback-held lock is held during drain. |
| Released | Only after the GPU event has actually signalled AND callbacks have drained may the event/context/fence registration record be destroyed or reused. |

Disarming a Windows wait cancels notification delivery, not D3D's event registration.
An expired deadline, stale generation, GetCompletedValue observation alone or a
request to stop is not permission to close/reset/reuse the registered event.
No periodic completion retry and no process-abort guard belongs in production.
If a notified nonblocking Map still reports busy, the later migration must arrange
a new one-shot completion notification covering the dependency; an already-ready
flag must not drive a hot loop. The manual probe tests whether Map is immediately
readable after the selected marker on the user's GPU; it cannot prove all drivers.

## Failure and bounded controller response

On Signal/registration failure terminate the affected path using the existing
fault policy. Keep any earlier successful registrations owned until their events
resolve. There is no polling or Flush1 fallback in production. A failed registration
creates no successful registration record; nevertheless submitted GPU commands
must be flushed before propagating that error. Do not retry registration blindly.

On an operation timeout or device failure, report the fault and request Stop before
entering terminal retirement. Close admission; discard output permission. The
existing capture executor may wait for its outstanding registered events during
terminal cleanup. It does not block the dispatcher or controller. The controller's
existing finalization deadline reports failure if the worker has not exited.
The worker continues to own the recording lease and resources; new recording is
refused until that owner exits. This is a bounded controller response, **not a
bounded cleanup guarantee** for a permanently unresponsive driver.

This policy reuses controller.rs finalization and RecordingWorker::_lease ownership;
no detached reaper, global orphan queue, restart or second resource pool is added.
Do not release the recording lease early, publish Complete, or claim recovery while
retirement is still active. Even device removal is not used as a substitute for
observing the registered event before closing its handle.

## Entry probe and remaining implementation

The test-only E4 fixture reuses E1 D3D device/texture/row-copy helpers. It checks:

- Signal then registration, and registration after known fence completion;
- an event already signalled before the Windows wait is armed;
- one-shot callback delivery and explicit rearming;
- disarm before a later signal, rearm, and callback-context drain while a callback
  is deliberately gated on another test event;
- a drained callback retains its original generation identity; publication and
  real cancellation checks remain production-integration tests;
- injected pre-registration failure, with submitted copy flushed and independently
  completed for test cleanup; it is not a real out-of-memory/device-removal test;
- actual copied bytes and one nonblocking Map after completion, without readiness
  polling or sleeps used as evidence.

The manual test retains a test-only unresolved-registration abort guard. If its
bounded wait fails, the test process stops before unwinding a HANDLE still
registered with D3D. This cannot be copied into production. Injected cancellation
and failure exercise protocol boundaries; they do not prove a real driver hang,
physical device removal, or the future production generation/timeout handlers.

Run after unpacking this entry delta:

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log e4_gpu_notification_lifetime -- --ignored --nocapture --test-threads=1
```

A successful user-run probe is required by plan section 5 before removing existing
polls. After it passes, implement the notification owner above, fresh-time completion
service before all three video submission routes, pending approval with original
deadline, thumbnail/still completion notification, and existing PNG worker event
waits. Wire and test each publisher before removing its poll. Then review the whole
E4 delta independently. E4 is not closed by this probe.

## Primary API evidence

Microsoft documents D3D11 fence SetEventOnCompletion and GetCompletedValue as
equivalent to their D3D12 counterparts. Completion registration may fail; it has
no documented cancellation method. We therefore require actual event observation
rather than inferring safety of closing a pending HANDLE. Microsoft explicitly
prescribes disarm + callback drain + close for the Windows wait object. These are
two separate lifetimes. D3D12 completion value MAX indicates device removal,
not usable pixels; this is also consistent with the existing Converter::ready.

- https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-seteventoncompletion
- https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-getcompletedvalue
- https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12fence-getcompletedvalue
- https://learn.microsoft.com/en-us/windows/win32/api/threadpoolapiset/nf-threadpoolapiset-setthreadpoolwait
- https://learn.microsoft.com/en-us/windows/win32/api/threadpoolapiset/nf-threadpoolapiset-waitforthreadpoolwaitcallbacks
- https://learn.microsoft.com/en-us/windows/win32/api/threadpoolapiset/nf-threadpoolapiset-closethreadpoolwait
- Binding signatures checked against windows 0.62.2 documentation:
  https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/System/Threading/fn.CreateThreadpoolWait.html
  and its PTP_WAIT_CALLBACK type.

## Review

Independent critic accepted the entry design and the complete test/documentation
slice on 2026-12-03 by static review. No blocking type, ownership, lifetime or
production-scope defect was found. The gated callback is running at disarm; the
test verifies completed draining, not a measured duration blocked inside drain.
The user Windows run is still pending. No compilation or execution was performed
by either author or critic; production E4 remains open.

## E4 probe wake correction (2026-12-03)

The first user run passed fence/query/pixel assertions in all four cases, but
RegisteredBeforeFlush took 5,008,847 us with its callback at about 2,926 us after
preparation. This does not accept timely router delivery. Static review found a
legal missed-wake schedule in the test: asynchronous startup Control remains in
the mailbox; its wake token is consumed; Video coalesces into the nonempty mailbox
without another wake. The old loop accepted Video after its five-second timeout.
The earlier static acceptance of that test's timely-wake check is withdrawn.

Owner::service retains its existing behavior through a shared atomic consume
operation. The test wait now consumes and returns all reasons in one mailbox
lock, accumulates required reasons, and rejects an expired absolute deadline
before accepting readiness. It never uses separate peek/clear operations.
The existing real-router fixtures use the same corrected test helper. Production
routing policy and capture algorithms are unchanged. No warning-driven cleanup
or Rust minimum-version change is included.

Three deterministic regression tests cover Control followed by Video at the
consume-to-park boundary, coalesced Control/Video without a wait, and Video present
when the timeout returns (which must fail). No sleeps or hardware timing assertions
are used in these regressions. The manual fixture additionally prints route_wait_us,
separating router waiting from total elapsed time and callback time since preparation.

Run the ordinary router tests, then repeat the hardware probe:

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log event_router -- --nocapture --test-threads=1
cargo test -p screen-fix-core --release --lib --features dev-log e4_gpu_notification_lifetime -- --ignored --nocapture --test-threads=1
```

Windows rerun is pending. The previous GPU/pixel evidence remains valid, but the
E4 entry gate is not closed until the corrected notification test passes.

Independent critic accepted the final four-file correction statically on
2026-12-03. The existing re-registration test still verifies absence of stale
deadlines in the consumed reasons, not in an already-cleared mailbox. Neither
author nor critic compiled or executed the changes.

## Router rerun and warning cleanup (2026-12-03)

The user reran all 11 event_router tests with dev-log: 11 passed, zero failed.
This includes the three new regressions and retained startup/re-registration
checks. The injected-panic message is expected and caught by the cleanup test.
The corrected manual GPU probe has not yet been rerun; its gate remains open.

Warning-only changes: use try_update with the exact existing orderings/closure
in Pending::offer (already used in six other places in this codebase); remove
unused mut on the test Merge binding; remove the never-constructed private
Dropped::RateLimit variant. No Rust source constructs or names that variant and
Dropped derives Serialize, not Deserialize. PNG pacing already defers a job with
None/not_before; its admission, deferral, counters and output paths are unchanged.
This does not remove a working operation or alter emitted diagnostic reasons.
No compiler warning is suppressed. No assistant compilation or execution claimed.

Independent critic accepted the complete five-file warning-cleanup slice
statically on 2026-12-03; no algorithm changes or unrelated edits were found.

## Successful entry rerun and production scheduling block (2026-12-03)

The corrected manual probe passed on the user Windows machine: four cases,
fence=1, query=S_OK/TRUE, exact pixels; callback counts 1/1/1/0 as expected.
route_wait_us was 6/0/0/0; total test time 0.08 seconds. Combined with the 11
passing router tests this closes the entry API gate, not all of E4.

The next connected implementation block replaces nested await_approval with one
pending source lease in Intake. Its original content-time +20ms bound and source,
dequeue, receipt timestamps remain unchanged. Control/epoch/geometry changes
cancel this lease before capture close/recreation; run exit drops Intake before
CaptureOwner::finish. Every loop services other completed work before revisiting
approval. Policy publication wakes the existing router. Pending GPU/readback paths
still use their original probes until the remaining E4 publishers are connected;
no blanket claim that capture is already fully event-driven is made.

Ready video delivery is checked immediately before timeline-held submission and
before each Resources::publish (direct and individually staged frames). An
approval-deferred video no longer prevents servicing the other capture work.
Sleep adjustment is inside the common delivery entry, before every timeout check,
so early timeline delivery cannot misclassify time spent suspended.

Four deterministic e4_ tests use real FramePolicy and controlled clocks: immutable
approval bound/final lookup, publication/revocation/epoch, elevated private staging,
and suspend adjustment before conversion timeout without deadline renewal.
CaptureApproval and CaptureTake timings remain; dev-log capture_approval_wait
measures pending residence until decision or cancellation, excluding take_frame.
The diagnostic span disappears entirely without the compile-time feature.

Independent critic accepted the scheduling code and four tests statically.
Windows build/runtime validation of this production block is pending; no assistant
build or test was run. Next integrate the separately reviewed GPU registration
owner, retirement during pause/reconfigure, completion events and exact deadlines,
then PNG/row/outcome notifications. Keep the existing 1/3/1 destination slots,
GPU4/RAM20 limits, and no source-completion fence before WGC return.

Independent critic accepted the final six-file scheduling/test/diagnostic/documentation
slice statically on 2026-12-03, including both dev-log branches. No acceptance
of the unimplemented GPU/PNG event migration is implied.
<<<<<<< HEAD

## Destination and PNG event integration (2026-12-03)

The user's scheduling-block run passed 127 ordinary tests, with 9 manual tests
ignored (136 total, 6.71 s). That evidence belongs to the preceding scheduling
archive. It does not validate the implementation below.

The production capture owner now connects conversion, thumbnail and still
readback to `gpu_completion::Owner`. Its five fixed slots are partitioned 1/3/1;
prepared and cancelled registrations consume their original slots. Conversion
reuses its existing fence. The callback only publishes readiness; the executor
observes the actual event, rechecks the fence after observing it, drains the
callback and completes the ticket. Service itself publishes readiness too: it may
observe another consumer's event before that consumer's callback starts. Dropping
a ticket cancels permission, not the native registration. A nonblocking Map that
is still busy arms a new one-shot destination marker without changing source time
or the original conversion/readback deadline.

Pending cancelled records acquire a lifecycle retirement deadline before parking,
including cancellation late in the current iteration. SuspendWatch adjusts that
bound once per suspend. Pause retires destinations before waiting for Resume.
Format replacement waits for old records and RAW consumers, then releases the old
GPU4/RAM20 pool before allocating its replacement. Allocation failure follows the
existing terminal failure path. Stop/error cleanup retains native registrations
and the recording lease; fault reporting precedes terminal waiting. A failed
native wait does not authorize destruction of a still-registered HANDLE.

Capture readiness polling at 1/5/10 ms and PNG queue polling at 5 ms are removed.
The existing dispatcher receives GPU, PNG, input decision/disconnection, RAW
capacity and video probe/reply notifications. Capture exposes its existing pacing,
approval, conversion, still selection, Observe, readback, format retirement and
finalization deadlines. The one-second device-health check remains a health
check. Unchanged external input/controller/encoder qualification/verifier loops
are outside this migration. The dispatcher performs no native capture, conversion,
Map, encoding, file operation or callback drain.

PNG retains one worker and its existing queue, priorities, digest registry, rate
window, file publication, privacy checks and ordered journal. The latch survives
foreign waits consuming a park token. Queue changes, cancellation, promotion,
row publication/approval/disconnection and control/policy changes wake it. Rate
waits use the oldest actual publication plus the existing window. Finalization
makes deferred jobs serviceable as well as waking the worker. Journal deadlines
use one service-time snapshot; expired obsolete deadlines are not recycled into
a busy loop. Sender disconnection and RAW capacity release precede notification.

### Validation boundary

Added deterministic tests cover latch/coalescing, row disconnect visibility and
deadline snapshots, finalization overriding rate deferral, original selection
bounds and deferred batch continuation. Manual tests exercise the production
completion owner and all five slots, cancelled tickets, actual destination pixels,
and real WGC intake/return/resize followed by destination notification. A separate
E5 matrix feeds 20 unique frames within one second at 1920x1080, 3000x2000 and
3840x2160, allows at most five further seconds, runs the actual PNG worker and
journal owner on their threads, and decodes files and checks original timestamps.

The matrix's admitted frames are synthetic. It does not instantiate the complete
CaptureOwner or prove OS privacy classification, application behavior, pause,
suspend or physical device removal. WGC handoff and resize have a separate real
OS test. The complete recorder lifecycle still requires the Windows scenarios in
the acceptance note. Neither author nor critic ran a build, formatter or test.
Runtime acceptance of this new implementation is pending; E4/E5 are not marked
hardware-validated on the strength of earlier logs.

Independent critic accepted the complete integration/test/documentation slice
statically on 2026-12-03 after correction and re-review of each reported blocker.
No author/critic compilation or execution was performed. Windows and complete
recorder lifecycle acceptance remain explicitly pending.
=======
>>>>>>> 84150ff3ad7a01d23025ad223081ed258697ef4c
