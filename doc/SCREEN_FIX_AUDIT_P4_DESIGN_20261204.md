# P4 accepted-history reuse design

Status: revision 3 implemented through PNG stage11; stage12 addresses Stop inventory handoff and video pending readiness. Stage13 fixes lifecycle-only stale snapshots; whole-P4 static review accepted.
Date: 2026-12-04 UTC. Scope: all five mandatory A01 substeps in the audit plan.
Accepted base: P3 full, SHA-256
98078d8c9ab426a9cdcf045228cba2adee3ebe9b407f926532760b9a67ba9f47.
This document defines new private metadata, not a wire/package schema amendment.
No code, build, typecheck, formatter, test, application or benchmark has run.

## 1. Existing mechanisms and choices

Keep Recorder's acknowledged durable prefix and failure latch; Raw normalization;
source-time key `(earliest, latest, revision)`; reconciliation's actual predicates;
the allowed-run reducer; Domains/Index fixed disk records and binary queries;
whole-frame capture/display checks; withdrawal markers; CURRENT transactions;
the sole PNG publication/deletion owner and the existing serial codec owner.
Core currently has no redb dependency; do not add one for temporary indexes.

The pre-P4 redundant work was: each live snapshot renormalizes/sorts the
entire prefix; each bundle rebuilds/revalidates its own epoch index; video scans
all earlier bundles on registration; PNG rescans every old occurrence and digest.
An in-pass map addresses only one of these causes and is not the selected design.

Use a private, attempt-local disk history with bounded immutable sorted runs,
resumable existing reconciliation, shared validated interval artifacts, and disk
reverse metadata. Native callbacks and UI retain only their existing work/wakes.
One nonblocking metadata-build reservation bounds construction. An owner that
cannot reserve it returns Pending and retries on publication, never waits under
an observer mutex. There is no request queue, service thread or new scheduler.

Every private structure has a concrete purpose on an existing path: raw cursor
and source runs eliminate `snapshot` prefix normalization/sort; reconciliation
checkpoints reuse `resolve` state and avoid replay/sort of an unchanged prefix;
validated head descriptors avoid `Index::open_checked` per-consumer run scans;
Claim footprints preserve earlier-bracket dependencies that time overlap misses;
generation records extend the existing READY reservation/commit handoff; reverse
epoch/FrameId links select actual CURRENT bundles; occurrence/digest links reuse
`ImageDecisions` retention on the sole PNG owner. These are private concrete
files beside their existing owners, with no universal indexing API, journal
schema layer, service endpoint, new dependency or independent authority.

## 2. Authority and incremental source ordering

The history owner records `(ClockOrigin, accepted_revision, raw_byte_offset)`.
A build first snapshots Recorder exactly as today. For acknowledged revision R,
seek a fresh independently opened raw file to the last complete byte offset and
read precisely revisions previous+1 through R. Check each JSONL bound/newline,
original Raw shape, exact consecutive envelope revision and normalization. Do
not use a moving EOF to extend R. A malformed record, missing revision, failed
journal or changed ClockOrigin is an error, never a cache hit or permission.

Persist each new normalized observation once. Partition snapshots by their
actual admission; retain attempt-scoped transitions/barriers in the attempt
partition. A partition's exact record count and newest revision are committed
with the global contiguous raw cursor. Their counts sum to R. Even records for
currently unqueried admissions are validated at this ingestion boundary.

Sort only the new records in existing chunks of at most 1,024. Reuse the existing
source comparison and 16-way merge. Maintain at most fifteen immutable runs per
base-16 level, with at most sixteen levels for the u64 record space. On the
sixteenth run merge those sixteen into the next level. This is ordered-run
compaction, not normalization or comparison-sorting of the accepted prefix.
Do not retain a vector proportional to events or admissions. Partition manifests
are on disk, opened one partition at a time; a root scalar records total count.

Each run carries fixed records of first source key, byte offset and count for
successive 1,024-record blocks. Binary search can start a replay at a source key
without rereading earlier blocks. Merge heads use the exact source key; every
record occurs in exactly one active run. A run header records its count and
partition, and compaction proves output count equals summed input counts. Build
replacement descriptors completely before the short publication transition.
Old private run files are deleted after successful root publication and release
of their construction/read phase; a failed preparation remains unadopted and
propagates the existing failure path. Counts/cursors commit together as follows.
Each changed partition has a fixed-record version directory ordered by transaction
revision; a version record points to its complete run manifest/counts. Prepare
all new runs and partition manifests under the builder's unique transaction
number T, independent of evidence revision R (a derived-only build can keep R).
Append their version records with that transaction's proposed T and accepted R,
flush all prepared files, then atomically replace ONE root descriptor containing
T, R, raw offset, clock and total accepted partition-record count. A reader
binary-searches the last partition version <= its root T; future prepared
entries are ignored. T is prechecked and never reused after uncertainty. No
per-partition HEAD becomes authority independently of this root commit. Before
commit verify old total + exact delta count == R and all new partition counts
match their constructed runs; unchanged partition totals carry through exactly.

