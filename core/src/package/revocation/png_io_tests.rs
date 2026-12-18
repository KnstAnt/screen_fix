//! File-lifetime experiment only. The production control below still runs
//! Rows::resume_file and PngPrefix::batch on a growing pair of journals.
use super::{Directory, Domain, Flush, Owner, PngPrefix, Raw, SelectedSourceKind,
    append, bounds, clock, shortcut, snapshot, span};
use crate::{
    package::{journal::ReadablePrefix, revocation::{journal::RECORD_BYTES, raw::NativeRow, rows::{PngReader, Rows}}},
    protocol::{CaptureEpoch, FrameId, FrameSequence, MonitorId},
};
use std::{fs::File, io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path, time::Instant};

const STEPS: u64 = 60;
const REPEATS: usize = 4;
const EMPTY: ReadablePrefix = ReadablePrefix { rows: 0, bytes: 0 };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode { Control, Reopen, Handle, Buffered }

#[derive(Default)]
struct Times {
    total: Vec<u128>, open: Vec<u128>, metadata: Vec<u128>, seek: Vec<u128>,
    read: Vec<u128>, decode: Vec<u128>, position: Vec<u128>, close: Vec<u128>,
    buffers: Vec<u128>,
}

fn timed<T>(samples: &mut Vec<u128>, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = f();
    samples.push(start.elapsed().as_nanos());
    result
}

impl Times {
    fn report(&mut self, mode: Mode, journal: &str) {
        let n = STEPS as usize * REPEATS;
        assert_eq!(self.total.len(), n);
        if mode != Mode::Control {
            let rows = if journal == "evidence" { REPEATS * 153 } else { n };
            assert_eq!(self.read.len(), rows);
            assert_eq!(self.decode.len(), rows);
            assert_eq!(self.seek.len(), n);
            assert_eq!(self.position.len(), if journal == "evidence" { n } else { 0 });
            assert_eq!(self.metadata.len(), if journal == "provenance" { n } else { 0 });
            let opens = if mode == Mode::Reopen { n } else { REPEATS };
            assert_eq!(self.open.len(), opens);
            assert_eq!(self.close.len(), opens);
            assert_eq!(self.buffers.len(), if mode == Mode::Buffered { REPEATS } else { n });
        }
        let mut out = serde_json::Map::new();
        for (name, samples) in [
            ("total", &mut self.total), ("open", &mut self.open), ("metadata", &mut self.metadata),
            ("seek", &mut self.seek), ("read", &mut self.read), ("decode", &mut self.decode),
            ("position", &mut self.position), ("close", &mut self.close), ("buffers", &mut self.buffers),
        ] {
            if samples.is_empty() { continue; }
            samples.sort_unstable();
            let n = samples.len();
            out.insert(name.to_owned(), serde_json::json!({"n":n, "sum_us":samples.iter().sum::<u128>() / 1000,
                "p50_ns":samples[n.div_ceil(2)-1], "p95_ns":samples[(95*n).div_ceil(100)-1],
                "max_ns":samples[n-1]}));
        }
        eprintln!("PERF_LAST phase=png_io mode={mode:?} journal={journal} metrics={}", serde_json::Value::Object(out));
    }
}

// One independently opened reader per journal. The writer remains open.
// Seek on every pass in ALL variants to isolate handle and buffer lifetimes.
#[derive(Default)]
struct Reader {
    handle: Option<File>,
    buffered: Option<BufReader<File>>,
    line: Vec<u8>,
}

