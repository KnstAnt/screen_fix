> r8 follow-up (2026-12-05): r7 user Windows matrix PASS (32 stages, no failures/skips). Buffered normalization and reuse of successfully OS-flushed evidence prefixes address measured IO costs while preserving flush/publication ordering; new race/cancellation/rollback tests and corrected PNG unavailable-age reporting. See `SCREEN_FIX_HISTORY_IO_FIX_20261205.md`. Use `screen_fix_audit_remediation_full_r8_20261205.zip`; focused history-IO delta applies to r7. r8 build and execution remain pending. Earlier notes below are historical.

> r7 follow-up (2026-12-05): synthetic history scaling and unchanged-work assertions, existing bundle phase measurements, and extended real GPU/PNG stress CSV with optional repeats. Production recording code is unchanged from r6. See `SCREEN_FIX_PERFORMANCE_TESTS_20261205.md`; use `screen_fix_audit_remediation_full_r7_20261205.zip` or the focused performance-tests delta against r6. Static review only; Windows build/test execution remains pending. Earlier notes below are historical.

> r6 follow-up (2026-12-05): bounded timing diagnostics now cover video decisions/permission/segment transfer, PNG correction and every attempt including Pending, history preparation/adoption and MFT calls. Existing CPU/GPU timing output is compacted without removing metric fields. Logger IO wait/write cost and write-failure counts are exposed. See `SCREEN_FIX_PERFORMANCE_LOGGING_20261205.md`. Use `screen_fix_audit_remediation_full_r6_20261205.zip`; delta is against r5. Independent Critic static review accepted; r6 build/tests and a new recording remain pending. Earlier notes below are historical.

> r5 follow-up (2026-12-05): remove unused private wrappers and the obsolete footprint candidate counter; compile the two test-only helpers only under cfg(test), and the operations accessor only under test/dev-log. Active ingestion, footprint dispatch, index lease lifecycle and final verification are unchanged. Use `screen_fix_audit_remediation_full_r5_20261205.zip`; see `SCREEN_FIX_WARNING_CLEANUP_20261205.md`. r4 monitor-zero correction is retained. No r5 build/test run is claimed; r4 real-recording qualification has not been supplied. Earlier notes below are historical.

> r4 follow-up (2026-12-05): r3 passed the user Windows full current test matrix (31 stages, zero failures/skips, including stress). A subsequent real recording on display ID 0 exposed a production defect: bundle identity parsing rejected valid zero-based MonitorId(0). r4 removes that incorrect restriction and adds registration/dirty-routing regression coverage. Use `screen_fix_audit_remediation_full_r4_20261205.zip`. r4 has not been built or executed locally; Windows matrix and real recording must be repeated. See `SCREEN_FIX_MONITOR_ZERO_FIX_20261205.md`. Earlier status notes below are historical.

> r3 follow-up (2026-12-05): user execution now reaches tests. Core reports 9 failures in each feature mode; recorder build and isolated native checks passed, overall matrix still FAIL. Root-cause tracing found incorrect live-repair fixture setup/expectations; r3 changes tests only and retains production r2 bytes. Use `screen_fix_audit_remediation_full_r3_20261205.zip`; see `SCREEN_FIX_RUNTIME_FIXTURES_20261205.md`. Repeat execution remains pending.

> r2 follow-up (2026-12-05): the user log confirms recorder build success, but core tests fail to compile at eight ProbeError unwrap calls. These test-only calls are corrected; no successful core run is claimed. Use `screen_fix_audit_remediation_full_r2_20261205.zip`; see `SCREEN_FIX_TEST_BUILD_FIX_20261205.md`.

> Build correction: the user's Windows compilation failed with E0277 (missing Footprint: Clone). The r1 source adds the required derive only; see `SCREEN_FIX_FOOTPRINT_CLONE_FIX_20261204.md`. Previous static acceptance was not successful compilation. Rebuild/Windows qualification remains unconfirmed. Use `screen_fix_audit_remediation_full_r1_20261204.zip`.

# Audit remediation result — 2026-12-04

Status: individual slices, conditional dispositions and cumulative P8 source review statically accepted; P8 source and documentation statically accepted; archive integrity checked separately. No build, typecheck, formatter, test, application or benchmark has run for these changes. The previous Windows PASS qualifies an older snapshot only.

## Disposition of every finding

