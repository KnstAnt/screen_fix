> r8 follow-up (2026-12-05): r7 user Windows matrix PASS (32 stages, no failures/skips). Buffered normalization and reuse of successfully OS-flushed evidence prefixes address measured IO costs while preserving flush/publication ordering; new race/cancellation/rollback tests and corrected PNG unavailable-age reporting. See `SCREEN_FIX_HISTORY_IO_FIX_20261205.md`. Use `screen_fix_audit_remediation_full_r8_20261205.zip`; focused history-IO delta applies to r7. r8 build and execution remain pending. Earlier notes below are historical.

> r7 follow-up (2026-12-05): synthetic history scaling and unchanged-work assertions, existing bundle phase measurements, and extended real GPU/PNG stress CSV with optional repeats. Production recording code is unchanged from r6. See `SCREEN_FIX_PERFORMANCE_TESTS_20261205.md`; use `screen_fix_audit_remediation_full_r7_20261205.zip` or the focused performance-tests delta against r6. Static review only; Windows build/test execution remains pending. Earlier notes below are historical.

> r6 follow-up (2026-12-05): bounded timing diagnostics now cover video decisions/permission/segment transfer, PNG correction and every attempt including Pending, history preparation/adoption and MFT calls. Existing CPU/GPU timing output is compacted without removing metric fields. Logger IO wait/write cost and write-failure counts are exposed. See `SCREEN_FIX_PERFORMANCE_LOGGING_20261205.md`. Use `screen_fix_audit_remediation_full_r6_20261205.zip`; delta is against r5. Independent Critic static review accepted; r6 build/tests and a new recording remain pending. Earlier notes below are historical.

> r5 follow-up (2026-12-05): remove unused private wrappers and the obsolete footprint candidate counter; compile the two test-only helpers only under cfg(test), and the operations accessor only under test/dev-log. Active ingestion, footprint dispatch, index lease lifecycle and final verification are unchanged. Use `screen_fix_audit_remediation_full_r5_20261205.zip`; see `SCREEN_FIX_WARNING_CLEANUP_20261205.md`. r4 monitor-zero correction is retained. No r5 build/test run is claimed; r4 real-recording qualification has not been supplied. Earlier notes below are historical.

> r4 follow-up (2026-12-05): r3 passed the user Windows full current test matrix (31 stages, zero failures/skips, including stress). A subsequent real recording on display ID 0 exposed a production defect: bundle identity parsing rejected valid zero-based MonitorId(0). r4 removes that incorrect restriction and adds registration/dirty-routing regression coverage. Use `screen_fix_audit_remediation_full_r4_20261205.zip`. r4 has not been built or executed locally; Windows matrix and real recording must be repeated. See `SCREEN_FIX_MONITOR_ZERO_FIX_20261205.md`. Earlier status notes below are historical.

> r3 follow-up (2026-12-05): user execution now reaches tests. Core reports 9 failures in each feature mode; recorder build and isolated native checks passed, overall matrix still FAIL. Root-cause tracing found incorrect live-repair fixture setup/expectations; r3 changes tests only and retains production r2 bytes. Use `screen_fix_audit_remediation_full_r3_20261205.zip`; see `SCREEN_FIX_RUNTIME_FIXTURES_20261205.md`. Repeat execution remains pending.

> r2 follow-up (2026-12-05): the user log confirms recorder build success, but core tests fail to compile at eight ProbeError unwrap calls. These test-only calls are corrected; no successful core run is claimed. Use `screen_fix_audit_remediation_full_r2_20261205.zip`; see `SCREEN_FIX_TEST_BUILD_FIX_20261205.md`.

> Build correction: the user's Windows compilation failed with E0277 (missing Footprint: Clone). The r1 source adds the required derive only; see `SCREEN_FIX_FOOTPRINT_CLONE_FIX_20261204.md`. Previous static acceptance was not successful compilation. Rebuild/Windows qualification remains unconfirmed. Use `screen_fix_audit_remediation_full_r1_20261204.zip`.

# Audit remediation handoff — 2026-12-04

## Current state

The requested plan has source implementations for mandatory A01/A02/A05/A07. A09/A10/A11 are improved in the agreed narrow scope; A03/A06/A08 and remaining A10 pause traversal have explicit reviewed deferrals. A04 remains excluded. The independent single Critic accepted P2, whole P4 after stage13, P6 and the cumulative P8 source diff. P8 source and documentation are statically accepted; archive integrity is checked separately. No build, typecheck, formatter, test, application or benchmark has run for this remediation.

Read `SCREEN_FIX_AUDIT_REMEDIATION_RESULT_20261204.md` for the complete matrix, exact remaining checks and original baseline SHA. Final standalone delivery name: `screen_fix_audit_remediation_full_20261204.zip`. Use that full archive, not an earlier WIP or overlapping delta chain. A cumulative delta against the original audit baseline and focused P2/P6 deltas accompany it. `FULL_ARCHIVE_SHA256.txt` inventories workspace contents.

## Work retained and new corrections

Continuation began from package1 full SHA256 `3bfcbbd753b6f6ccd9f803f86aac5f64933ae392ef4b6d069d9dc2ec65ecea5b`, Library `libfile_4225f73e13288191b2047a926c953be8`. Earlier P1 diagnostic and P3 reservation work was retained. The current author and one Critic completed PNG suffix/dependency routing, pending readiness, operation counters and whole sealed-reference review.

Stage11 alone is superseded: stage12 reconciles actual PNG deletion with inventory even on Stop; stage13 refreshes stale snapshots on lifecycle registration as well as raw revision, including the reservation race. Their fixtures are authored/unrun. Recoverable stage13 full WIP was saved as `libfile_0ab6a07c477881919485897855a1072e`; final delivery supersedes it and adds P2/P6 plus final docs.

P2's aggregate wire proposal is withdrawn and replaced by exact upstream batch deferral. No approval is pending. One UIA worker leaves the next batch in fixed native slots/counters until pending TextEdit gaps flush, and rechecks before replacing a subscription. At most13 pending loss runs; existing positions/causes/wire/transport failures remain. See P2 design for scope and lifetime proof and the required real-Grant Windows scenario.

P6 caches32 successful PNG results per JournalScan with row/type/dimension checks retained, and indexes overlap queries in-place by sorted prefix-max ends. P4 already batches PNG inventory filtering and shares narrow live/final provenance parsing. The read-only verifier still retains total timing in RAM (A06 deferred); native repair byte copies remain (A08 deferred). No measured improvement or complete PNG decode is claimed.

## Next action

The next engineering work is separately authorized Windows compilation/regression/native qualification, with exact commands in the result document. Preserve existing code, no automatic tree or replacement architecture. Do not equate static acceptance or old user-run PASS with executed success for this snapshot. Any failure must preserve typed causes and current package evidence; do not weaken sealed final verification to make tests pass.
