# P4 stage 4: incremental evidence primitives

Status: frozen implementation slice for owner review, not A01 completion.
No build, typecheck, formatter, test, application or benchmark has run.

The existing source sorter shares its actual bounded 16-way merge. Store advances
an acknowledged raw byte/revision cursor, checks every original before partitioning,
sorts only new normalized records and compacts bounded immutable source runs.
Sparse fixed disk blocks seek after an exact source key. The complete projected
count is the committed attempt plus admission count; irrelevant originals are
validated at ingestion. Reconciliation reuses its former state/predicates through
State::push/finish, with bounded Claim dependencies. Checkpoints retain all pending
state, accept EOF only on a clone, and roll back output by emission counters.
New outputs sort/merge with retained old streams even when emitted times are older.

Prepared output is not publication authority and Store has no production hook yet.
Stage 5 must integrate the bounded immutable cache and compose head/footprint/impact
permissions into the same root transaction before exposure. Bundle/PNG routing and
sealed verification remain mandatory. No codec, selector, thread, pixel pool,
dependency or P2 source/wire changed.

Raw journal and derivation failure latches are independent and both guard outputs.
Known pre-publication Interrupted abandons private preparation without poisoning
raw health or recursively cleaning on the PNG error path. The next builder truncates
the private normalized suffix and restores exact version-log lengths from a ledger
flushed BEFORE each append. Proposed T never repeats. Once publication starts,
actual/uncertain errors latch failure; Interrupted keeps its cause but cannot be
swallowed as ordinary Stop handoff. A readable exact committed T remains committed
even on reported failure. Successful publication commits in-memory root before
fallible cleanup. Interrupted retired-metadata cleanup preserves that committed root;
private metadata remnants belong to final workspace cleanup. This disposes unpublished
derivation; it does not recover capture or clear actual raw failure.

Authored fixtures compare resumed/complete reductions with explicit allowed/denied
expectations: unchanged/other-admission zero replay; late A-B-A/second update;
1,024-record pending Claim/EOF rollback; old pending emission before retained output;
16-run compaction/count/reclamation; failed root, invalid other admission, truncated
or nonconsecutive prefixes/journal identity; checkpoint corruption; leading attempt
context/event loss; pre-publication Stop; post-commit interrupted cleanup; uncertain
publication reported after the root move. None has run.

Counters distinguish normalized/source-sorted, compaction, projected boundary reads,
replayed rows, both suffix-sort inputs and resolved merge reads. No historical merge
is claimed constant. Complete 10/100/1,000-bundle evidence waits for consumer integration.
On authorized Windows execution: `cargo test -p screen-fix-core incremental -- --nocapture`,
then applicable existing revocation/reconcile/live-repair checks. These are instructions.

## Stage 5 counter correction

Frozen targeted correction adds checked parsed-input counters for normalized delta
discovery, every old resolved row scanned before retained filtering, actual new
merge inputs (including prefetched heads), and old dependency rows before filtering.
`resolved_merged` continues to mean surviving OUTPUT rows; it does not represent
old scan cost. `resolved_sorted` counts both start/end suffix-sort INPUTS.
The authored EOF-rollback fixture asserts discarded old rows/dependency are counted,
separately from one newly discovered normalized row and final merge input/output.
Reader errors still cross reader.check; no filter/count shortcut swallows them.
No fixture has run, and this correction adds no production cache integration.
