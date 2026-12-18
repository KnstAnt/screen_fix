# screen_fix · Intercall Recorder M1

Start with [M1 operating rules and open checks](doc/M1_CURRENT.md), the [M1 specification](doc/SCREEN_FIX_M1_SPEC_ADDENDUM.md) and [ownership rules](doc/SCREEN_FIX_ARCHITECTURE_R12.md). Keep the original Windows PDF alongside these amendments.

Only hook movement triggers pre_motion. Input makes a single rest decision after 500 ms and resolves the capture route at that time. The screenshot and UIA read share that decision. Each monitor has 22 CPU buffers for its active size, including two arrival places.
The Windows desktop recorder collects approved on-screen activity, input and context into a local attempt. M1 is the capture core. The workspace contains the desktop Recorder, the standard input helper and the separately elevated capture application.

## Entry points

| Package | Entry point | Responsibility |
| --- | --- | --- |
| `screen-fix` | `ui/src/main.rs`, no arguments | Opens the desktop recorder. `ui/src/app.rs` submits commands and renders session status. |
| `screen-fix-input-helper` | `core/capture/input/src/main.rs` | The recorder launches the helper with its own restricted IPC handles. Launching the helper directly does not start a recording. |
| `screen-fix-elevated-capture` | `core/capture/elevated/src/main.rs` | Accepts a single authenticated launch from an installed Recorder and supplies target-scoped native input and context evidence. Direct invocation does not start capture. |
| `screen-fix-core` | `core/src/platform/mod.rs` | Owns the production session entry, package API, and native capture, encoding, context, and writing. |
| `screen-fix-protocol` | `protocol/src/lib.rs` | Defines portable time, evidence, identities, and bounded IPC records. |

### Ordinary development and portable use

Build the two ordinary Windows executables together:

```powershell
cargo build --release -p screen-fix -p screen-fix-input-helper
```

Keep `screen-fix-input-helper.exe` beside `screen-fix.exe` and run the desktop normally. The Recorder and standard helper run asInvoker with UIAccess disabled. They use the launch token, which can already be high when the built-in Windows Administrator starts the Recorder normally. The workspace sets the desktop as its default member. Development and portable builds support ordinary recording. A foreground eligible for the standard source under that token can be recorded directly. An approved foreground that requires the separate collector returns deployment-required status. The source ZIP carries the Rust code and release authoring. Windows executables, signatures and an MSI are absent. `Cargo.lock` is tracked, so builds use the locked dependency resolution. The workspace is Windows-only: every crate except the platform-independent `screen-fix-protocol` stops a build for another target with `compile_error!`.

Development logging is off by default. Enable it explicitly at compile time with `cargo build --release -p screen-fix --features dev-log`. It writes a development `dev.log` (timing, counters, reasons, error messages and window class names; no titles, text, keys or paths) into each attempt directory. Build without it for anything you distribute:

```powershell
cargo build --release --no-default-features -p screen-fix -p screen-fix-input-helper
```

Official release builds use `--no-default-features --features elevated-release` for each signed image; `elevated-release` together with `dev-log` is a compile error, as described in the [Windows deployment instructions](deploy/windows/README.md).

### Official protected installation

Use the signed x64 MSI to install the matching Recorder, standard helper and elevated collector under the 64-bit Program Files `screen_fix` directory on the local Windows installation volume. Administrator authorization is required for machine-wide installation. The installer gives Users read and execute access and reserves mutation for SYSTEM, Administrators and TrustedInstaller. Launch the Recorder normally. It makes no request to elevate itself. Windows elevation consent applies to the separate collector when the actual approved foreground requires protected capture.

The [Windows deployment instructions](deploy/windows/README.md) specify WiX authoring, matching release resources and publisher pin, required release inputs and image/MSI signing. The Recorder verifies the installed files, access controls, signer, release identity and live peer before accepting protected capture. Supported targets are approved instances on the Recorder's unlocked interactive desktop with the same interactive account and logon context, including linked UAC split tokens. Cross-user credentials, other sessions/desktops, SYSTEM and protected targets are outside this mode.

## Recording an attempt

