//! Test-only comparisons at the packed NV12 boundary. M4 moves one unlocked
//! buffer between two threads in the process MTA. The CPU gets no COM pointer.
mod handoff;
mod pending;
pub(in crate::platform::windows) use pending::{run_native, write_sample};
use super::*;
use std::thread;
use super::super::{com_apartment, encoder, pixels};
use serde_json::{Value, json};
use std::sync::OnceLock;

pub(super) type Stamp = Arc<OnceLock<Instant>>;
pub(super) struct Prepared {
    pub buffer: Option<IMFMediaBuffer>,
    pub stamp: Stamp,
}

struct Row {
    mode: usize,
    start: Instant,
    pack: Duration,
    alloc: Duration,
    lock: Duration,
    copy: Duration,
    unlock_length: Duration,
    filled: Instant,
    attached: Option<Instant>,
    process: Option<(Instant, Instant)>,
    stamp: Stamp,
}

pub(in crate::platform::windows) struct Probe {
    gate: Option<pending::Gate>,
    shared: Option<SharedInput>,
    width: usize,
    contract: MFT_INPUT_STREAM_INFO,
    round: usize,
    repeat: bool,
    rows: Vec<Row>,
    held: Option<IMFSample>,
    expected: Option<Arc<[u8]>>,
    withdrawn: bool,
    count: usize,
}

pub(in crate::platform::windows) fn verify(buffer: &IMFMediaBuffer, expected: &[u8]) {
    let mut data = std::ptr::null_mut();
    let mut len = 0;
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }.unwrap();
    // The available buffer stays locked throughout this comparison.
    let matches = !data.is_null() && len as usize == expected.len()
        && unsafe { std::slice::from_raw_parts(data, expected.len()) } == expected;
    unsafe { buffer.Unlock() }.unwrap();
    assert!(matches, "NV12 input payload changed before submission");
}

// Only the video owner chooses a buffer. The callback publishes its existing
// time stamp. An absent stamp always excludes the native allocation from use.
struct SharedInput {
    buffer: Arc<nv12::Frame>,
    source: Arc<[u8]>,
    forced: bool,
    wrapped: bool,
    last: Option<Stamp>,
    submitted: usize,
    fallbacks: usize,
    reused: usize,
}