There is one builder, so no writer can reuse an uncertain transaction number.
Any actual preparation, append, flush or root-replacement error reports the
original failure and latches history failure before releasing the reservation.
Stage-4 Stop clarification: known pre-publication Interrupted may abandon only
unpublished private preparation without poisoning raw journal health. Defer exact
private-tail/version-log cleanup to the next builder; proposed T is never reused.
Once atomic publication starts, unknown/actual errors still latch failure and
cannot be swallowed as ordinary Stop handoff. A known committed T remains committed
when later metadata cleanup is interrupted. Raw failure is never cleared. Old root
alone does not permit continued positive proof after that failure. Abort leaves
private remnants for incomplete-attempt cleanup, never retries/guesses commit.
Root publication uses the existing complete pending JSON + write-through atomic
move. Retain the last root and any bounded in-flight root leases until readers
have copied their selected immutable permission descriptors. Reclamation cannot
delete files selected by such a root. This is a private transaction over the
existing evidence derivation, not another authoritative journal or database.
The root T record also names the immutable global footprint-index descriptor,
the lifecycle/epoch-state version directory generation and the exact source
partition version-directory generation used for accepted R. All epoch version
entries are tagged T. A query first pins root T/R, selects epoch state/head at
or below T, and takes the footprint authority only from that root's named
index. It never combines the newest independently visible sidecar files. A
root lease pins every selected file until its immutable query descriptor has
been acquired. Future prepared T entries cannot alter a query at an older T.

An ingestion transaction may commit newer R before rebuilding affected epochs
(the sufficient stable-read case below instead retains a positive-only suffix):
it must prepare every selected epoch's DIRTY state before committing that root.
DIRTY epochs are forbidden from positive finite aliases until rebuilt, even if
an older head has an earlier limited proof. Existing dirty epochs remain dirty
across later ingestions; they cannot escape through a stale inference footprint.
Clean epochs' footprints are exact at their declared derivation root; all new
accepted source deltas are classified against those clean footprints. A snapshot
addition directly dirties its actual whole admission. Attempt additions use the
source-time and footprint dependency selection described below. An unrebuilt
epoch's tentative inferences cannot become new clean authority anywhere else.

An epoch rebuild, even with unchanged R, prepares its checkpoint/output/head,
replacement footprints and new global footprint-index descriptor, and a CLEAN
epoch state referencing those exact files. Commit them together through root
T+1. Clear dirty state only in that root. Any failure before root commit exposes
neither a clean alias nor a new footprint authority. Publication failure latches
history failure and forbids positive reuse, regardless of the older durable
root. Reclaim old files only after all older root leases release them. This is
one concrete metadata transaction under the existing builder, not independently
atomic epoch/footprint updates with an assumed cross-file transaction.
Only the metadata builder reads these mutable construction structures. Published
permission artifacts are immutable independent files, so query readers never
hold old source-run cursors across compaction.

A query for epoch e merges the attempt partition and e's snapshot partition.
The projection's count is exactly the sum of those two committed counts. Replace
`original_count == global_revision` only for this authority-checked projection:
verify the two expected counts, source order, admissible scopes and revisions
against R. This does not reinterpret a truncated complete source as a projection.
The original complete-source API and its truncation checks stay for final sealed
verification and the test reference until equivalence coverage is authored.

## 3. Incremental reconciliation and emitted-output rollback

Extract the state already local to `reconcile::resolve` into its own resumable
value; the original function becomes its one-shot caller. Retain every field:
previous source key, barrier_end, group(start/end/count/blocked), transition_upper,
pending evidence/group/confirmed claim/resolved flag, last_known_snapshot. A
claim keeps its complete snapshot, inferred start and whole_transition flag.
No eligibility predicate, strict inequality or equal-time ordering changes.

Persist a pre-EOF checkpoint after each 1,024 consumed projected observations.
Its physical directory is a fixed-record file ordered by consumed source key;
each 64-byte entry stores that complete 24-byte key, projected input count,
emitted count, state-file ID and reserved validation fields. The state file is
bounded to 32 KiB and stores the complete state, never arbitrary journal Values.
Binary-search this directory for the last key strictly below the smallest new
projected key. Initial empty state is a distinguished offset-zero entry. Source
run compaction never changes keys; checkpoint lookup therefore does not depend
on current run ordinals, receipt order or byte offsets inside an old source run.
Each retained prefix count remains valid because every added projected key is
strictly after its selected checkpoint key. Replay count plus retained input
count must equal the new exact projection count. Fixed block directories on
runs seek to that key and discard only earlier keys in the boundary block.

Prepare checkpoint-directory replacement, state files, resolved sorted streams,
footprints and allowed index as one epoch derivation transaction referenced by
one complete atomic epoch descriptor prepared for transaction T. Its epoch
version entry and the corresponding global footprint-index descriptor become
visible together through the atomic root T commit. No updated checkpoint can reference old
resolved streams, or vice versa. A failed stage leaves the previous descriptor
unadopted and reports/latches failure. While a new epoch result is built, readers
use immutable previously selected index descriptors and observed-R authority;
they do not traverse construction files. Only this builder edits checkpoints.
Old epoch files are reclaimed only after descriptor/root leases release them.

