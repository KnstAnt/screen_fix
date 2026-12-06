//! One validated frame-journal ingestion, bounded external ordering and a disk
//! index. Random group lookup preserves the caller's original segment order,
//! which also determines replacement segment IDs.
use std::{fs::{self, File}, io::{self, BufWriter, Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}};
use crate::package::revocation::journal::{sort_keyed, Records};
use super::{Frame, invalid, path};
use crate::{package::{ArtifactKind, metadata::SegmentSummary, revocation::rows::Rows},
    protocol::{MonitorId, StreamId}};

const ENTRY_BYTES: u64 = 40;
struct Work(PathBuf);
impl Drop for Work { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
#[derive(Default)]
struct Counts { raw: u64, parsed: u64, encoded: u64, ordered_reads: u64, index_reads: u64, groups: u64, consumed: u64 }
struct Diagnostic {
    #[cfg(feature = "dev-log")] scope: &'static str,
    #[cfg(feature = "dev-log")] started: std::time::Instant,
    counts: Counts,
    #[cfg(feature = "dev-log")] complete: bool,
}
impl Drop for Diagnostic {
    fn drop(&mut self) {
        #[cfg(feature = "dev-log")]
        crate::devlog::devlog!("repair_scan", "scope={} raw_rows={} parsed_rows={} encoded_frames={} sort_reads={} index_reads={} groups={} segment_consumed={} total_us={} outcome={}",
            self.scope, self.counts.raw, self.counts.parsed, self.counts.encoded, self.counts.ordered_reads, self.counts.index_reads,
            self.counts.groups, self.counts.consumed, self.started.elapsed().as_micros(),
            if std::thread::panicking() { "unwind" } else if self.complete { "complete" } else { "incomplete" });
    }
}
// Handles precede Work so directory removal follows their close, including errors.
pub(super) struct FrameGroups<'a> {
    rows: Records<'a, Frame>, index: File, diagnostic: Diagnostic, _work: Work,
}
fn key(frame: &Frame) -> (u32, u32, u64) {
    (frame.monitor.0, frame.segment.expect("validated encoded segment").0, frame.seq)
}
fn entry(file: &mut File, monitor: u32, segment: u32, offset: u64, count: u64) -> io::Result<()> {
    for value in [u64::from(monitor), u64::from(segment), offset, count, 0] { file.write_all(&value.to_le_bytes())?; }
    Ok(())
}
fn read_entry(file: &mut File, number: u64) -> io::Result<[u64; 5]> {
    file.seek(SeekFrom::Start(number.checked_mul(ENTRY_BYTES).ok_or_else(invalid)?))?;
    let mut bytes = [0; ENTRY_BYTES as usize]; file.read_exact(&mut bytes)?;
    Ok(std::array::from_fn(|i| u64::from_le_bytes(bytes[i*8..i*8+8].try_into().unwrap())))
}
impl<'a> FrameGroups<'a> {
    pub(super) fn build(root: &Path, stage: &Path, _scope: &'static str,
        check: &'a dyn Fn() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        let directory = stage.join("work/frame-groups");
        fs::create_dir(&directory)?;
        let work = Work(directory);
        let mut diagnostic = Diagnostic {
            #[cfg(feature = "dev-log")] scope: _scope,
            #[cfg(feature = "dev-log")] started: std::time::Instant::now(),
            counts: Counts::default(),
            #[cfg(feature = "dev-log")] complete: false,
        };
        let source = work.0.join("source.jsonl");
        let mut output = BufWriter::new(File::create_new(&source)?);
        let mut input = Rows::open(&path(root, ArtifactKind::Journal(StreamId::Frames)))?;
        while let Some(row) = input.next(check)? {
            diagnostic.counts.raw = diagnostic.counts.raw.checked_add(1).ok_or_else(invalid)?;
            // Keep the original scalar Frame projection. Other JSON fields,
            // including fragment metadata, remain in the original journal for
            // stage_frames and final validation; this spool is not its replacement.
            let frame: Frame = serde_json::from_value(row).map_err(io::Error::other)?;
            diagnostic.counts.parsed = diagnostic.counts.parsed.checked_add(1).ok_or_else(invalid)?;
            if !frame.encoded { continue; }
            if frame.segment.is_none() || frame.frame_in_segment.is_none() { return Err(invalid()); }
            diagnostic.counts.encoded = diagnostic.counts.encoded.checked_add(1).ok_or_else(invalid)?;
            // Fixed-size typed projection, never the potentially MAX_ROW_BYTES
            // original JSON. Every projected field is an integer/enum/Option.
            serde_json::to_writer(&mut output, &frame).map_err(io::Error::other)?;
            output.write_all(b"\n")?;
        }
        output.flush()?; drop(output); drop(input);
        let ordered = sort_keyed::<Frame, _>(&source, &work.0, "frames", diagnostic.counts.encoded, &key,
            &mut |frame, _| if frame.encoded && frame.segment.is_some() && frame.frame_in_segment.is_some() { Ok(()) } else { Err(invalid()) },
            &mut || { diagnostic.counts.ordered_reads = diagnostic.counts.ordered_reads.checked_add(1).ok_or_else(invalid)?; Ok(()) }, check)?;
        fs::remove_file(source)?;
        let mut rows = Records::<Frame>::open_checked(&ordered, check)?;
        let mut index = File::options().read(true).write(true).create_new(true).open(work.0.join("groups.idx"))?;
        let mut group: Option<(u32, u32, u64, u64)> = None;
        loop {
            let offset = rows.position()?;
            let Some(frame) = rows.read()? else { break; };
            diagnostic.counts.index_reads = diagnostic.counts.index_reads.checked_add(1).ok_or_else(invalid)?;
            let (monitor, segment, _) = key(&frame);
            if let Some((old_monitor, old_segment, first, count)) = group {
                if (old_monitor, old_segment) == (monitor, segment) {
                    group = Some((monitor, segment, first, count.checked_add(1).ok_or_else(invalid)?));
                    continue;
                }
                entry(&mut index, old_monitor, old_segment, first, count)?;
                diagnostic.counts.groups = diagnostic.counts.groups.checked_add(1).ok_or_else(invalid)?;
            }
            group = Some((monitor, segment, offset, 1));
        }
        if let Some((monitor, segment, first, count)) = group {
            entry(&mut index, monitor, segment, first, count)?;
            diagnostic.counts.groups = diagnostic.counts.groups.checked_add(1).ok_or_else(invalid)?;
        }
        check()?;
        Ok(Self { rows, index, diagnostic, _work: work })
    }
    pub(super) fn segment(&mut self, monitor: MonitorId, segment: &SegmentSummary,
        check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<Frame>> {
        let capacity = segment.encoding.as_ref().ok_or_else(invalid)?.capacity.segment_pictures;
        if segment.frame_count > capacity { return Err(invalid()); }
        let wanted = (u64::from(monitor.0), u64::from(segment.segment.0));
        let (mut low, mut high) = (0, self.diagnostic.counts.groups);
        while low < high {
            check()?;
            let mid = low + (high - low) / 2;
            let item = read_entry(&mut self.index, mid)?;
            match (item[0], item[1]).cmp(&wanted) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    if item[4] != 0 || item[3] != segment.frame_count || item[3] > capacity { return Err(invalid()); }
                    self.rows.seek(item[2])?;
                    let mut frames = Vec::new();
                    for position in 0..item[3] {
                        check()?;
                        let frame = self.rows.read()?.ok_or_else(invalid)?;
                        if frame.monitor != monitor || frame.segment != Some(segment.segment)
                            || frame.frame_in_segment != Some(position)
                            || frame.admission_epoch != segment.encoding.as_ref().ok_or_else(invalid)?.admission_epoch { return Err(invalid()); }
                        frames.push(frame);
                    }
                    self.index.seek(SeekFrom::Start(mid.checked_mul(ENTRY_BYTES).and_then(|offset| offset.checked_add(32)).ok_or_else(invalid)?))?;
                    self.index.write_all(&1_u64.to_le_bytes())?;
                    self.diagnostic.counts.consumed = self.diagnostic.counts.consumed.checked_add(item[3]).ok_or_else(invalid)?;
                    crate::devlog::devlog!("repair_segment_rows", "monitor={} segment={} consumed={}", monitor.0, segment.segment.0, frames.len());
                    return Ok(frames);
                }
            }
        }
        if segment.frame_count == 0 { Ok(Vec::new()) } else { Err(invalid()) }
    }
    pub(super) fn finish(&mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        for number in 0..self.diagnostic.counts.groups {
            check()?;
            if read_entry(&mut self.index, number)?[4] != 1 { return Err(invalid()); }
        }
        if self.diagnostic.counts.consumed != self.diagnostic.counts.encoded { return Err(invalid()); }
        check()?;
        #[cfg(feature = "dev-log")] { self.diagnostic.complete = true; }
        Ok(())
    }
}

#[cfg(test)]
#[path = "repair_groups_tests.rs"]
mod tests;
