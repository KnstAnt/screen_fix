# Full-resolution peak extension — 2026-12-02

Scope: stress.rs and stress-test documentation only. Existing production code,
PDF, pacing and earlier acceptance tests are unchanged.

Each resolution/base-frequency variant now has a fresh peak pipeline: 20 frames
within one second, then at most five additional seconds to complete all writes.
Assertions cover source misses, source deadline, generated/saved/dropped counts,
remaining expectations, existing source/receipt timestamp checks and PNG inventory.
PNG worker runs concurrently, with the original pacing policy.

Independent critic accepted the code statically, with no blockers. Documentation
was clarified per review: 2580 frames/90 seconds describe sustained runs only;
the combined matrix has 18 runs and 2760 scheduled frames. Only sustained overload
may drop frames. No compilation or execution was performed by the assistant.