It contains the complete state, last consumed source key, projected input count,
emitted-record counter and accepted prefix identity. The initial checkpoint is
empty state. Record stable input keys, not positions in receipt chronology.

For a delta, find its smallest projected source key. Select the last checkpoint
whose consumed key is strictly smaller. Retain only emissions whose emission
counter is at or below that checkpoint's emitted counter. Restore its state and
replay the merged current source projection after its key. A late observation
inside an earlier read bracket therefore starts before the bracket; an old
pending transition is carried in restored state, even when its original source
key precedes the checkpoint. Replay through the complete projected input, not
just through the new observation or domain end.

EOF acceptance is special. Finish a clone of the pre-EOF state and store its
emissions as a replaceable tail. Never checkpoint the EOF-accepted state. Drop
that tail before an append or late replay. This preserves a formerly pending
claim that a later accepted event can invalidate. An emission already accepted
before a chosen input checkpoint cannot be invalidated by an insertion strictly
after that checkpoint: the acceptance watermark was already strictly beyond
its claim bracket. Earlier insertions select an earlier checkpoint and remove
those emissions. No receipt-time assertion replaces this source-order argument.

Output order is separate from replay order. A restored older pending transition
or derived point can be emitted behind previously retained output bounds. Give
private resolved records their emission counter, sort only the newly replayed
emissions with the existing start/end comparison, filter old sorted streams by
the retained counter, and merge old and new sorted streams. Do not concatenate
by input key or assume the rollback is a time suffix. Check retained/new counts
and output ordering before replacing the private resolved descriptors. The
private counter is not written to the public accepted-evidence journal.

Run the existing bounded allowed-run reducer over those two complete resolved
streams. A necessary affected admission reduction remains linear in that
admission's projected evidence. It need not become a new incremental temporal
reducer: the old prefix is neither renormalized nor resorted, unaffected epochs
are not reconstructed, and consumers share one resulting index. Merges may read
existing sorted records; report those reads separately from normalized/replayed
and sorted records. A late first-key insertion can legitimately replay an entire
affected admission. That is a domain replay, not an ordinary global fallback.

## 4. Immutable interval artifacts and finite query views

An immutable index construction key is `(attempt-local identity, ClockOrigin, epoch, source,
epoch_start, attempt_partition_revision, admission_partition_revision,
reconciliation_algorithm_version)`. It records the global acknowledged prefix R
that proved those projection identities and counts. An exact-key hit needs no
alias. A later root R may certify reuse of that older artifact only over a
proved finite coverage, without falsely changing its construction key or counts.
For each epoch a disk state records its latest affected revision and the earliest
impact since its current head artifact; the atomic history root certifies that
ALL accepted deltas through R have been classified into these impact states.
Epochs untouched by those deltas need no per-epoch update. Epoch state versions
are selected at root T, not merely R: derived-only publication may leave R
unchanged. Query authority is `(root T/R, epoch state selected at T, immutable
artifact, finite covered span)`.
A full-decision alias is valid iff the epoch state is CLEAN, the construction
clock/source/start still match, no
relevant change through R intersects the finite query span, and the query end
is at/before the epoch head's conservative valid-through impact bound. Thus an
attempt transition at t after a closed epoch end can advance the global source
partition revision without rebuilding that closed epoch's finite proof.

The global cursor/count root is still checked through R; the older artifact's
projection counts remain explicitly older. The alias proves irrelevance of the
additional normalized observations over the queried finite domain; it never
asserts identical complete projections or canonical future runs. Epoch closure
can narrow that covered domain. A query beyond the certified prefix builds a
new artifact from the actual current projection. Footprint hits lower impact
before this alias test. In-flight proofs retain their observed root; changes
after that root stay dirty and ordinary post-publication revision checks remain.
Index construction uses the
canonical domain `[epoch_start, i64::MAX)` for ordinary evidence. The reducer's
emitted runs are then clipped by each actual finite query domain.

This is exactly equivalent to reducing the same evidence for the finite domain:
epoch end affects only clipping/offering spans; source observations and all
reconciliation context remain identical. `admission_observed` still uses the
same epoch start. All queries first enforce the real source and epoch, and
`[epoch_start, min(acknowledged_snapshot_fence, known_epoch_end, requested_fence))`.
PNG still requires fence strictly greater than latest capture uncertainty;
video retains its existing required-fence test. i64::MAX is an index horizon,
never a proof fence or permission to publish future media. Arithmetic overflow
and an empty finite domain retain existing errors/pending handling.

Thus different finite fences over the same exact evidence projection share one
index; each History view retains its exact finite bounds. Epoch closure narrows
the view and changes its lifecycle identity, without renormalizing evidence.
The final sealed builder may use the finite legacy domain as its independent
complete check; clipped canonical runs must match it exactly.

The artifact is validated once before publication: header, revision, admission,
file length and every ordered nonoverlapping allowed run. Share an immutable
validated descriptor with Arc. Each consumer opens its own File and cursor from
that descriptor, with the expected immutable length/header; it does not rerun
full run validation. Do not use shared seek cursors, File::try_clone cursor
assumptions, or an I/O-spanning Mutex. Only a short cache mutex copies descriptors
or reserves construction. Missing/corrupt private metadata fails closed.

