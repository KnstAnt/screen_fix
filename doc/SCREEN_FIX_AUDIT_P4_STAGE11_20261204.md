# P4 stage11 — incremental PNG occurrences

Status: historical stage11 checkpoint, superseded by stage12. Initial static acceptance was withdrawn for a subsequently discovered Stop deletion/inventory defect; stage12 fixes that defect and restores static acceptance of the corrected chain. This is a bounded substep, not completion of P4/A01 or runtime qualification.

Base: package1 full WIP SHA256 3bfcbbd753b6f6ccd9f803f86aac5f64933ae392ef4b6d069d9dc2ec65ecea5b. Author plus one independent Critic replaces the previous chat's tree for this continuation.

The existing PNG owner passes its committed provenance sequence. Its scalar sequence/byte cursor ingests only new complete rows, with immutable occurrence dependencies, epoch/FrameId/digest links and separate dispositions on disk. Existing history and withdrawal dispatchers select PNG candidates. New occurrences are always dirty; history preparation follows link installation. Claims preserve invalidations received during a pass. Pending readiness is aggregated in constant owner state and its disk set is read only when a required dependency becomes ready or actual pending removal requires recomputing the aggregate. A unique newly appended occurrence does not scan older pending rows.

Touched digests receive a fresh ImageDecisions reduction. Every pending/allowed ordinary occurrence and successful elevated publication protects shared bytes. Rejected ordinary evidence removes bytes only without another protector. Inventory is filtered once for the revoked batch. Live and final provenance consumers share a narrow parser that preserves the legacy elevated shape. No codec, selector, thread, dependency or wire schema changed.

The first static review found repeated pending scans and an overlapping-epoch fixture; both were corrected and reviewed again. Existing fixtures that seed provenance manually now supply an explicit committed test prefix. Authored scenarios cover shared digest withdrawal, legacy elevated protection, missing epoch, truncated suffix, actual Worker fast-save/dedup without revision change, pending histories of 10/100/1000, repeated dirty during a claim, partial link failure and invalidation before link publication. They have NOT run.

Remaining P4 work: complete linked final/sealed audit, Allowed-to-rejected late-evidence PNG regression using actual epoch dispatch, aggregate operation evidence and current algorithm/architecture/status documentation. P2 exact loss accounting analysis remains open; its aggregate semantic-loss proposal remains withdrawn. P5–P8 are not completed by this stage.

No build, typecheck, formatter, test, application or benchmark was run.
