# P6 narrow verifier improvements — 2026-12-04

Independently statically accepted. `JournalScan` retains at most32 successful image checks for one closed-package pass, keyed by complete ArtifactKind under the same attempt. Expected kind/attempt are checked before cache hits; each still dimension and cursor mask relation is checked anew. Eviction reopens/revalidates. No full PNG decode or global file cache.

Gate3 exclusion lookup sorts the existing interval vector after Context/Input accumulation, stores prefix-max ends in place and performs an inclusive binary lookup. It preserves overlapping/nested intervals and nonmonotonic query order without a second attempt-sized vector. P4 separately performs one PNG inventory filter per batch.

Authored regressions exercise real Context/Input journal passes before repeated still checks, cached differing dimensions/type, missing file in a new pass,33 artifacts with32-entry eviction, and Gate3.finish against the prior linear predicate. The Critic caught and corrected missing action state and unsorted fixture inventory before acceptance. No test or compilation ran. A06 timing memory and remaining paused_at traversal are explicitly deferred in the conditional review.
