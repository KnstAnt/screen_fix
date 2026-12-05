# Footprint Record bound correction — 2026-12-04

The user Windows build of the audit remediation archive failed with E0277: Footprint did not implement Clone, required by journal::Record. The previous static review missed this compilation blocker. No successful build of that archive is claimed.

The only Rust change adds Clone to Footprint's existing Serialize/Deserialize derives in package/revocation/incremental.rs. Its fields are Evidence (already Clone + Copy) and u64. Derived cloning copies their values with no shared mutable state or new allocation. Record's contract is preserved rather than weakened. All other Record implementations already implement Clone.

Static inspection traces replace_footprints, bounded sort/merge, block-index construction and footprint_hits/impacts. Sort keys, original/settling revisions, admission scope, support/effect bounds, count checks and affected-domain callbacks are unchanged, as are serialization and final sealed checks. This correction does not change the algorithm. It does not prove the absence of other algorithmic or compilation defects.

No new test merely mirroring derive was added: the existing Record impl itself enforces the bound at compilation. Existing incremental equivalence and live-repair fixtures remain the relevant behavioral checks. The assistant has not run compilation, typecheck, formatter, tests or Windows execution. Rebuild and run the documented Windows checks when authorized.

Base full archive SHA256: b0699d4c44ab53f78101a202c8db379f7fb615e1c6bdf210ab64ecda6a696785. Deliverables: a focused delta and corrected standalone r1 full archive.

The same independent Critic statically accepted the one-line fix and the affected algorithm chain.
