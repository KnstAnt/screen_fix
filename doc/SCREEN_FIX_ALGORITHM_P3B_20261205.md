# P3b — create snapshot work only when needed

Status: implemented and statically accepted by the point and plan owners.
No compilation, formatter, test, application or benchmark has been run; these
operations are explicitly prohibited. Runtime timings are not claimed.
Base: accepted P3a full archive, SHA-256
`ce4832f581d2acfc21aec035747b1bc6302995ca75b2e7987c78c37c05904f3f`.
The saved P3b WIP is incorporated, not an additional patch to apply afterward.

## Transition and ownership

The existing Snapshot still reserves a unique number/path and owns its media lease,
finite fence, clock, registration generation and acknowledged raw prefix. Its
constructor does not create an unused private directory. The only production path
consumer is PNG occurrence reduction: it calls `prepare_directory` immediately
before creating the existing image-decisions and image-deleted stores. History
lookup, refresh, permission and bundle correction never use snapshot-local files.
No new filesystem abstraction, cache, dependency or owner is introduced.

The Snapshot records ownership only after `create_dir` succeeds. Collision and
other create errors leave it unowned, so Drop cannot remove a foreign directory.
Cancellation is checked before and after preparation. Cancellation after creation
keeps ownership and the existing ordinary error cleanup. Store locals drop before
the Snapshot. Stop-sensitive work retains the previous deferred cleanup policy;
unused paths require no cleanup at all. The media lease still covers the Snapshot
lifetime. No disk IO occurs under a common mutex.

Permission and history freshness, late corrections, raw durability, pinned index
leases, PNG deletion/inventory ordering and complete sealed verification are
unchanged. The directory is transient reduction work, not an authority artifact.

## Operation accounting and authored checks

`history_snapshot_directory` observes create attempts and their result/duration.
It is absent for read-only work. The test-only `snapshot_directories` counts
successful creations, including a creation subsequently cancelled; repeated
preparation of the same owned Snapshot does not increment it. These definitions
deliberately differ on failed creation. The existing history stress fixture now
reports `warm_snapshot_directories` and asserts zero alongside P3a's independent
Head/Epoch metadata counters. No wall-clock speedup is inferred from this assertion.

Authored regressions cover permission/history with no directory, unique reserved
numbers, Stop without materialization, collision preserving foreign content,
idempotent preparation, cancellation and partial ImageDecisions cleanup, an actual
occurrence reduction failure, successful reduction cleanup, and the dev-log create
event. The existing Stop-transfer test now materializes actual work explicitly;
its deferred-cleanup requirement is preserved rather than removed. Tests are not
executed. Historical r8 results do not qualify this source.

P4–P7 were outside this stage delivery. Their final disposition is recorded in
SCREEN_FIX_ALGORITHM_RESULT_20261205.md; this document preserves the P3b scope.
