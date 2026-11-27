# Test coverage audit (2026-11-27, read-only)

This audit read all 42 existing tests and every candidate module; no test proposed below duplicates an existing one.

Four areas have no coverage:
- clock and slot arithmetic;
- privacy rules: key losses recorded as a count only, the sensitive/ordinary split, `MetadataScrubber` boundaries;
- wire framing and the launch arguments, which are a security boundary;
- the input pipeline. Testing it needs a fixture.

## Batch 1: pure functions, no fixtures
| Module → test | Cases | Priority |
|---|---|---|
| `protocol/time.rs` `session_time_floor`, `wgc_time_not_after_receipt` | Non-divisible frequencies (3 579 545, 10 MHz). origin−1 → −1 µs. A WGC stamp of floor(q·10⁷/f) is never later than `time(q)`, before and after the origin. `wgc_offset_100ns` agrees with `offset_100ns`. | High |
| `time.rs` `ticks_rounding` | `ticks` floors and `ticks_ceil` ceils at 1 ns; exact multiples are equal; `Duration::MAX` → None; `duration(f−1)` < 1 s; `ticks_to_us_ceil(1)` = 1. | High |
| `time.rs` `message_tick_wrap` | anchor 0xFFFF_FFF0 with tick 0x10 → +32; a tick behind the anchor gives a negative value; exactly 2³¹ → None and `coarse_estimate` → OutOfRange; anchor tick64 > 2³². | High |
| `time.rs` `bracket_and_interpolate` | midpoint at the i64 extremes; reversed → ReversedSample; `interpolate_filetime` is exact at the endpoints, OutOfRange outside them, and rejects reversed anchors. | Medium |
| `clock.rs` `estimate_boundaries` | the edges of `predates`, `not_before`, `is_late` (16 ms + bracket). | High |
| `slots.rs` `closed_prefix_boundaries` | At 30 fps: cutoff on boundary k → k; boundary+1 → k+1; ≤ origin → first. `with_first`. `containing(boundary)` is the next slot. Pre-origin times clamp. `slot(u64::MAX)` is an error. `Slot::duration` errors when cutoff ≤ start. | High |
| `slots.rs` `evidence_ring_tags` | A stale tag after the ring wraps reads 0; an older slot does not overwrite; priority is queue > capture > timeline. | Medium |
| `still_time.rs` `adjustment_boundaries` | `from_receipt` minus p999, with overflow. `seen_boundary` at 60000/1001 rounds up to 16 684. A zero rate → UnknownRefresh. | Medium |
| `package/outcome.rs` `loss_merge_privacy` | Sensitive + ordinary → Err; different producer → Err; Unknown absorbs Known; one-sided `merge_bounds`; `GapRecord::is_valid` (`count_known` mismatch, Some(0), last > admitted, a half-present pair). | High |
| `capture/input/loss.rs` `key_losses_count_only` | A key loss → Sensitive; `ProducerLoss` emits the key count first, then the range of the others; `Outcomes::loss` splits sensitive and ordinary. | High |
| `native-observation/identity.rs` `scrubber_boundaries` | "dev" does not touch "Device" or "dev1"; `_dev_`; ASCII case; the profile path before the user name; a non-ASCII letter before the value; the limit never splits a token or a UTF-8 sequence; empty input. | High |
| `session/labels.rs` `pause_labels_and_tail_reason` | latch → elevation_transition; latch + User → user; lock → secure_desktop; `input_tail_reason` priority; `pen_capture` with a truncated inventory. | Medium |
| `session/fault.rs` `fault_log_bounds` | dedupe of attempt causes; the 33rd distinct cause → omitted=1, and a repeat stays 1; `primary_outcome` = index 0. | Medium |

