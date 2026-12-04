# Event latency diagnostics and frame revocation review

## Implemented diagnostic delta

Only dev-log instrumentation changes. Approval TTL, frame admission, event subscription,
encoding and publication decisions remain unchanged. No revocation implementation is
claimed by this delta. The original PDF is unchanged.

Each consumed foreground/desktop-switch notice now emits approval_event_latency,
correlated by context poll number and notice index (not a window/process identifier):

- source_to_callback_us: estimated delivery delay interval, including source-clock uncertainty;
- callback_to_drain_us: delay from the existing callback receipt to context queue drain;
- drain_to_policy_return_us: foreground reading, notice validation and policy publication;
- callback_to_policy_return_us and source_to_policy_return_us: combined delays;
- batch_interrupted and batch_notices_lost: properties of the batch, not a claim that
  each listed notice caused a replacement.

Source bounds reuse notice_interval and the existing MessageTickAnchor conversion.
Bounds are signed; a negative lower bound is retained rather than hidden by clamping.
Missing ticks, anchors, conversion failures or QPC read failures remain None. No raw
source tick, source timestamp, HWND, PID, title or text is added to this diagnostic.
Callback means the existing notice enqueue QPC receipt, not the physical switch.
Latency rows appear only if the poll reaches policy return; an earlier exit retains the
existing partial-poll diagnostics. callback_to_drain includes any deferral in future_notices.
All notices in a batch share drain and policy-return timestamps. Policy return includes
existing transition logging and notification; it is not the exact lock-release time or
proof that a generation changed. Logging runs after policy publication and lock release.
The two optional QPC samples and event rows exist only under dev-log and add overhead.
The following approval_refresh row may include event-log IO in its next stage timing.
There are no per-frame event-latency lines or extra foreground queries.

The new fixture checks signed uncertainty bounds, missing evidence, split-stage values
and absence of window/raw-tick payload. Compilation and execution are left to Windows.
Static critic review accepted this three-file delta.

## Existing reusable mechanisms

- context/frame_policy.rs and capture/frame.rs already carry approval generations,
  admission epochs and elevated coverage. Ordinary approval needs its own revocable
  interval; do not silently reuse the elevated visit certificate as ordinary authority.
- video.rs rejects revoked pending encoded output; video/segment.rs can withdraw an
  unpublished segment and its staged rows using coverage.
- mp4.rs checks authorization during decode verification, then Claim::try_publish and
  rename establish publication. Claim cannot abandon a segment after publication begins.
- still_png.rs checks authorization around writing and rename, removes a newly revoked
  PNG, and shares digest-named images. It does not repair arbitrary earlier journal rows.
- package/journal.rs has append-only writers. Published frame/still rows and the segment
  summary cannot be corrected by deleting a media file alone.

## Proposed revocation model (not implemented)

Represent a revoked half-open interval [start, end), scoped to the attempt, admission
and relevant approval generation; an unknown end stays open until a separately verified
resume. Keep original event time, callback receipt and processing time distinct. Apply
existing clock uncertainty conservatively at revoke/resume boundaries. Late events must
not widen an already revoked interval back into approval or resurrect old generations.
Duplicate/overlapping revocations must be idempotent and unioned by the owner.

At intake or before GPU/PNG/encoder work: reject affected work through shared authority.
For work already executing: let ownership cleanup finish, but refuse publication. Cover
shared jobs and every reference, not only the first consumer. Source capture time alone
is insufficient for video: a repeated old frame can be displayed during a revoked range.
Check both capture eligibility and sample display interval, including its duration.

At publication: serialize the revocation revision and commit through a single owner or
short commit protocol. Do not hold a policy lock during encoding or filesystem IO. An
in-flight verification result carries its revision; a newer revoke either blocks commit
or schedules repair of the committed artifact. The current check-then-rename sequence
alone does not close that race.

After publication: mark the attempt as requiring repair and block successful finalization,
export and upload until its media and metadata agree. A flag alone is not sanitization:
forbidden pixels must disappear from the final package, including temporary/old copies.
A repair cannot erase copies another program already exported; publication-to-consumers
must therefore have a controlled boundary.

## Video alternatives

