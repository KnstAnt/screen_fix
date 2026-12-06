//! Disk-backed rewritten physical mappings. One fixed-size descriptor per
//! original journal sequence; payloads are appended in source-picture order.
use crate::package::diagnostics::cause::technical_error;

use std::{fs::File, io::{self, Read, Seek, SeekFrom, Write}, path::Path};
use crate::{package::metadata::MediaFragment, protocol::SegmentId};
const MAX_FRAGMENTS: u64 = 4096;
const WITHDRAWN: u64 = u64::MAX;
pub(crate) struct Mapping { slots: File, fragments: File, count: u64 }
impl Mapping {
    pub fn create(directory: &Path) -> io::Result<Self> {
        let create = |name| File::options().read(true).write(true).create_new(true).open(directory.join(name));
        Ok(Self { slots: create("mapping.idx")?, fragments: create("mapping.bin")?, count: 0 })
    }
    pub fn changed(&self) -> io::Result<bool> { Ok(self.slots.metadata()?.len() != 0) }
    fn descriptor(&mut self, seq: u64) -> io::Result<(u64, u64)> {
        let offset = seq.checked_mul(16).ok_or_else(invalid)?;
        if seq == 0 { return Err(invalid()); }
        if offset >= self.slots.metadata()?.len() { return Ok((0, 0)); }
        self.slots.seek(SeekFrom::Start(offset))?;
        let mut bytes = [0; 16]; self.slots.read_exact(&mut bytes)?;
        Ok((u64::from_le_bytes(bytes[..8].try_into().unwrap()), u64::from_le_bytes(bytes[8..].try_into().unwrap())))
    }
    fn write_descriptor(&mut self, seq: u64, first: u64, count: u64) -> io::Result<()> {
        if seq == 0 { return Err(invalid()); }
        self.slots.seek(SeekFrom::Start(seq.checked_mul(16).ok_or_else(invalid)?))?;
        self.slots.write_all(&first.to_le_bytes())?; self.slots.write_all(&count.to_le_bytes())
    }
    pub fn withdraw(&mut self, seq: u64) -> io::Result<()> {
        if self.descriptor(seq)? != (0, 0) { return Err(invalid()); }
        self.write_descriptor(seq, 0, WITHDRAWN)
    }
    pub fn append(&mut self, seq: u64, fragment: MediaFragment) -> io::Result<()> {
        let (first, count) = self.descriptor(seq)?;
        let (first, count) = if count == WITHDRAWN { (self.count, 0) } else { (first, count) };
        if count >= MAX_FRAGMENTS || first.checked_add(count) != Some(self.count) { return Err(invalid()); }
        self.fragments.seek(SeekFrom::End(0))?;
        for number in [u64::from(fragment.segment.0), fragment.frame_in_segment, fragment.pts_100ns as u64, fragment.duration_100ns as u64] {
            self.fragments.write_all(&number.to_le_bytes())?;
        }
        self.count = self.count.checked_add(1).ok_or_else(invalid)?;
        self.write_descriptor(seq, first, count + 1)
    }
    /// None means unchanged; Some(empty) means a revoked logical slot.
    pub fn get(&mut self, seq: u64) -> io::Result<Option<Vec<MediaFragment>>> {
        let (first, count) = self.descriptor(seq)?;
        if count == 0 { return Ok(None); }
        if count == WITHDRAWN { return Ok(Some(Vec::new())); }
        if count > MAX_FRAGMENTS || first.checked_add(count).is_none_or(|end| end > self.count) { return Err(invalid()); }
        self.fragments.seek(SeekFrom::Start(first.checked_mul(32).ok_or_else(invalid)?))?;
        let mut output = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let mut bytes = [0; 32]; self.fragments.read_exact(&mut bytes)?;
            let number = |start| u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap());
            output.push(MediaFragment { segment: SegmentId(u32::try_from(number(0)).map_err(|_| invalid())?),
                frame_in_segment: number(8), pts_100ns: number(16) as i64, duration_100ns: number(24) as i64 });
        }
        Ok(Some(output))
    }
}
fn invalid() -> io::Error { technical_error(io::ErrorKind::InvalidData, "Invalid repaired slot mapping or fragment bound exceeded") }