impl Probe {
    pub(super) fn prepare(&mut self, input: &Input) -> Result<(Input, Prepared), ProbeError> {
        let source = match input {
            Input::Memory(bytes) if self.gate.is_none() => bytes.clone(),
            Input::Nv12(frame) if self.gate.is_some() => {
                let shared = self.shared.as_ref().unwrap();
                assert!(Arc::ptr_eq(frame, &shared.buffer) && !frame.busy());
                shared.source.clone()
            }
            _ => panic!("unexpected software input"),
        };
        // Rotate the same picture index through every case over each three runs.
        let mode = if self.repeat { 2 } else { (self.rows.len() + self.round) % 3 };
        let length = u32::try_from(source.len()).unwrap();
        let size = length.max(self.contract.cbSize);
        let align = self.contract.cbAlignment.max(1);
        assert!(align.is_power_of_two() && align <= 512, "unsupported MFT alignment {align}");
        let mask = if mode == 2 { align - 1 } else { 0 };
        self.expected = Some(source.clone());
        let stamp = Arc::new(OnceLock::new());
        let start = Instant::now();
        if let Some(shared) = &mut self.shared {
            if shared.last.as_ref().is_none_or(|last| last.get().is_some()) {
                // A fresh tracked sample and PTS, without modifying the buffer.
                // Both paths share the payload. A wrapper is never permission
                // to access memory before the preceding callback.
                // Only M5 compares raw COM references with wrapped references.
                // M6 leaves the native view and lease entirely to input_sample.
                let buffer = if self.gate.is_some() { None }
                    else { Some(shared.buffer.comparison_view(shared.wrapped)?) };
                shared.last = Some(stamp.clone());
                self.rows.push(Row { mode: 3, start, pack: Duration::ZERO, alloc: Duration::ZERO,
                    lock: Duration::ZERO, copy: Duration::ZERO, unlock_length: Duration::ZERO,
                    filled: Instant::now(), attached: None, process: None, stamp: stamp.clone() });
                return Ok((input.clone(), Prepared { buffer, stamp }));
            }
            // A busy native buffer cannot be read, copied or resubmitted.
            // Use the fixture's independent immutable source for a new buffer.
        }
        if self.gate.is_some() { return Err(unavailable("M6 would require a fallback copy")); }
        let packed = if mode == 0 { Some(pixels::fixture_pack_nv12(&source, self.width)) } else { None };
        let data = packed.as_deref().unwrap_or(source.as_ref());
        let allocating = Instant::now();
        let buffer = mf::buffer(size, mask)?;
        let locking = Instant::now();
        let mut copying = locking;
        let mut copied = locking;
        let mut address = 0usize;
        write_buffer(&buffer, length, |dst| {
            address = dst.as_ptr() as usize;
            copying = Instant::now();
            dst.copy_from_slice(data);
            copied = Instant::now();
        })?;
        let filled = Instant::now();
        assert_eq!(address % align as usize, 0, "default MF buffer does not meet {align}-byte alignment");
        let row = Row { mode, start, pack: allocating - start, alloc: locking - allocating,
            lock: copying - locking, copy: copied - copying, unlock_length: filled - copied,
            filled, attached: None, process: None, stamp: stamp.clone() };
        // Keep M1–M3 and the M5 comparison copy alive through SampleLease.
        let lease = Input::Memory(packed.unwrap_or_else(|| source.clone()));
        self.rows.push(row);
        Ok((lease, Prepared { buffer: Some(buffer), stamp }))
    }

    pub(super) fn attached(&mut self, sample: &IMFSample, active: usize) {
        let now = Instant::now();
        let i = self.rows.len() - 1;
        self.rows[i].attached = Some(now);
        if let Some(gate) = &mut self.gate { gate.attach(i, sample, active); }
        // Verify bytes outside measured preparation, before native submission.
        // Never relock a buffer already owned by the encoder.
        let expected = self.expected.take().unwrap();
        let buffer = unsafe { sample.GetBufferByIndex(0) }.unwrap();
        verify(&buffer, &expected);

        let force_overlap = self.shared.as_ref().is_none_or(|s| s.forced);
        if self.repeat && force_overlap && i == 1 {
            let first = self.held.take().unwrap();
            assert!(self.rows[0].stamp.get().is_none());
            let a = unsafe { first.GetBufferByIndex(0) }.unwrap();
            assert_ne!(a.as_raw(), buffer.as_raw());
            assert_ne!(unsafe { first.GetSampleTime() }.unwrap(), unsafe { sample.GetSampleTime() }.unwrap());
        }
        // Keep the first sample across the second preparation, then the
        // final one through drain and encoder teardown. One extra reference
        // does not allocate another frame or change the scheduler limits.
        if self.repeat && force_overlap && (i == 0 || i == self.count) {
            assert!(self.held.replace(sample.clone()).is_none());
        }
    }

    pub(super) fn submitted(&mut self, start: Instant) {
        if let Some(gate) = &mut self.gate { gate.submitted(); }
        let row = self.rows.last_mut().unwrap();
        row.process = Some((start, Instant::now()));
        if let Some(shared) = &mut self.shared {
            if row.mode == 3 {
                shared.reused += usize::from(shared.submitted != 0);
                shared.submitted += 1;
            } else {
                shared.fallbacks += 1;
            }
        }
    }
}

struct Run<T> {
    wake: Arc<channel::Wake>,
    probe: Probe,
    check: T,
    sent: usize,
    received: usize,
    source: Arc<[u8]>,
    origin: Option<Instant>,
}