impl Reader {
    fn pass(&mut self, mode: Mode, path: &Path, from: ReadablePrefix, end: ReadablePrefix,
        evidence: bool, last: bool, t: &mut Times) -> io::Result<()> {
        let start = Instant::now();
        let mut input = if let Some(reader) = self.buffered.take() { reader } else {
            let file = match self.handle.take() {
                Some(file) => file,
                None => timed(&mut t.open, || File::open(path))?,
            };
            timed(&mut t.buffers, || if evidence { BufReader::with_capacity(RECORD_BYTES as usize, file) }
                else { BufReader::new(file) })
        };
        if !evidence { assert!(timed(&mut t.metadata, || input.get_ref().metadata())?.len() >= end.bytes); }
        timed(&mut t.seek, || input.seek(SeekFrom::Start(from.bytes)))?;
        let mut remaining = end.bytes.checked_sub(from.bytes).expect("monotone byte cursor");
        for seq in from.rows + 1..=end.rows {
            if evidence && mode != Mode::Buffered { self.line = Vec::new(); }
            self.line.clear();
            let cap = if evidence { RECORD_BYTES + 1 } else { Rows::MAX_LINE_BYTES + 1 };
            let size = timed(&mut t.read, || (&mut input).take(remaining.min(cap)).read_until(b'\n', &mut self.line))?;
            assert!(size > 0 && (size as u64) < cap && self.line.last() == Some(&b'\n'));
            remaining -= size as u64;
            timed(&mut t.decode, || -> io::Result<()> {
                if evidence {
                    let row: NativeRow = serde_json::from_slice(&self.line).map_err(io::Error::other)?;
                    assert_eq!(row.seq, Some(seq));
                    let raw = Raw::try_from(row).map_err(io::Error::other)?;
                    assert_eq!(raw.revision, seq);
                    let observation = raw.normalize(clock()).expect("valid evidence");
                    assert_eq!(observation.observed_grant(), Some(bounds(0, seq as i64)));
                } else {
                    let row: serde_json::Value = serde_json::from_slice(&self.line).map_err(io::Error::other)?;
                    assert_eq!(row["seq"].as_u64(), Some(seq));
                    assert_eq!(row["source_t_us"].as_u64(), Some(end_time(seq)));
                }
                Ok(())
            })?;
        }
        assert_eq!(remaining, 0);
        if evidence { assert_eq!(timed(&mut t.position, || input.stream_position())?, end.bytes); }
        if mode != Mode::Buffered { self.line = Vec::new(); }
        if last || mode == Mode::Reopen {
            let file = input.into_inner();
            timed(&mut t.close, || drop(file));
        } else if mode == Mode::Handle {
            self.handle = Some(input.into_inner());
        } else {
            self.buffered = Some(input);
        }
        t.total.push(start.elapsed().as_nanos());
        Ok(())
    }
}

#[test]
fn r17_png_handle_retries_from_committed_offset_and_rewinds() -> io::Result<()> {
    let dir = Directory::new();
    let path = dir.path("image_provenance.jsonl");
    let mut reader = PngReader::default();
    assert!(reader.file(&path).is_err());
    assert_eq!(reader.opens(), 0);
    let first = b"{\"seq\":1}\n";
    let second = b"{\"seq\":2}\n";
    let boundary = first.len() as u64;
    let end = ReadablePrefix { rows: 2, bytes: boundary + second.len() as u64 };
    let mut writer = File::create_new(&path)?;
    writer.write_all(first)?;
    writer.write_all(&second[..3])?;
    {
        let file = reader.file(&path)?;
        let mut rows = Rows::resume_file(file, 0, 0, ReadablePrefix { rows: 1, bytes: boundary })?;
        assert_eq!(rows.next(&|| Ok(()))?.unwrap()["seq"], 1);
        assert!(rows.next(&|| Ok(()))?.is_none());
        drop(rows);
        assert!(Rows::resume_file(file, 1, boundary, end).is_err());
    }
    writer.write_all(&second[3..])?;
    drop(writer);
    for (sequence, offset) in [(1, boundary), (0, 0)] {
        let mut rows = Rows::resume_file(reader.file(&path)?, sequence, offset, end)?;
        for expected in sequence + 1..=end.rows {
            assert_eq!(rows.next(&|| Ok(()))?.unwrap()["seq"], expected);
        }
        assert!(rows.next(&|| Ok(()))?.is_none());
    }
    assert!(reader.file(&dir.path("other.jsonl")).is_err());
    assert_eq!(reader.opens(), 1);
    drop(reader);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        drop(File::options().read(true).share_mode(0).open(&path)?);
    }
    Ok(())
}

