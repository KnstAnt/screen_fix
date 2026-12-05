# GPU4 / shared RAM20 implementation plan

> Current status, 2026-12-04: the user-run 02:41 Windows matrix passed all 31 stages,
> and the latest supplied recording completed with package validation. See
> [current validation and accepted seen behavior](SCREEN_FIX_VALIDATION_20261204.md) for exact coverage and remaining limits.
> Earlier execution-pending/failure statements below are dated historical checkpoints
> and are superseded only for the checks explicitly confirmed in that report.

Date: 2026-12-02. Status: B1–B5 implemented; B6 static review accepted, Windows acceptance pending.
Authority: `SCREEN_FIX_M1_STILL_BURST_ADDENDUM.md` §7, latest user decisions.
Baseline: delivered `screen_fix_still_burst_ram20_delta_20261202.zip` atop encoder
negotiation changes. Reuse existing capture, readback, shared-work, PNG and journal
owners. Original PDF is immutable. No unrelated refactoring or functionality removal.

## Follow-up scheduling plan

The accepted event-driven dispatcher/worker follow-up is specified in
[SCREEN_FIX_M1_EVENT_PIPELINE_PLAN.md](SCREEN_FIX_M1_EVENT_PIPELINE_PLAN.md).
It is planned, not implemented. Its scheduling/owner changes supersede the earlier
single-capture-owner execution guidance only where explicitly stated; the GPU4,
shared RAM20, temporal selection, privacy and publication contracts below remain.

## Goal and boundaries

Four retained GPU history frames; one shared twenty-image RAM buffer per monitor.
Spill potentially needed history before GPU replacement. Resolve events against
both locations. Unconfirmed images lose first; any authorized save reference
protects the entire shared image. Preserve selection, times, privacy and the
existing image/video output formats. No second RAM history reserve or extra GPU
retention queue. Distinguish logical data retention from bounded transfer/video
working allocations, inventorying every physical copy.

## Execution order

### B1 — Measure the early-event path and specify ownership

Read `input.rs`, `input/receiver.rs`, `input/provisional.rs`, `input_helper.rs`,
`monitor.rs`, `native.rs`, `readback.rs`, `stills/*`, `still_time.rs` and schema.
Map source receipt -> helper delivery -> provisional opening -> capture handling
-> readback submission -> RAM completion, on the original common clock. Keep
original event times separate from measurements of processing delay.

Identify work before early dispatch (context refresh, cursor sampling, routing),
FIFO head-of-line waits and batching before readback. Specify which existing proof
can safely be reused and which checks cannot move. Capture already has one owner
thread per monitor and PNG has its own worker. Do not duplicate those owners.
Prefer moving lightweight dispatch earlier in the existing input path. Introduce
a dedicated early-event intake thread only if an unavoidable blocking dependency
is established; it must hand off a small ordered message, never publish directly
or race another consumer of the same helper channel/D3D context.

Deliverable: documented ownership map, bounded queues and additive timing fields
in JOURNAL_SCHEMA before code adds diagnostics. Existing evidence/consent checks
remain mandatory for ordinary and elevated sources.

### B2 — One physical RAM pool and category-aware admission

Extend `readback::CpuBuffers/Budget`, `native::Holds/HeldFrame`, `stills::FrameWork`
and current reclaim rather than creating a parallel storage implementation.
Represent location/transfer state separately from confirmation category; maintain
one FrameId identity and all live consumers. Exactly twenty RAM slots cover
reserved readbacks, unresolved history, selected waiting images and active PNG.
A reference or a promotion must not allocate another raw image.

Centralize admission/reclaim with §7.3 category ordering, then existing role and
tie-break rules. An unconfirmed arrival never evicts selected work. A selected
arrival reclaims unconfirmed work before considering any selected victim. Handle
readback/encoder ownership explicitly: request cancellation/release, do not
recycle bytes still in use. Reclaim for GPU pressure only when it can release the
needed GPU resource. Remove the old combined 23-hold assumption.

Acceptance: all four overflow-table cases; role-priority inversion across
categories; equal-priority policy; mixed confirmed/unconfirmed references to one
frame; promotion/revocation during admission; in-flight victim cannot cause a
selected victim to be substituted. Count bounds and return of actual capacity.

### B3 — Unified temporal selection and safe GPU history spill

Adapt `native.rs`, `monitor.rs`, `readback.rs`, `still_time.rs`, and selection sites
in `stills/private.rs`, `settle.rs`, `scroll.rs`, `mod.rs`, `work.rs`.
Expose existing temporal selectors to eligible records in both GPU and RAM,
preserving ordering, before/seen boundaries, geometry/admission/coverage and
calibration semantics. Preserve metadata/tombstones needed to report missing
history; no substitution with later pixels. Only payload retention is bounded by
the twenty-place RAM pool; auxiliary metadata must also have explicit bounds.

Before replacing a history frame, decide selected/unresolved/proven-unneeded.
Reserve its common RAM place and submit a required transfer before safe GPU reuse.
Use certified input progress plus unresolved requests and selector lookback to
establish irrelevance; a plain timestamp comparison or empty input queue is
insufficient. Keep a required predecessor at the boundary. An unresolved frame
spilled before any event exists can later be promoted or released in RAM.

Remove `EXTRA_HOLDS` as an additional retention facility and the 4+1+3 native pool
policy. Determine safe four-frame reuse with current copy/readback/video consumers;
account for staging without creating an alternate queue of retained GPU images.
Do not overwrite a source or block capture indefinitely. Allocation/device errors
and admission loss remain explicit. Size changes must respect both epoch validity
and the shared capacity; do not accidentally create another twenty-slot live queue.