impl<T: EncodeOwner> EncodeOwner for Run<T> {
    fn codec_wake(&self) -> Arc<channel::Wake> { self.wake.clone() }
    fn owner_deadline(&mut self) -> Option<Instant> { self.probe.gate.as_ref().and_then(pending::Gate::deadline) }
    fn mf_probe(&mut self) -> Option<&mut Probe> { Some(&mut self.probe) }
    fn fixture_busy(&mut self, pts: i64) { self.probe.gate.as_mut().unwrap().blocked(pts); }
    fn observe_admission(&mut self) -> Result<bool, ProbeError> {
        if let Some(gate) = &mut self.probe.gate { gate.observe(); }
        Ok(false)
    }
    fn prefix_drained(&mut self) -> Result<(), ProbeError> { Ok(()) }
    fn next_frame(&mut self) -> Result<Next, ProbeError> {
        if self.sent == self.probe.count || self.probe.gate.as_ref().is_some_and(|g| g.stop) { return Ok(Next::End); }
        let i = self.sent;
        let ticks = |n: usize| n as i64 * 10_000_000 / 15;
        if self.probe.gate.as_ref().map_or_else(|| self.probe.shared.as_ref().is_some_and(|s| !s.forced), |g| g.paced()) {
            let origin = self.origin.get_or_insert_with(Instant::now);
            if origin.elapsed() < Duration::from_nanos(ticks(i) as u64 * 100) {
                return Ok(Next::Wait(Some(*origin + Duration::from_nanos(ticks(i) as u64 * 100))));
            }
        }
        if !self.probe.repeat {
            // Generate input outside timed spans. Same pattern at a given
            // PTS in every run. Vary luma and chroma independently.
            let data = Arc::make_mut(&mut self.source);
            let y = data.len() / 3 * 2;
            for (j, block) in data[..y].chunks_mut(128).enumerate() {
                block.fill(16 + ((j + i) % 200) as u8);
            }
            data[y..].fill(96 + i as u8);
        }
        self.sent += 1;
        let input = if self.probe.gate.is_some() {
            Input::Nv12(self.probe.shared.as_ref().unwrap().buffer.clone())
        } else { Input::Memory(self.source.clone()) };
        Ok(Next::Frame(Picture { input, pts: ticks(i),
            duration: ticks(i + 1) - ticks(i), force_idr: i == self.probe.count / 2 }))
    }
    fn withdraw_pending(&mut self, pts: i64) -> Result<bool, ProbeError> {
        if let Some(gate) = &self.probe.gate {
            if gate.withdraw == Some(pts) {
                self.probe.withdrawn = true;
                return Ok(true);
            }
            return Ok(false);
        }
        // Withdraw one prepared sample before ProcessInput. A new sample
        // occupies that PTS on the next pass, preserving the E5 output checks.
        if self.probe.repeat && self.probe.shared.as_ref().is_none_or(|s| s.forced)
            && self.sent == 4 && !self.probe.withdrawn {
            self.probe.withdrawn = true;
            self.sent -= 1;
            return Ok(true);
        }
        Ok(false)
    }
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        let retired = self.check.output(transform, sample)?;
        if let Some(gate) = &mut self.probe.gate {
            gate.output(self.received, transform, sample)?;
        }
        self.received += retired;
        Ok(retired)
    }
}

fn distribution(rows: &[&Row], measure: impl Fn(&Row) -> Duration) -> Value {
    let mut values: Vec<_> = rows.iter().map(|r| measure(r).as_nanos()).collect();
    values.sort_unstable();
    let n = values.len();
    let rank = |p: usize| values[(n * p).div_ceil(100) - 1];
    json!({"n":n,"p50":rank(50),"p95":rank(95),"p99":rank(99),"max":values[n-1]})
}

fn run(size: [u32; 2], round: usize, repeat: bool) -> Result<Vec<Row>, ProbeError> {
    run_with(size, round, repeat, None)
}

fn report_pending(width: usize, forced: bool, wrapped: bool, phase: &str, index: usize, row: &Row) {
    println!("PERF_MF_PENDING {}", json!({"width":width,"forced":forced,"wrapped":wrapped,
        "phase":phase,"index":index,"direct":row.mode == 3,"submitted":row.process.is_some(),
        "age_us":row.start.elapsed().as_micros(),"stamp_refs":Arc::strong_count(&row.stamp)}));
}