1. Open the application to be recorded and select its executable under **Approve an executable…**. Use the approved application in the foreground when the countdown ends. The M1 stub selects one executable in the desktop UI and gates public evidence by foreground and receipt. An empty approval list grants no approval.
2. Choose the output folder, displays and capture pace. Under **PNG compression**, keep **Fast** (default) or select **Fastest**, which may produce larger files. Both preserve all screenshot pixels and leave video unchanged. The selection applies to subsequent recordings until changed or the app closes. Clipboard and pen-HID collection are opt-in. Keep each selected window on a selected display when its screen evidence is required.
3. Open **Recorder hotkeys** if a default cannot register. Start, Pause/Resume, Checkpoint request and Stop default to Ctrl+Alt+F9/F10/F11/F12. Windows reserves F12 for debugger use. Choose an unused function key from the actual F1–F24 choices, for example F8 if it is free, then wait for registration or use **Retry hotkey registration**. Start requires successful registration of all four bindings. The hotkey for a checkpoint creates a request. A still tied to a save needs successful-save evidence through the trusted fixture API in M1. Stop does not initiate a save.
4. Click **Start recording** or use its registered chord, then switch to the approved app. Keep it in front when the countdown ends. Startup checks the Windows environment, target eligibility, storage, selected displays, encoders and standard helper registration. An approved foreground eligible for the standard source can start without a UAC request, including a same-sign-in elevated target within the Recorder’s existing high-integrity access. When Windows requests consent for the elevated collector, respond and return to the same approved window instance. The Recorder first shows consent/readiness and then waits for certified coverage from the collector before showing **enhanced capture**. A failed collector preparation appears as **Elevated capture unavailable**. A token verification failure during foreground approval reports that recording did not start and gives the reason. Denial and other failed preparations require a new attempt.
5. Use **Pause recording** or the Pause/Resume chord to close admission. Bring the approved target into the foreground and use **Resume recording** or the chord for a manual or low-disk pause, once disk space permits. Lock, sleep, secure-desktop and source-transition reasons clear under their own conditions. A source switch closes the old visit first. A collector-backed visit requires fresh authorization and synchronization. Keep private information outside open capture intervals.
6. Use **Stop recording** or its chord to finish the attempt, including during countdown, consent, readiness or pause. Stop before admission cancels startup. If a required protected source fails after admission, the Recorder closes the provable prefix and shows a failed result. When the failed manifest is confirmed, the result gives the attempt directory and verified video-frame count. Review the displayed reason and local diagnostic path when available.

A click-through, non-activating native indicator shows recording status on the foreground window's monitor even when the main recorder window is minimized. It uses the existing UI message loop timer and a nonblocking controller snapshot. M1 does not exclude recorder windows from capture: the indicator can appear in video and stills. Full own-window exclusion remains M3.

For developer verification of save-linked stills (M1-08), build the desktop with `cargo build -p screen-fix --features fixture-save`. While recording, the main window then shows **Confirm fixture save** and **Confirm final fixture save**. Each calls the trusted in-process `SessionHandle::confirm_fixture_save` seam for the approved executable, routed by the approved window geometry, and shows the returned save ID or error. The feature is off by default, and builds without it contain no save producer.

To exit during startup or recording, close the main window to request Stop. The window closes automatically after Stop and any resulting error report, including for incomplete attempts. You can close a displayed incomplete result directly. Choose **Acknowledge incomplete recording** only to enable another attempt in the same session. An indicator failure stops recording and reports the UI failure without discarding the backend result. Diagnostic reports use the selected output directory.

Stop allows up to 10 seconds for normal finalization. If the deadline expires before the owner is authorized to publish the complete manifest, the recorder reports a timeout and the attempt stays incomplete. If authorization was obtained in time, the recorder shows **Final publication pending** while Windows finishes the atomic replacement. The same attempt stays active and holds the recording lease. The final result reflects the Windows response, with a native error in diagnostics if publication fails. An already recorded required-source failure remains the primary reason if Stop later times out. The retained failed-attempt path and verified-frame count require confirmed manifest publication. Windows shutdown and suspend retain their shorter waits.

