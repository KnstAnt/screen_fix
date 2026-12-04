# E4/E5 nonblocking readback test correction

## Observed Windows result

The E4 notification lifetime probe passed. The production completion owner probe
retired its five registrations, then failed because its first nonblocking Map
returned WAS_STILL_DRAWING. No pixel mismatch was reported: pixels were not read.
This observation does not identify the driver-internal reason for the busy Map.

## Correction

The E4 owner probe and the E5 WGC destination probe now follow the existing
production readback policy: on WAS_STILL_DRAWING, register another one-shot GPU
completion, wait through the event router, then retry nonblocking Map. They keep
the same absolute five-second deadline across retries. Other Map errors remain
failures; exact pixel checks and resource ownership checks remain in place.
E4 reports map_retries and map_elapsed_us; E5 reports map_retries per readback.
The legacy E3 blocking Map path is unchanged. No production code is changed.

## Validation and application

Static review only; the assistant did not build or run tests. Repeat the Windows
runner after extracting this delta over the full E4/E5 source archive:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\test-event-pipeline.ps1
```

The observed failure does not invalidate notification delivery, and this fix alone
does not establish full recorder lifecycle acceptance. Runtime acceptance remains
open until the corrected hardware probes and existing lifecycle checks pass.