Resident cache holds at most 32 validated descriptors with LRU eviction. Existing
synchronous callers retain at most 34 independent views (32 monitor video owners,
PNG, live correction); at most 66 resident descriptors/open-reader views are
retained. This is NOT a bound of 66 total disk artifacts. A disk epoch manifest
owns one latest head artifact plus its decision version, footprint descriptor
and finite-alias validity. There can be D such heads for D registered admissions,
with no resident D-entry map. This persistent head is what later comparisons and
current-version proofs reference after resident LRU eviction.

A live descriptor/root lease additionally pins old artifacts while a head is
replaced. A proof descriptor stores its checked decision version and finite
coverage; it does not pin every historic index. When its epoch becomes DIRTY,
that proof is not new authorization: the existing finite current files wait for
the rebuilt decision comparison, or their own ordinary source/withdrawal checks.
Only affected candidate routing determines which media rows need examination. Publish the new head and updated
version first, then delete superseded artifacts only when neither a disk head nor
a bounded resident/root lease references them. An evicted descriptor leaves its
head file intact. Reopening an evicted head validates it completely again; only
resident validated descriptors omit repeated full validation. Do not retain all
previous indexes just to preserve proof-version numbers. At most D latest heads
plus artifacts pinned by bounded live leases/cache or one builder survive.

Temporary sorted construction files are removed before publication where no
checkpoint owns them. Keep resumable checkpoints/resolved streams only for the
current active admission and at most two recently used closed admissions in a
disk LRU; eviction retains the head index/footprints and forces an explicitly
counted LateDomainReplay if that closed domain later changes. This bounds retained
replay workspaces, without an attempt-sized RAM map. Source partitions, current
head indexes and footprints live until final sealed verification/workspace
removal. No private file becomes package authority.

Only one builder holds source-order/reconciliation construction state. Cache
hits remain available during that work. Busy misses return a distinct history
wait, observed alongside a monotonic history-publication revision. Releasing,
committing or failing construction publishes the existing Policy/wake latch;
it does not grant authorization. No job list or synchronous wait is added.
A builder takes no registration writer gate. Concretely, add `history` to the
existing Revisions tuple and `history` to WaitFor's pending bits; aggregate merge
ORs it and `pending()` includes it. `PendingProof::ready` compares the complete
observed tuple, so a history publication/release changes readiness even with
unchanged policy/epoch/capture revisions. Busy correction saves its pre-operation
history revision and history wait. Live run's processed tuple includes history;
PNG correct_live_images' live_checked and queued job permission_wait do likewise.
A pure history wait has no invented time deadline; lifecycle/disk checks remain.

On completed/failed/dropped construction, publish the monotonic history revision
BEFORE publishing Policy and the existing owner wake. PNG queue selection and
next-deadline selection share the same full readiness predicate; no history-ready
job remains blocked behind its old tuple. Video source_permission does not cache
Pending. Its real selection call retries on existing codec-work/deadline wakes,
and observes history revision alongside policy/capture around source selection;
recheck a changed tuple before submitting a picture. Preserve the existing
video worker wake/deadline path rather than add a polling timer or proof service.
Cache hits take no construction reservation and do not increment publication.
A publication may cause one empty recheck pass, which consumes no new evidence.
The history failure latch is checked before any later positive cache decision.
 Counters are prechecked; RAII releases
busy state on every return/unwind. The existing worker fault/cancellation/disk
checks remain inside record/merge/reducer loops.

With sixteen base-16 levels, one queried source partition has at most 240 heads;
two projected partitions have at most 480. Cap each buffered head at the existing
4,096-byte evidence limit and each reader buffer at 4,096 bytes: at most 3.75 MiB
for these heads/buffers, plus one 1,024-record sort chunk (at most 4 MiB), one
16-way compaction, bounded state and fixed descriptors. Close run readers before
starting another phase. Declare an explicit 12 MiB construction metadata budget;
check capacities before allocation. No pixels are added to GPU4/RAM20 or R1.
The single build reservation enforces this budget across consumers.

## 5. Impact domains and decision identity

A non-stable snapshot addition affects only its declared admission. Routine
same-grant raw reads have a narrower, positive-retention certificate below;
they do not automatically dirty the whole admission or enqueue old bundles. A new known-time
attempt transition/barrier initially invalidates times from its earliest source
bound onward, never from receipt. Existing inferred earlier evidence needs an
additional dependency. When the existing reconciliation accepts a whole group
or a derived tail, record `(epoch, group_start, claim_snapshot_latest,
emitted_effect_start, original_revision, settling_revision)` in a private disk
sidecar. This footprint includes the entire supporting bracket, not merely the
derived point. It also exists for a whole-transition refinement.

For an inserted attempt record with earliest key/time t, include every old
inference footprint in that epoch whose support can contain that key/time;
equal bounds are included conservatively. Lower the affected start to each
included emitted effect start and group start. Inferences are not input evidence,
so changing their emission does not create an untracked new source insertion.
Replay starts from the original inserted input key as section 3 defines; the
lower output-impact bound is separately used for candidate lookup. A future
event cannot invalidate an earlier inference whose completed support bracket
ends strictly before its earliest source bound.

