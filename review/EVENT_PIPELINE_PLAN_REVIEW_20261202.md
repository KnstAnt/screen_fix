# Event pipeline plan review

Status: final v2 accepted by the independent critic, static review, 2026-12-02.
Scope: SCREEN_FIX_M1_EVENT_PIPELINE_PLAN.md and its references from the existing
architecture/shared-buffer plan. No production source edits, builds or test runs.

The review checked event-driven scheduling, reuse, lease ownership, bounded
mailboxes/permits, GPU4/shared-RAM20, temporal/privacy contracts, generation barriers,
exactly-once return, notification coverage, deadline semantics and integrated tests.

Resolved findings:
- E1 explicitly blocks dependent production lease splitting (E3) until required
  API safety evidence is available, including hardware validation when necessary.
- Newest acquisition is bounded by available permits; readiness remains pending
  until actual empty dequeue with a concurrent-notification revision check.

This accepts the plan and work order, not an already implemented or hardware-proven
architecture. Copy/Signal failure cleanup and WGC concurrent-close preconditions
are explicit E1 obligations. Independent E2 preparation may proceed without
pretending those dependent obligations are closed.
