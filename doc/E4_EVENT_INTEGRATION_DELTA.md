# Destination/PNG event integration delta — 2026-12-03

Apply over the previously delivered screen_fix_e4_scheduling_delta_20261203.zip
and its existing project base. This archive contains only this latest connected
implementation/test/documentation change. It is not a full or cumulative archive.
There are no file deletions. The original PDF is unchanged.

Implemented: fixed destination completion ownership, notified conversion/
thumbnail/readback, event-driven capture/PNG waits with domain deadlines,
decision and capacity publishers, retirement during lifecycle transitions,
non-overlapping old/new raw pools and bounded compile-time dev-log diagnostics.
Existing selection, automatic screenshots, source times, privacy checks, single
PNG owner, digest registry, publication and video pacing are retained.

Added deterministic regressions, production completion-owner and real WGC event
fixtures, and the full-resolution 20-frame/1+5-second real PNG/journal matrix.
The independent critic accepted the connected slice by static review. No build,
formatter, tests or application were run by the author/critic. The precise
remaining Windows acceptance boundary is documented in
SCREEN_FIX_M1_EVENT_PIPELINE_ACCEPTANCE.md.

Run from the project directory:

```powershell
.\tools\test-event-pipeline.ps1
```

The script retains a timestamped log and stops on a failed command. It does not
run automatically. Optional -Stress includes the existing long measurement.
Changed source/document mtimes and ZIP timestamps are refreshed at packaging
(Europe/Moscow for ZIP entries), so extraction exposes these files as newly edited.
