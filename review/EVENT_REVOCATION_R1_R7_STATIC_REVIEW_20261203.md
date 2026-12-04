# Event revocation R1–R7 — final static review

Date: 2026-12-03. Author and the same independent critic reviewed the connected final
implementation. Critic verdict: **PASS for static implementation R1–R7** on immutable
`review_plan_final`. The subsequent changes only record that verdict, refresh archive
instructions/current README version and add archive inventories.

The review covered native accepted-event ownership, revision/source-bound ordinary
opening, retained in-flight provenance, disk temporal history, post-Stop lifecycle,
bounded codec reuse, exact physical fragments, shared PNG references, frozen inventory,
coherent metadata installation and final publication. No unresolved demonstrated blocker
remained. No unrelated dependency or alternate scheduler/capture pipeline was introduced.

Corrections during review included durable prefix/seal ordering and cancellation,
empty admissions, pending OS budgets at repair entry, releasing decoder/cache before
verification, avoiding an extra NV12 allocation, preserving confirmed elevated shared
digest occurrences, disk-based digest decisions, PNG orphan-counter reconciliation and
the optional PNG owner counter contract. Regression fixtures were inspected, including
the real native codec repair fixture; none were executed.

The review does not certify compilation, Windows behavior, hardware compatibility,
measured native codec memory or fault-injection results. Those require the separate
execution matrix in doc/SCREEN_FIX_EVENT_REVOCATION_ACCEPTANCE.md. Windows undelivered-event
uncertainty remains the explicitly accepted C6.2 physical limitation.

## Follow-up: compiler feedback

The user release build exposed E0282 and six E0277 sites missed by the prior static
review. The correction explicitly types the PNG IO result, converts platform errors
through existing CaptureError, and preserves that nested cause at the local repair
report boundary. The same independent critic accepted these three-file changes
statically. A successful rebuild remains unconfirmed; no tests/builds were run here.

## Follow-up: warnings after successful user build

Independent static review of review_warning_fix accepted all warning corrections.
The full normalize/source-order/reconcile/reduce/index/capture/display/final-publication
chain remains wired. Checked production functions retain cancellation and deadline checks.
Revision mismatches remain rejected by the actual disk header; negative tests remain.
Test-only convenience methods now use cfg(test), not allow(dead_code). The redundant
getter assertion was removed with its cached field; disk mismatch assertions are unchanged.
No new tests were needed for the non-algorithmic cleanup. No build/tests were executed
by either agent; the reported successful build precedes the warning cleanup.

## Follow-up: test-build correction

The same independent critic statically accepted review_test_name_fix. Both stale names
now use the production contention bound. The ordinary generation/admission expectation
was corrected under R3; payload release and privacy diagnostics assertions remain.
Only monitor/integration_tests.rs changed in Rust code. No tests/builds were run here.

## Follow-up: scheduling expectations

review_scheduling_fix was accepted by the same critic: fixtures reflect approved R2b
persistent ordinary authority while preserving real contention timeout and authority
recheck coverage. No production change, no test execution by the agents. The user log
records 184 passed/2 failed/23 ignored before this correction, not after it.

## Follow-up: E5 provisional ordinary delivery

The same critic accepted review_e5_fix statically. It checks exactly one same-admission
ordinary payload after clear with unchanged capture provenance, and retains rejection
for a different admission, unavailable video and cleared elevated permission. The output
is dropped before fixture cleanup. Adjacent E5 assertions were inspected; no additional
obsolete ordinary generation/TTL expectations were found. No production changes.
User E5 rerun remains pending; neither agent ran tests.