An admission is a candidate if its end is after the resulting impact start,
including a later admission whose leading state depends on an attempt record
before its start. Do not restrict candidates to bound overlap or current epoch.
For late broad uncertainty this can include every later ordinary admission;
reduce each complete affected admission rather than guessing an independent
boundary. A new snapshot marks its whole admission, including older brackets.
Unknown native source time/loss normalizes to the existing attempt-start barrier
and explicitly requires global-domain invalidation. Elevated certificate rules
retain their separate authority and are not promoted to ordinary evidence.

Candidate admission discovery reuses the Domains fixed-record/binary-search
pattern in a live lifecycle table: records are in increasing epoch and admission
time; every completed admission end is <= the next admission start, and the
single open final admission has end i64::MAX. First binary-search the earliest
end > the initial impact start. Stream only that suffix, not all closed epochs.
Admission-scoped snapshots go directly to their epoch record by binary search.
Lifecycle table updates come from committed generation records, never guessed
window IDs. Missing lifecycle metadata retains Pending/error semantics.

Inference footprints also need reverse lookup before choosing an earlier impact
start. Maintain one global fixed-record footprint index ordered by support end;
records carry epoch, support start/end and emitted effect start. Its binary
end-directory seeks the first end >= new earliest bound. Stream only that suffix,
test support start, and lower impact for actual hits. A footprint ending strictly
before the new source bound cannot be affected, even when its group began long
ago. Epoch derivations replace only their own footprint records: filter that
epoch from the old sorted stream, merge its new sorted sidecar, and atomically
publish the resulting index/count; count these merge reads separately. This
maintenance can read prior footprint metadata when a domain is rebuilt, but a
routine discovery is a binary seek plus potentially affected suffix, not a
full history/closed-domain enumeration. No footprint resident vector is added.
After lowering impact, repeat lifecycle lower-bound discovery at the lowered
start; additional candidates are its finite earlier suffix. Footprints are
concrete dependencies of accepted Claim emissions in existing reconcile,
not a generic interval graph. The file has exact row counts. Search the first end >= t, then
stream the suffix and test support start and epoch. Future footprints examined
by this conservative lookup are counted, not hidden as constant work. In the
routine chronological case this does not scan completed earlier footprints.
Replace an epoch's footprints together with its resolved/index publication;
old versions are not used to certify a new index. Before an epoch has a footprint
sidecar, a needed new build is the documented first-query domain construction.

Each affected epoch gets a checked evidence version. Reduce it once, compare
canonical runs to its previous validated artifact and record a decision version
that advances only if runs change. Equivalent runs preserve prior proof identity.
A broad candidate whose decisions are unchanged does not reread media. Fence
advancement, epoch registration and media registration have distinct revisions;
none implies every authorization interval changed. Accepted raw records arriving
during construction remain beyond R and dirty for the next observed pass.

### 5.1 Sequential same-grant observations

Retain all raw observations and advance the exact accepted byte/revision cursor,
including every stable read. The narrow sufficient stable rule is: the preceding
accepted raw item was a Snapshot; same admission and same optional grant tuple
(generation, permission earliest), same actual ClockOrigin; the new native read
before is >= the preceding read after; no intervening transition/barrier/loss
record; optional permission/generation shape remains valid. An allowed grant's
new permission latest is its actual new read end. Unknown-to-allowed, grant,
admission or source change, overlapping native brackets, intervening evidence or
missing original timing do not get this certificate. Reuse the same tuple and
inequality already used by FramePolicy's sequential-read rule; fast-source proof
keeps its separate strictly-normalized bracket condition. Do not equate >= native
brackets with the fast proof's > normalized condition.

Such an appended snapshot cannot shrink any previously proved allowed interval:
an allowed same grant adds only allowed evidence and cannot invalidate an older
completed supporting bracket; a sequential unknown same grant can only extend
an already unknown tail. The full raw set remains available if a subsequent late
transition changes that conclusion. Therefore ingestion records a positive-only
monotonic suffix on that epoch instead of DIRTY, and enqueues no old bundle or
old PNG occurrence. The state records the artifact's exact construction prefix
and the newer stable suffix through R; it does not pretend their complete runs
or all negative decisions are equal. A record that fails the sufficient rule
uses ordinary conservative impact/replay and rebuilds when required.

Only an old positive complete predicate can use this certificate. An already
proved retained bundle needs no row scan. An old allowed PNG capture query may
return true after its current finite epoch/fence and withdrawal checks. If an
old index would return false, obtain an exact current-R artifact before denying
or withdrawing a newly examined source; do not turn an out-of-date negative into
a tombstone. A new bundle requiring full capture/display evaluation obtains an
exact current artifact (or an already exact hit), while earlier unchanged bundle
proofs are untouched. Pending fence/epoch readiness still has its own existing
checks. A newly sufficient fast source proof stays the cheapest ordinary path.

