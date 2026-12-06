# Historical ordinary frame approval refresh review (2026-12-03)

> Historical incident analysis, not current ordinary media admission policy.
> The later accepted SPEC A7.8 and ALG §13.14 supersede this document's ordinary
> 50-ms expiry/generation-reset descriptions and the old boundary-test expectations.
> Ordinary approval does not expire through observation age alone. Elevated
> visit/certificate freshness and all explicit invalidation rules remain in force.
> The old evidence below is retained to explain that incident, not to restore its policy.

## Authority at the reviewed checkpoint

The original PDF PRIV-1/PRIV-2 specifies approved processes and response to an
unapproved foreground, lock/desktop changes and sleep. PRIV-2 gives a 200 ms target
for response and holding evidence. It does not prescribe a 50 ms foreground
observation TTL or a new approval generation solely because that TTL elapsed.
The 50 ms cursor polling requirement in CTX-3 is a different mechanism.

The project specification addendum A7.8 explicitly says an ordinary approval is
per process incarnation, preserves generation/since across top-level windows of
that process, and starts a new generation or clears approval after a stale
observation (among other reasons). Thus resetting stale approval is documented
project policy, not a new inference from the PDF. The numeric MAX_AGE_US=50_000
in context/frame_policy.rs is an implementation choice, not a PDF requirement.
This review records provenance; it neither changes that policy nor retroactively
claims an explicit user decision on the numeric threshold.

## Mechanism at the reviewed checkpoint and observed incident

Context::poll runs on the input/context owner. It drains notices, reads foreground,
checks interruption evidence, then publishes frame approval. Ordinary publication
continues the current generation only for the same process, admission epoch,
non-interrupted ordinary approval and an observation gap in [0, 50_000] us.
Otherwise a new generation begins at the new observation. The rest of context
poll (hung/routing/window/cursor/queries) and other work on that owner delay the
next refresh. There is no independent renewal thread guaranteeing a 50 ms period.

In the supplied attempt the new approval at 23.526218 s has same_process=true and
interrupted=false, unchanged admission and ordinary source. The code points to a
stale observation as the remaining transition condition. This does not establish
whether time was spent in foreground reads, later context work, other owner work
or scheduling. The former log cannot distinguish those causes. New before/seen
selection belongs to the new generation, which can have no preceding frame yet;
old next/settled requests cannot simply cross that boundary.

The implementation is conservative about uncertain foreground continuity. Its
short refresh tolerance can nevertheless fragment ordinary same-process work.
Blindly increasing the TTL or retaining approval indefinitely would change safety
assumptions. First measure the source of the refresh gap; then consider isolating
cheap foreground certification from slower context enrichment while preserving
notice-loss, process/desktop changes and revocation semantics. That redesign is
outside this diagnostic delta.

## Added dev-log evidence

- approval_transition records old generation/since/observed time, signed observation
  gap, maximum age and independent transition predicates. It distinguishes missing
  previous approval, process/epoch change, interruption, elevated scope and staleness.
- approval_notice names the first interruption witness examined by the unchanged
  short-circuit logic: desktop switch, absent approved foreground, unreadable notice
  window, other process or mismatched thread. Lost notices remain a separate count.
- approval_refresh records context-poll sequence, completeness, actual stage times,
  previous post-publication tail, time outside context polling and policy-return gap. The latter is measured after
  FramePolicy::publish returns (including its logging); observation_delta_us in the
  transition record is the exact session-clock gap used by the freshness decision.
  Diagnostic file writes for the transition occur after releasing the policy lock.
  Stages cover health, notice draining, foreground read, notice validation, policy
  publication, hung detection, routes, foreground sweep, busy/caret, notice rows,
  trailing locations, pointer query, cursor sample, IME/queries and final tail.
  Partial returns emit the last completed stage plus unmeasured tail. Outside-poll
  time includes other owner work, waits and scheduling; it is not labelled CPU time.
- Fast polls do not emit per-poll rows. Repeated slow polls each emit a full row;
  this is not a fixed per-second log bound, and dev-log adds IO/timing overhead. Full rows are emitted for polls >=5 ms,
  publication gaps >=40 ms, interruption or partial return. These are diagnostic
  thresholds, not new authorization limits. State and instrumentation compile only
  with dev-log. No extra native reads, refresh calls or waits are introduced.

Existing approval decisions and the 50 ms bound are unchanged. Tests cover the
inclusive 50 ms continuation / 50 ms + 1 us replacement boundary and logging of a
partial poll. Author/critic validation is static; Windows execution is pending.