fn run_with(size: [u32; 2], round: usize, repeat: bool, shared: Option<SharedInput>) -> Result<Vec<Row>, ProbeError> {
    run_case(size, round, repeat, shared, None)
}

fn run_case(size: [u32; 2], round: usize, repeat: bool, shared: Option<SharedInput>,
    gate: Option<pending::Gate>) -> Result<Vec<Row>, ProbeError> {
    let encoder = encoder::for_repair(size, 15)?;
    let mut info = MFT_INPUT_STREAM_INFO::default();
    stage(unsafe { encoder.transform.GetInputStreamInfo(0, &mut info) }, "Read software MFT input contract")?;
    let width = size[0] as usize;
    if round == 0 && !repeat {
        println!("PERF_MF_CONTRACT {}", json!({"width":width,"height":size[1],"dwFlags":info.dwFlags,
            "cbSize":info.cbSize,"cbAlignment":info.cbAlignment,"hnsMaxLatency":info.hnsMaxLatency,
            "cbMaxLookahead":info.cbMaxLookahead,
            "does_not_addref":info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 != 0,
            "in_place":info.dwFlags & MFT_INPUT_STREAM_PROCESSES_IN_PLACE.0 as u32 != 0}));
    }
    let source: Arc<[u8]> = if let Some(native) = &shared {
        encoder::check_nv12_contract(&info, native.buffer.length)?;
        native.source.clone()
    } else {
        vec![128u8; width * size[1] as usize * 3 / 2].into()
    };
    let (length, check) = encoder::fixture_output_check(encoder.format, Input::Memory(source.clone()));
    let count = length as usize;
    let probe = Probe { gate, shared, width, contract: info, round, repeat, rows: Vec::with_capacity(count + 1),
        held: None, expected: None, withdrawn: false, count };
    let mut run = Run { wake: Arc::default(), probe, check, sent: 0, received: 0,
        source, origin: None };
    if run.probe.gate.is_some() {
        pending::execute(&encoder.transform, &mut run)?;
        encoder.finish()?;
        pending::finish(&mut run.probe, run.received, &run.wake)?;
        return Ok(run.probe.rows);
    }
    let submitted = record(&encoder.transform, None, &mut run)?;
    assert_eq!((submitted, run.received), (count, count));
    encoder.finish()?;
    let probe = run.probe;
    let exercise_hold = repeat && probe.shared.as_ref().is_none_or(|s| s.forced);
    assert_eq!(probe.withdrawn, exercise_hold);
    assert_eq!(probe.rows.len(), count + usize::from(exercise_hold));
    if exercise_hold {
        assert!(probe.rows[3].process.is_none());
        assert!(probe.rows.last().unwrap().stamp.get().is_none());
        drop(probe.held.expect("last sample retained through drain"));
    }
    // The test owns exactly one persistent native reference. Retire it
    // before waiting for final callbacks. In particular, the caller must
    // not keep a clone across this barrier.
    let start = Instant::now();
    let mut before_drop = 0;
    let mut direct_pending = 0;
    if let Some(ref shared) = probe.shared {
        for (index, row) in probe.rows.iter().enumerate() {
            if row.stamp.get().is_none() {
                before_drop += 1;
                direct_pending += usize::from(row.mode == 3);
                report_pending(width, shared.forced, shared.wrapped, "before_drop", index, row);
            }
        }
        if shared.last.as_ref().is_some_and(|s| s.get().is_some()) {
            shared.buffer.verify(&shared.source);
        }
    }
    // Move the counters out separately so the buffer cannot survive via
    // the report. The shared stamp owns no COM reference.
    let summary = probe.shared.map(|shared| {
        drop(shared.buffer);
        (shared.forced, shared.wrapped, shared.submitted, shared.fallbacks, shared.reused)
    });
    while probe.rows.iter().any(|r| r.stamp.get().is_none()) {
        if start.elapsed() >= PROGRESS_TIMEOUT {
            let (forced, wrapped) = summary.map_or((exercise_hold, false), |s| (s.0, s.1));
            for (index, row) in probe.rows.iter().enumerate() {
                if row.stamp.get().is_none() {
                    report_pending(width, forced, wrapped, "deadline", index, row);
                }
            }
            return Err(unavailable("MF sample release deadline"));
        }
        if !run.wake.take() { run.wake.wait(Some(start + PROGRESS_TIMEOUT)); }
    }
    assert_eq!(probe.rows.iter().filter(|r| r.process.is_some()).count(), count);
    if let Some((forced, wrapped, direct, fallback, reused)) = summary {
        assert_eq!(direct + fallback, count);
        assert!(direct > 0);
        if forced { assert!(fallback >= 1 && probe.rows[1].mode != 3); }
        let times = |direct: bool| {
            let group: Vec<_> = probe.rows.iter()
                .filter(|r| r.process.is_some() && (r.mode == 3) == direct).collect();
            if group.is_empty() { Value::Null } else {
                distribution(&group, |r| r.attached.unwrap() - r.start)
            }
        };
        println!("PERF_MF_REUSE {}", json!({"width":width,"forced":forced,"wrapped":wrapped,
            "submitted":submitted,"output":run.received,"released":probe.rows.len(),
            "pending_before_drop":before_drop,"direct_pending":direct_pending,
            "withdrawn":usize::from(exercise_hold),"paced":!forced,
            "direct":direct,"reuse_after_release":reused,"fallback":fallback,
            "direct_prepare_ns":times(true),"fallback_prepare_ns":times(false)}));
    } else if repeat {
        println!("PERF_MF_OWNERSHIP {}", json!({"width":width,"submitted":submitted,"output":run.received,
            "released":probe.rows.len(),"withdrawn":1,"overlap":true,"held_through_finish":true}));
    }
    Ok(probe.rows)
}