A positive-only epoch's head footprints describe exactly the old artifact's
positive decisions. Additional tentative inferences from the retained stable
suffix are not used to authorize any old negative. Before an exact new artifact
can authorize newly expanded runs, replay all needed stable records and publish
its new footprints/head/clean state together through root T. A subsequent late
non-stable event dirties that epoch and forbids positive-only reuse until the
full affected derivation is rebuilt. This prevents a stale footprint from
certifying a new backward inference. Unknown-source loss still invalidates all
potentially affected domains. Global cursor R/counts are never skipped.

Author the actual same-grant regression with 10/100/1,000 older bundles plus
sequential raw reads and a new PNG request in an already proved interval: raw
cursor consumes only its delta, old-bundle proofs/rows revisited = 0, admission
reductions = 0, and the old positive artifact is reused. A future/new source that
needs an expanded proof can build once; repeat unchanged wakes cannot rebuild.

## 6. Bundle registration, current versions and affected lookup

Extend the existing reserved registration transaction with one immutable record
per committed generation: kind epoch/bundle, epoch and exact bundle identity.
Prepare the record outside the state mutex before the same durable publication
and infallible counter commit. A future record is ignored exactly like future
READY. A missing record at/below committed generation is an ownership failure,
not permission to enumerate a guessed subset. Preserve all accepted P3 ordering,
failure latch, single reservation and drained closure invariants.

The live owner retains only last consumed generation and epoch-decision change
cursor. Direct generation records identify new bundles without directory-scanning
old bundles. First examination reads the new CURRENT, complete sidecar and media
fence; write its bounded proof/dependency descriptor under that bundle. Record
capture uncertainty envelope and guarded display envelope using the existing
container and frame checks. Per-epoch disk directories link bundle identities;
per-FrameId directories link every consuming bundle. New registration examines
existing withdrawal markers before granting anything.

On an epoch decision change enumerate that epoch's disk links and test the stored
capture/display envelopes against affected bounds. Broad envelopes may select
extra bundles but cannot omit one. A FrameId withdrawal selects all its linked
current bundles, even repeats published after an ordinary approval reopens.
Withdrawal dispatch stays entirely outside the video transfer gate. Keep the
existing permanent FrameId marker and capture revision. Its writers acquire no
registration transfer guard, registration reservation or other owner's I/O lock.
The reverse links for one FrameId reside in that FrameId's directory and identify
current bundle IDs and PNG occurrence sequences. After creating/flushing the
marker, enumerate that frame's links only and create empty coalescing dirty
candidate files in separate `dirty-video/<bundle>` and `dirty-png/<sequence>`
namespaces. Flush those files before the existing capture-revision publication
and Policy/wake. A repeated marker is idempotent; no scan of all marker names
or global withdrawal-ID log is needed. The dirty file's name is its exact typed
candidate identity; invalid names, missing committed candidate records or I/O
failures are errors, never permission to omit a dependency. A failed partial
dispatch reports the original fault and leaves the attempt incomplete.

Link publication has an explicit race rule. First write/flush the candidate's
complete immutable dependency record, then publish its FrameId reverse link.
AFTER the link exists, recheck the permanent withdrawal marker and current
capture revision. If withdrawn, create that candidate's dirty marker before
publishing its registration/occurrence progress. If the revision changed while
linking, repeat its marker check before completing the handoff. No link is
published speculatively without a valid candidate descriptor. A withdrawal that
predates the link is caught by this post-link check; a withdrawal after that
check enumerates a link already present. A link published while withdrawal
enumeration is in progress is still caught by its own post-link marker check.
Stable links are not removed during live processing. New media/occurrences also
perform their ordinary withdrawal-first authorization check, independently.

The video owner alone consumes its dirty namespace; the PNG owner alone consumes
its own. Claim a dirty name by renaming it to a pass-owned work name BEFORE
reading relevant current state. A concurrent invalidator can then recreate the
original dirty name. Remove only the claimed work name after successful proof;
never clear a producer's newly recreated name. A crash/failed proof leaves the
claim as incomplete work and cannot authorize Complete. Disk names coalesce
arbitrarily many changes without a resident per-candidate list; discovery scans
only outstanding dirty candidates, not all frames/bundles/occurrences. This is
the exact progress authority, while capture_revision is only a wake/version
hint. Work created during a pass remains in the producer namespace for the next
pass. Both namespaces and claims must drain on controlled closure.

Registration Epoch/Bundle transfers retain the accepted P3 gate/reservation
unchanged. Internal closing correction may still create withdrawal markers as
before; it does not attempt a new forbidden registration reservation. Before
closing run exits, reobserve registration generation/drained closure, policy,
capture and history revisions after process, AND check no video dirty/work or
pending candidate remains. Exit requires the observed producer set to be drained
and the processed tuple still current. Producer joins already precede finish;
new accepted foreground evidence after this bounded live handoff is retained
for the final close/drain/sealed check. Never use the former immediate
`closing && !waiting` return after a pass. PNG's Stop handoff retains its pending
dirty/claim metadata for final verification on the package owner.
New links appearing after observed generation remain dirty. Pending bundles keep
a disk pending marker; deadline wake visits only pending candidates. No growing
resident bundle set or per-bundle wake queue is introduced.

