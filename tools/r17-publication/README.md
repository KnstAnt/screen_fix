# R17 · Publication comparison

The comparison script reconstructs the historical baseline in its temporary copy.
For the installed implementation run the following command directly in the workspace.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_action_ r17_id_only input_revocation r17_pairing_ rotation_ --nocapture --test-threads=1
```

Extract at the workspace root containing Cargo.toml. Use Windows PowerShell with cargo.exe and git.exe on PATH. The launcher creates an isolated source copy in TEMP, applies the comparison patch there and removes that copy on exit. Only test binaries under target/r17-publication and logs remain. Do not redistribute these binaries.

```powershell
.\tools\test-r17-publication.ps1 -Log .\publication-tests.log
.\tools\test-r17-publication.ps1 -Native -Log .\publication-live.log
```

Current preserves both decisions. Gate removes the minimum age of a key and a confirmed text event. Pending classification, IME evidence, focus confirmation, redaction and certification still apply. Control allows a known public release at the head with an empty Gate and an unambiguous currently visible hotkey candidate after both sources have progressed. It retains the existing fallback, prefix lookahead, and deadlines. Both enables both experiments.

## Interpretation

The six synthetic tests use actual control classification, held state, focus evidence and IME logic with scripted arrival, progress and publication readiness. The FIFO test drives a model of ordered publication. UI Automation and focus notifications are synthetic. Each negative control asserts the expected difference. A passing test does not imply equivalence. Check equivalent=false for a late competing key or focus change. The long Ctrl test reports the initial prefix even if it is already classified as application input. The following regression group runs the existing tests in Current.

## Live run

The launcher builds the actual recorder and standard input helper with a private target directory. Four independent UI launches use the same binary. Use an ordinary approved non-elevated application and a disposable window. This makes real recordings with normal attempt files. Use only dummy input. Never use live credentials or sensitive content, including during focus changes. No real password entry is needed.

For each mode start one attempt. Repeat the same actions at least 30 times for useful medians. Tap a harmless key, press Ctrl+C on dummy data, release Ctrl and immediately click and scroll. Hold Ctrl for a second before a checkpoint chord. Pause, resume, stop, wait for the attempt to finish and exit the UI. The next mode launches automatically. Compare similar sample sizes. Repeat in reverse order to reduce drift.

```powershell
.\tools\test-r17-publication.ps1 -Native -Modes Both,Control,Gate,Current -Log .\reverse.log
```

The phase publication_live contains QPC measurements in microseconds. ipc_* starts at each native receipt and ends after validation in InputHelper. Other stages start at the ordered row's first packet QPC and end immediately after submit_linked returns. Commit starts at observed_at. This measures journal ingress, not disk writes or final retention. Packet and row counts differ. Do not subtract quantiles. Each owner reports at disposal, with at most 65536 samples per stage. INCOMPLETE identifies missing kinds. An ordinary key release and a modifier release have different stages. No event payload is added to the latency metrics. Logs append across launches. Compare the synthetic cases for equivalence and use live runs for latency only.