| Audit | Result | Remaining qualification |
|---|---|---|
| A01 | Implemented: incremental accepted suffix/source ordering/reconciliation, shared bounded immutable indices, affected video/PNG dependencies, retained pending readiness | Authored operation/equivalence/race fixtures unrun; native measurements pending |
| A02 | Implemented: private writer reservation and disk preparation outside observer mutex, atomic READY/epoch commit and drained closure | Delayed storage, concurrent monitors and Stop race execution pending |
| A03 | Existing bounded source cache and fast predicate retained; P4 improves fallback reuse | Further miss-path IO removal deferred: withdrawal publication/order and native ownership |
| A04 | Excluded, unchanged | Header/inventory validation does not certify complete PNG decoding |
| A05 | Implemented: defer next UIA batch in fixed upstream slots/counters, ≤13 pending exact loss runs, no wire change or fatal overflow | Real Grant/focus/visit/Stop pressure scenario pending |
| A06 | Analysed and deferred | Full verifier still holds O(total samples) timing; safe external spool needs separate ownership/cleanup design |
| A07 | Implemented: bounded typed technical causes/ErrorKind/native details preserved through diagnostics | Conversion/report/UI authored checks and runtime confirmation pending |
| A08 | Analysed and deferred | Real decode-to-Arc and Arc-to-MF copies preserve native lifetime; Arc clones do not copy pixels |
| A09 | Implemented: 32-entry successful PNG result cache per JournalScan, preserving row/type/mask checks | Repetition, eviction and missing-asset fixtures unrun |
| A10 | Implemented: binary exclusion lookup with prefix maxima and one PNG inventory filter per batch | `paused_at` traversal retained with explicit rationale; no speedup claimed |
| A11 | Implemented: narrow shared live/final image provenance parser | Legacy/current/malformed/pending/shared-digest scenarios authored/unrun |

Mandatory A01/A02/A05/A07 outcomes have source implementations. Conditional deferrals do not count as fixes. See P2 design, P4 design and the conditional review for exact bounds and reasoning.

## Preserved contracts and discovered corrections

Existing owners, codecs, bounded pools, selector and ordinary older-permitted-seen behavior remain. No Cargo dependency, thread, IPC/package schema or original PDF/target change is intended. Complete still requires the fixed Stop cutoff, postprocessing plus one-second minimum observation, accepted-evidence close/drain/seal and full final authorization/package verification. Live cursors/caches do not certify final publication. Shared allowed/pending PNG references protect bytes; monotonic source withdrawal and current-version video repair remain.

Independent review caught and corrected a Stop deletion/inventory handoff defect and a lifecycle-only stale snapshot index-name collision. It also corrected fixture reachability/inventory ordering. Stage11 alone is superseded by the corrected full archive. Full source and docs are included; do not layer earlier WIP deltas over the final standalone archive.

## Validation to run only when separately authorized

From the workspace root on the supported Windows toolchain:

```powershell
cargo test -p screen-fix-core live_repair::tests -- --nocapture
cargo test -p screen-fix-core --features dev-log live_repair::tests -- --nocapture
cargo test -p screen-fix-core package::revocation -- --nocapture
cargo test -p screen-fix-core package::reader::repeated_validation_tests -- --nocapture
cargo test -p screen-fix-core package::tests -- --nocapture
cargo test -p screen-fix-native-observation --features context uia_commits::pressure_tests -- --nocapture
cargo test -p screen-fix-core platform::windows::diagnostic_tests -- --nocapture
.\tools\test-event-pipeline.ps1
```

The existing matrix covers workspace and isolated native checks; its result must explicitly finish with no failures/skips. Separately exercise delayed storage versus PNG observation, late/out-of-order evidence and A→B→A, repeated current-version correction, shared PNG digests, Stop during deletion/registration/reconciliation, suspended/resumed proof readiness and accepted post-cutoff tails. Run the real elevated Grant pressure scenario in P2: upstream fixture alone does not establish scope correctness under transport stalls.

Compare operation counts for 10/100/1000 histories/bundles: unchanged wakeups do no normalization/replay/index work; a new independent bundle/PNG does not traverse old pending rows; global/loss fallback and final full checks must be distinguished from routine work. Optional dev-log reports aggregate history/PNG counters outside shared locks. No measured latency/RAM/throughput result is claimed.

## Cumulative baseline and archive integrity

Original audit baseline: `screen_fix_full_20261204.zip`, SHA256 `4b520d0d40eabbd588422ca1d102e140318e3796d764757ae0afd95e3561fb7d`. Continuation started from package1 full SHA256 `3bfcbbd753b6f6ccd9f803f86aac5f64933ae392ef4b6d069d9dc2ec65ecea5b`, preserving preceding P1/P3/P4 work. Final delivery contains a standalone full archive, cumulative delta against the original baseline and focused P2/P6 deltas. Exact path/hash/deletion manifests and ZIP CRC/byte checks establish archive completeness, not Rust correctness.