A bundle proof records checked CURRENT version, decision version, domain/fence
identity and withdrawal progress. If all relevant versions match, do no provenance,
MP4, container or history work. Repeated wakes retain this proof. A change runs
the existing current-file selector/withdrawal/stage_video/stage_frames transaction.
Commit verified CURRENT before deleting its predecessor. Update proof only for
the committed current version; a no-change repair records successful proof too.
A change arriving during that work is not consumed by its old observed tuple.
Current-version repair and source provenance are never replaced by original-file
reconstruction. Final install still walks all current bundles as required.

## 7. PNG occurrences, digest dependencies and sole ownership

Use one small typed parser for the provenance fields already read by live and
final correction (the narrow P4 A11 disposition). Keep pending live proof distinct
from final sealed validation and preserve on-disk fields/legacy interpretation.
The PNG owner already durably increments provenance seq after newline+sync. Feed
its actual committed sequence to correction; retain `(seq, byte_offset)` and read
only newly appended complete rows. Standalone fixtures supply a bounded observed
file prefix through the same parser. The cursor advances only after all new row
metadata is written successfully. Malformed/truncated/repeated sequence is an
error; file size or wake alone is not evidence progress.

Each occurrence has a disk record by sequence: canonical digest, actual FrameId,
admission/source, bounds, published flag and current disposition Pending/Allowed/
Rejected, plus checked epoch-decision/lifecycle versions. Disk directories link
by epoch, digest and FrameId. A new ordinary occurrence is evaluated on its own;
a successful elevated publication retains its existing protection, unsuccessful
elevated intents do not. Before/seen occurrences remain independent. Intent and
success rows remain separate occurrences with the existing retention semantics.

New rows select only themselves and their digest. An affected epoch selects its
occurrence links; a withdrawal selects its FrameId links. Repeated unchanged
versions reuse disposition and do not rerun history. A finite pending set resides
on disk and is revisited only on epoch/fence/history readiness. Keep the existing
aggregate earliest deadline plus missing-epoch/history dependencies in memory.
A proof never converts Pending to a withdrawal solely because its fence is young.

For every touched digest, reduce all its linked occurrence dispositions using the
existing rule: retain if any still-valid ordinary occurrence, pending ordinary
occurrence, or successful elevated publication protects it; delete only when
rejected ordinary evidence exists and no protecting occurrence remains. Shared
bytes must not be deleted because one occurrence was withdrawn. Pending protects
bytes provisionally just as the old live scan does. This rescan is limited to the
necessary shared-digest dependency, which can legitimately contain many rows.
Source withdrawals stay monotonic even if later evidence would allow them.

Deletion and inventory changes stay on the PNG owner. Accumulate touched digest
markers on disk, delete final and .png.pending copies using the existing errors,
and filter the current inventory once for the resulting revoked batch. This
narrow inventory batching accompanies P4; it does not claim unrelated P6 work.
Provenance writes made after correction's observed seq remain unconsumed for the
next iteration, including fast-proof dedup hits. Advancing a media registry
revision cannot falsely consume those new PNG occurrences. Snapshot proof-cache
reuse never replaces withdrawal-first save and post-write revision checks.

### Stage11 integration rules (2026-12-04)

The existing PNG worker owns an additional scalar ingestion cursor `(seq, offset)`.
Its correction condition includes unconsumed committed provenance sequence and
outstanding dirty PNG names, independently of policy/registration revisions.
The cursor acknowledges complete dependency ingestion only, never authorization.
The worker passes its durable sequence directly; no moving EOF defines authority.

Ingest ALL rows through that sequence before evaluating any selected occurrence,
then evaluate candidates, then reduce touched digests and filter inventory once. Track completed final-PNG
deletions separately from revocation decisions; reconcile those actual deletions
even if Stop interrupts the batch, before transferring inventory to final repair.
Each occurrence has immutable dependency metadata and a separate mutable disposition.
Publish metadata before epoch/digest/FrameId links, always dirty new occurrences,
and check the permanent withdrawal marker after linking. Prepare current history
AFTER links are installed and before evaluation. Thus an epoch dispatch preceding
link publication cannot strand an occurrence with an old proof. Changes during a
pass recreate dirty names; claims are released only after reobserving capture,
registration and history authority, otherwise they return to dirty work.

The existing history post-adoption dispatcher and withdrawal dispatcher both
fan out to PNG links without the video writer gate. Pending candidates remain on
disk with their actual readiness dependencies. Unchanged successful positive
proofs may be reused only with the same decision and epoch lifecycle, after the
withdrawal-first check. Rejections remain monotonic through FrameId withdrawal.

For each touched digest construct a FRESH ImageDecisions reduction from all linked
current dispositions. Never reuse monotonic allowed bits from an earlier pass.
Pending ordinary protects provisionally; rejected ordinary contributes rejection;
successful elevated publication protects; unsuccessful elevated intent contributes
neither. Keep elevated parsing independent of ordinary-only required fields.
Stop and any partial ingestion/link/publication failure leave the final complete
sealed pass authoritative; ingestion progress cannot skip that pass.

## 8. Stop, sealing, fallback and evidence