## Batch 2: wire formats, parsers, journal
| Module → test | Cases | Priority |
|---|---|---|
| `protocol/ipc.rs` `packet_header_rejections`, `validate_input_rules` | Round trip. Bad magic, version, direction, reserved field, length 0 or mismatched, over the maximum. OutputTooSmall vs PacketTooLarge. A hook sample without a tick or with a foreground attestation; a HID report with no fields. | High |
| `ipc/elevated/runtime.rs` and `attachment.rs` `frame_round_trip`, `frame_rejections`, `scope_codec` | Foreign attempt or session; kind vs header; trailing bytes; sequence mismatch, MAX, or below FIRST; nonzero reserved bytes 9..12. Scope: ID padding, zero release, zero frequency; `check_header`. `ContextGap::count` = 1 for equal positions. | High |
| elevated `wire.rs` `launch_arguments` | `command()` round-trips through `parse`. Rejected: leading zero, pid 0, upper-case hex, 31 or 33 hex digits, an extra argument, an all-zero rendezvous, a wrong version. | High |
| native `hooks.rs` `entry_round_trip` | negative x/y; proof None and Some; tick u32::MAX; Gap and Progress with a negative QPC. | Medium |
| native `lib.rs` `loss_counter_take`; `input/loss.rs` `Losses` | empty → None; a zero-count note is ignored; bounds are never inverted; same cause merges; a new cause is kept apart; at the limit the last range is extended; `flush` stops at a refusal and keeps order. | Medium |
| `journal.rs` `sensitive_loss_never_gap_row` | sensitive + ordinary loss with the same reason → one gap row plus `sensitive_items`; two ordinary losses with one key merge; a lower admission → Order error; first > last is rejected. | High |
| `h264.rs` `bits_and_framing`, `inspect_rules` | emulation prevention `00 00 03`; ue/se; 31 leading zeros → None. Annex B with 3- and 4-byte start codes; leading junk; trailing zeros; empty NAL. Length-prefixed with 0 or truncated length. IDR with B; mixed IDR and non-IDR; NAL 2–4 rejected. `segment_header` needs SPS and PPS. Non-High profile. | Medium |
| `capture/input/hid.rs` `hid_scaling` | `normalize` with min == max or out of range; `degrees` 0x14 vs 0x12 and the exponent; the physical [0,0] fallback; ScanClock wrap and a gap reset; `signed(·,4)`; 32-bit unsigned `limits`; `report_extent` overflow. | Medium |

## Batch 3: input pipeline (needs a `#[cfg(test)]` `CollectedInput` builder)
| Module → test | Cases | Priority |
|---|---|---|
| `normalize.rs` `key_normalization`, `pointer_parts` | E0 fake shift; Pause and NumLock 0x45/E1; scan 0x36 is right Shift; extended Ctrl and Alt are the right keys; `LLKHF_EXTENDED` → E0; make code 0 fallback; overrun 0xFF → None; `VK_PACKET`; AltGr companion 0x21D; the order of the parts; swapped buttons only when a device is present; wheel 0xFF88_0000 → −120; absolute 0/65535/out of range. | High |
| `matching.rs` `matcher_scenarios` | Matched within 20 ms; MissingScan; Unmatched after progress; Ambiguous 2 raw + 3 hook → `excess_hooks=1` on the first only; Discontinuous across a gap; `finish` with no progress → Undecidable once; at `MAX_PENDING`: a MatcherCapacity gap and Dropped. | High |
| `held.rs` `altgr_and_boundaries` | companion + right Alt at 20 000 µs is AltGr, at 20 001 it is not; reverse order; release; synthetic releases at Pause. | Medium |
| `control.rs` `hotkey_chords` | Recorder key with confirmation → Recorder; Ctrl prefix + key → Application; a loss in the window → Uncertain; 200 ms timeout → Uncertain; the consumed release → Recorder. | High (privacy) |
| `sampling.rs` `motion_thinning` | the 1/60 s window → Thinned/Retained; an idle of 16 667 µs closes; held motion is never thinned; negative floor. | Medium |
| `publication.rs` `modifier_knowledge` | an unknown or ambiguous repeat hides the bit; a release clears `possibly_hidden`. | Low |

## Rejected
- `util.rs`, `LossSpan::merge`: trivial, or already covered through their callers.
- `Failure::reason`: an exhaustive match, so the compiler checks it.
- `AtomicState` and grant phases: need Win32 events.
- `Deadline`, `Bootstrap`, HMAC, `secret`: depend on the clock, events, pipes or BCrypt.
- Trust paths, the stills digest, `RateWindow`, `LocationLimiter`, `hung.rs`, topology `same_item`: wrappers, trivial, or tied to Win32.
- `MarkTag`: epochs start at 1. The merge is covered by the gate tests.
- `config`, `summary()`, hotkey arithmetic, `FinalRows`: guards and mappings.
- `validate_recorded_inventory`: covered by the valid path. At most one negative test, low priority.
- `without_report_detail`, `owner.rs` startup, `still_png`: low value or not pure.

## Blockers
- **Batch 3:** needs a `#[cfg(test)]` builder for `CollectedInput`/`Receipt`; for HID, also a builder for bounded fields. This is test code only.
- **`still_time::preceding/next`:** take `&NativeImages`, which is GPU-backed. A seam over `&FrameMetadata` would be needed; worth adding only if before/seen selection tests are wanted.
- **`MetadataScrubber`:** a struct literal inside the module is enough.
- **`writer::input_timing`:** if its `Receipt` can be built from plain values, add High-priority tests that a pre-boundary message is excluded and a straddling message is kept.
