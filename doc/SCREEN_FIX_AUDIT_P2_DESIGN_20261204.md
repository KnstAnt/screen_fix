# P2 — bounded exact elevated loss accounting

2026-12-04. Design and implementation statically accepted by the independent Critic. No build, typecheck, formatter, test, application or benchmark has run. The earlier aggregate wire proposal is withdrawn; no user decision is pending and no wire semantics changed.

## Actual storage and lifetime

The context lane has 1,024 Item slots. Its separate pending `State::lost` previously used an unbounded VecDeque: only the latest gap of the same producer and same cause could merge. Pending gap Items contain numeric metadata, an Arc to an already owned Grant, no captured text and no Delivery. The enum Item still occupies its full compiled layout, and VecDeque has allocation capacity overhead. Memory is `capacity(State.lost) × size_of::<Item>()` plus the fixed queue and shared retained objects; no invented byte measurement or Rust layout is claimed.

Only TextEdit alternates causes in this outbox. Notices, NativeRead, Automation and Ime generate Overflow. The callback-side UIA queue already has four fixed text slots and five per-cause LossCounters. One sole UIA worker can take at most five loss entries and four retained commits per drain. Previously it could repeat drains while transport remained full, assigning more exact position runs indefinitely. The 4 ms receive timeout is not a rate limit when jobs are immediately ready. The 500 ms essential-progress watchdog is an independent failure rule, not a hard bound on entries allocated before it fires.

## Reuse-first implementation

`Outbox::commits_ready` uses the existing short state mutex, exact-visit selection and nonblocking flush. It permits another UIA batch only when no TextEdit gaps remain pending. A canceled exact visit bypasses through the existing discard path; ordinary stale focus/revision does not bypass the gate while the visit is still eligible.

`Worker::commits` gates before either `take_loss` or `take`, leaving callbacks free to use the existing bounded counters/slots. A replacing focus read calls commits, then checks again: that drain can itself create pending gaps. While pressure remains it returns the existing optional Unavailable outcome before drop/clear/rearm, retaining the old subscription and binding. There is no blocking native callback, extra queue, disk spill, worker, wire version or pressure-triggered fatal error.

Assigned producer positions, causes, contiguous-run merge, nonmonotonic min/max QPC accounting and gap-before-later-data/progress ordering are unchanged. Transport disconnection, authorization cancellation and existing progress/lifetime failures retain their meanings. Callback storage keeps its existing counter arithmetic and time-bound semantics; this change does not claim a new precision or overflow guarantee for those preexisting counters.

## Fixed bound proof

Before a batch, TextEdit pending is empty. The sole worker can generate at most five gaps from reason counters and four from commits (stale, too-long or outbound overflow). Flush can remove these; it cannot increase their count. A subsequent batch cannot start while any TextEdit run remains. Each other producer contributes at most one pending Overflow run: it cannot publish later retained evidence ahead of pending losses, and same-producer Overflow extends the latest run. Thus at most `5 + 4 + 4 = 13` pending Items exist. VecDeque may round capacity upward, but growth is bounded by that fixed maximum, not recording duration or offered count.

Delivery::gate may turn an already queued stale Commit into a singleton Stale gap in the same Item. It does not append another pending run. Exact canceled visit selection cannot reset a newer visit's state; the existing eligibility check precedes any reset. The bound assumes the actual sole TextEdit producer/cause call graph, checked by the Critic; future producers must preserve it.

## Validation and pending Windows qualification

Authored fixtures exercise actual Handler.store and Queue with 10/100/10000 offers while drain is withheld: fixed four occupied slots/five counters, every cause count, backwards receipt order/min/max and refill after drain. They have not run. They validate upstream accumulation, not the complete native Grant/transport chain.

Required Windows scenario: create a real active Grant, fill the context lane, offer alternating callback causes and commits, attempt a focus replacement while pending, drain/refill, cancel old visit and establish a new visit, then Stop. Verify ≤13 pending entries, exact assigned per-producer sequence/cause/count/bounds, no premature subscription replacement, no cross-visit rebinding, and unchanged transport/progress failures. Use existing runtime diagnostics and test infrastructure; no fake Grant or new production representation was introduced merely for a synthetic test.
