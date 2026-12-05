//! Read-only timing bounds for our single-track, no-B-frame MF MP4 files.
//! The decoder's integer timestamps cannot prove a rational container boundary.
use crate::package::diagnostics::cause::technical_error;

use std::{fs::File, io::{self, Read, Seek, SeekFrom}, path::Path};

#[derive(Clone, Copy)]
struct Region { start: u64, end: u64 }
fn invalid() -> io::Error { technical_error(io::ErrorKind::Other, "Unsupported or invalid repair MP4 timing tables") }
fn read<const N: usize>(file: &mut File, region: Region, offset: u64) -> io::Result<[u8; N]> {
    let start = region.start.checked_add(offset).ok_or_else(invalid)?;
    if start.checked_add(N as u64).is_none_or(|end| end > region.end) { return Err(invalid()); }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = [0; N]; file.read_exact(&mut bytes)?; Ok(bytes)
}
fn number(file: &mut File, region: Region, offset: u64) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read(file, region, offset)?))
}
fn one(file: &mut File, region: Region, tag: &[u8; 4], check: &dyn Fn() -> io::Result<()>) -> io::Result<Option<Region>> {
    let mut at = region.start;
    let mut found = None;
    while at < region.end {
        check()?;
        let parent = Region { start: at, end: region.end };
        let header = read::<8>(file, parent, 0)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let (size, header_size) = match size {
            0 => (region.end - at, 8),
            1 => (u64::from_be_bytes(read(file, parent, 8)?), 16),
            size => (u64::from(size), 8),
        };
        let end = at.checked_add(size).filter(|end| *end <= region.end).ok_or_else(invalid)?;
        if size < header_size || matches!(&header[4..], b"edts" | b"moof") { return Err(invalid()); }
        if &header[4..] == tag {
            if found.is_some() { return Err(invalid()); }
            found = Some(Region { start: at + header_size, end });
        }
        at = end;
    }
    Ok(found)
}
fn required(file: &mut File, region: Region, tag: &[u8; 4], check: &dyn Fn() -> io::Result<()>) -> io::Result<Region> {
    one(file, region, tag, check)?.ok_or_else(invalid)
}