Acceptance: late event selects the exact spilled FrameId/pixels; before/seen
cross the GPU/RAM boundary; selected frame remains intact during replacement;
invalid geometry/coverage never publishes; original selectors still pass.

### B4 — Service early signals promptly

Apply B1's dependency analysis to the existing input/capture loops. Dispatch
provisional openings before unrelated slow enrichment when valid proof exists.
Avoid blocking ready independent requests behind an unrelated context wait;
retain ordering where dependencies require it and preserve ordered journal output.
Interleave bounded request processing with available transfer submission rather
than admitting a large batch before any transfer can start. Keep the existing
wake mechanism; a shorter polling delay alone is not the solution.

Do not remove the elevated certificate gate or bypass privacy. If a request must
wait, its eligible history survives through B3's shared-pool spill subject to the
explicit overflow policy. Measure latency and throughput before adding threads,
parallel PNG workers, or additional transfer staging.

### B5 — Integrate completion, boundaries and evidence

Reuse `still_png.rs`, `still_rows.rs`, `monitor::finish_stills` and controller
final-publication separation. Ownership release, shared confirmation, dedup and
late-before promotion must remain consistent through deferred PNG and actual
completion. Normal Pause/Stop drains authorized selected work; undecided spill
resolves under existing certification/suppression rules. Preserve genuine stall,
OS shutdown/suspend, video/input deadlines and final package ordering.

Add bounded aggregate counters for occupancy by category, spill, promotion,
confirmed/unconfirmed rejection or eviction, and delay endpoints from B1. Counts
must distinguish physical images from logical references. Do not expose private
per-key timing through loss diagnostics. Record planned fields in the schema
before implementing; no new incompatible package format.

### B6 — Review and Windows acceptance

Independent critic reviews finished cohesive slices and the final baseline diff:
contract consistency, ownership, no hidden extra queues, no unrelated edits and
no removed functionality. Resolve findings before publishing a code delta.
Assistant work remains static; builds/tests/hardware runs are handed to Windows.

Extend the existing native/PNG fixtures and regression tests rather than making
an independent model that bypasses production admission and eviction. Test:

- Four retained GPU frames and at most twenty RAM places across every stage.
- Isolated twenty distinct images with timely confirmation; repeat after drain.
- Delayed events with GPU history already replaced; exact source times and pixels.
- Full RAM mixes, all unconfirmed, all selected; every incoming category and tie.
- One shared image with both selected and unresolved consumers; no duplicate copy.
- Event/confirmation arrival during transfer, eviction and PNG completion.
- Suppression/revocation, missing history, calibrated before/seen and two producers
  progressing at different speeds; no premature irrelevance decision.
- Immediate Pause/Stop, real stalls, forced OS bounds, ordinary resize, concurrent
  monitors and software/hardware video. No old timeout cancels healthy selected work.
- Bounded overload: allowed losses follow the category rule and remain truthful.

Record actual event and readback latency, occupancy, generated/selected/saved/
reused/dropped counts and original-to-publication delay. A test of 20 timely
confirmed images does not establish unlimited retention for arbitrary delayed
confirmation. Adapt the old GPU3 fixture assertions before marking this plan done.

## Completion and delivery

Mark B1–B6 separately as implemented/reviewed/Windows-verified; do not equate static
review with hardware acceptance. Deliver only changed source/docs/tests, retaining
the encoder work and original PDF unchanged. Update the addendum, algorithms,
remediation status and schema to reflect actual implementation and remaining
verification. Actual status:

| Step | Implementation | Independent static review | Windows execution |
| --- | --- | --- | --- |
| B1 | Owner/dependency map and timing fields implemented; addendum §9 | Accepted statically | Measurement pending |
| B2 | One pool, live categories, actual-owner reclamation | Accepted statically | Pending |
| B3 | Four textures, spill before reuse, exact metadata history | Accepted statically | Pending |
| B4 | Cursor work after dispatch, bounded batches, dependency-aware retry | Accepted statically | Pending |
| B5 | Shared PNG/lifecycle integration, epoch release, aggregate diagnostics | Accepted statically | Pending |
| B6 | Regression/native fixtures and Windows handoff prepared | Accepted statically | Not run |

See amendment §9 for the implemented ownership map and explicit conservative
metadata-compaction behavior. No dedicated event/capture thread or intermediate
compression was added. Runtime acceptance is deliberately separate from code
completion because assistant builds/runs are prohibited by the project rules.


### B6 test follow-up — 2026-12-02

Added admitted-frame integration fixtures for actual saved files and timestamps:
`burst_twenty_frames_are_saved_with_original_times_and_pixels` and
`high_rate_frames_without_events_lose_before_event_frames`. They reuse real D3D,
RAM admission, temporal selection, shared work and PNG publication. The second
forces category eviction/rejection and checks the exact ten-event saved set.
See `SCREEN_FIX_M1_BURST_TESTS.md` for Windows commands and coverage boundaries.
Independent static review accepted the test slice; execution remains pending.


### B1/B5 diagnostic follow-up — 2026-12-02

Completed development-log series behind the explicit compile-time `dev-log` flag,
new phase-delay measurements and physical pool/category peak tracking. Readback
failures/cancellation retain typed reasons and cannot masquerade as submission.
Added flag-on/off and diagnostic-accounting tests; see SCREEN_FIX_M1_LOGGING.md.
Mandatory manifest evidence remains independent of the development-log feature.
Runtime/Windows execution remains pending.