The [persistent controller](doc/SCREEN_FIX_M1_SPEC_ADDENDUM.md#controller-and-hotkeys) in core/src/platform/windows/controller.rs handles native hotkeys while idle and during attempts. It takes the ready configuration at Start. The selected ordinary or elevated source supplies Input. One capture thread services the monitor pools, the CPU buffer owner selects stills, each video thread encodes one monitor, and the PNG worker receives packed pixels. The journal owner joins delivered results. The controller owns the final Complete decision.

Executable version resources are an optional snapshot of approved files read by the startup coordinator before capture starts. Window records label this provenance as `approved_file_at_startup`; it does not prove the version of a loaded process image. During capture, alternative executable path spellings are resolved by one separate owner with 64 bounded pending requests. Unknown approval remains private. An asynchronous positive result admits only receipts at or after its QPC confirmation boundary. Resolution failure or a pending wait exceeding two seconds is diagnosed; no replacement owner is started while the old one still holds a native call. Executable selection uses the existing setup worker, so path resolution does not block the desktop UI.

## Running tests

Run these commands from the workspace root in PowerShell on Windows with the MSVC Rust toolchain. Plain `cargo test` selects the desktop crate. Use `--workspace` for the whole project. Both runs below skip tests marked `#[ignore]`.

```powershell
cargo test --workspace --release --no-fail-fast -- --test-threads=1
cargo test --workspace --release --no-fail-fast --features screen-fix-core/dev-log,screen-fix/dev-log -- --test-threads=1
```

For Stop repair and video reopening, run the following synthetic checks. On an unchanged recording look for `same_prefix=true`, `rewritten=false` on `stage_video` and `temporary_files=0` on `stage_stills`. A newly accepted foreground event still triggers comparison.

~~~powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_stop_ package::revocation::repair_tests platform::windows::repair::tests ordinary_closing_tests --nocapture --test-threads=1
~~~

For Settled, run the following command on Windows. The eight comparisons call the production selector. Legacy reproduces the former shared reset in the test driver. Next uses the new behavior directly. Three additional tests cover delayed openings, batched scores and a pending comparison. CPU pressure uses the real pool with simulated PNG completion.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_settled_compare r17_settled_gap r17_stills_packet_ r17_scroll_248_retention stills::settle::tests stills::deadlines::tests r17_click_237_reported_gap --nocapture --test-threads=1
```

For the 10-second cleanup schedule and inclusive 60-second revocation window, run the following synthetic tests. They cover publication before and after the age boundary, Context without UIA, Pause, Resume, Stop, withdrawals and the independent video rotation period.

~~~powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_cleanup_ r17_id_only_minute_schedule package::journal::tests r17_stills_minute r17_settled_gap_minute_policy_retention withdrawal_age_limit_applies_before_the_first_sweep accepted_withdrawal_must_survive_sweep --nocapture --test-threads=1
~~~

For a focused check, pick the relevant command. The first covers journal writes, CaptureHealth, Stills completion packets, the minute buffer and Settled corrections. The next two exercise native observation and the elevated helper.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- package::journal::tests still_rows::tests r17_stills_packet_ r17_settled_gap --nocapture --test-threads=1
cargo test -p screen-fix-native-observation --release --lib --features context -- --nocapture --test-threads=1
cargo test -p screen-fix-elevated --release --lib -- --nocapture --test-threads=1
```

For synthetic input matching or collector checks, run the corresponding script command. Each saves its own log.

```powershell
.\tools\test-r17-joint.ps1 -Log .\joint.log
.\tools\test-r17-joint.ps1 -Collector -Log .\collector.log
```

### Interactive and stress runs

Use a test desktop without sensitive content. The native SequenceMulti comparison observes real input through the helper and IPC. Follow the prompts for two 12-second passes using clicks, Shift and scrolling.

```powershell
.\tools\test-r17-joint.ps1 -SequenceMulti -Native -Log .\joint-native.log
```

The event pipeline script runs both workspace configurations, builds the recorder and runs selected ignored fixtures. It requires an interactive Windows desktop, D3D11 and Media Foundation. Some fixtures require user actions. Choose one command. The stress run includes the regular stages and adds GPU, PNG, video and long-history workloads with substantial memory and disk usage. Check the timestamped `event-pipeline-*.log` in the workspace root for failed or blocked stages.

```powershell
.\tools\test-event-pipeline.ps1
.\tools\test-event-pipeline.ps1 -Stress
```

To list ignored fixtures without running them, use the same features as the pipeline.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- --ignored --list
cargo test -p screen-fix-native-observation --release --lib --features context -- --ignored --list
```

## Output and inspection

The selected output directory contains `attempts/attempt_<id>/`:

```text
manifest.json
raw/input.jsonl
raw/context.jsonl
raw/frames.jsonl
raw/stills.jsonl
raw/video/m<monitor>/seg_<segment>.mp4
raw/images/<digest>.png
raw/cursors/<digest>.png
```

Hardware selection tries alternative media-type negotiations before reducing resolution or selecting the existing 15 fps software fallback. Finalized `manifest.encoder_negotiation` and `dev.log` show each probe's strategy, size, FPS and error. A fallback does not by itself prove that the GPU lacks H.264 support. Compatibility on an affected AMD/Intel machine still requires a real recording and `verify_attempt`.

The manifest and journals use package format v7, and the reader also opens legacy v6 scalar mappings. Automatic late-event media repair is implemented; see the [correction rules](doc/SCREEN_FIX_ARCHITECTURE.md) and [pending Windows execution checks](doc/SCREEN_FIX_EVENT_REVOCATION_ACCEPTANCE.md). The [M1 journal schema](doc/SCREEN_FIX_M1_JOURNAL_SCHEMA.md) lists every row kind and field per stream, marked as PDF or extension, with the loss and health vocabularies and the validation rules.

| Evidence | How to join it |
| --- | --- |
| Clock | `manifest.clock` records the QPC origin and frequency, measured UTC FILETIME brackets labelled by admission epoch, and both the actual Stop and last admitted cutoff. UTC is sampled at Start, at intervals of up to 60 seconds while the attempt is active, and at Stop, including while paused. When stopped from pause, the cutoff remains the time admission closed. Interpolate UTC within the same continuous interval. Context records describe pauses and discontinuities. |
| Selected displays and actual modes | `selected_displays` is the request. `monitor_capture` holds the last known mode and aggregate counters. `monitor_epochs` records activated capture and geometry versions. Context records describe missing/reconfiguring displays and topology. A segment lists its own resolution, effective FPS, hardware/software selection, configured bitrates and opening capture/geometry identities. |
| Event timing | Journal `recv_t_us` orders rows by logical receipt, with `seq` breaking ties. `source_t_us` is null when the provider has no session-clock timestamp. Raw Input, hook and WinEvent ticks carry `tick_ms` and `tick_uncertainty_us`, with `late` null when unclassifiable or based on an injected hook. Context rows triggered by a matching WinEvent carry `win_event_recv_t_us` for the native callback receipt used by the lateness check. Their `recv_t_us` describes the context poll. UIA completion and cursor observation retain separate times. |
| Profile and input | The manifest records stub revision, approved identity count, requested options, helper registration, bounded observed devices/settings and unavailable evidence. Device descriptors are observed across the attempt, including devices that may have been removed. Missing calibration is explicit. |
| Selected input source | Optional `source_evidence` records accepted source coverage, observed protected launch/attachment/configuration/registration/stop stages, and blind or uncertified intervals. `input_registration` and `input_capture.registration` record standard helper registration. |
| Key transitions | Approved native `key_down` and `key_up` rows carry `vk`, `scan` (the make code with its E0/E1 prefix folded in; the prefix is also in `scan_prefix`) and `key`, with separate `raw_input` and `keyboard_hook` witnesses. A missing witness is `null`. `VK_PACKET` scan fields are `null` because the units belong to `text_commit`. `mods` lists the sides held after the transition (`shift_l`, `ctrl_r`, …) among the known sides in `mods_known`; a side missing from `mods_known` is unknown. `repeat` is `null` when the press state is unknown. Synthetic edges carry `synthetic: true` and their `boundary`, with both witnesses `null` and empty `mods` and `mods_known`. |
| Pointer, pen and blind rows | `pointer_down`, `pointer_up`, `pointer_move` and `scroll` carry `pos`, `pos_recv`, `monitor`, `delta` and `warp` as evidence objects, `held` (buttons 1–5 after the row), `mods` and `coalesced`; button rows add `button` and `button_physical`. `pen` rows lift `xy`, `tip`, `in_range`, `pressure`, `tilt` and the other INP-11 values from the decoded HID report and keep the per-field evidence in `fields`. `blind` rows (`reason`, `start_us`, `end_us`) and `input_health` rows are in `input.jsonl`. |
| Windows, focus and elements | An approved `foreground` row carries `pid`, `exe`, `product`, `version`, `version_string`, `rect`, `monitor`, `title` and `class`; an unapproved one is only `approved: false`. `focus` carries `uia`, `caret` and `ime`; `element` carries `trigger`, `pos` and `uia`. `uia` is the element (`control` by name, `framework`, `editable`, `password`, `name`, `rect`, …) or the read outcome, such as `"timeout"`. |
| Hung applications | In `context.jsonl`, pair `app_hung` boundaries by `process`, `window`, and `thread_id`. A verified Ghost continues the original window’s interval. An unresolved Ghost produces an unattributed `app_hung_ghost` marker with `association: "unknown"`. `app_hung_coverage` indicates limited observation. Process-scoped `app_busy` rows with `scope: "process_hung"` report the hung contribution to busy state. Pause and Stop end observation without establishing recovery. Settled images and hung evidence cannot establish operation completion. |
| Encoded frames | Join `monitor` and `segment` to the MP4; the index carries `frame_in_segment`, decoded-local `pts_100ns` and duration. `pts_us` is the slot start, `slot_decided_t_us` the slot decision, and `source_t_us` and `capture_recv_t_us` the frame's capture time and receipt. `recv_t_us` is the capture receipt only on a row that newly selects a frame. On a repeated or frameless row it is an ordering receipt that keeps the stream order and can be earlier than `slot_decided_t_us`; use the other times for timing. On repetition, `obs_id` and the native frame identity are reused. A skipped slot has an explicit `reason` and no encoded sample reference. |
| Native stills and cursor assets | `stills.jsonl` has one row per target for a trigger, subject to delivery and routing rules. `event_ref` locates the causal input journal row by stream and sequence. `frame_obs_id` and `frame.id` identify the actual source even if it has no corresponding video sample; pre-motion and pre-action rows add `seen_obs_id`, and `seen_file` only when the seen image differs. A `still` row's `file` is `images/<digest>.png`, relative to `raw/`, and rows can share the same PNG. A `still_dropped` row gives its `reason`. `geometry`, admission and save fields preserve selection provenance. In `context.jsonl`, an available `cursor_asset` references the optional cursor PNG and XOR mask by attempt-relative path, independently of screen pixels. |
| Controls and loss | `context.jsonl` contains recorder controls, checkpoint request IDs and pause/resume/Stop evidence. `input.jsonl` contains blind intervals and the synthetic edges of held-state boundaries. Every journal has its own sequence and receipt order. A loss is a `gap` row with `reason`, `producer`, `count` and `count_known` (`count` is `null` when unknown), the original receipt bounds `first_recv_t_us` and `last_recv_t_us`, and native sequence or QPC bounds when known; the row's own `recv_t_us` is its admission receipt. Privacy-sensitive losses are only counted in the manifest. Health conditions are `health` rows, or `input_health` rows in the input stream. |
| Health summary | `manifest.health` sums the persisted rows across streams as `pauses`, `gaps`, `blind_intervals` and `dropped_stills`, with `recovered_prefix: false`. It adds unapproved-foreground suppression intervals and their duration, per-stream `dropped_by_reason` and `suppressed_by_class`, activity losses, omitted health conditions and undelivered frames. Each `manifest.streams` summary keeps the stream's own row, gap, health, pause, blind and unavailable counts. |
| Measurements | Closed journals report rows, loss, reserved entry/byte peaks and flush counts and latency. Capture reports native allocation and pressure counters. Video reports slot outcomes and repetitions. PNG records pressure, deduplication, and maximum queue and processing duration. These are producer measurements and buffer accounting, not end-to-end acceptance measurements. |

`package::metadata::PackageReader::open` loads the manifest. `artifact_for_uri` resolves canonical attempt-relative paths, and `open_artifact` checks identity, kind/inventory and file shape. The reader exposes a summary when source evidence is present. The callable `PackageReader::validate_gates` (`core/src/package/reader.rs`, formerly `validate_v5_artifacts`) is a read-only, platform-independent API for later package inspection. It reads each listed journal once (context first) and checks the M1-10 acceptance gates 1–4 and the index part of gate 2. Gate 1: every row parses, `seq` increases by one, `recv_t_us` never decreases, and gap and health rows are well formed; row counts, last receipts and gap totals reconcile with the stream summary and the manifest `health` block. Gate 2 (index part): listed segment files exist with their published size; encoded frames rows name a listed segment with consecutive frame indexes and increasing PTS, within its frame count; still and cursor references point to inventoried PNGs whose header, size and dimensions match the manifest `images`/`cursors` lists; still `event_ref` values name an input action row. Gate 3: every key or button press outside pause, blind, gap, discontinuity and suppression intervals is released, presses open at a pause boundary are closed there by a synthetic release, and a release without a press carries `press_unavailable`. Gate 4: inside a pause interval the context journal holds only boundary, loss, health and unapproved-foreground rows, input rows are only gap, blind, health or suppression rows, no frames row belongs to a paused slot and no still is triggered. A complete package is checked strictly: every stream summary is present, each monitor's slots are contiguous and fully counted, and each segment's frame count and extent match its frames rows. The first failing rule is returned. Gate 2–4 violations name their gate, stream and row; parse, order and reconciliation failures name the stream and row. The same strict gates also run on the Stop repair path through `MetadataOwner::validate_repair`, for staged and installed revisions before Complete publication. The gate 2 decode comparison is a separate Windows check and not part of it: during recording the per-monitor segment verifier decodes each finalized segment and checks its timing and dimensions before the MP4 is published (a rejected or overdue verification leaves the `.part` file and marks the slots `segment_unverified`). `package::verify_attempt` repeats that comparison on a closed package (see below). Stop joins admitted producer work and reconciles inventory and closed stream summaries before atomic manifest publication. It does not reopen and decode the entire completed attempt.

A `complete` v7 attempt (with legacy v6 reader compatibility) has certified required closure, including usable video from every selected monitor. It can contain accounted losses or degraded encoding modes. Cancellation, approval suppression, unverified required streams and finalization failures can leave an `incomplete` attempt. Pending and part files are not published artifact references. A timeout before authorization can leave the initial incomplete manifest and physical files from the closed prefix.

### Verifying a recording

```text
cargo run --release -p screen-fix-core --example verify_attempt -- <output>/attempts/attempt_<id>
```

The verifier only reads the attempt; it never repairs or changes it. It opens the package with `PackageReader::open`, runs `validate_gates` (gates 1–4) and, when they pass, decodes each published segment in software and compares every decoded picture with its `encoded:true` frames row (PTS and duration within 1 ms; the decode part of gate 2). It prints the streams with their row counts, the video slots and segments, the image counts and the source summary, then one line for gates 1–4 (`PASS`, or `FAIL` with the gate, stream, row and reason of the first finding), one line per decoded segment and `Result: PASS` or `Result: FAIL`. The exit status is 0 when everything passes, 1 on any finding and 2 when the package is missing or cannot be opened.

## Current limits

- Pen pressure is recorded only when observed through the selected native HID path. Vendor tablet mode and per-application settings are unknown/unavailable. No Wintab context is opened. The touchpad SPI and contact-report paths are present. Per-device Precision Touchpad Feature Type is explicitly unavailable because blocking Feature IO on the Raw Input owner has no deadline. No MIDI path is required by M1.
- The 300 MiB per 4K monitor figure is a measurement target. Native texture and queue counters do not include the complete GPU/driver footprint.
- M2–M6 cover task/file workflows, production application adapters, full privacy/review, delivery views, upload and server services. The stub and fixture routes here do not implement those services.

The [Windows technical specification](<doc/Intercall Recorder technical spec v1 Windows.pdf>) and the [M1 specification addendum](doc/SCREEN_FIX_M1_SPEC_ADDENDUM.md) define the capture scope. The [M1 architecture](doc/SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md), [M1 algorithms](doc/SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md), and [elevated capture specification addendum](doc/SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) describe ownership, publication and protected capture.

The included source revisions were reviewed statically. Windows compilation, execution, signing, installation and hardware validation remain unverified.

See [architecture](doc/SCREEN_FIX_ARCHITECTURE.md) for Stop, repair and verification.

### CTX-10 and Stills packet regression (Windows)

Run from the workspace root. The synthetic replay covers clicks 232 and 603, scoped withdrawal, the original Input link, FIFO publication and Stop. It does not exercise a live UIA provider.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_ctx10_ package::journal::tests r17_stills_packet_ r17_settled_gap_ --nocapture --test-threads=1
cargo test -p screen-fix-elevated --release --lib -- --nocapture --test-threads=1
```