Keep the fixed capture cutoff; drain producers, join the single live chain and
install CURRENT mappings as before. Keep foreground observation until normal
synchronization/postprocessing completes AND at least one second from Stop.
Then close/unhook on its owner, finish callbacks, drain and seal every accepted
raw record. Final normalization proves consecutive revisions and EOF once.
Build complete finite closed-domain authorization with the existing full path;
this explicit final verification is required and not a routine live fallback.
Whole-run equivalence fixtures compare canonical clipped live artifacts with
a complete sealed reference at the same accepted prefix. Runtime final verification
uses the independent complete history and performs full installed package and
media checks; no live positive cache can authorize omission of that check. Reuse verified bytes only for equal retention decisions. A changed
accepted tail corrects already-current files and references; no unconditional
second decode/re-encode. Cleanup and required validation precede Complete.

Expose bounded aggregate operation counters through existing optional dev-log:
raw delta normalized; source records merged; reconcile records replayed; resolved
records sorted/merged; index builds; index validated runs; cache hits/misses;
new/affected/current bundles proved; new/affected/digest occurrences examined;
domain replays; global fallbacks by fixed reason; final full verification rows.
No captured data, keys, paths, titles or per-event log floods. Counters do not
claim measured latency. Fixed fallback reasons: InitialHistory, LateDomainReplay,
UnknownSourceTime, EventLoss, FinalSealedVerification. InitialHistory and domain
replay are distinguished from global invalidation. Corruption/I/O/cancellation
are errors, not successful fallback that hides missing authority.

Author golden fixtures against the one-shot reducer/reconcile: out-of-order and
A-B-A; earlier pending claim/EOF rollback; overlapping/touching brackets; barriers
and lost events; before-epoch attempt evidence; same-grant reads; epoch close;
missing epoch and future fences; new bundle with unchanged old data; new PNG
occurrence after checked policy; shared digest and successful elevated intent;
withdrawal repeats; second repair of CURRENT; change during native work; post-
cutoff notices and accepted Stop tail; truncated other-admission evidence. Assert
normal chronological fixtures have zero global fallbacks. Keep the one-shot
reference test-only after production consumers migrate; final complete verification
uses the same canonical predicates, not a permanently divergent algorithm.

Author static operation evidence for histories of 10/100/1,000 bundles with a
fixed source projection and bounded segment rows. Adding one unaffected bundle
visits one new registration and its sidecar; old bundle proofs/rows and indexes
built are 0/0/0, raw normalized is 0, and cache uses the same artifact if resident.
Appending one PNG occurrence with a unique digest visits one new occurrence and
one digest link, independent of old history length. Same-digest work is linear
in that digest's necessary occurrences and reported separately. An unchanged
wake does no normalization, replay, sort, index construction or media proof.
For one monotonic evidence append, normalize one delta, replay at most the last
1,024-source checkpoint tail plus additions (or the explicitly affected suffix),
comparison-sort only replayed emissions, merge/reduce only affected epochs, and
revisit only selected current references. Source-run compaction cost is amortized
and counted. These are authored structural expectations, not executed benchmarks.

## 9. Stages, saves and dependent review gates

Stage 1: this full design, current continuation and exact source findings. Freeze
and obtain item-owner design acceptance before any dependent source change.
Stage 2: design clarification correction covering finite alias authority, disk
head lifetime, exact candidate seeks/withdrawal cursor, checkpoint/root commits
and all history readiness consumers. Save/freeze again; source gate stays closed.
Stage 3: second design correction; remove the withdrawn cross-owner video-gate
proposal and specify exact dirty-name/link race authority and coherent root T.
Save/freeze again before any code. Counters include all three design saves.
Stage 4: incremental accepted cursor/run ordering and resumable reconciliation;
author rollback/count/completeness golden fixtures. Save complete changed files,
base/deletions and continuation; freeze for source review before cache integration.
Stage 5: checked operation-input counters correction after actual source review;
retain output counters and author discarded-row rollback accounting assertions.
Save/freeze targeted correction before dependent cache integration.
Stage 6: immutable canonical index descriptors, bounded cache/build readiness and
all permission/history consumers. Save/freeze for review before candidate routing.
Stage 7: registration generation records, disk bundle dependencies/current proof
reuse and live affected-domain dispatch. Preserve P3 failure/closure fixtures.
Save/freeze for review before PNG integration relies on those revisions.
Stage 8: typed provenance parser, seq cursor, disk occurrence/digest/FrameId links,
pending/deletion/inventory integration. Save/freeze for shared-digest/privacy review.
Stage 9: complete sealed verification integration, authored operation evidence,
all cross-consumer fixtures and ALG14/architecture/event-plan actual limitations.
Save one standalone full package plus cumulative delta for whole-P4 acceptance.

Every source stage is bounded/coherent and saved before its dependent gate.
Review corrections count as stages within the current package. At ten stages,
completion or blockage, freeze a standalone package; replace executor at five
packages/fifty stages. No compilation or execution is implied by authored tests.
No P2 source/wire changes or unrelated P5/P6/P7 implementation is included.
P2's aggregate proposal is withdrawn; its next task is the separately assigned
exact-storage/lifetime analysis, not a pending aggregate-semantics user answer.
