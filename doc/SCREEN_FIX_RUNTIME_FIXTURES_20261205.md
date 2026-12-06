# r3 live-repair regression fixture corrections — 2026-12-05

## User execution evidence

Log: event-pipeline-20261205-014730.log, 01:47: 30–01:50: 30 MSK. The prior compilation fixes worked. Core without dev-log: 263 passed, 9 failed, 23 ignored. With dev-log: 270 passed, 9 failed, 25 ignored. Recorder build passed. Overall matrix: 30 stages, 2 failed, 1 skipped; the skipped large-frame stress case requires -Stress. Isolated native stages shown in the log passed. The same nine live-repair fixtures failed in both feature modes. Deliberate panic-injection output from passing tests is not counted as another failure.

## Root causes and retained checks

| Failing fixture(s) | Cause | Correction |
|---|---|---|
| accepted_png_is_revisited_by_actual_late_epoch_dispatch; png_epoch_dispatch_before_link_is_caught_by_new_occurrence_evaluation | Allowed read100 settles the original single event20; source50 remains allowed. Unknown read210 cannot undo that accepted proof. | Keep reads0/100, inject late event120 received200 and unavailable read210, and require withdrawal/deletion of source150. Add a positive control that source50 remains allowed. Dirty dispatch checks remain. |
| actual_finish_waits_for_reserved_zero_and_nonzero_generations_and_abort_wakes_run | Directly changing registration generation and committing without its durable ledger row leaves the incremental reader a missing file. | Prepare actual initial epoch registration and complete epoch/Registered descriptors for the reserved commit. Still test zero/nonzero initial generation, finish blocked by reservation, successful installation and failed abort with no installation. |
| actual_owner_thread_closes_registration_and_joins_before_installation | Test deliberately attempts an invalid post-close transfer, which reports a fault, then incorrectly expects no fault. | Verify successful clean finish before that operation; verify error and fault afterward. |
| more_than_resident_capacity_reopens_without_dirtying_a_closing_observation; new_bundle_skips_old_pending_rows_for_increasing_histories; new_png_suffix_does_not_read_unchanged_pending_metadata | Metadata IO can exceed the existing 3-second disk-evidence lifetime; these fixtures supplied only one sample and no sampler. | Reuse the existing native fixture's 100 ms healthy-sample heartbeat as a shared RAII helper. It serializes with Fixture::read using disk_gate, stops/joins on scope exit and is used only by tests. All production expiry checks and operation-count/cache assertions remain. |
| png_owner_waits_for_missing_epoch_without_rebuilding_on_input_wakes | Initial cache adoption publishes a new authority revision. Its settling pass was mistaken for a proof triggered by Input. | Allow exactly one initial settling iteration, establish baseline at snapshot 2, then require unchanged count for each unrelated Input/healthy-disk wake. Epoch arrival must still remove the out-of-domain PNG. |
| post_adoption_unwind_releases_the_real_reservation_and_retains_committed_builder | Failure requests Stop; public image_permission intentionally denies with Decided(false) at Stop instead of returning Err. | Retain failed/released reservation, committed builder/root and fault assertions. Require Stop, explicit denial without permanent tombstone, and rejection of a new internal snapshot. |

## Scope and limits

Only core/src/platform/windows/live_repair/tests.rs changes from r2. The existing native codec fixture uses the same extracted heartbeat helper; its assertions and 100 ms renewal policy remain. Production Rust source, algorithms, serialization, dependencies and limits are byte-identical to r2. No test is disabled or marked ignored, and no failing assertion is replaced with unconditional success. Reported dead-code warnings remain separate and unchanged.

These conclusions are static tracing against the actual code and user log, not a successful r3 run. No local build, typecheck, formatter, test, application or benchmark was run. Repeat tools/test-event-pipeline.ps1 on Windows; use -Stress separately if the optional stress qualification is intended.

The same independent Critic statically accepted the corrected fixtures after checking all nine failures against r2, including sampler synchronization and cleanup.
