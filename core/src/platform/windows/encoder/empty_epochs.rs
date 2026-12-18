//! Synthetic NV12 input on real hardware MFTs. Only the isolated queue
//! experiment consumes events outside record(), after the stream has ended.
use super::*;
use super::super::event_api_tests;

const SIZE: [u32; 2] = [3840, 2160];
const FPS: u32 = 30;
const EMPTY_US: [u64; 4] = [855_946, 512_796, 416_479, 431_893];

struct Epoch {
    check: Check<'static>,
    count: u32,
    idle_us: u64,
    first: u32,
    reject_pts: Option<i64>,
}

impl encode::EncodeOwner for Epoch {
    fn fixture_reject_input(&mut self, pts: i64) -> bool {
        if self.reject_pts != Some(pts) { return false; }
        self.reject_pts = None;
        eprintln!("MF_INJECT pts={pts} MF_E_NOTACCEPTING");
        true
    }
    fn observe_admission(&mut self) -> Result<bool, ProbeError> { Ok(false) }
    fn next_frame(&mut self) -> Result<encode::Next, ProbeError> {
        let c = &mut self.check;
        let pts = c.ticks(self.first + c.sent);
        let due = c.pace_origin + Duration::from_micros(self.idle_us) + Duration::from_nanos(c.ticks(c.sent) as u64 * 100);
        if Instant::now() < due { return Ok(encode::Next::Wait(Some(due))); }
        if c.sent == self.count { return Ok(encode::Next::End); }
        c.sent += 1;
        Ok(encode::Next::Frame(encode::Picture {
            input: c.input.clone(), pts, duration: c.ticks(self.first + c.sent) - pts, force_idr: c.sent == 1,
        }))
    }
    fn prefix_drained(&mut self) -> Result<(), ProbeError> { unreachable!() }
    fn output(&mut self, transform: &IMFTransform, sample: &IMFSample) -> Result<usize, ProbeError> {
        let c = &mut self.check;
        let pts = stage(unsafe { sample.GetSampleTime() }, "Read replay PTS")?;
        assert_eq!(pts, c.ticks(self.first + c.received), "unexpected output order");
        if c.received == 0 {
            let media = stage(unsafe { transform.GetOutputCurrentType(0) }, "Read replay type")?;
            c.headers.read_media_type(&media)?;
        }
        let picture = c.headers.inspect(sample)?;
        assert!(!picture.b_slice);
        if c.received == 0 { c.headers.segment_header(&picture)?; }
        c.received += 1;
        Ok(1)
    }
}

impl Epoch {
    fn new(encoder: &Encoder, input: &encode::Input, count: u32, idle_us: u64) -> Self {
        Self {
            check: Check { admission: None, format: encoder.format, input: input.clone(), pace_origin: Instant::now(),
                sent: 0, received: 0, headers: h264::Headers::default() },
            count, idle_us, first: 0, reject_pts: None,
        }
    }

    fn run(mut self, encoder: &Encoder, epoch: usize) {
        eprintln!("MF_REPLAY epoch={epoch} first={} pictures={} idle_us={}", self.first, self.count, self.idle_us);
        let result = encode::record(encoder, &mut self);
        let submitted = result.unwrap_or_else(|e| panic!("epoch={epoch} offered={} received={} {e}",
            self.check.sent, self.check.received));
        assert_eq!(submitted, self.count as usize);
        assert_eq!(self.check.received, self.count);
    }
}

// Inspect separately. Reading the queue here would change the next Start.
fn inspect_ended(encoder: &Encoder) -> usize {
    let source: IMFMediaEventGenerator = encoder.transform.cast().unwrap();
    let mut need = 0;
    loop {
        let event = match unsafe { source.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => event,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
            Err(e) => panic!("read ended stream events: {e}"),
        };
        unsafe { event.GetStatus().unwrap() }.ok().unwrap();
        let kind = unsafe { event.GetType() }.unwrap();
        eprintln!("MF_ENDED event={kind}");
        if kind == METransformNeedInput.0 as u32 { need += 1; }
        assert_ne!(kind, METransformHaveOutput.0 as u32, "unconsumed output");
    }
    need
}

