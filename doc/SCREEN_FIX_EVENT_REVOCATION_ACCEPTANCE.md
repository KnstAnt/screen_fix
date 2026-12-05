# Event revocation acceptance — 2026-12-03

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

Implementation: R1–R7 connected. Independent static review covers the combined owner,
repair, reader and publication path. No build, typecheck, formatter, test or application
was executed in this session, as required by the project context. The following execution
checks remain for the Windows qualification pass; they are not reported as passed.

## Automated fixtures supplied

- Native delivery, loss, source-time normalization, stale publication, Pause/Stop/source
  races and observer closure: existing foreground/frame-policy/journal fixtures.
- Accepted-prefix flush versus final seal, interruption, source ordering, delayed A-B-A,
  uncertain overlap and allowed islands: `package/revocation/journal_tests.rs`, timeline
  and reconciliation fixtures. Source time is not inferred from callback time.
- Empty admission followed by ordinary/elevated lifecycle boundaries; final boundary
  mismatch and interrupted domain build: `package/revocation/repair_tests.rs`.
- One logical slot with two retained physical fragments; revoked/unchanged descriptors;
  v7 logical versus physical counts, v6 extension refusal and overlap rejection:
  revocation repair fixtures and `package/tests.rs`.
- Shared PNG digest survives; solely revoked PNG and `.pending` are removed; early
  cancellation preserves originals; both before/seen columns count references:
  Windows `repair.rs` fixtures.
- Ordinary silence beyond the old TTL, final clipped slots at Pause/Stop, hard repair
  deadline precedence and refusal of Complete before final receipt: frame policy,
  video closing and controller repair fixtures.
- Ignored Windows native codec fixture
  `repair_non_idr_chain_and_whole_frame_exclusion`: runs at 10 and 30 FPS and writes an eight-frame
  native H.264 source including a bright forbidden frame and non-IDR pictures; calls the
  real `encode_run` for neighboring whole-frame runs, consumes the source once, and decodes replacements,
  checks timing and retained luminance/absence of the forbidden marker, and checks original
  source bytes remain unchanged during staging. This exercises the real software codec,
  MP4 writer and gate 2; it is deliberately not auto-executed here.

## Windows execution matrix still required

| Scenario | Required observation |
| --- | --- |
| Approved silence, same-process windows, Recorder/foreign foreground, delayed A-B-A | No timer expiry; direct invalidation; final temporal gaps retain available allowed neighbors |
| Unknown/reused process or Ghost, source handoff, lock/sleep | No inherited authority; existing independent elevated/input contracts retained |
| Cut at first/last IDR, middle of dependent chain, repeat, multiple segments, fully revoked segment | Retained decoded pictures and exact timing; no forbidden marker; no accidental whole-segment loss |
| Multiple monitors; hardware capture and software capture | Same final software repair path and source provenance; no concurrent raw-image owners |
| Events arriving during preliminary repair | Final close/drain revision forces full original-inventory rescan |
| Stop beyond ordinary deadline | Responsive Repairing UI, no new capture or concurrent recording; no early Complete |
| Session-end/suspend, low or stale disk sample, codec stall | Existing hard bounds/failure handling; result stays unexportable |
| Rename/journal replacement/deletion failure, PNG orphan or pending copy | No Complete; allowed shared digest retained; required forbidden copies removed on success |
| Final package inspection | v7 fragments/counts, stable references, no repair workspace, correct final revision |
| Resource measurement | Encoder lease/outstanding peaks <=3; bounded per-run resources; record actual codec/process RAM separately |

C6.2 remains the explicit limitation: Windows may not have delivered every prior physical
foreground change before subscription closure. No test establishes a universal delivery
deadline. No automatic crash recovery or full M3 content-redaction claim is made.
