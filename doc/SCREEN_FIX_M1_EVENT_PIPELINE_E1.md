# E1 ownership and API audit

Date: 2026-12-02. Scope: E1 of SCREEN_FIX_M1_EVENT_PIPELINE_PLAN.md.
Status: E1 design/audit and test preparation complete. Independent static review
accepted the corrected return boundary. Windows build/run evidence remains pending;
E3 integration/shipping waits for those results, E2 may proceed.
No production worker split or scheduling change is included. Original PDF unchanged.

## Existing ownership and reuse boundaries

| Existing code | Owner and operations | Migration boundary |
| --- | --- | --- |
| wgc.rs Capture | item, pool (3 internal buffers), session, subscriptions; TryGetNextFrame, Recreate, session/pool Close | Intake owns lifecycle. Return worker only owns acquired frames. Recreate/teardown require all acquired frames of that generation returned and callbacks quiesced. |
| wgc.rs newest | Takes at most three frames, closes replaced candidates inline | Preserve selection semantics; move every replaced-frame Close to return executor, accounting for the same acquired-frame permits. |
| wgc.rs BorrowedFrame | Owns frame; source SystemRelativeTime and receipt QPC; Surface/texture access; explicit Close and Drop fallback | Move-only future lease. Drop must route closure to the return owner after the source CPU scope ends. No frame/surface use after return. |
| monitor.rs take_frame | Admission rejection, elevated staging-full rejection, native copy followed by explicit Close; errors can reach Drop | All paths must use the same eventual lease state machine. Current source Close follows submission, not an explicit native-copy completion event. E1 does not change it. |
| monitor.rs lifecycle | Capture replacement on activation, loss and finish; approval wait and epoch checks | Preserve authorization decisions, deadline origins, content time and generation boundaries; no channel operation grants permission. |
| native.rs | NativeImages and HeldFrame; copy into retained GPU history; staging copy | Keep current GPU history accounting (4) and destination allocation. Keep source-copy submission separate from destination-consumer readiness. |
| readback.rs, pixels.rs | One staging texture; nonblocking Map, row copy, RAII Unmap; raw-buffer ownership | No mapped pointer crosses a channel. RAM jobs move only after row copy and Unmap. Keep shared RAM capacity 20. |
| gpu.rs | Converter, context, pending conversion/fence; video processor Blt; software staging | Preserve one pending conversion. Completion notification must not be confused with approval or publication. |
| hdr.rs, monitor.rs thumbnail paths | Tone mapping and content analysis | Keep existing automatic still/video-change functions; this stage does not remove processing. |
| video.rs, encoder.rs | Video handoff; hardware MFT DXGI device manager can share capture device | Preserve ID3D11Multithread protection already installed by capture_device. Application single-owner context is not exclusive access by MFT. |
| stills/*, still_png.rs | Rc/RefCell graph on current owner; existing PNG worker owns its CPU/write work | Keep graph on GPU owner. Do not mark Rc state Send or wrap everything in a shared mutex. Reuse PNG executor. |

Close inventory includes newest replacement, explicit BorrowedFrame::close,
BorrowedFrame::drop, Capture::close_resources and Capture::drop. Pool/session
Close is distinct from individual frame Close. Retaining an ID3D11Texture2D COM
reference alone is not proof that a checked-in WGC surface will not be reused.

## Planned ownership messages (E3, not implemented here)

| Message | Payload | Transfer/completion rule |
| --- | --- | --- |
| FrameReady | readiness revision, monitor/generation | Coalesced notification; no frame ownership. Drain then recheck revision before sleeping. |
| FrameLease | owned frame, source time, receipt QPC, generation, acquired-frame permit | No Clone; permit covers intake, queued, active GPU and pending return. At most three acquired leases across these stages. |
| DestinationReady | destination identity/generation and verified readiness result | Not a source-return gate. Never turn timeout, S_FALSE or removed-device sentinel into successful output. |
| ReturnFrame | owned lease and existing permit | Reserve return capacity before accepting work. No dependence on PNG/output progress. |
| Returned | generation and released permit | Produced after Close; generation barrier waits for all returns before Recreate/session/pool teardown. |
| RamReady | owned raw buffer, original timestamps, selection/approval metadata | Existing shared RAM20 accounting continues through queue and active worker; no second image queue. |
| Stop/Revoke | generation/control state | Separate wake from data capacity. Stop requests are nonblocking; joining is performed only after ownership acknowledgements. |

## Verified return boundary and failure handling

The earlier audit introduced a stronger condition than the existing implementation:
waiting for explicit GPU completion before WGC Close. That condition is removed,
not worked around. Microsoft's ScreenCaptureforHWND SimpleCapture::OnFrameArrived
submits CopyResource, ends the source/frame scopes, then calls Present1; it has no
source-completion wait. WGC documentation forbids retaining application references
to checked-in source surfaces. Frame metadata declares Agile/Both. Combining this
published usage with exclusive ownership and a channel happens-before relationship
supports moving Close to another thread. This is an engineering conclusion from
those sources, not a new claim that COM references prevent pool reuse.

Concrete protocol:

1. GPU owner owns the lease during scoped Surface/GetInterface/source-copy access.
2. Reuse NativeImages::copy: immediate CopySubresourceRegion followed by Flush.
   For HDR the initial target is tone_map.scratch; finish_copy later consumes that
   owned scratch. Do not substitute an unrelated BGRA completion marker.
3. Exit the source scope, releasing application source texture/surface aliases.
   All source CPU API calls have returned; no deferred source commands exist.
4. Move the frame lease and its permit to the reserved return queue. The sender
   cannot access the frame again. Return worker calls Close exactly once, then
   releases the frame interface and reports its result. Permit is released on
   success; on Close error it is retired and admission to that generation stops.
5. Destination consumers retain their own synchronization and authorization rules.
   Source return does not certify pixels, PNG publication or video readiness.

| Situation | Concrete handling |
| --- | --- |
| Allocation, size or admission failure before source copy | End source scope if entered; transfer unused lease to return worker. |
| Immediate copy/Flush returned | Drop source aliases; transfer lease; Close on return worker without source fence. |
| Later destination Signal or event registration fails | Return source identically; invalidate affected destination work and use existing terminal fault policy. No source quarantine or new fallback Map. |
| Diagnostic query is S_FALSE or event times out | No successful destination completion claim. Source return does not depend on diagnostic status. |
| Device removed | Stop generation admission/publication; end source API scopes; return remaining leases; drain return ownership, then unsubscribe and tear down session/pool and dependent resources. No automatic restart. |
| Close returns an error | Report it, release interface on return worker, retire permit, stop generation; drain remaining owners and attempt session/pool cleanup. Never count the frame as successfully returned for new admission. |
| Native API has not returned | Worker remains inside that call; controller reports existing terminal timeout/failure, never successful Complete. Do not terminate a Rust thread or release its owned objects from another thread. |

Pool methods belong to intake; frame.Close belongs to return. Pool Recreate/Close
and session teardown are serialized behind drained old-generation ownership.
This retains the existing OS-native cleanup boundary. No new polling loop, second
staging allocation, source fence or process-abort production policy is introduced.
The long duration of Close may remain inside the return executor; E3 isolates it
from dispatcher/GPU servicing, rather than promising to accelerate the driver.

Destination notifications still need explicit registration lifetime management in
E4. A timeout does not cancel a successful SetEventOnCompletion registration, and
no null-handle blocking registration is inserted into dispatcher code. This is
separate from WGC source ownership; the GPU diagnostic probe retains its handles
until all registered notifications finish and contains unresolved test failures.

## Manual probes and honest coverage

New modules are cfg(test) only. Both hardware tests are ignored by default.
Run from an interactive Windows desktop, each command separately:

```powershell
cargo test -p screen-fix-core --release --lib e1_transfer_types_are_send
cargo test -p screen-fix-core --release --lib e1_gpu_completion_and_fallback -- --ignored --nocapture --test-threads=1
cargo test -p screen-fix-core --release --lib e1_wgc_transfer_return_resize -- --ignored --nocapture --test-threads=1
```

Repeat with `--features dev-log` before the test filter to check both builds.

- GPU probe: three modes (normal fence, omitted Signal, omitted registration),
  synthetic BGRA texture, event waits without periodic polling, raw query proof,
  exact readback pixels. It independently awaits every registered event before
  releasing its OS handle. Omissions do not simulate device removal/driver errors.
- WGC probe: own generated test window, 16 transferred frames over two pool
  generations, a dedicated Close thread, bounded channels and at most three
  outstanding frames, unchanged source/receipt times checked at return, fully
  drained old generation before resize. Reuses BorrowedFrame::with_texture,
  NativeImages::copy and BorrowedFrame::close. No query/fence/Map is waited before
  handoff. After Close acknowledgement the test reads the owned destination and
  checks its digest again after further WGC acquisitions. Four native slots and
  the existing single staging are reused; previous generation is dropped before
  allocating the next. It captures only its own window and writes no images.
  Full dispatcher integration remains E3/E5 work.
- The return worker and intake may run concurrently; this fixture does not assert
  measured overlap or prove behavior on every Windows/driver combination.
- During unresolved GPU/return operations an armed guard aborts the **test
  process** on failure rather than unwinding into resources still in use. Run
  these probes separately. This is diagnostic containment, never production
  cleanup, and a process abort is a failed test, not a successful result.
- Bounded event/ack waits do not bound a driver API call that hangs internally.
  If the test process stops responding, terminate that test manually; a future
  subprocess watchdog would improve harness isolation, not resolve E1 safety.

Assistant validation: static inspection only, no compilation/test execution.
Windows results are pending. Existing burst/stress success does not validate
this new threading boundary. No automatic stage advancement on passing Send.

## Sources

Primary source for the preserved submission/return order:
https://github.com/microsoft/Windows.UI.Composition-Win32-Samples/blob/master/cpp/ScreenCaptureforHWND/ScreenCaptureforHWND/SimpleCapture.cpp
(OnFrameArrived: CopyResource, nested scope ends, then Present1, then Recreate.)


- https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe
- https://github.com/MicrosoftDocs/windows-dev-docs/blob/docs/hub/apps/develop/media-authoring-processing/screen-capture.md
- https://github.com/robmikh/Win32CaptureSample/blob/main/Win32CaptureSample/SimpleCapture.cpp
- https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11devicecontext4-signal
- https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11devicecontext3-flush1
- https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-seteventoncompletion
- https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro

E1 exit checklist: ownership/resource/message inventory complete; source-close
boundary and error handling specified; threading/preconditions documented; ignored
fixtures prepared; independent static review accepted. No project build/run was
performed by the assistant. Windows outcomes are explicitly pending.

Continuation: E2 notification wiring. Collect Windows probe results before E3
integration/shipping. Preserve domain algorithms and accepted resource limits.
