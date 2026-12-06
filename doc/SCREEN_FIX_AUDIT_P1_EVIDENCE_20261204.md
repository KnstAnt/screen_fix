> Current disposition: P1 was subsequently accepted by the prior owners; the original frozen-review report below retains its historical wording. The current cumulative P8 review covers its retained source changes. No execution is implied.

# P1 — bounded diagnostic causes

Date: 2026-12-04 UTC. Status: implementation prepared for tree owner review; not accepted. Mandatory A07 only. P0 is accepted; P2–P8 are not started. No Rust execution, build, typecheck, formatter, application or benchmark was authorized or run.

## Defect and reuse-first correction

`windows::io_error` previously kept a source only for a native OS code. A non-native I/O error became the stage text alone. `CaptureError::into_diagnostic` serializes `Failure`, not `CaptureCause.message`, and `spawn_reporter` also constructs snapshots from `Failure` directly. FaultLog deduplication compares `Failure`; adding text only to ProbeError Display would neither preserve reports nor distinguish two non-native causes. Additionally, context-free `into_diagnostic` dropped already recorded secondary failures.

The existing ProbeError → CaptureError → Copy Failure → FaultReport/FaultLog → DiagnosticSnapshot path remains. Failure adds one optional fixed-size I/O detail; same_cause includes it. It therefore reaches direct per-monitor/input reports, selected primary failures and additional_failures without a second reporting channel. The existing first-failure selection, fault-report bounds, component ownership, remedy/attempt classification and UI report-unavailable composition remain. Context-free snapshots retain their existing secondary vector in an optional top-level field; context-attached snapshots retain it only in the existing context, with no duplicate copies.

## Safe facts and limits

The detail stores the original outer ErrorKind. Approved technical messages come from an explicit producer wrapper accepting a static string. Text is restricted to printable ASCII/space and at most 192 bytes in a fixed array. All current production technical messages are shorter than the bound (the direct literal scan maximum is 66 bytes; enum reason mappings are also below 192); none is truncated or collides because of this bound. This is diagnostic representation, not a new error classifier.

Arbitrary custom strings and arbitrary recursive Error::source chains are not formatted or retained. Unknown custom causes retain ErrorKind and a fixed withheld marker. Kind-only standard I/O errors remain kind-only; the attempt-directory SystemTimeError producer has a fixed clock-before-epoch technical cause. JSON errors retain category, line and column, plus the typed underlying I/O kind where available; their Display may quote an unexpected captured value and is never used. For owned JSON I/O errors, safe facts are copied before consuming the public serde-to-I/O conversion to recover any native code. This avoids assuming that serde Error::source exposes the wrapped io::Error itself.

Exactly one known JournalError or PackageError wrapper is inspected. It supplies fixed stream/step or package-operation context, underlying ErrorKind/native code, and the same approved technical/JSON facts. Deeper arbitrary wrappers are withheld. Actual journal I/O sources are OS errors, fixed technical errors or serde errors converted by the existing From conversion; the live repair/finalization wrappers inspected here contain these sources. Non-I/O PackageError Display is safe only because every variant was inspected: enum/integer facts and fixed static reasons, with no path, unknown-field value or captured payload. Its I/O variant is handled separately and never formatted as arbitrary source text.

Plain wrapped JournalError and PackageError have not yet received CaptureError attribution: they keep the existing outer Probe owner and operation. An already attributed nested CaptureError retains its existing cause/remedy. Direct journal and package conversions keep their existing Journal/PackageMetadata attribution. Native Probe I/O keeps the existing HRESULT mapping; direct package/journal conversions retain their raw native codes. Inner wrapper/JSON native codes are explicit source facts, without changing the existing outer native field or recovery classification. Interrupted stays the same I/O kind; no new ProbeKind, retry, cancellation branch or failure policy is introduced.

The new detail remains Copy and contains no growing strings, retained JSON values or recursive source chains. Existing bounded fault/monitor report storage remains authoritative. Local diagnostic JSON adds optional report-only fields; `without_report_detail` removes the I/O detail before health journal serialization. No package/wire version or manifest schema changes are made.

## Changed paths and necessity

