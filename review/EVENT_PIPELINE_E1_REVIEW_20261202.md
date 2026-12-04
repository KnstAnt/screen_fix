# E1 final review — 2026-12-02

Independent critic accepted the corrected E1 design/audit and test preparation.
Windows builds and manual runs were not performed; they remain required before
E3 integration/shipping. Production threading is unchanged.

## Design correction

An earlier review imposed a new source-completion fence before WGC Close.
Primary-source review of Microsoft's ScreenCaptureforHWND example showed that
this is not required for the existing immediate-copy path. The corrected boundary
preserves CopySubresourceRegion + Flush, ends application source aliases, transfers
the exclusively owned frame and calls Close on its return worker. Destination
readiness and notification lifetime remain separate. The critic explicitly
withdrew the additional source-completion requirement on this evidence.

No new source fence, source quarantine, blocking Map production fallback or
process-abort production policy is introduced. Close failure retires the permit
and ends its generation; it is not counted as successful reusable capacity.

## Static test review

- Actual BorrowedFrame/NativeImages copy and close methods reused.
- At most three outstanding leases, four native destinations and one staging.
- No GPU query/fence/Map before frame handoff.
- Destination readback occurs after Close acknowledgement; a retained destination
  is hashed again after subsequent acquisitions to check stability.
- Source and receipt stamps checked; old generation drained before resize, old
  native pool released before allocating the next.
- No claim of known expected WGC pixels or measured concurrent API overlap.
- GPU notification probe waits each registered event before releasing its handle.
  An armed probe-only guard contains unresolved failures by terminating the test
  process before resource unwinding. This remains diagnostic-only behavior.
- No confirmed static type/visibility errors found; BorrowedFrame send error does
  not require Debug. Send checks include the actual BorrowedFrame wrapper.

Earlier event-handle unwind finding was corrected and remains fixed. No builds,
tests or benchmarks were executed by assistant or critic. Plan/audit wording and
scope accepted together; no unrelated production behavior change.

Delivery is the final replacement E1 delta, including its module wiring so the
previous incomplete E1 archive is not required. Other project fixes are excluded.
All archive entries have refreshed Europe/Moscow timestamps; CRC and byte equality
are checked separately from code correctness.
