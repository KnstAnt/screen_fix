# Algorithm remediation result — P0–P7

Date: 2026-12-05. Status: P0–P7 implementation and integration independently
statically accepted by the point and plan owners. The permitted implementation
work is complete; compilation and execution have not been performed. This result is
not a claim that the original real-recording performance problem is resolved.

Baseline: `screen_fix_audit_remediation_full_r8_20261205.zip`, SHA-256
`0a22d411b7f0eff249cabdb9af28d62e07ff779e4f0d0e70d14f47705b58944b`.
Governing plan: SCREEN_FIX_ALGORITHM_REMEDIATION_PLAN_20261205.md. Original audit:
SCREEN_FIX_ALGORITHM_AUDIT_20261205.md. Stage documents retain detailed ownership,
failure reasoning and authored regression coverage.

## Finding disposition

| Finding | Final implementation/disposition | Evidence and remaining limit |
| --- | --- | --- |
| F01 / P1 | Consecutive same-epoch changes share one working Head; epoch switches spill privately, final Head/dispatch dependencies remain synced before ROOT. | Source-derived constant Head load/spill count for one same-epoch batch; every raw record still processed. Alternating/global/late/error cases have authored checks. Cold-time improvement is unmeasured. |
| F02 / P3a/P3b | Immutable Head/Epoch metadata belongs to the existing bounded resident index; unused snapshot directories are no longer created. | ROOT/raw/registration/clock/domain identity and current lifecycle checks remain. Warm unchanged path structurally avoids Head/Epoch file reads and directory creation after attachment. Race/eviction/cleanup checks authored, not run. |
| F03 / P2 | PositiveOnly capture proof reused only with its immutable History and exact epoch/source/bounds; all other paths retain the predicate. | Current failure/cancellation checks and publication authorization remain. Authored operation assertions distinguish producer query, consumer fallback and exact reuse. |
| F04 / P4 | One original frame-journal ingestion per stage_video, existing bounded external sort, disk group index and original manifest processing order. | Input/group completeness, provenance, timings, errors and cleanup are checked; original JSON stays authoritative. Sort/merge passes scale with input, not segment count. Decode/output equivalence and elapsed finalization time remain unexecuted. |
| F05 / P5 | Explicitly deferred; external verifier unchanged. | Timing element payload is 16 × N bytes before capacity/map/decoder costs. Read-only inspection has no scratch ownership; P4 scalar projection is incompatible with verifier fragment inputs and decoder slice API. Reopen on demonstrated verifier memory cost plus a selected external scratch lifecycle. See P5 document. |
| F06 / P5 | Separate immutable sorted pause prefix-max lookup; original pause vector preserved. | O(P log P) preparation and O(log P) query, O(P) extra descriptors. Strict/open endpoints and arbitrary query order retained. Linear-equivalence and 4096-pause assertions authored, not measured. |
| F07 / P6 | Explicitly deferred; synchronous diagnostic sink unchanged. | Available old logs do not measure an active sink. Existing real-file fixture remains. Reopen with comparable on/off source-identified runs and real-recording log_io windows. No lossy queue, merged distinct causes or unsupported negligible-cost claim. See P6 document. |
| Obsolete descriptions / P0/P7 | Ordinary 50-ms expiry, old queue capacity and rate-drop wording marked historical/superseded; current acceptance/version notes reconciled. | Elevated freshness, GPU4/RAM20, six-PNG pacing and deferred accepted work remain unchanged. |

## Integration review and one local correction

The cumulative Rust delta was read against r8, including production changes,
feature gates, consumer adaptations and regression additions. The linked transition
was traced from raw-prefix acquisition through Head preparation and ROOT adoption,
immutable history selection, capture proof consumption, snapshot cleanup, media
repair grouping and final package gates. No new dependency or replacement service
was introduced. Existing full sealed reconstruction and external verifier source
remain unchanged. Source/build/tool changes stay within diagnostics, live-history
reuse, repair grouping, pause lookup and their existing fixtures/runner.

P7 found one concrete cross-platform integration defect: the new Records::seek
method in package/revocation/journal.rs was unconditional while its Seek/SeekFrom
imports and companion position method were Windows-only. Its sole consumer is
Windows FrameGroups. The method now has the same cfg(windows) boundary. This
preserves portable journal use and the Windows implementation without adding an
unused cross-platform API. The finding and correction are established by source
inspection; no compiler was invoked and no compilation success is claimed.

The integration preserves these independent safeguards:

- Working Head mutations, including global invalidation, use one owner and cannot
  overwrite newer staged state. Final delta sync covers post-commit dirty dispatch,
  in addition to epoch/catalog authority. Cancellation has no flushing destructor.
- Resident metadata never substitutes for an acknowledged raw prefix or current
  ROOT/registration checks. Positive proof reuse cannot authorize a different
  capture or escape its History; bundle consumers discard the proof wrapper.
- Read-only snapshots retain unique numbering, media lease and cancellation even
  without a directory. Only successful create establishes cleanup ownership;
  occurrence stores close before Snapshot cleanup, with Stop deferral retained.
- Frame grouping changes data access, not capture/display authorization, withdrawal,
  decoding/re-encoding or final publication. Bounded sort memory/fan-in, per-group
  consumption and unchanged final-evidence predicates remain connected.
- Pause lookup is built after Context and before Input/Frames/Stills. It does not
  mutate pause endpoints used for synthetic release and exclusion processing.

## Verification limits and follow-up evidence

No build, typecheck, formatter, clippy, test, application or benchmark was run.
The explicit user prohibition was obeyed. Source review and archive byte/hash/CRC/
metadata checks are separate from program execution. Authored tests are not PASS.
The historical r8 Windows matrix passed 32 stages with no failures/skips/warnings;
its core 277/287 results qualify r8 only, not these changes.

The existing Windows runner retains both feature modes, recorder/native fixtures,
three-repeat GPU/PNG stress controls and history operation counters. Future results
must identify the source archive and active-sink mode. Numerical speedup, new-source
runtime correctness and resolution of real-recording video/PNG symptoms remain
unverified. A comparable real recording must correlate slot/source losses, history,
bundle handoff, PNG queue/processing/source age, codec stages and sink cost; passing
isolated fixtures alone cannot settle that question. This is outstanding evidence,
not an unauthorized execution step or a failed test result.

## Delivery

The final standalone full archive and cumulative delta contain complete files.
Apply the cumulative delta only over the exact r8 full baseline above, overwriting
included paths; do not layer earlier P0–P6 or WIP deltas afterward. The full archive
can be unpacked into a fresh directory. ARCHIVE_MANIFEST.json lists actual changed
and deleted paths and per-file SHA-256; FULL_ARCHIVE_SHA256.txt lists payload hashes.
The single continuation file is fixes/SCREEN_FIX_ALGORITHM_STATE_20261205.md.

All ZIP entries receive one current Europe/Moscow timestamp at ZIP two-second
precision, including unchanged files; timestamps are not the change list. Archive
verification checks CRC, entry metadata, payload identity and that applying the
cumulative delta to r8 gives exactly the full payload. Nested delivery archives,
target and temporary review files are excluded. F05/F07 deferrals and unexecuted
runtime evidence remain explicit in the final package.
