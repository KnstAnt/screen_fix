# Still burst and selective overflow integration tests

Each selected monitor has four native history textures and 22 interchangeable packed CPU buffers for its active extent. Retain up to 20 distinct images, leaving two places for arrivals. On resize release idle old storage immediately. Old allocations still in use may temporarily take the total above 22. Release each on last use without waiting for PNG.
Source: `core/src/platform/windows/stills/burst_acceptance.rs`.

## Run on Windows

From the project directory, with a working D3D11 hardware adapter:

```powershell
cargo test -p screen-fix-core --release --lib burst_acceptance -- --ignored --nocapture --test-threads=1
```

Run the existing native-resolution transfer fixture separately:

```powershell
cargo test -p screen-fix-core --release --lib twenty_native_frames_reach_private_ram_in_one_second -- --ignored --nocapture --test-threads=1
```

The first command selects ignored tests under `burst_acceptance`, including
the event and large-frame submodules. For the two small fixtures alone use
the filters `burst_twenty_frames_are_saved_with_original_times_and_pixels`
and `high_rate_frames_without_events_lose_before_event_frames` separately.
These tests require Windows GPU hardware and real disk writes.

## 1. Twenty-frame burst

`burst_twenty_frames_are_saved_with_original_times_and_pixels` generates twenty
unique 64×48 BGRA frames at 50 ms intervals. Generation must finish within one
second; a slower generator fails the fixture rather than weakening the assertion.
Each frame receives a synthetic approved event. The actual `next` temporal
selector must choose that precise frame. During generation the PNG worker drains
the transport into its own queue. Encoding and disk writes remain stalled so
fast saving cannot hide missing capacity.
Publication begins only after an additional 200 ms delay.

The test exercises the real four-texture D3D pool, ordered staging readback,
shared 22-buffer RAM pool, temporal selector, shared work, PNG queue/rate
pacing, hashing, encoding, file synchronization and immutable publication.
It requires all twenty observations to complete as newly saved images, with no
selected eviction/rejection or PNG processing loss. It then writes the real
production still-row serialization into a fixture JSONL file and reads it back.
For each row it verifies frame ID, source time, receipt time in frame evidence,
trigger time, input stream/event ID, and a distinct actual file. Every PNG is
decoded and compared byte-for-byte with independently generated expected RGBA.
The row IDs and physical file count must match the complete expected set.

Timestamp truth here is the generator's recorded monotonic source timeline;
source, receipt and trigger times are deliberately different. File modification
or publication time is never used as source time. This verifies preservation of
known input timestamps; it does not calibrate Windows/WGC timestamp accuracy.

## 2. High-rate source with sparse events

`high_rate_frames_without_events_lose_before_event_frames` generates 64 unique
frames at a nominal 200 frames/s (5 ms spacing). This is a synthetic test source,
not a change to the recording capture profile. Only frame IDs
`20, 23, 26, 29, 32, 35, 38, 41, 44, 47` receive approved events. The initial
unconfirmed frames fill the shared pool before event-selected images arrive.
The writer remains stalled throughout generation, forcing actual RAM pressure.

The fixture requires nonzero unconfirmed eviction **and** unconfirmed admission
rejection; otherwise it fails because the intended overflow was not exercised.
Every observed dropped shared work must belong to a frame without an event.
No selected eviction/rejection is allowed. After draining, exactly the ten
expected event frames must have rows and PNG files, with the same full-pixel,
identity, source/receipt/trigger time and event-link checks as the first test.
No event-free frame may be published. Some event-free candidates may still be
retained in bounded history: the test does not require gratuitously discarding
all such candidates while capacity remains.

The selected set stays below 20 retained images deliberately. A test with more than twenty
selected frames and a stalled writer would contradict the accepted overload
contract if it demanded that no selected frame ever be lost.

## Bounds and diagnostics

Both tests assert physical native allocation of four frames and RAM use no
greater than twenty during servicing. Expected bytes and audit references are
test instrumentation, not additional production retention. Native/PNG drain
loops have deadlines. A successful test prints generated/saved counts, RAM peak,
and unconfirmed eviction/rejection totals. Temporary files are removed after
success; assertion failures retain their directory for inspection where possible.

## Scope and remaining acceptance

The new fixtures use 64×48 images to isolate correctness from full-resolution
hardware throughput. The existing 3000×2000 native fixture generates 20 frames within one second
and verifies their transfer into RAM with a subsequent drain bounded at five
seconds from the start. Neither replaces real-monitor T22 qualification.

Synthetic frames enter at the admitted capture boundary; synthetic events enter
at the approved-event/temporal-selection boundary. Existing production stages
are serviced explicitly. The serializer is production code, but the fixture
JSONL sink is not the ordered journal merger. WGC acquisition, OS/helper event
collection, privacy classification, the journal merge, ordinary Pause/Stop,
multiple monitors and AMD/software-video contention still need their existing
Windows acceptance matrix. No runtime test is reported as passed here.
