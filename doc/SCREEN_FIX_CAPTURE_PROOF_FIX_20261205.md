# Query-bound positive capture reuse (P2 / F03)

Date: 2026-12-05. Input: accepted P1 full archive SHA-256
`7e4508e7d98c67203c09a6528417f9b47b075abbcbc706bceaa6447d03968bd7`.
Status: implemented and independently statically accepted by the point and plan
owners. Compilation/runtime qualification was not performed under the explicit
execution prohibition. See SCREEN_FIX_ALGORITHM_RESULT_20261205.md for final scope.

## Result

The existing PositiveOnly cache paths already established `permits_capture` for
the requested epoch, source and capture bounds, then the image or PNG-occurrence
caller repeated that predicate on the same returned immutable History. A small
private `ResolvedHistory` now owns that History and its optional positive query
proof. Both resident and reserved-builder paths use the same local constructor.
No package History algorithm, evidence ingestion, authority cache or publication
protocol was replaced.

Only a successful PositiveOnly predicate creates a proof. Exact and newly rebuilt
histories carry none. A negative PositiveOnly query takes the existing rebuild
path. Capture callers check current lifecycle/health before reusing a matching
proof; another epoch/source/bounds uses the original predicate, including its
invalid-domain/source/bounds errors. The wrapper has no Clone, mutable History
accessor or proof extraction. Consuming it into ordinary History discards the proof;
bundle repair and existing reference-test consumers use this route.

A proof is valid only for its immutable history/query, not for a later authority
or publication operation. New snapshots still observe the acknowledged raw prefix,
registration and ROOT checks. Failure/cancellation, withdrawal and PNG authorization
around hashing/writes/rename remain independent. Dirty and Pending results never
become success through this wrapper. Full sealed reconstruction is unchanged.

## Diagnostics and authored checks

`history_positive_query` continues to count the producer's actual predicates.
`permission_capture_query` now records only actual caller fallback predicates;
`permission_capture_reuse` records the lifecycle check and exact proof consumption,
including cancellation/error outcomes; its duration is not interval-query time. Both use the existing bounded owner timing table, only in dev-log.
No per-frame log line or new logger was added.

Authored tests use the real evidence journal/cache and cover:

- Identical-query positive reuse and mismatched bounds/epoch/source/invalid bounds.
- Cancellation injected after proof creation, current cancelled ownership,
  and Stop before consumption; reuse/fallback cancellation diagnostic outcomes.
- Accepted late exclusion after a prior positive result, repeated stable reads and
  persistent withdrawal: a newer history must still reject the old source.
- Dev-log operation counts: one interval query per PositiveOnly builder/resident
  request and per PNG occurrence; no duplicate consumer query; rebuilt/Exact
  requests retain their original fallback predicate.

Existing busy-builder Pending, reopened/pinned-history, late-event full-reference,
P1 operation-count, cancellation and native publication checks are retained. The
package History source is byte-identical to P1. Source review confirms all Ready
consumers are adapted and proof ownership does not cross the bundle interface.

No build, typecheck, formatter, test, application or benchmark was run. The user's
r8 PASS32 result is historical and does not qualify P0/P1/P2. The Windows matrix in
the plan, including both feature modes and real recording, remains required.
No numerical speedup is claimed.
