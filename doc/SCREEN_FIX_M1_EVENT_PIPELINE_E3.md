# E3 — dedicated WGC intake and return owners

Date: 2026-12-02. Implementation accepted by independent static review; user Windows validation passed (details below).
E2: the user confirmed the full library suite green with and without dev-log,
following the seven passing event-router tests. No assistant compilation or run.

## Ownership and behavior

The existing WGC setup/color fallback/recreation/texture-access operations are
retained in NativeCapture and the shared scoped texture helper. Capture is now a
facade for one WGC intake thread. Its newest() call publishes one request or takes
one completion without waiting for native dequeue/Close. Acquisition remains
requested by the existing GPU owner only after pacing and native preparation.
One mutex owns request id, pending state and completion. Pause cancels pending
work; late results fail the request-id check and return through cleanup. Resume
must issue a new request. Callback revision changes retain arrival readiness
until an actual empty dequeue; batch/permit exhaustion is not an empty observation.

Three fixed return cells correspond to the existing WGC pool's three permits.
A permit is reserved before dequeue and covers intake, newest candidate, forward
cell, GPU source access, return mailbox and active Close. Each lease is move-only.
Its Drop transfers the raw payload into that exact reserved cell; it cannot fail
with a channel Full/disconnection or allocate a fourth image slot. Empty permits
are released immediately; frame-bearing permits only after final interface release.

A return thread holds each raw payload outside catch_unwind. Before-Close unwind
enters terminal cleanup on that same thread. After-Close-entry unwind never
retries Close. HRESULT failure closes admission and reports through the existing
controller fault/stop path, including while GPU capture is paused; other leases
still drain. Raw frame final release never moves back to dispatcher or intake.
The ordinary handoff is called return_ready(), not a synchronous Close acknowledgement.

Reconfigure/Stop cancels the forward request and cell, drains all acquired leases,
then recreates/closes the native pool on intake. Caller must have returned its own
source lease before this lifecycle call. Join is performed by the capture lifecycle
owner, never the dispatcher. Callback closures contain only Arc-owned notification
state, not raw frames/pool pointers; late notifications cannot publish old pixels.
No CPU source alias escapes the existing copy scope; the original immediate copy
and Flush precede the handoff, with no added source-completion fence.

GPU4, shared RAM20, staging1, WGC3, timestamp admission, approval, color fallback,
video conversion and PNG selection/publication algorithms remain unchanged.
Approval/GPU/PNG waits are still E4 work; E3 does not claim their removal.

## Notification ledger

- FrameArrived: revision publication then intake wake and Wgc dispatcher reason.
- Item Closed: closure flag publication then the same notification route.
- Completion: request-checked forward cell publication then Wgc router reason.
- Return capacity: final raw release, permit release, then intake/router wake.
- Fatal return failure: sticky admission failure, controller fault/stop, wake.
- Cancel/reconfigure/stop: control/request state publication then intake wake.

Wgc=64 expands the packed router mask to seven bits; diagnostics use the same
shift consistently. A feature-independent unit test covers bit/stamp separation.

## Validation

Deterministic tests cover permit capacity during gated Close, independent work
and router progress before gate release, before/after-Close unwinding, producer
unwind, HRESULT fault drain, request completion, pause cancellation and stale
completion after resume. The E1 fixture additionally asserts source timestamp
monotonicity and a genuinely changed ContentSize and pool configuration on resize.
The new ignored E3 fixture exercises the production facade, intake/return/router,
checks 16 controlled client colors from independently owned images, source order,
actual changed size and completed shutdown drain. No claimed hardware result yet.

Run on Windows:

```powershell
cargo test -p screen-fix-core --release --lib
cargo test -p screen-fix-core --release --lib --features dev-log
cargo test -p screen-fix-core --release --lib --features dev-log e1_wgc_transfer_return_resize -- --ignored --nocapture --test-threads=1
cargo test -p screen-fix-core --release --lib --features dev-log e3_wgc_production_handoff_pixels_and_resize -- --ignored --nocapture --test-threads=1
```

Synthetic independent work proves application-level isolation only. Real driver
serialization and Close overlap remain hardware measurement obligations; native
calls that never return cannot be repaired by an in-process unwind shell.
E4 and E5 are not completed by these changes.

## Review and continuation

Independent critic accepted the final connected E3 slice on 2026-12-02 after
corrections to request/pause synchronization and the E1 resize readiness loop.
No confirmed remaining blocking type/ownership/lifecycle or scope findings.
The static verdict is not a Windows build, hardware run or E4/E5 completion.
The next user-run validation supplies the E3 stage-exit evidence before E4's
notification-lifetime work is integrated.

## User Windows validation received after full E3 archive

The user supplied successful results on 2026-12-02: 115 passed / 7 ignored
without dev-log; 120 passed / 8 ignored with dev-log. Both ignored WGC probes
passed (E1 transfer/resize and E3 real intake/return/router). The production E3
fixture checked 16 controlled frame colours, two sizes and drained shutdown.
E3 runtime acceptance for these cases is closed. No speedup or cross-driver
coverage is inferred. Continue with the E4 entry lifetime/API gate.

## WGC timestamp qualification correction (2026-12-03)

The 14:29 full matrix exposed three fixture failures at strict raw timestamp
assertions. These probes bypass CaptureOwner::admit_frame. They now discard raw
non-advancing frames using the existing return paths, under the same original
five-second deadline, and restart the timestamp high-water mark after recreation.
Strict ordering is required for accepted frames, not every raw WGC dequeue.
Original timestamps are retained verbatim; source/receipt, pixels, sixteen frames
and actual resize checks remain. No production code changes. The supplied log
cannot distinguish equal from backward timestamps; new rejection logs show both.
