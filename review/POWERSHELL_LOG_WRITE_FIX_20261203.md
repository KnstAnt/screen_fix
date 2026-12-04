# PowerShell summary-log write correction — 2026-12-03

The user reported Add-Content/GetContentWriterArgumentError, "Stream was not
readable", while the runner copied the first native stage output into its summary.
This is a runner logging failure, not a Rust assertion. The stage process had
already exited before this replay; its independent 001.log retains its output.
The report alone does not establish why the PowerShell content provider failed.

Only tools/test-event-pipeline.ps1 changes. File.AppendAllText with explicit UTF-8
replaces Add-Content and bypasses the content provider. Write failures are reported
once immediately and latched; they do not stop remaining test stages. Aggregate
status fails if summary logging failed. A second check before PASS and an explicit
console RESULT FAIL plus exception in finally cover late result/footer failures.
Pop-Location precedes the final exception. Native logs, test selection, process
isolation, exit checking, timeouts and all Rust source remain unchanged.

No PowerShell runner, build, application or Rust test was executed by the assistant.
The change requires confirmation on the user's Windows PowerShell 5.1 environment.

The independent critic accepted the final script statically; no mandatory findings remain.
