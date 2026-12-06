# Unused-code warning cleanup — 2026-12-05

## Scope

The user supplied seven dead-code warning groups from screen-fix-core. All references were searched across the project before editing. No allow(dead_code) suppression was added. Changes are limited to incremental.rs, index.rs and domains.rs plus delivery documentation.

| Warning | Change | Existing active path retained |
| --- | --- | --- |
| Operations.footprint_candidates_read / Store.footprint_impacts | Remove uncalled duplicate query and its counter | cache Builder ingestion uses incremental::footprint_hits; returned candidate count is accumulated in Builder counters |
| Store.advance | cfg(test): existing test wrapper retained with unchanged body | Production calls advance_with with atomic authority preparation |
| ArtifactLease.new / Validated.reopen / Index.validated | Remove uncalled wrapper chain | new_deferred, reopen_with_lease, validated_with_lease retain shared ownership and deferred retirement |
| Validated.retire | Remove unused forwarding wrapper | Cache retires ArtifactLease directly |
| Index.same_runs | cfg(test): full comparison remains available to tests | same_within remains in production for affected-domain comparisons |
| Domains.snapshot | Remove uncalled single-domain builder | LiveEditor/live_find/live_affected for live state; Domains.build for complete final lifecycle verification |

Store.operations is additionally guarded by cfg(any(test, feature = "dev-log")), matching all its callers and preventing an accessor warning in builds without dev-log. Counter accumulation remains unchanged. The removed counter was only written by the removed unused method; actual footprint-candidate diagnostics remain in the cache's separate counter. Debug output no longer contains that unused zero field; no serialized package format changes.

## Algorithm preservation

No active function body is modified. Evidence ingestion, transactional root publication, footprint hits, index construction and reads, lease retirement, live epoch edits, ownership transfer, PNG correction and final verification retain their r4 implementation. Test helper bodies and all tests remain unchanged. The r4 MonitorId(0) correction and regression are included.

The prior r3 full Windows matrix passed, but that is not r5 validation and it missed the subsequent monitor-zero bug. Source/reference and archive checks are static only. No local build, typecheck, formatter, test, application or benchmark was run. Windows builds with and without dev-log and the existing test matrix must confirm the cleanup; real capture on display 0 remains to be confirmed after r4/r5.

## Delivery

Full archive: screen_fix_audit_remediation_full_r5_20261205.zip.
Focused delta against r4: screen_fix_warning_cleanup_delta_20261205.zip.
Archive CRC, member bytes and SHA-256 inventory are checked. Delta contains exactly the three source files above and documentation/inventory updates; no source files are removed from the project.
