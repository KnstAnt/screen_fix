# P4 stage13 — lifecycle-only snapshot refresh

Whole-P4 static review found a real stale-snapshot collision after epoch closure without new raw evidence. Both root-view lookup and reserved-builder guards now refresh on newer registration authority as well as newer raw revision. Existing finite fence retention remains. A one-shot test-only hook exercises the actual publication between lookup and reservation, alongside publication before lookup. No new production synchronization or cache invalidation rule was introduced.

Status: independently statically accepted, including whole-P4 linked review. No compilation or execution. The stage13 full WIP checkpoint supersedes stage11 and includes stage12 corrections, current docs and all package1 source. P2 and P5–P8 were still open at that checkpoint; see the final remediation result for their later disposition.
