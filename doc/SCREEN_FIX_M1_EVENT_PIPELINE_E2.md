# E2 — event routing and publication hooks

Scope: revision 2 of SCREEN_FIX_M1_EVENT_PIPELINE_PLAN.md, E2 only.
Status: implemented and accepted by independent static review on 2026-12-02.
Initial Windows tests exposed a test-gate synchronization defect. After its
correction, the user confirmed all seven router tests and the full library suite
in both feature configurations green (2026-12-02). E2 is closed. No production WGC ownership split is part of E2.

## Implementation boundary

pipeline.rs owns a readiness router thread, not selection or image work. Storage
is fixed by the configured monitor list: one coalescing mailbox, owner registration
and optional absolute deadline per monitor. Publications use an atomic reason mask
and the existing Rust Thread::unpark token mechanism; a token published before
park is retained. The dispatcher has no captured frames, GPU calls, PNG work or IO.
A round rotates its starting monitor and visits each configured slot once.

Existing capture owners register themselves and consume their readiness at the
start of the old service loop. Their domain state, incoming channels, timing and
selection logic stay authoritative. Registration forces an initial state reread.
There is at most one outstanding mailbox wake per monitor; multiple reasons merge.
Control uses its own reason bit, never an image queue slot. Deadlines are absolute,
replaceable/cancellable and consumed once when reached; capture pacing uses this
mechanism without deleting the old waits on unconverted paths.

The dispatcher rechecks publications before sleeping; publication after that check
unparks its retained token. Deadline changes and stop also unpark it. Owner removal
clears only that owner's mailbox/deadline. The recording worker retains dispatcher
lifetime until nested owners have finished. Environment startup still precedes
recording startup. No dependency or extra raw image allocation was introduced.

## Publication ledger

| Source | Concrete publication site | Consumer / scope |
| --- | --- | --- |
| Stop latch | controller/lifecycle.rs::latch_stop, after atomic latch | Dispatcher -> capture owners |
| Start/pause/resume/stop boundaries | controller/transitions.rs, after releasing facts lock | Dispatcher -> capture owners; old condvar retained |
| Input/video pause-prefix progress | controller/worker.rs, after releasing facts lock | Capture owners plus existing controller wake |
| Suspend/resume, desktop/session events | controller/environment.rs, after authoritative atomic state | Dispatcher -> capture owners; existing environment logic retained |
| Approval/revocation and completed policy write | context/frame_policy.rs::PolicyWrite::drop, unlock before publication | Capture owners; early-return transactions also notify contention completion |
| Topology snapshot and route revision | display/topology.rs, after snapshot/route publication | Capture owners; OS survey polling is unchanged/outside this migration |
| Input/provisional/save/rest/activity/certification | stills::Requests methods, after channel/atomic publication | Capture owners; old direct unpark remains until E4 pending-state integration |
| Video timeline and format replies | video.rs, after publishing timeline/reply | Capture owners; existing video algorithm untouched |
| Pacing deadline | monitor.rs::CaptureOwner::run -> pipeline Owner deadline | One-shot dispatcher wake; old GPU-dependent waits retained |
| FrameArrived, item closure and frame return | Existing WGC paths | E3 dedicated-owner routing pending |
| GPU/thumbnail/still completion, PNG policy/outcomes, RAM/native capacity | Existing paths | E4 routing and full polling removal pending |
| Startup admission-check internals, other controller-only facts | Existing controller/condvar protocol | Not replaced; no claim that all controller loops are event-only |

## Validation and continuation

No builds/tests have been run by the assistant. Seven tests cover coalescing with
control preserved, monitor rotation, deadline replacement/cancellation/one-shot
expiry and three real dispatcher-thread scenarios. Test-only gates control the
publication-between-drain-and-park interleaving, deadline replacement before sleep,
and startup/unregister/re-register. No sleep-based synchronization is used: waits
have a single test-failure deadline. Shutdown wakes an idle dispatcher. A separate injected-panic test verifies that
the test gate is released before dispatcher join during unwinding.

With dev-log, notifications atomically carry their first publication time with
coalesced bits. Owner summaries distinguish publish_route_max_us from
route_service_max_us, and report serviced count/reasons/monitor. First sample,
at most one summary per second, and final pending summary on owner destruction.
Dispatcher never writes logs. Diagnostic timestamps/aggregates and their work are
compiled out without dev-log; the existing absolute pacing deadline is functional.

Run on Windows in both feature configurations:

```powershell
cargo test -p screen-fix-core --release --lib
cargo test -p screen-fix-core --release --lib --features dev-log
```

To isolate the seven new checks use the `event_router` filter before `--`.
The ignored E1 hardware tests remain separate. Existing direct fixture tests do
not prove the future E3/E4 pipeline integration.

User-supplied E1 results (2026-12-02): GPU completion probe passed all three modes
(Fence 4462 us, omitted Signal 130 us, omitted registration 104 us), each with
QUERY_EVENT S_OK/TRUE. The WGC probe returned 16 frames over two generations,
max outstanding 3, Close 36–540 us; timestamps increased and printed digests were
distinct. The test reported owned-destination stability after return. Omission
modes are not actual failed driver HRESULTs. Explicit changed-size assertions
remain the planned E3 entry-test strengthening; no assertion is inferred as run.

Next: E3 fixture strengthening and ownership transfer, tracked in the plan. E4 must consume pending approval
and destination readiness through events before removing those polling waits.

## Windows test-gate correction (2026-12-02)

The initial run failed `event_router_real_publish_between_drain_and_park` and
`event_router_real_deadline_change_before_sleep_and_stop`, and hung in
`event_router_gate_releases_before_join_on_test_panic`. Its printed
`injected test failure before gate release` panic is deliberate and caught;
success requires the subsequent `ok` after dispatcher teardown completes.

The test-only blocking channel receive used the same thread park token as the
production wait. It could consume notification/stop wakeups before the actual
park. Replace only that gate receive with a durable Mutex<bool>/Condvar predicate;
arrival uses nonblocking try_send into its single-use, capacity-one channel.
Release remains idempotent and runs before Dispatcher destruction on unwind.
No extra production wake or post-hook check masks the tested race. No production
routing, capture, encoding or persistence behavior is changed.

The required rerun succeeded: seven router tests passed in 0.02 s, then the user
confirmed both full-suite configurations green. E3's E2 dependency is resolved.
