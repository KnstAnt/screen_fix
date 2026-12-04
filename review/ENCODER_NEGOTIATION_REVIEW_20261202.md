# Adaptive encoder negotiation: delivery and review

Baseline: archived `screen_fix.zip`, branch `M1_test`, HEAD `fbb7168`.
The two pre-existing uncommitted progress-log entries are preserved.

## Result

The existing format selection now tries full, types_first, minimal_output and encoder_type at each hardware size. The original size search, software fallback (15 fps), 30-picture self-check and SPS/VUI parser remain in use. Every trial owns a fresh transform; the best size is recreated with its qualified strategy and advertised-type index. A release failure stops selection.

All strategies disable supported B-frame generation before SetOutputType, as PDF VID-5 requires. Alternative strategies move the remaining codec controls after media types. Mandatory VBR/peak/GOP, High/8-bit/4:2:0, no-B, IDR and color requirements are preserved. MP4 metadata retains the converter's color contract when optional output color attributes were omitted during negotiation.

Attempt diagnostics reach the finalized manifest even when no segment was created. The bounded encoder_negotiation block retains 4096 entries plus an omitted count; dev.log records individual attempts. Documentation describes the optional v6 extension. No new dependency, vendor-specific branch or active-encoder recovery was added.

## Independent review

One independent critic reviewed immutable diffs v1, v2 and v3.
- The critic found that pre-enumeration setup failures could repeat through all 64 advertised indices and produce a false limit diagnosis. Fixed by tracking whether an advertised type was actually read, preserving the original operation and HRESULT.
- The author subsequently found the PDF's no-B-before-output requirement. The existing no-B control was factored into one helper and applied before types in every strategy. The critic re-read VID-5 and accepted this correction.
- Final code/doc slice v3 accepted statically, SHA256 of review diff: 661bbca569dc94b348b8263cc16f5103f7e6aa284a6a5807fc441e0c9f1920fa. This receipt and the progress-log acceptance update were added afterwards; code is unchanged.
- No remaining confirmed defects or unrelated edits identified. Acceptance does not certify compilation or hardware behavior.

## Validation and remaining work

Performed: static tracing of selection, COM cleanup, both callers, failed-startup finalization and schema constructors; API signature/semantics checks; git diff --check; archive content verification.
Added (not executed): setup-failure classification test; diagnostic history round-trip/bound test with package gates before and after the extension. Existing H.264 self-check and tests retained.
Not run: compiler, formatter, tests, recorder or hardware probes. The project is Windows-only; this editing environment is Linux.

On Windows, run from the project root:

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release -p screen-fix -p screen-fix-input-helper
```

Keep both executables together. Record on the affected Intel/AMD computer, then run:

```powershell
cargo run --release -p screen-fix-core --example verify_attempt -- <attempt_dir>
```

Inspect manifest.encoder_negotiation, actual segment FPS/software mode and dev.log. Test normal start and a monitor size change; retain pause/Stop regression checks. Record GPU/driver/Windows versions and time spent selecting. Trying several genuinely advertised formats may take longer; 64 is a defensive enumeration bound, not a latency guarantee. A rejected hardware candidate still falls back to software 15 fps. AMD/Intel success and 30 fps are not claimed without measurement.

## Apply

The full archive contains the complete tracked source/doc tree plus this receipt, without .git, target or recorded attempts. The delta contains replacement files relative to the supplied baseline (including the preserved progress-log entries); extract its screen_fix directory over the corresponding source tree. No files need deletion. Preserve any newer local changes when applying.

## API references

- https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfactivate-shutdownobject
- https://learn.microsoft.com/en-us/windows/win32/api/mftransform/nf-mftransform-imftransform-getoutputavailabletype
- https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/Media/MediaFoundation/struct.IMFTransform.html (windows 0.62.2)