pub(in super::super) fn with_hardware(run: impl FnOnce(Encoder, encode::Input)) {
    let _apt = super::super::com_apartment().unwrap_or_else(|e| panic!("{e}"));
    let _mf = mf::Runtime::initialize().unwrap_or_else(|e| panic!("{e}"));
    let device = event_api_tests::device();
    let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast().unwrap();
    let adapter: IDXGIAdapter1 = unsafe { dxgi.GetAdapter() }.unwrap().cast().unwrap();
    let desc = unsafe { adapter.GetDesc1() }.unwrap();
    let mut selected = None;
    let encoder = select(&adapter, desc.AdapterLuid, SIZE, FPS,
        &mut |encoding| probe_input(&device, encoding),
        &mut |attempt| if attempt.qualified {
            selected = Some((attempt.strategy, attempt.type_index));
            eprintln!("MF_SELECTED {:?}", attempt.name);
        })
        .unwrap_or_else(|error| panic!("{}", error.last));
    assert!(!encoder.software(), "hardware MFT required");
    assert_eq!((encoder.format.encoded, encoder.format.fps), (SIZE, FPS));
    assert!(encoder.asynchronous, "async MFT required");
    let input = probe_input(&device, encoder.encoding()).unwrap_or_else(|e| panic!("{e}"));
    let (strategy, type_index) = selected.expect("missing qualified configuration");
    assert_eq!((encoder.strategy, encoder.type_index), (strategy, type_index));
    run(encoder, input);
}

fn replay(empty: &[u64], inspect: bool) {
    with_hardware(|encoder, input| {
        Epoch::new(&encoder, &input, 60, 0).run(&encoder, 1);
        if inspect { assert_eq!(inspect_ended(&encoder), 0, "unexpected request after normal Drain"); }
        for (i, &duration) in empty.iter().enumerate() {
            Epoch::new(&encoder, &input, 0, duration).run(&encoder, i + 2);
        }
        if inspect {
            let need = inspect_ended(&encoder);
            eprintln!("MF_ENDED empty={} remaining_need_input={need}", empty.len());
            assert_eq!(need, 0);
        } else {
            Epoch::new(&encoder, &input, 384, 2_633_333).run(&encoder, empty.len() + 2);
        }
        drop(input);
        encoder.finish().unwrap_or_else(|e| panic!("{e}"));
    });
}

// Only the rejected call is simulated. Reuse the qualified hardware configuration
// and source texture, without running selection or the 30-picture probe again.
fn reactivate(index: u32) {
    with_hardware(|encoder, input| {
        let mut run = Epoch::new(&encoder, &input, index + 1, 0);
        let pts = run.check.ticks(index);
        run.reject_pts = Some(pts);
        let error = encode::record(&encoder, &mut run)
            .expect_err("injected rejection must leave record");
        assert_eq!(error.kind(), ProbeKind::EncoderStream);
        assert!(run.reject_pts.is_none(), "failed before injection: {error}");
        assert_eq!(error.source.as_ref().map(|e| e.code()), Some(MF_E_NOTACCEPTING));
        assert_eq!(run.check.sent, index + 1);
        assert!(run.check.received <= index);
        eprintln!("MF_INTERRUPTED offered={} received={}", run.check.sent, run.check.received);
        drop(run);

        let selected = (encoder.strategy, encoder.type_index);
        let start = Instant::now();
        let mut attempts = 0;
        let replacement = encoder.reactivate(&mut |attempt| {
            assert!(attempt.qualified && !attempt.software);
            assert_eq!((attempt.strategy, attempt.type_index), selected);
            attempts += 1;
        }).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(attempts, 1);
        let elapsed = start.elapsed().as_micros();
        assert_eq!((replacement.strategy, replacement.type_index), selected);
        assert_eq!((replacement.format.encoded, replacement.format.fps), (SIZE, FPS));
        assert!(!replacement.software());
        let mut resumed = Epoch::new(&replacement, &input, 60, 0);
        resumed.first = index + 1;
        let first = resumed.check.ticks(resumed.first);
        resumed.run(&replacement, 2);
        drop(input);
        replacement.finish().unwrap_or_else(|e| panic!("{e}"));
        eprintln!("MF_REACTIVATE rejected_pts={pts} first_pts={first} release_configure_us={elapsed} pictures=60");
    });
}

#[test]
#[ignore = "Windows async hardware H.264 4K30"]
fn r17_mf_epochs_control() { replay(&[], false); }

#[test]
#[ignore = "Windows async hardware H.264 4K30"]
fn r17_mf_epochs_reactivate_first() { reactivate(0); }

#[test]
#[ignore = "Windows async hardware H.264 4K30"]
fn r17_mf_epochs_queue_drain() { replay(&EMPTY_US, true); }

#[test]
#[ignore = "Windows async hardware H.264 4K30"]
fn r17_mf_epochs_reactivate_repeat() { reactivate(326); }

#[test]
#[ignore = "Windows async hardware H.264 4K30"]
fn r17_mf_epochs_replay_drain() { replay(&EMPTY_US, false); }
