# Late-evidence and committed-metadata regression contracts

Base: `screen_fix_algorithm_final_full_20261205.zip`, SHA-256
`7b1d22b7555c457862cb38c8e8676334a66117c4759c835c5aaaf3b6b9973d12`.
Only regression tests and this report change. Production algorithms remain unchanged.
No compilation, typecheck, formatter, test, application or benchmark was executed.

## Late evidence: distinguish refinement from withdrawal

The algorithms addendum's live-repair contract retains every raw observation and
reconciles by source time; it does not use receipt order to infer the forbidden
interval. SPEC C6.3 preserves allowed tails after delayed events and requires final
temporal repair. `reconcile::State` accepts the earliest qualifying observation
for an isolated transition when its continuous ordinary grant covers the transition.
An absent snapshot permission is Unknown, not a proven Forbidden state.

The former failing fixture had allowed reads at 0 and 100, a transition at source
10 delivered at 200, an Unknown read at 210, and a new allowed grant at 300. The
read at 100 has grant [0,100]; it settles the source-10 transition as Allowed.
The Unknown read at 210 cannot retrospectively invalidate capture time 20. The
old assertion expecting denial therefore contradicted the evidence it supplied.

That scenario is retained as `late_event_settled_by_an_accepted_read_keeps_capture_allowed`.
The negative regression keeps the prior positive permission queries, but places
the late transition at source 110 and capture at 120, after the last allowed read
at 100. The first subsequent read at 210 is Unknown, blocking that inference;
the new grant starts at 300 and cannot cover 120. Both scenarios use the same
existing journal/Handle/reconciliation path. They assert the new decision and
withdrawal marker, then append a stable read and query fresh and reused frame IDs.
The negative result must not resurrect; the positive scenario must not invent a
withdrawal. After closing the epoch and sealing raw evidence, both assert the
expected decision directly against the complete reference index, the live index,
and equality of the complete live/reference runs, not merely the selected point.

## Catalog loss: validate required disk data, retain valid owned metadata

ALG's P3a resident metadata section expressly permits a matching ROOT/raw revision/
registration/clock/epoch descriptor to bypass Head-file reads. The P3a report
states the same. No requirement was found to continuously monitor externally
modified cache metadata at every warm query. The private cache is not an edit
interface or the authoritative raw evidence. A valid owned descriptor can serve
its unchanged observation while the actual interval reader remains checked.
This does not certify external disk corruption as harmless or bypass final
complete sealed verification (ALG live repair, SPEC C6 finalization).

Users should not lose valid recording work solely because unchanged metadata is
not reread. When the application actually needs disk metadata, it must report
unreadable/inconsistent data instead of issuing permission, treating it as a
privacy withdrawal, or silently reconstructing missing committed state. SPEC A2
requires an explicit failed/incomplete result when required data cannot be produced;
automatic damaged-file recovery is outside M1. The existing PNG permission consumer maps the error to live.failure and a failed
outcome, rather than ApprovalSuppressed; this change adds no recovery or polling
behavior. The fixture checks the permission boundary, not the UI/report path.

Tests now separate those boundaries:

- A matching resident request still answers from owned metadata after catalog/Head
  removal, and real counters prove zero new Head reads and an actual resident hit.
- Three independent owners exercise a half catalog record removed (8 bytes), a
  complete committed record removed (16 bytes), and a missing selected Head.
  Each first evicts and successfully reopens healthy data without rebuilding the
  index. It then damages the file, evicts again through the existing helper, and
  calls the actual image-permission entry. This must return an error, must not
  create a temporal withdrawal, and must not hide corruption by rebuilding.
  Read counters prove each fault reached the disk path. Independent fixtures
  prevent a prior failure from making a later case pass spuriously.

Only source tracing and comparison with the published base were performed.
The supplied Windows log established the old assertions failed; it does not
establish that these authored corrections have executed successfully.