// 153 evidence rows over 60 publications, including three setup observations.
fn end_time(step: u64) -> u64 { 3 + step * 150 / STEPS }

fn run(mode: Mode, images: &mut Times, evidence: &mut Times) -> io::Result<()> {
    let dir = Directory::new();
    let history_path = dir.path("evidence.jsonl");
    let image_path = dir.path("image_provenance.jsonl");
    let owner = Owner::<Raw>::start(history_path.clone(), |_| {}).unwrap();
    let mut writer = File::create_new(&image_path)?;
    let mut provenance = PngReader::default();
    let mut state = PngPrefix::default();
    let mut image_reader = Reader::default();
    let mut history_reader = Reader::default();
    let mut previous = EMPTY;
    let mut published = EMPTY;
    for step in 1..=STEPS {
        let at = end_time(step);
        for tick in previous.rows + 1..=at {
            append(&owner, tick as i64, snapshot(tick as i64, tick as i64, Some(0)));
        }
        let prefix = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
        let next = prefix.readable_prefix();
        assert_eq!(next.rows, at);
        let id = FrameId { monitor: MonitorId(1), epoch: CaptureEpoch(1), sequence: FrameSequence(step) };
        let row = serde_json::json!({"seq":step, "file":format!("raw/images/{step:064x}.png"),
            "frame_id":id, "capture_source":"ordinary", "source_t_us":at, "recv_t_us":at+1,
            "approval_generation":1, "source_uncertainty_us":0, "admission_epoch":1, "published":true});
        let mut encoded = serde_json::to_vec(&row).map_err(io::Error::other)?;
        encoded.push(b'\n');
        writer.write_all(&encoded)?;
        let end = ReadablePrefix { rows: step, bytes: published.bytes + encoded.len() as u64 };
        if mode == Mode::Control {
            timed(&mut images.total, || -> io::Result<()> {
                let mut rows = Rows::resume_file(provenance.file(&image_path)?, published.rows, published.bytes, end)?;
                assert_eq!(rows.next(&|| Ok(()))?, Some(row));
                assert!(rows.next(&|| Ok(()))?.is_none());
                Ok(())
            })?;
            let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, at as i64 + 1) };
            let capture = [bounds(at as i64, at as i64)];
            let result = timed(&mut evidence.total, || shortcut(&mut state, &prefix, domain, &capture))?;
            assert_eq!(result, Some(vec![true]));
        } else {
            image_reader.pass(mode, &image_path, published, end, false, step == STEPS, images)?;
            history_reader.pass(mode, &history_path, previous, next, true, step == STEPS, evidence)?;
        }
        published = end;
        previous = next;
    }
    if mode == Mode::Control {
        assert_eq!(state.normalized(), 153);
        assert_eq!((provenance.opens(), state.opens()), (1, 1));
    }
    drop((provenance, state));
    drop(writer);
    owner.seal()?;
    Ok(())
}

#[test]
#[ignore = "manual PNG journal reader lifetime comparison"]
fn r17_png_io_comparison() -> io::Result<()> {
    use Mode::*;
    let modes = [Reopen, Handle, Buffered, Control];
    assert_eq!(REPEATS, modes.len(), "rotate each mode through every position");
    let mut totals = modes.map(|_| (Times::default(), Times::default()));
    for repeat in 0..REPEATS {
        for index in 0..modes.len() {
            let i = (index + repeat) % modes.len();
            let (images, evidence) = &mut totals[i];
            run(modes[i], images, evidence)?;
        }
    }
    eprintln!("PERF_LAST phase=png_io_workload steps={STEPS} repeats={REPEATS} evidence_rows=153 provenance_rows=60");
    for (mode, (mut images, mut evidence)) in modes.into_iter().zip(totals) {
        images.report(mode, "provenance");
        evidence.report(mode, "evidence");
    }
    Ok(())
}
