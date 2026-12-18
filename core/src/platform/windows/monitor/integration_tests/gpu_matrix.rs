//! Capture-side isolation only. No WGC, encoder, timeline, PNG or disk in the feed.
use super::*;
use super::super::super::{event_api_tests, gpu_diagnostics, gpu_completion::{Kind, Owner}};
use serde_json::{Value, json};

pub(super) const UHD: SizeInt32 = SizeInt32 { Width: 3840, Height: 2160 };
const SECONDS: u32 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case { Native, Video, Thumbnail, Full, FullNoQueries, Contended }

fn distribution(mut values: Vec<u128>) -> Value {
    if values.is_empty() { return Value::Null; }
    values.sort_unstable();
    let n = values.len();
    let rank = |p: usize| values[(n * p).div_ceil(100) - 1];
    json!({"n": n, "p50": rank(50), "p95": rank(95), "p99": rank(99), "max": values[n - 1]})
}

fn timings(rows: &[(Option<u64>, u128)]) -> Value {
    json!({
        "registrations": rows.len(),
        "no_callback": rows.iter().filter(|r| r.0.is_none()).count(),
        "callback_us": distribution(rows.iter().filter_map(|r| r.0.map(u128::from)).collect()),
        "service_us": distribution(rows.iter().map(|r| r.1).collect()),
        "after_callback_us": distribution(rows.iter().filter_map(|r| r.0.map(|t| r.1.saturating_sub(t.into()))).collect())
    })
}

fn texture(device: &ID3D11Device, seed: u8) -> ID3D11Texture2D {
    let image = pixels::texture(device, UHD.Width as u32, UHD.Height as u32,
        DXGI_FORMAT_B8G8R8A8_UNORM, 0, false).unwrap_or_else(|e| panic!("{e}"));
    let pitch = UHD.Width as u32 * 4;
    let mut bytes = vec![seed; pitch as usize * UHD.Height as usize];
    for (y, row) in bytes.chunks_exact_mut(pitch as usize).enumerate() {
        row[1..5].copy_from_slice(&(y as u32).to_le_bytes());
    }
    unsafe { device.GetImmediateContext().unwrap().UpdateSubresource(&image, 0, None,
        bytes.as_ptr().cast(), pitch, 0); }
    image
}