1. Delete the entire affected segment: easy to reuse existing discard paths but also
   removes allowed neighboring frames. Not recommended as normal behavior and not
   authorized by this analysis.
2. Remux only: feasible for independent decodable boundaries with suitable timestamps;
   not a general exact cut. P pictures can reference preceding pictures even with no B
   pictures. A following verified IDR provides independence; an arbitrary I picture is
   not sufficient. Retaining hidden forbidden samples in an MP4 edit list is not deletion.
3. Re-encode affected segments: recommended initial implementation for exact cuts. Read
   and decode the old segment from its verified IDR, suppress forbidden pictures/display
   intervals, and encode each remaining contiguous run into an independent replacement
   segment starting at a verified IDR. Reuse the codec negotiation, MP4 writing, H.264
   inspection and gate-2 verification. Do not implement a second recording pipeline.

Unchanged segments remain byte-for-byte unchanged. Re-encoding is lossy for the affected
video; frame-exact retention is not a claim of pixel-identical re-encoding. Preserve PNG
pixels when a still remains authorized. Stream the repair through bounded resources on
an independent owner; do not accumulate decoded segments in the existing 20-frame pool.

Keep session time unchanged: a cut creates a gap, never pulls later actions earlier.
Recompute local sample PTS/DTS/duration and frame indices, retain original source times,
and map each replacement segment to its original session interval. Trim sample durations
at the cut boundary so a permitted picture is not displayed across the excluded interval.
If a source image itself is forbidden, never reuse it on an otherwise allowed display slot.
Repeated late revocations invalidate unfinished repair revisions rather than publishing a
replacement based on stale authorization.

## PNG and package consistency

A digest-named PNG can have multiple references. Remove revoked references first; retain
an identical file while other authorized references need it. Temporal exclusion of one
occurrence and content-wide redaction are different operations; PRIV-6 content-wide
redaction may require removal of further copies as well.

Repair must rebuild affected frames/stills journals, segment summaries, counts, links,
checkpoints/final metadata and hashes under one package revision. Quiesce affected
append-only owners before replacement or finalize a new package generation; never rewrite
a live writer's file in place. Stage and verify all replacement artifacts, switch the
reader-visible revision, then remove superseded sensitive files before marking repair
complete. Multiple file renames are not a single atomic transaction. A failed repair must
remain explicitly incomplete and unexportable, with failure reported, rather than exposing
an apparently valid package. Automatic crash recovery is not introduced by this proposal.

The PDF PRIV-2/PRIV-6 requires correction of every relevant stream, not only media:
input, text, context, app events/logs, checkpoints and derived exports also require review.
Thus media-only repair must not be labelled complete PRIV-2 compliance. Full delayed
publication and retrospective privacy processing are deferred by M1 A6.2/C2; implementing
this proposal requires an explicit addendum/plan update, not an incidental logging edit.

## Proposed implementation order and acceptance scenarios

1. Define interval boundaries, unknown event-time behavior, revoke revisions and final
   publication semantics in the addendum. Preserve elevated certificates and input privacy.
2. Reuse existing authority checks for ordinary queued/in-flight media. Verify queued,
   already encoding, deduplicated PNG and repeat-video-source scenarios.
3. Close the commit race; test revoke before check, after check, during rename and after
   verdict. Verify each outcome is either prevented or queued for repair, never forgotten.
4. Add exact affected-segment repair and package revision rebuilding. Test cuts within a
   P-frame chain, through a sample duration, at IDR/segment edges, across two segments,
   and a whole-segment cut; preserve permitted neighbors and session timestamps.
5. Test repeated/overlapping revokes, A-B-A, unknown bounds, Stop while repair is pending,
   filesystem failure and stale verifier/repair completion. Re-run existing package gates,
   decoded pixel/timing checks and capture stress with repair active.

## References

Original PDF PRIV-2 and PRIV-6; SCREEN_FIX_M1_SPEC_ADDENDUM.md A6.2, A7.8 and C2.
Microsoft H.264 frame definitions (P references past frames; IDR resets dependencies):
https://learn.microsoft.com/windows/win32/api/d3d12video/ne-d3d12video-d3d12_video_encoder_frame_type_h264
Microsoft event delivery semantics:
https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwineventhook
