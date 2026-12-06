# GPU detail diagnostics and submission order — static review

Scope: retain all existing observation functions and contract; identify capture
CPU stages and GPU timestamp intervals; prioritize video submission ahead of the
same image's thumbnail commands. Original PDF unchanged.

Independent critic accepted immutable gpu_detail_review_v2 on 2026-12-02 after:
1. Separating CPU operation timing from diagnostic Begin/End marker overhead.
2. Summing hardware smoke-test completions across all summary windows.

Reviewed: raw GetData S_OK/S_FALSE handling against windows 0.62.2 bindings;
bounded query lifecycle and nonblocking polling; error/invalid/disjoint handling;
feature gates and changed draw/poll_rows call sites; immediate GPU execution vs
deferred CPU preparation; unchanged thumbnail coverage, video selection and
GPU4/RAM20; capture finish cleanup after a thumbnail submission failure.
No additional confirmed defects or unrelated edits identified.

New tests: timestamp conversion/invalid clocks; separate timing/error aggregation;
ignored real D3D11 CopyResource timestamp smoke. Existing tests are retained.
No compiler, recorder or tests were run by the assistant or critic. Static checks
included full delta review, bindings inspection, git diff --check and archive
content verification. Windows compilation and the ignored hardware smoke remain
required before claiming runtime validation.

This change does not implement ready-result delivery rescheduling or change the
one-in-flight conversion contract. GPU timestamps locate operation intervals,
not exclusive engine utilization or calibrated queue latency. Diagnostic failures
are visible and do not become recording failures.
