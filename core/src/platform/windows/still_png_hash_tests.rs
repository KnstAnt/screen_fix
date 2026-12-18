//! Run the unchanged PNG digest in separate Cargo builds. Only synthetic input
//! has its full digest printed, for byte-for-byte comparison by the runner.
use super::{CaptureColor, digest};
use crate::capture::frame::FrameExtent;
use crate::platform::windows::{fixture_distribution, readback::{Budget, CpuBuffers, fixture_pixels_at, image_bytes}};
use std::{hint::black_box, rc::Rc, time::Instant};

#[test]
#[ignore = "manual 1080p/4K BLAKE3 comparison via tools/test-png-hash.ps1"]
fn r17_png_hash_comparison() {
    for (width, height) in [(1920, 1080), (3840, 2160)] {
        let extent = FrameExtent::new(width, height).unwrap();
        let size = image_bytes(extent).unwrap();
        let pool = CpuBuffers::new(size).unwrap_or_else(|error| panic!("{error}"));
        let budget = Rc::new(Budget::default());
        let mut frames: Vec<_> = (1..=8)
            .map(|seq| fixture_pixels_at(seq, &pool, &budget, extent)).collect();
        let colors = [CaptureColor::Sdr, CaptureColor::HdrToneMappedToSdr, CaptureColor::HdrSystemBgra8];
        let mut expected = Vec::new();
        for (index, pixels) in frames.iter_mut().enumerate() {
            assert_eq!(pixels.bgra().len(), size);
            for (tag, color) in colors.iter().enumerate() {
                pixels.metadata.color = *color;
                let value = digest(pixels);
                assert!(!expected.contains(&value));
                println!("PERF_HASH_VECTOR {width} {height} {index} {tag} {value}");
                expected.push(value);
            }
        }
        let mut samples = Vec::with_capacity(96);
        for round in 0..12 {
            let tag = round % colors.len();
            for (index, pixels) in frames.iter_mut().enumerate() {
                pixels.metadata.color = colors[tag];
                let start = Instant::now();
                let actual = black_box(digest(black_box(&*pixels)));
                let elapsed = start.elapsed().as_micros();
                assert_eq!(actual, expected[index * colors.len() + tag]);
                samples.push(elapsed);
            }
        }
        println!("PERF_HASH_US,{width},{height},{size},{}", fixture_distribution(&mut samples));
    }
}
