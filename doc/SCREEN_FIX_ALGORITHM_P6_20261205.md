# P6 — diagnostic sink overhead disposition

Status: independently statically accepted by point and plan owners. F07 is explicitly deferred,
not fixed and not measured negligible. P6 changes documentation only; the P5
source, tests and logging policy are retained. No compilation, test, application
or benchmark was executed, as expressly required by the user.

## Evidence and limits

The supplied r8 `event-pipeline-20261205-092008.log` contains history timings and
the dev-log feature selection, but no `log_io` records or `history_diagnostics`
active-sink marker. Its 32-stage PASS is historical r8 evidence, not an on/off
comparison of a real file sink or qualification of P0–P5. The available older
recording log likewise has no `log_io` records. Absence of these records means
sink cost is unavailable, not zero. Neither log establishes that logging caused
the observed frame losses or PNG delay.

Static tracing of `core/src/devlog.rs` confirms synchronous `LineWriter<File>`
writes under the existing SINK mutex. Each enabled call with an active file
records mutex wait and the formatting/write interval; compact `log_io` summaries
are emitted after a one-second window and forced at close. `lock_us` sums caller
waits, which can overlap across threads; it is not exclusive CPU time.
`write_us` includes formatting inside `writeln!`, but excludes pre-lock clock and
thread lookup, statistics bookkeeping, the summary's own write, and final flush.
Consequently lock plus write totals are not a complete logging-cost measurement
and must not be added to inclusive owner-stage durations as independent work.
Failed data-line/summary writes retain failure accounting until a successful
summary, with a stderr notification; open and final-flush failures also notify
stderr. A persistently failing destination cannot guarantee recovery of the
missing diagnostic text. This existing limitation is not a claim of lossless
diagnostic storage, and recording data policy remains separate.

P0 already added the real file-sink history fixture and isolated accounting
windows, including forced partial-window output and preservation of assertion
failure diagnostics. The existing authored fixture test covers short runs,
failed runs and separation of subsequent accounting. The history stress wrapper
prints `sink=fixture_file` and retains emitted owner summaries and `log_io` in
the native stage output. These fixtures were not executed here. They exercise
history operations and do not reproduce all concurrent recorder owners, PNG
terminal output, context polls and storage contention. Another equivalent test
or logger abstraction would duplicate existing work without resolving that gap.

## Decision and reopening criteria

Retain the current synchronous sink and all technical causes, per-job terminal
outcomes, counters, maxima/identities and explicit unknown values. There is no
measured basis for merging distinct events or introducing an asynchronous queue.
A bounded queue with nonblocking producers must define overflow: dropping records
violates the evidence goal, while blocking only relocates the wait. An unbounded
queue violates the resource goal. That ownership/overflow decision is not a local
formatting optimization and is not introduced by P6.

Reopen F07 when the user supplies comparable runs from one identified source
revision with and without dev-log, plus a representative real recording with an
active sink and `log_io` windows (including the final partial window). Keep capture
pace, resolution, application activity and storage comparable; retain repetition
and source/archive fingerprints. Correlate lock/write maxima and failed lines
with owner-stage timing, source/slot losses, PNG queue/processing ages and terminal
accounting. First investigate repeated owner emissions only if that evidence
shows material overhead coincident with the delay. Any consolidation must compare
complete causes, totals, terminal dispositions and identities before/after; a
matching message string alone does not establish interchangeable events.

The missing measured evidence is the precise outstanding input. Measurements and
any later optimization are outside the current no-execution work, not silently
declared successful. The permitted P6 result is this reviewed conditional deferral;
P7 can complete documentation and delivery without running prohibited commands.