/// Outward-rounded [start,end) bounds in 100 ns. No floating-point conversion.
pub(in crate::platform::windows) fn bounds(path: &Path, samples: usize, check: &dyn Fn() -> io::Result<()>) -> io::Result<Vec<(i64, i64)>> {
    check()?;
    if samples == 0 { return Err(invalid()); }
    let mut file = File::open(path)?;
    let root = Region { start: 0, end: file.metadata()?.len() };
    let movie = required(&mut file, root, b"moov", check)?;
    let track = required(&mut file, movie, b"trak", check)?;
    let media = required(&mut file, track, b"mdia", check)?;
    let handler = required(&mut file, media, b"hdlr", check)?;
    if &read::<4>(&mut file, handler, 8)? != b"vide" { return Err(invalid()); }
    let header = required(&mut file, media, b"mdhd", check)?;
    let version = read::<4>(&mut file, header, 0)?;
    let offset = match version { [0,0,0,0] => 12, [1,0,0,0] => 20, _ => return Err(invalid()) };
    let scale = i128::from(number(&mut file, header, offset)?);
    if scale == 0 { return Err(invalid()); }
    let info = required(&mut file, media, b"minf", check)?;
    let table = required(&mut file, info, b"stbl", check)?;
    // Composition offsets would require a different presentation timeline.
    // Zero-offset tables are harmless and are emitted by some muxers.
    if let Some(offsets) = one(&mut file, table, b"ctts", check)? {
        let version = read::<4>(&mut file, offsets, 0)?;
        if !matches!(version, [0,0,0,0] | [1,0,0,0]) { return Err(invalid()); }
        let entries = number(&mut file, offsets, 4)?;
        if offsets.end - offsets.start != 8 + u64::from(entries) * 8 { return Err(invalid()); }
        let mut count = 0_u64;
        for index in 0..entries {
            check()?;
            let at = 8 + u64::from(index) * 8;
            let n = number(&mut file, offsets, at)?;
            count = count.checked_add(u64::from(n)).ok_or_else(invalid)?;
            if n == 0 || count > samples as u64 || number(&mut file, offsets, at + 4)? != 0 { return Err(invalid()); }
        }
        if count != samples as u64 { return Err(invalid()); }
    }
    let times = required(&mut file, table, b"stts", check)?;
    if read::<4>(&mut file, times, 0)? != [0; 4] { return Err(invalid()); }
    let entries = number(&mut file, times, 4)?;
    if times.end - times.start != 8 + u64::from(entries) * 8 || u64::from(entries) > samples as u64 { return Err(invalid()); }
    let mut result = Vec::with_capacity(samples);
    let mut ticks = 0_i128;
    for index in 0..entries {
        check()?;
        let at = 8 + u64::from(index) * 8;
        let count = number(&mut file, times, at)? as usize;
        let duration = i128::from(number(&mut file, times, at + 4)?);
        if count == 0 || duration == 0 || count > samples - result.len() { return Err(invalid()); }
        for _ in 0..count {
            check()?;
            let start = ticks * 10_000_000 / scale;
            ticks += duration;
            let end = (ticks * 10_000_000 + scale - 1) / scale;
            result.push((i64::try_from(start).map_err(|_| invalid())?, i64::try_from(end).map_err(|_| invalid())?));
        }
    }
    if result.len() != samples { return Err(invalid()); }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(tag); bytes.extend_from_slice(body); bytes
    }
    fn fixture(scale: u32, entries: &[(u32,u32)], offsets: Option<u32>, edits: bool) -> Vec<u8> {
        let mut header = vec![0; 24]; header[12..16].copy_from_slice(&scale.to_be_bytes());
        let mut times = vec![0; 4]; times.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (count, duration) in entries { times.extend_from_slice(&count.to_be_bytes()); times.extend_from_slice(&duration.to_be_bytes()); }
        let mut table = atom(b"stts", &times);
        if let Some(offset) = offsets {
            let mut composition = vec![0; 4];
            for value in [1, entries.iter().map(|(count,_)| count).sum(), offset] { composition.extend_from_slice(&value.to_be_bytes()); }
            table.extend(atom(b"ctts", &composition));
        }
        let mut handler = vec![0; 12]; handler[8..].copy_from_slice(b"vide");
        let mut media = atom(b"mdhd", &header); media.extend(atom(b"hdlr", &handler));
        media.extend(atom(b"minf", &atom(b"stbl", &table)));
        let mut track = atom(b"mdia", &media);
        if edits { track.extend(atom(b"edts", &[])); }
        atom(b"moov", &atom(b"trak", &track))
    }
    struct Temp(std::path::PathBuf);
    impl Drop for Temp { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
    #[test]
    fn rational_mp4_bounds_cover_rounding_and_reject_ambiguous_tables() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let file = Temp(std::env::temp_dir().join(format!("screen-fix-mp4-time-{}-{nonce}", std::process::id())));
        // The real failing attempt: stts=(992,1000,1000), timescale=30000.
        let bytes = fixture(30000, &[(1,992),(2,1000)], None, false);
        std::fs::write(&file.0, &bytes).unwrap();
        assert_eq!(bounds(&file.0, 3, &|| Ok(())).unwrap(),
            [(0,330667),(330666,664000),(664000,997334)]);
        assert!(bounds(&file.0, 2, &|| Ok(())).is_err());
        assert!(bounds(&file.0, 3, &|| Err(io::Error::other("shutdown"))).is_err());
        for bytes in [fixture(0,&[(1,1)],None,false), fixture(30000,&[(1,0)],None,false),
            fixture(30000,&[(1,1)],Some(1),false), fixture(30000,&[(1,1)],None,true),
            bytes[..bytes.len()-1].to_vec(), [bytes.clone(),bytes].concat()] {
            std::fs::write(&file.0, bytes).unwrap();
            assert!(bounds(&file.0, 1, &|| Ok(())).is_err());
        }
        std::fs::write(&file.0, fixture(30000,&[(1,1000)],Some(0),false)).unwrap();
        assert_eq!(bounds(&file.0,1,&|| Ok(())).unwrap(), [(0,333334)]);
    }
}