#[test]
#[ignore = "Windows Microsoft software H.264 NV12 input allocation, copy and lease comparison"]
fn mf_nv12_input_comparison() {
    let _apartment = com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _runtime = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    for size in [[1920,1080], [3840,2160]] {
        let mut rows = Vec::new();
        println!("PERF_MF_BEGIN width={}", size[0]);
        for round in 0..12 {
            let batch = run(size, round, false).unwrap_or_else(|e| panic!("{e}"));
            rows.extend(batch.into_iter().skip(3));
        }
        for (mode, case) in ["M2.1","M2.2","M2.3"].into_iter().enumerate() {
            let subset: Vec<_> = rows.iter().filter(|r| r.mode == mode).collect();
            let s = subset.as_slice();
            assert_eq!(s.len(), 108);
            println!("PERF_MF_INPUT {}", json!({
                "width":size[0],"height":size[1],"case":case,"verified":s.len(),
                "pack_ns":if mode == 0 { distribution(s, |r| r.pack) } else { Value::Null },
                "alloc_ns":distribution(s, |r| r.alloc),"lock_ns":distribution(s, |r| r.lock),
                "copy_ns":distribution(s, |r| r.copy),"unlock_length_ns":distribution(s, |r| r.unlock_length),
                "sample_ns":distribution(s, |r| r.attached.unwrap() - r.filled),
                "prepare_ns":distribution(s, |r| r.attached.unwrap() - r.start),
                "process_ns":distribution(s, |r| { let (a,b) = r.process.unwrap(); b - a }),
                "prepare_process_ns":distribution(s, |r| {
                    let (a,b) = r.process.unwrap();
                    (r.attached.unwrap() - r.start) + (b - a)
                }),
                "release_ns":distribution(s, |r| *r.stamp.get().unwrap() - r.process.unwrap().0),
            }));
        }
        run(size, 0, true).unwrap_or_else(|e| panic!("{e}"));
    }
    check_delayed_sample_release();
}