| Path under core/src unless noted | Reason |
|---|---|
| `package/diagnostics/cause.rs` (new) | Shared fixed-size typed technical/JSON/wrapper facts and safe serialization/display. |
| `package/diagnostics.rs` | Copy Failure detail, cause equality, report-only stripping, context-free secondary snapshot retention. |
| `error.rs` | Attach I/O facts, preserve journal source facts, transfer secondary failures into snapshots. |
| `platform/windows.rs` | Probe I/O conversion/display, already attributed CaptureError preservation, direct package I/O consumer, final evidence deadline producer, regression module wiring. |
| `package/revocation/journal.rs` | Evidence lifecycle, ordering/seal/length errors; exhaustive fixed enum-reason mappings. Sources flow to snapshot/history repair and the same I/O conversion. |
| `package/revocation/domains.rs`, `history.rs`, `index.rs`, `mapping.rs`, `rows.rs` | Existing repair validation producers; retain their exact ErrorKind and fixed cause instead of erasing the string's trusted origin. No authorization algorithm changes. |
| `platform/windows/live_repair.rs`, `repair.rs`, `repair_video/timing.rs` | Existing live/final correction ownership, provenance, verification, timing and interruption producers. No repair transaction or timing algorithm changes. |
| `platform/windows/controller/worker.rs` | Existing repair admission/lease/deadline/publication producers; original conditions and kinds unchanged. |
| `package/journal.rs` | Existing bounded row-size producer reaches JournalError conversion. |
| `package/owner.rs` | Existing repair inventory and package publication/deadline/manifest-size producers reach the finalization consumer. |
| `platform/windows/diagnostic_tests.rs` (new) | Nine pure conversion/fault-selection/serialization cases through production entry points. |
| `ui/src/app.rs` | One pure regression for the existing UI report-unavailable composition; no UI behavior changes. |
| This evidence, plan operating status, single continuation | Current implementation, tree override and restoration/review state. |

## Static checks and pending execution

Reviewed the complete source diff against accepted P0, including callers and consumers: live ownership failure; evidence normalize/seal and history checks; final repair; journal conversion; package finalization; monitor report snapshots; fault log retained/omitted cause equality; primary and additional selection; context transfer; UI message/report result. The static producer substitutions preserve message text, ErrorKind, conditions and return paths. Native/Interrupted handling and original-on-report-failure were traced. Target, original PDF, Cargo files/dependencies remain byte-identical to P0. Static inventory at 2026-12-04T06:38:56Z: exactly 18 Rust and 3 documentation files changed/new, 359 full workspace files and no deletions. Archive hashes/CRC/UTC metadata are verified at packaging, separately from Rust validation.

Cargo.lock pins serde_json 1.0.154 and windows 0.62.2. No dependency/API was changed. Published serde_json 1.0.145 API/source confirms the long-standing classify/line/column/io_error_kind and From<Error> for io::Error APIs; the exact locked 1.0.154 source was unavailable to this read-only session. This is an API inspection limit, not a claim of compilation or exact-version source verification. Relevant reference: https://docs.rs/serde_json/1.0.145/serde_json/struct.Error.html and its linked error.rs source. No assumption about Error::source delegation is required by the implementation.

Authored cases cover same-stage/same-kind distinct fixed causes and duplicate reporting; first cause followed by cleanup/interruption; context-free and context-attached secondary failures; direct Failure snapshots; serde value-payload exclusion and unknown arbitrary-string exclusion; native HRESULT/raw codes; already attributed nested CaptureError/remedy; wrapped journal/package facts with unchanged outer attribution; health-row field stripping; bounded/control-free text with unchanged Interrupted; and JSON I/O native-code recovery. UI test exercises the actual existing with_report composition with a fixed technical message and an unavailable outcome, with/without a secondary native code. It does not inject a file-write failure or drive an egui screen. Core assertions cover BeforeAdmission and existing remedy preservation; runtime recovery/presentation remains unexecuted.

Pending authorized Windows commands (do not infer PASS from their presence):

```powershell
cargo test -p screen-fix-core platform::windows::diagnostic_tests
cargo test -p screen-fix-core session::fault::tests
cargo test -p screen-fix unavailable_report_keeps_the_original_technical_error
cargo test -p screen-fix-core --features dev-log platform::windows::diagnostic_tests
```

The existing Windows event-pipeline matrix remains pending for integration under P8; P1 does not claim capture/codec performance gains. The package is ready for item-owner and plan-owner review, not accepted.
