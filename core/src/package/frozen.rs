//! Reconcile the existing owner inventories after every media producer and
//! verifier has joined. No live registry or second publication owner is added.
use std::{fs, io, path::Path};
use super::{ArtifactKind, RAW_VIDEO,
    manifest::{ImageFile, MonitorVideo}, owner::AttemptLayout};

pub(super) fn reconcile(layout: &AttemptLayout, video: &[MonitorVideo],
    images: Option<&[ImageFile]>, cursors: Option<&[ImageFile]>, check: impl Fn() -> io::Result<()>) -> io::Result<()> {
    video_inventory(layout, video, false, &check)?;
    reconcile_images(layout, images, cursors, &check)
}

pub(super) fn reconcile_images(layout: &AttemptLayout, images: Option<&[ImageFile]>,
    cursors: Option<&[ImageFile]>, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
    image_inventory(layout.root(), images, true, check)?;
    image_inventory(layout.root(), cursors, false, check)?;
    check()
}

/// The same physical inventory is read-only before final correction and removes
/// proven unreferenced video only after all handlers and final journal readers end.
fn video_inventory(layout: &AttemptLayout, video: &[MonitorVideo], remove_unreferenced: bool,
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    check()?;
    // Validate every referenced file before the first removal. An incomplete
    // descriptor or missing/corrupt referenced extent is never an orphan.
    for (index, monitor) in video.iter().enumerate() {
        if video[..index].iter().any(|other| other.monitor == monitor.monitor)
            || monitor.segments.windows(2).any(|pair| pair[0].segment.0 >= pair[1].segment.0) {
            return Err(inconsistent());
        }
        for segment in &monitor.segments {
            check()?;
            if segment.monitor != monitor.monitor { return Err(inconsistent()); }
            let bytes = segment.published_bytes.filter(|bytes| *bytes != 0).ok_or_else(inconsistent)?;
            file(&layout.path(ArtifactKind::VideoSegment { monitor: monitor.monitor, segment: segment.segment }), bytes)?;
        }
    }
    let mut removed = 0_u64;
    let result = (|| {
        let directories = match fs::read_dir(layout.root().join(RAW_VIDEO)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound && video.iter().all(|monitor| monitor.segments.is_empty()) => return Ok(()),
            Err(error) => return Err(error),
        };
        for directory in directories {
            check()?;
            let directory = directory?;
            if !directory.file_type()?.is_dir() { return Err(inconsistent()); }
            let name = directory.file_name().into_string().map_err(|_| inconsistent())?;
            let monitor = name.strip_prefix('m').and_then(|id| id.parse::<u32>().ok())
                .map(crate::protocol::MonitorId).ok_or_else(inconsistent)?;
            if name != format!("m{}", monitor.0) { return Err(inconsistent()); }
            for entry in fs::read_dir(directory.path())? {
                check()?;
                let entry = entry?;
                if !entry.file_type()?.is_file() { return Err(inconsistent()); }
                let name = entry.file_name().into_string().map_err(|_| inconsistent())?;
                let uri = format!("{}/{}", ArtifactKind::video_dir(monitor), name);
                let canonical = uri.strip_suffix(".part").unwrap_or(&uri);
                let Some(ArtifactKind::VideoSegment { monitor: owner, segment }) = ArtifactKind::from_relative_uri(canonical)
                    else { return Err(inconsistent()); };
                if owner != monitor { return Err(inconsistent()); }
                let referenced = canonical == uri && video.iter().find(|owner| owner.monitor == monitor)
                    .is_some_and(|owner| owner.segments.binary_search_by_key(&segment.0, |row| row.segment.0).is_ok());
                if remove_unreferenced && !referenced {
                    match fs::remove_file(entry.path()) {
                        Ok(()) => removed += 1,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        check()
    })();
    if remove_unreferenced {
        crate::devlog::devlog!("package", "video_cleanup removed={} failed={}", removed, u8::from(result.is_err()));
    }
    result
}

/// Startup cancellation/failure can legitimately have no Frames or video files.
/// This check never infers absent references for an existing physical file.
pub(super) fn has_video_files(layout: &AttemptLayout) -> io::Result<bool> {
    let directories = match fs::read_dir(layout.root().join(RAW_VIDEO)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for directory in directories {
        let directory = directory?;
        if !directory.file_type()?.is_dir() { return Ok(true); }
        if fs::read_dir(directory.path())?.next().transpose()?.is_some() { return Ok(true); }
    }
    Ok(false)
}

/// Called once after all using handlers have joined and the final journal
/// scan has retained only referenced entries. No live cleanup or Drop IO.
pub(super) fn remove_unreferenced_video(layout: &AttemptLayout, video: &[MonitorVideo],
    check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    video_inventory(layout, video, true, check)
}

fn image_inventory(root: &Path, images: Option<&[ImageFile]>, still: bool,
    check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
    let images = images.ok_or_else(inconsistent)?;
    if images.windows(2).any(|pair| pair[0].file >= pair[1].file) { return Err(inconsistent()); }
    for image in images {
        check()?;
        let kind = ArtifactKind::from_relative_uri(&image.file).ok_or_else(inconsistent)?;
        if !matches!((kind, still), (ArtifactKind::StillImage(_), true) | (ArtifactKind::CursorImage(_), false)) {
            return Err(inconsistent());
        }
        file(&root.join(&image.file), image.bytes)?;
    }
    // ALG 6.2/13.12 allows auxiliary PNG/cursor failure remnants and counted
    // unreferenced elevated images. Their mere presence is not an unknown
    // publication orphan. R6 reconciles references and required ordinary
    // cleanup using the image owner's facts; do not redefine that policy here.
    Ok(())
}

fn file(path: &Path, bytes: u64) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || bytes == 0 || meta.len() != bytes { return Err(inconsistent()); }
    Ok(())
}
fn inconsistent() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The closed media inventory does not match the recording files")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MonitorId, SegmentId, SessionTimeUs};
    use super::super::{ImageDigest, RAW_IMAGES, RAW_CURSORS, manifest::{Geometry, SegmentSummary}};

    struct Directory(AttemptLayout);
    impl Directory {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("screen-fix-frozen-{nonce}-{index}"));
            for directory in [RAW_VIDEO, RAW_IMAGES, RAW_CURSORS] { fs::create_dir_all(root.join(directory)).unwrap(); }
            Self(AttemptLayout::still_fixture(root))
        }
    }
    impl Drop for Directory { fn drop(&mut self) { let _ = fs::remove_dir_all(self.0.root()); } }

    #[test]
    fn readonly_inventory_preserves_extra_files_until_final_reference_cleanup() {
        let directory = Directory::new();
        let layout = &directory.0;
        fs::create_dir(layout.root().join(ArtifactKind::video_dir(MonitorId(1)))).unwrap();
        let path = layout.path(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(1) });
        // Extent reconciliation does not substitute for the existing decoder.
        fs::write(&path, b"extent").unwrap();
        reconcile(layout, &[], Some(&[]), Some(&[]), || Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"extent", "early reconciliation must not remove an orphan");
        let mut video = MonitorVideo { monitor: MonitorId(1), fps: 15, degraded: false, slots: 1, encoded: 1, repaired_samples: None,
            approval_suppressed: 0, unavailable: false, counters: Default::default(), intervals_without_video: 0,
            short_intervals_without_video: 0, open_interval: None,
            segments: vec![SegmentSummary { monitor: MonitorId(1), segment: SegmentId(1), frame_count: 1,
                common_start_us: SessionTimeUs(0), local_end_100ns: 10, published_bytes: Some(6), encoding: None,
                geometry: Geometry { display_id: "fixture".into(), desktop_rect: [0, 0, 2, 2], source_size: [2, 2],
                    video_size: [2, 2], content_rect: None, video_scale: None } }] };
        reconcile(layout, &[video.clone()], Some(&[]), Some(&[]), || Ok(())).unwrap();
        video.segments[0].published_bytes = Some(7);
        assert!(reconcile(layout, &[video], Some(&[]), Some(&[]), || Ok(())).is_err());
        assert_eq!(fs::read(path).unwrap(), b"extent", "reconciliation never deletes media");
    }

    #[test]
    fn retained_unpublished_part_is_not_a_published_inventory_entry() {
        let directory = Directory::new();
        let layout = &directory.0;
        fs::create_dir(layout.root().join(ArtifactKind::video_dir(MonitorId(1)))).unwrap();
        let canonical = layout.path(ArtifactKind::VideoSegment { monitor: MonitorId(1), segment: SegmentId(1) });
        let part = canonical.with_extension("mp4.part");
        fs::write(&part, b"unpublished bytes").unwrap();
        reconcile(layout, &[], Some(&[]), Some(&[]), || Ok(())).unwrap();
        assert_eq!(fs::read(&part).unwrap(), b"unpublished bytes", "retained parts are not deleted");
        assert!(!canonical.exists());
        let malformed = part.with_file_name("seg_1.mp4.part");
        fs::write(&malformed, b"not a canonical part name").unwrap();
        assert!(reconcile(layout, &[], Some(&[]), Some(&[]), || Ok(())).is_err());
        fs::remove_file(malformed).unwrap();
        fs::remove_file(&part).unwrap();
        fs::create_dir(&part).unwrap();
        assert!(reconcile(layout, &[], Some(&[]), Some(&[]), || Ok(())).is_err(), "a directory is not a retained media part");
    }

    #[test]
    fn auxiliary_image_residue_does_not_change_recorded_disposition() {
        let directory = Directory::new();
        let layout = &directory.0;
        let kind = ArtifactKind::StillImage(ImageDigest([1; 32]));
        let file_name = kind.relative_uri();
        fs::write(layout.path(kind), b"png extent").unwrap();
        let image = ImageFile { file: file_name, bytes: 10, width: 2, height: 2 };
        reconcile(layout, &[], Some(&[image.clone()]), Some(&[]), || Ok(())).unwrap();
        let unreferenced = layout.path(ArtifactKind::StillImage(ImageDigest([2; 32])));
        fs::write(&unreferenced, b"retained elevated residue").unwrap();
        let pending = layout.path(kind).with_extension("png.pending");
        fs::write(&pending, b"partial still").unwrap();
        let cursor_pending = layout.path(ArtifactKind::CursorImage(ImageDigest([3; 32]))).with_extension("pending");
        fs::write(&cursor_pending, b"partial cursor").unwrap();
        reconcile(layout, &[], Some(&[image.clone()]), Some(&[]), || Ok(())).unwrap();
        assert!(unreferenced.exists() && pending.exists() && cursor_pending.exists());
        assert!(reconcile(layout, &[], Some(&[image]), Some(&[]), || Err(io::Error::other("deadline"))).is_err());
        assert!(layout.path(kind).exists());
    }
}