#[test]
#[ignore = "Windows D3D11 hardware, 4K capture stages at 30 and 60 FPS"]
fn gpu_stage_stress_matrix() {
    for fps in [30u32, 60] {
        for case in [Case::Native, Case::Video, Case::Thumbnail, Case::Full, Case::FullNoQueries, Case::Contended] {
            println!("PERF_GPU_MATRIX_BEGIN case={case:?} fps={fps}");
            with_owner_format(false, false, false, Some((UHD, fps)),
                |mut owner, mut cpu, open, mut receive, _, _, _, _marks| {
                authorize(&owner, open);
                let full = matches!(case, Case::Full | Case::FullNoQueries | Case::Contended);
                let thumb = full || case == Case::Thumbnail;
                let video = case != Case::Native;
                let sources = [texture(&owner.device, 37), texture(&owner.device, 151)];
                let mut template = readback::fixture_pixels(1).metadata;
                template.extent = owner.images.extent;
                template.geometry = owner.mode.geometry;

                // Independent device, same executor. At most one burst in flight.
                let load = (case == Case::Contended).then(|| {
                    let device = event_api_tests::device();
                    let context = unsafe { device.GetImmediateContext().unwrap() };
                    let pair = [texture(&device, 13), texture(&device, 91)];
                    let events = Owner::new(owner.worker.pipeline_notify());
                    (device, context, pair, events)
                });
                // Finish uploads before starting the fixed-rate feed.
                let marker = owner.completion.prepare(&owner.device, Kind::Still).unwrap_or_else(|e| panic!("{e}")).unwrap();
                let _upload = marker.submit(owner.images.native.context()).unwrap_or_else(|e| panic!("{e}"));
                wait_gpu(&owner);
                if let Some((device, context, _, events)) = &load {
                    let marker = events.prepare(device, Kind::Still).unwrap_or_else(|e| panic!("{e}")).unwrap();
                    let _upload = marker.submit(context).unwrap_or_else(|e| panic!("{e}"));
                    wait_completions(&owner, events);
                    events.fixture_measure();
                }
                gpu_diagnostics::fixture_begin(case == Case::FullNoQueries);
                owner.completion.fixture_measure();
                let count = fps * SECONDS;
                let mut next = 0u32;
                let mut ids = Vec::new();
                let mut delivered = Vec::new();
                let mut copied = Vec::new();
                let mut changes = 0usize;
                let mut missed = 0u32;
                let mut native_busy = 0u32;
                let mut marker_busy = 0u32;
                let mut peak = 0usize;
                let mut occupancy = [0u64; gpu::HARDWARE_CONVERSIONS + 1];
                let mut bursts = 0usize;
                let mut copy_us = Vec::new();
                let start = Instant::now();
                let at = |i: u32| start + Duration::from_nanos((u64::from(i) * 1_000_000_000).div_ceil(u64::from(fps)));
                let deadline = at(count) + Duration::from_secs(5);
                loop {
                    assert!(Instant::now() < deadline, "GPU drain timeout {case:?} {fps}");
                    owner.pipeline.as_ref().unwrap().service();
                    owner.service_ready(open, Instant::now()).unwrap_or_else(|e| panic!("{e}"));
                    if let Some((_, _, _, events)) = &load { events.service().unwrap_or_else(|e| panic!("{e}")); }
                    while let Ok(out) = receive.try_recv() { delivered.push(out.metadata.id.sequence.0); }
                    while let Ok(msg) = cpu.input.frames.try_recv() {
                        match msg {
                            StillMessage::Change(..) => changes += 1,
                            StillMessage::Still(stamp, result, _) => {
                                let pixels = result.expect("readback rejected");
                                assert_eq!(stamp.id, pixels.metadata.id);
                                let seq = stamp.id.sequence.0;
                                let seed = if seq % 2 == 1 { 37 } else { 151 };
                                let bytes = pixels.bgra();
                                assert_eq!(bytes.len(), 3840 * 2160 * 4);
                                assert_eq!((bytes[0], bytes[bytes.len()-1]), (seed, seed));
                                for (y, row) in bytes.chunks_exact(3840 * 4).enumerate() {
                                    assert_eq!(&row[1..5], &(y as u32).to_le_bytes());
                                }
                                copied.push(seq);
                            }
                            StillMessage::Frame { .. } => unreachable!("fixture bypasses selection"),
                        }
                    }
                    if full {
                        owner.readbacks.queue_oldest(&owner.device, &mut owner.images.native).unwrap_or_else(|e| panic!("{e}"));
                    }
                    if next == count {
                        if !owner.completion.has_pending() && !owner.readbacks.has_pending()
                            && owner.images.native.oldest_native().is_none() && !owner.images.thumbnails.has_pending()
                            && owner.video.pending.iter().all(Option::is_none)
                            && !load.as_ref().is_some_and(|x| x.3.has_pending()) { break; }
                        owner.pipeline.as_ref().unwrap().wait(Some(deadline));
                        continue;
                    }
                    if Instant::now() < at(next) {
                        owner.pipeline.as_ref().unwrap().wait(Some(at(next)));
                        continue;
                    }
                    // Do not generate a catch-up burst after a late wake.
                    let slot = (start.elapsed().as_nanos() * u128::from(fps) / 1_000_000_000)
                        .min(u128::from(count)) as u32;
                    missed += slot - next;
                    next = slot;
                    if slot == count { continue; }
                    next += 1;
                    if let Some((device, context, pair, events)) = &load {
                        if !events.has_pending() {
                            let marker = events.prepare(device, Kind::Still).unwrap_or_else(|e| panic!("{e}")).unwrap();
                            for _ in 0..4 {
                                unsafe {
                                    context.CopyResource(&pair[1], &pair[0]);
                                    context.CopyResource(&pair[0], &pair[1]);
                                }
                            }
                            marker.submit(context).unwrap_or_else(|e| panic!("{e}"));
                            bursts += 1;
                        }
                    }
                    // Native-only uses one marker in a free conversion slot, never a blit.
                    let marker = if video { None } else {
                        let Some(p) = owner.completion.prepare(&owner.device, Kind::Conversion)
                            .unwrap_or_else(|e| panic!("{e}")) else { marker_busy += 1; continue; };
                        Some(p)
                    };
                    let mut frame = template.clone();
                    frame.id.sequence = FrameSequence(u64::from(next));
                    frame.source_t_us = current(open);
                    frame.recv_t_us = frame.source_t_us;
                    let began = Instant::now();
                    let Some(owned) = owner.images.native.copy(&sources[slot as usize % 2], None)
                        .unwrap_or_else(|e| panic!("{e}")) else { native_busy += 1; continue; };
                    copy_us.push(began.elapsed().as_micros());
                    ids.push(frame.id.sequence.0);
                    if let Some(marker) = marker {
                        marker.submit(owner.images.native.context()).unwrap_or_else(|e| panic!("{e}"));
                    } else if full {
                        let published = owner.images.publish(owned, frame, &owner.painter, &mut owner.video,
                            UHD, began, owner.counters, &open, &owner.media.latest().bans).unwrap_or_else(|e| panic!("{e}"));
                        assert!(published.is_some());
                        owner.readbacks.queue_oldest(&owner.device, &mut owner.images.native).unwrap_or_else(|e| panic!("{e}"));
                    } else {
                        owner.video.submit(&owned, &frame, UHD, began, owner.counters).unwrap_or_else(|e| panic!("{e}"));
                        if thumb {
                            let images: &mut Resources = &mut owner.images;
                            if !images.thumbnails.submit(&owner.painter, images.native.context(), &owned, Arc::new(frame))
                                .unwrap_or_else(|e| panic!("{e}")) { owner.counters.thumbnail_pressure += 1; }
                        }
                    }
                    let occupied = owner.video.pending.iter().flatten().count();
                    occupancy[occupied] += 1;
                    peak = peak.max(occupied);
                }
                let elapsed = start.elapsed();
                let maps = gpu_diagnostics::fixture_end();
                let [conversion, thumbnail, still] = owner.completion.fixture_take();
                let (readbacks, readback_max_us, map_copy_max_us) = owner.readbacks.budget().statistics();
                println!("PERF_GPU_MATRIX {}", json!({
                    "maps":&maps, "case":format!("{case:?}"), "fps":fps, "scheduled":count, "elapsed_us":elapsed.as_micros(),
                    "missed":missed, "native_busy":native_busy, "marker_busy":marker_busy, "native":ids.len(), "native_cpu_us":distribution(copy_us),
                    "video_out":delivered.len(), "video_peak":peak, "video_occupancy":occupancy, "video_pressure":owner.counters.video_pressure,
                    "thumbnail_out":changes, "thumbnail_pressure":owner.counters.thumbnail_pressure,
                    "readbacks":readbacks, "readback_max_us":readback_max_us, "map_copy_max_us":map_copy_max_us,
                    "load_bursts":bursts, "first_stage":if video {"conversion"} else {"native_marker"},
                    "first":timings(&conversion), "thumbnail":timings(&thumbnail), "still":timings(&still)
                }));
                if maps.skip_queries { assert_eq!(maps.query_pairs, 0); }
                assert_eq!(maps.still.frames, readbacks);
                assert_eq!(maps.thumbnail.frames, changes as u64);
                assert_eq!(still.len() as u64, readbacks + maps.still.busy_pairs);
                assert_eq!(thumbnail.len() as u64, changes as u64 + maps.thumbnail.busy_pairs);
                assert!(!ids.is_empty() && ids.len() + (native_busy + marker_busy + missed) as usize == count as usize);
                assert!(!conversion.is_empty() && peak <= gpu::HARDWARE_CONVERSIONS);
                if video {
                    assert!(!delivered.is_empty() && delivered.windows(2).all(|p| p[0] < p[1]));
                    assert!(delivered.iter().all(|id| ids.binary_search(id).is_ok()));
                    assert_eq!(delivered.len() as u64 + owner.counters.video_pressure, ids.len() as u64);
                } else { assert_eq!(conversion.len(), ids.len()); }
                if thumb {
                    assert!(changes > 0 && !thumbnail.is_empty());
                    assert_eq!(changes as u64 + owner.counters.thumbnail_pressure, ids.len() as u64);
                }
                if full {
                    assert!(!still.is_empty());
                    assert_eq!(copied, ids);
                    assert_eq!(readbacks, ids.len() as u64);
                }
                if let Some((_, _, _, events)) = &load {
                    assert!(bursts > 0);
                    assert_eq!(events.fixture_take()[2].len(), bursts);
                }
                if case == Case::Full {
                    let (pitch, [rows, packed]) = readback::fixture_copy_comparison(&owner.images.native, owner.images.extent)
                        .unwrap_or_else(|e| panic!("{e}"));
                    println!("PERF_GPU_ROWS {}", json!({"fps":fps, "pitch":pitch, "row_bytes":UHD.Width * 4,
                        "rows_us":distribution(rows), "packed_us":distribution(packed)}));
                }
                owner.finish(Ok(None)).unwrap_or_else(|e| panic!("{e}"));
            });
        }
    }
}

#[path = "nv12_map.rs"]
pub(super) mod nv12_map;
