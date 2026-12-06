# Large-frame stress matrix review — 2026-12-02

Scope: test-only generalization of burst_acceptance.rs, new stress.rs and manual
stress instructions. No production code, existing timing policy, PDF or features
changed. Previous 103 tests passed on the user's Windows machine before this edit.

Independent critic found one compile blocker: formatting SlotOutcome using Debug,
which it does not implement. Fixed with existing serde serialization in test code.
Other checked areas: separate PNG worker, capture ownership, bounded audit lifetime,
source missed-slot accounting without replay, terminal outcome/file accounting,
old 64x48 tests preserved, documented measurement limitations.

Static review only. The new test has not been built or executed by the assistant.
Manual Windows compilation/run is required. Existing --include-ignored commands
will also run this stress matrix; use its name filter to run it separately.
