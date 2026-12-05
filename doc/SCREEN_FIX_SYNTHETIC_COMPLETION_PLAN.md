# Synthetic readiness completion plan

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

Date: 2026-12-03. Scope: the final event-pipeline readiness audit. Original PDF and domain algorithms remain unchanged. Each item requires independent critic acceptance. Author/critic validation is static; Windows execution remains user-run.

1. Reliable validation evidence. Preserve the existing runner stages, capture native stdout/stderr completely with explicit stage/exit markers, include retained targeted hardware regressions, and correct feature-specific warnings without removing diagnostics.
2. Production completion/return boundaries (A6/A7). Exercise production GPU completion registration failures and cancellation with other live registrations; strengthen the gated Close test with actual GPU work serviced before gate release. Keep fault injection test-only.
3. Capture integration (A1–A5 and video path). Add controlled fixtures that exercise existing capture/video/still/lifecycle methods, covering concurrent approval wait, three video submission routes, stale permission/epoch results, pause/stop/format barriers and suspend retirement/drain. Retain pixel/time/resource assertions and original deadlines. Do not claim a helper-only model is full capture integration.
4. Integrated review and evidence ledger. Update acceptance documentation with observed prior passes and new test-to-requirement mapping, mark new Windows results pending, review final changes with the critic, and deliver only this delta with fresh file/ZIP modification times.

Exit: implementation/test preparation for every item accepted statically; final runtime readiness remains pending the newly added tests on Windows. Do not claim tests were run by the assistant.

## Implementation ledger

- Item 1: implemented and independently accepted statically. Native stdout/stderr are merged before PowerShell 5.1 interpretation and written with stage and exit markers. Conditional diagnostic variants/imports retain the enabled vocabulary.
- Item 2: implemented and independently accepted statically, including terminal reporting through the item 3 CaptureOwner fault path. New ignored tests cover neighbour registration survival, actual GPU service while Close is gated and WGC lease cleanup after destination failure.
- Item 3: integration probes implemented and independently accepted statically. Existing service and resource replacement blocks were extracted for direct testing. Final A2 review found that release_waiting could deliver before the unavailable-video check; that check now precedes the first delivery/submission. The regression primes a readable pending result before marking the channel unavailable. Other service operations retain their order. Test-only controls hold policy/PNG progress and supply lifecycle facts; D3D, conversion, publication and journal operations remain real.
- Item 4: integrated changes and evidence documentation independently accepted statically; delivered as a delta against the audited baseline. New tests have not been executed by the author or critic.

## Scenario-to-production-method matrix

| Audit item | New check | Production operations exercised |
| --- | --- | --- |
| A1 | e5_capture_pending_approval_services_other_work | approval_decision under real policy write contention; CaptureOwner::service_ready; thumbnail/readback completion; real PNG worker; unchanged conversion deadline |
| A2 | e5_capture_three_video_routes | Resources::publish, Resources::release_staged, VideoFeed::release_waiting/deliver; preceding readable result remains uncollected; hardware texture and software NV12 memory inputs; exactly-once observation identities; service_and_stale_video additionally checks unavailable-video discard |
| A3 | e5_capture_pause_resume_and_stop_drain | CaptureOwner::on_pause/finish; finish_stills; real PNG write held at process entry; control acknowledgement/reopening; Native/Readback/Encoding boundary cases |
| A3 | e5_wgc_pending_source_lifecycle | Real WGC BorrowedFrame owned by Intake; same-admission retention and Pause/Stop/format/epoch cancellation; bounded capture close |
| A3 | e5_capture_retirement_format_and_fault | on_format_reply barrier, retire_destinations and actual replace_resources; weak ownership checks before new pool allocation |
| A4 | e5_capture_service_and_stale_video; e5_capture_revoked_png_cannot_publish | production policy/epoch checks at VideoFeed::deliver and real PNG authorization after revocation while its worker owns pixels |
| A5 | e5_capture_retirement_format_and_fault; e5_capture_pause_resume_and_stop_drain | update_retirement with suspend marks; suspend/resume during actual finish_stills wait with PNG still held; two observed waits retain original input/progress deadlines and no early pause acknowledgement |
| A6 | e5_return_close_gate_services_real_gpu | existing return executor gate remains closed while production GPU owner copies, notifies, maps and checks pixels |
| A7 | e4_production_failure_preserves_other_registrations; e5_wgc_source_return_after_destination_failure; e5_capture_retirement_format_and_fault | Prepared::submit failure points, WGC lease Drop/close, CaptureOwner::finish -> fault report and Stop |
| Video encoder | e5_encoder_selected_and_forced_software | Existing select/probe_input/self_check; automatic choice and forced software; 30 H.264 outputs, PTS/order, negotiated shape/rate, no B slices and IDR checks |

## Limits

The owner fixture constructs CaptureOwner directly with synthetic admission and a synthetic display description; it calls the same production service/lifecycle methods, not a duplicate state-machine model. OS monitor resolution and WGC intake remain covered by their separate real-window tests. The replacement probe exercises the allocation method and gate, not a physical desktop mode switch. Converter tests cover hardware texture vs software memory transport; they do not measure a real encoder's sustained FPS or validate every AMD driver. The separate encoder test reuses the existing startup self-check for actual H.264 output. Automatic selection may choose software; this is not proof of hardware encoder or AMD compatibility. Elapsed time includes the normal input pacing. It reports elapsed time but does not assert a sustained end-to-end video throughput guarantee.

The manual OS/sleep/desktop tests remain necessary after new Windows synthetic tests pass. No fresh runtime pass is claimed by this document.

## Independent acceptance

The critic accepted items 1, 2, 3 and 4 individually on 2026-12-03. No build,
typecheck, formatter, test or application was run by either agent. Apply the
delta to the audited full E4/E5 source plus its Map retry correction, then run:

```powershell
.\tools\test-event-pipeline.ps1
```

The original PDF, prompts and existing stress matrix are unchanged. The delta
contains no source deletion and no buffer-capacity or capture-contract change.

## Runtime evidence update — 2026-12-03

The user subsequently ran the final source revision: ordinary core 132/137,
recorder release build, E4 3/3, E5 12/12 and selective regression 1/1 passed.
The complete event-pipeline-20261203-071520.log ends with RESULT PASS. The critic
accepted synthetic readiness based on this evidence. The following full stress
matrix also passed, with all nine peaks saving 20/20 and post-feed drain
2.168–2.540 seconds. These results supersede the earlier pending-runtime status
in this document. Manual recording/lifecycle validation is the next gate.
