# E2 independent static review — 2026-12-02

Verdict: accepted after correction. Scope is E2 notification infrastructure and
publication hooks; E3/E4 behavior is not claimed implemented. No build/test run.

Reviewed: pipeline router, owner registration and deadline lifecycle, controller
and environment wiring, policy write/unlock notification, topology/input/video
publication hooks, existing capture-owner consumption, diagnostics and ledger.
No confirmed type, production deadlock or lost-wake defect found statically.
No image allocations/dependencies or domain algorithm replacement introduced.

Initial findings and resolution:
- Per-service logging -> bounded owner summaries; log-only timestamp/state/work
  excluded without dev-log. Publication-to-route and route-to-service separated.
- Synchronous-only checks -> three gated real dispatcher-thread scenarios added.
- Test failure could join dispatcher before releasing its gate -> ReleaseGate
  declared after Dispatcher, plus an injected-panic cleanup test. Final review
  confirmed release precedes join on unwind.

Seven tests prepared: coalescing/control, rotation within that check, absolute
one-shot/cancel/replace deadlines, post-drain publication, real before-park wake,
real deadline update/stop, real startup/re-registration, and failed-test cleanup.
(The coalescing test includes rotation; total #[test] functions is seven.)

Remaining Windows checks: library suite with dev-log disabled and enabled; build
application with dev-log. Existing E1 hardware results are user-supplied and
passed; E3 adds explicit size/distinct-frame assertions before integration.
Production WGC and GPU/PNG migration are outside this delta. Preserve existing
functional waits until their E3/E4 replacements are wired and validated.
