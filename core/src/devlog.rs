//! Development log of one attempt (`dev.log` in the attempt directory).
//!
//! Enabled by the `dev-log` feature, which is for development diagnosis only
//! and is to be removed or disabled for production. Without the feature every
//! call compiles to nothing. Writes never fail the recording: errors are
//! ignored. The file is not part of the attempt inventory and is not listed in
//! the manifest.
//!
//! Privacy: only timing, counters, ids, enum reasons, error stages, the
//! user-facing error messages, sizes and the class names of foreground
//! windows of the approved process are logged; never the class of another
//! process's window, key codes, text, window titles, paths or user names
//! (spec addendum A7.5).
//!
//! Each line is `<unix secs>.<micros> t_us=<session µs> [thread] tag: msg`;
//! `t_us` is `-` until the attempt clock is set at Start and is on the journals' clock.

use std::{borrow::Cow, fmt::Arguments, path::Path, time::{Duration, Instant}};

use crate::{config::ResolvedCaptureConfig, protocol::{ClockOrigin, QpcTick}};

/// Whether the development log is compiled in.
pub(crate) const ENABLED: bool = cfg!(feature = "dev-log");

/// The file name inside the attempt directory.
#[cfg_attr(not(feature = "dev-log"), allow(dead_code))]
const FILE_NAME: &str = "dev.log";

/// Write one line: `devlog!("tag", "format", args...)`.
macro_rules! devlog {
    ($tag:expr, $($arg:tt)+) => {
        if $crate::devlog::ENABLED {
            $crate::devlog::write($tag, format_args!($($arg)+));
        }
    };
}
pub(crate) use devlog;

#[cfg(feature = "dev-log")]
mod sink {
    use std::{
        cell::RefCell, fmt, fs::File, io::{LineWriter, Write}, path::PathBuf,
        sync::{Arc, OnceLock}, thread, time::{SystemTime, UNIX_EPOCH},
    };
    use screen_fix_native_observation::fifo;
    use super::{ClockOrigin, QpcTick};

    #[derive(Clone)]
    struct Producer {
        sender: fifo::Sender<String>,
        clock: Arc<OnceLock<ClockOrigin>>,
    }

    thread_local! {
        static PRODUCER: RefCell<Option<Producer>> = const { RefCell::new(None) };
    }

    pub(super) fn begin(capacity: usize, clock: Arc<OnceLock<ClockOrigin>>) -> super::LogInput {
        let (sender, receiver) = fifo::channel_with_capacity(Default::default(), capacity);
        PRODUCER.with(|slot| slot.replace(Some(Producer { sender, clock: clock.clone() })));
        super::LogInput { receiver, clock }
    }

    pub(super) fn inherit<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
        let attempt = PRODUCER.with(|slot| slot.borrow().clone());
        move || {
            PRODUCER.with(|slot| slot.replace(attempt));
            work()
        }
    }

    pub(super) fn start(path: PathBuf, input: super::LogInput) -> Option<thread::JoinHandle<()>> {
        let super::LogInput { receiver: mut input, clock } = input;
        thread::Builder::new().name("dev-log".into()).spawn(move || {
            let file = match File::create(path) {
                Ok(file) => file,
                Err(error) => { let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic log could not be opened: {error}"); return; }
            };
            let mut log = LogFile { file: LineWriter::new(file), stats: Stats::default(), clock };
            input.bind();
            loop {
                while let Ok(line) = input.try_recv() { append(&mut log, &line); }
                if input.is_closed() && input.is_empty() { break; }
                input.wait(None);
            }
            // The final line goes straight to the writer after the last sender
            // has gone. It is an I/O call but never a submission to this FIFO.
            let counts = input.counts();
            let line = format_line("devlog", format_args!("evicted_lines={} transport={counts:?}", counts.evicted),
                log.clock.get().copied());
            append(&mut log, &line);
            finish(log);
        }).map_err(|error| { let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic writer could not start: {error}"); }).ok()
    }

    #[derive(Default)]
    struct Stats { since: Option<std::time::Instant>, count: u64,
        write_us: u128, write_max_us: u128, failed_lines: u64 }
    struct LogFile {
        file: LineWriter<File>,
        stats: Stats,
        clock: Arc<OnceLock<ClockOrigin>>,
    }

    fn report(log: &mut LogFile, force: bool) {
        let LogFile { file, stats, clock } = log;
        let elapsed = stats.since.map(|since| since.elapsed()).unwrap_or_default();
        if stats.count == 0 || !force && elapsed < std::time::Duration::from_secs(1) { return; }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        if writeln!(file, "{}.{:06} t_us={} [devlog] log_io: calls={} window_us={} write_us={} write_max_us={} failed_lines={}",
            now.as_secs(), now.subsec_micros(), session_time(clock.get().copied()), stats.count, elapsed.as_micros(), stats.write_us, stats.write_max_us, stats.failed_lines).is_ok() {
            *stats = Stats::default();
        } else {
            if stats.failed_lines == 0 { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log write failed; recording policy is unchanged\n")); }
            stats.failed_lines += 1;
        }
    }
    fn finish(mut log: LogFile) {
        report(&mut log, true);
        if let Err(error) = log.file.flush() {
            let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic log final flush failed: {error}");
        }
    }

    #[cfg(test)]
    pub(super) fn capture(run: impl FnOnce(), path: PathBuf) {
        let prior = PRODUCER.with(|slot| slot.take());
        // Content fixtures assert all emitted diagnostics, including bursts larger than a production lane.
        let writer = start(path, begin(4096, Default::default())).expect("start diagnostic fixture");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        PRODUCER.with(|slot| slot.replace(prior));
        writer.join().expect("drain diagnostic fixture");
        if let Err(payload) = result { std::panic::resume_unwind(payload); }
    }

    #[cfg(test)]
    #[test]
    fn producer_outlives_controller_and_finishes_its_original_log() {
        use std::sync::mpsc;
        let path = std::env::temp_dir().join(format!("screen-fix-late-log-{}", std::process::id()));
        let origin = Arc::new(OnceLock::new());
        let input = begin(fifo::CAPACITY, origin.clone());
        assert_eq!(session_us(101), None);
        origin.set(ClockOrigin { origin_qpc: crate::protocol::QpcTick(100),
            qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::MIN) }).unwrap();
        line("fixture", format_args!("before directory creation"));
        let (release, wait) = mpsc::channel();
        let file_path = path.clone();
        let producer = thread::spawn(inherit(move || {
            wait.recv().unwrap();
            assert_eq!(session_us(101), Some(1_000_000));
            let writer = start(file_path, input).unwrap();
            line("fixture", format_args!("after controller exit"));
            writer
        }));
        PRODUCER.with(|slot| slot.take());
        release.send(()).unwrap();
        producer.join().unwrap().join().unwrap();
        let output = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(output.contains("after controller exit"));
        assert!(output.contains("before directory creation"));
        assert!(output.find("before directory creation").unwrap() < output.find("after controller exit").unwrap());
    }

    #[cfg(test)]
    #[test]
    fn early_lines_use_the_attempt_fifo_and_account_for_eviction() {
        let path = std::env::temp_dir().join(format!("screen-fix-early-log-{}", std::process::id()));
        let input = begin(2, Default::default());
        for message in ["oldest", "middle", "newest"] {
            line("fixture", format_args!("{message}"));
        }
        PRODUCER.with(|slot| slot.take());
        let writer = start(path.clone(), input).unwrap();
        writer.join().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!text.contains("fixture: oldest"));
        assert!(text.find("fixture: middle").unwrap() < text.find("fixture: newest").unwrap());
        assert!(text.contains("evicted_lines=1"));
        assert!(text.find("fixture: newest").unwrap() < text.find("evicted_lines=1").unwrap());
        assert!(text.contains("capacity: 2") && text.contains("observed_peak: 2"));
        assert!(text.contains("submitted: 3") && text.contains("received: 2"));
    }

    /// The session time of now, `-` before Start.
    struct SessionTime(Option<i128>);

    impl fmt::Display for SessionTime {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.0 {
                Some(us) => write!(f, "{us}"),
                None => f.write_str("-"),
            }
        }
    }

    fn scale(qpc: i64, origin: ClockOrigin) -> i128 {
        (QpcTick(qpc).ticks_since(origin.origin_qpc) * 1_000_000).div_euclid(i128::from(origin.qpc_frequency.0.get()))
    }

    #[test]
    fn diagnostic_session_time_matches_the_journal_around_start() {
        let origin = ClockOrigin { origin_qpc: QpcTick(100),
            qpc_frequency: crate::protocol::QpcFrequency(std::num::NonZeroU64::new(10_000_000).unwrap()) };
        for tick in [89, 90, 99, 100, 101, 109, 110] {
            assert_eq!(scale(tick, origin), i128::from(origin.time(QpcTick(tick)).unwrap().0));
        }
    }

    /// The session time of a QPC value, once the origin is set.
    pub(super) fn session_us(qpc: i64) -> Option<i128> {
        PRODUCER.with(|slot| slot.borrow().as_ref()?.clock.get().map(|origin| scale(qpc, *origin)))
    }

    /// The session time of now; no QPC read before Start.
    fn session_time(origin: Option<ClockOrigin>) -> SessionTime {
        SessionTime(origin.and_then(|origin| {
            crate::platform::windows::clock::qpc().ok().map(|now| scale(now.0, origin))
        }))
    }

    pub(super) fn line(tag: &str, message: std::fmt::Arguments<'_>) {
        let _ = PRODUCER.try_with(|slot| {
            if let Some(attempt) = slot.borrow().as_ref() {
                attempt.sender.send(format_line(tag, message, attempt.clock.get().copied()));
            }
        });
    }

    fn format_line(tag: &str, message: fmt::Arguments<'_>, origin: Option<ClockOrigin>) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let t_us = session_time(origin);
        let thread = std::thread::current();
        let micros = now.subsec_micros();
        let secs = now.as_secs();
        match thread.name() {
            Some(name) => format!("{secs}.{micros:06} t_us={t_us} [{name}] {tag}: {message}"),
            None => format!("{secs}.{micros:06} t_us={t_us} [{:?}] {tag}: {message}", thread.id()),
        }
    }

    fn append(log: &mut LogFile, line: &str) {
        let start = std::time::Instant::now();
        let failed = writeln!(log.file, "{line}").is_err();
        let elapsed = start.elapsed().as_micros();
        let stats = &mut log.stats;
        stats.since.get_or_insert(start);
        stats.count += 1;
        stats.write_us += elapsed;
        stats.write_max_us = stats.write_max_us.max(elapsed);
        if failed {
            if stats.failed_lines == 0 { let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic log write failed"); }
            stats.failed_lines += 1;
        }
        report(log, false);
    }

}

#[cfg(feature = "dev-log")]
pub(crate) struct LogInput {
    receiver: screen_fix_native_observation::fifo::Receiver<String>,
    clock: std::sync::Arc<std::sync::OnceLock<ClockOrigin>>,
}
#[cfg(not(feature = "dev-log"))]
pub(crate) type LogInput = ();

pub(crate) fn begin_attempt(_origin: &std::sync::Arc<std::sync::OnceLock<ClockOrigin>>) -> LogInput {
    #[cfg(feature = "dev-log")]
    return sink::begin(screen_fix_native_observation::fifo::CAPACITY, _origin.clone());
}

/// Bind a new recorder thread to the same attempt, including before its path is known.
pub(crate) fn inherit<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    #[cfg(feature = "dev-log")]
    return sink::inherit(work);
    #[cfg(not(feature = "dev-log"))]
    work
}

/// Start the writer once the attempt directory exists. Log configuration without paths or
/// executable names.
pub(crate) fn open(_input: LogInput, _attempt: &Path, _config: &ResolvedCaptureConfig) {
    #[cfg(feature = "dev-log")]
    {
        if sink::start(_attempt.join(FILE_NAME), _input).is_none() { return; }
        let profile = _config.profile();
        write("devlog", format_args!(
            "opened build={} features=[dev-log] debug_assertions={} monitors={} profile_revision={} fps={} clipboard={:?} pen_hid={} approved_executables={} calibrations={}",
            env!("CARGO_PKG_VERSION"), cfg!(debug_assertions), _config.monitors().len(), profile.revision(),
            profile.capture_pace().frames_per_second(), profile.clipboard(), profile.pen_hid(),
            profile.approved_identities().len(), _config.calibrations().len(),
        ));
    }
}

/// The session time of `qpc` in µs for a log line; `None` before Start or
/// without the feature.
pub(crate) fn session_us(_qpc: QpcTick) -> Option<i128> {
    #[cfg(feature = "dev-log")]
    return sink::session_us(_qpc.0);
    #[cfg(not(feature = "dev-log"))]
    None
}

/// A native code for a log line: `0x%08x`, or `none`.
pub(crate) fn native_code(code: Option<i32>) -> NativeCode {
    NativeCode(code)
}

pub(crate) struct NativeCode(Option<i32>);

impl std::fmt::Display for NativeCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(code) => write!(f, "{:#010x}", code as u32),
            None => f.write_str("none"),
        }
    }
}

/// Development log of one frequent condition (A7.5): the first of a run in
/// full, then the count of the further ones once per second while the run
/// lasts. A note at least `WINDOW` after the previous one first prints the
/// pending count of the last run, then starts a new run with a full line.
/// The pending count is also printed on drop. Inert without `dev-log`.
pub(crate) struct RunLog {
    tag: &'static str,
    what: Cow<'static, str>,
    count: u64,
    window_start: Option<Instant>,
    previous: Option<Instant>,
}

impl RunLog {
    pub(crate) const WINDOW: Duration = Duration::from_secs(1);

    pub(crate) const fn new(tag: &'static str, what: &'static str) -> Self {
        Self { tag, what: Cow::Borrowed(what), count: 0, window_start: None, previous: None }
    }

    /// A condition whose name is built at run time, such as one per reason.
    pub(crate) fn named(tag: &'static str, what: String) -> Self {
        Self { tag, what: Cow::Owned(what), count: 0, window_start: None, previous: None }
    }

    /// One occurrence; `detail` is formatted only for the first of a run.
    pub(crate) fn note(&mut self, detail: impl FnOnce() -> String) {
        if !ENABLED {
            return;
        }
        let now = Instant::now();
        let quiet = self.previous.replace(now).is_none_or(|previous| now.duration_since(previous) >= Self::WINDOW);
        if quiet {
            self.summarize();
            self.window_start = Some(now);
            write(self.tag, format_args!("{}: {}", self.what, detail()));
            return;
        }
        self.count += 1;
        if self.window_start.is_some_and(|start| now.duration_since(start) >= Self::WINDOW) {
            self.summarize();
            self.window_start = Some(now);
        }
    }

    /// Print the count of the further occurrences since the last line.
    pub(crate) fn summarize(&mut self) {
        let count = std::mem::take(&mut self.count);
        if ENABLED && count != 0 {
            write(self.tag, format_args!("{} since last summary: {count}", self.what));
        }
    }
}

impl Drop for RunLog {
    fn drop(&mut self) {
        self.summarize();
    }
}

#[doc(hidden)]
pub(crate) fn write(_tag: &str, _message: Arguments<'_>) {
    #[cfg(feature = "dev-log")]
    sink::line(_tag, _message);
}

/// Test the real sink/RunLog path without opening a recording or changing its clock.
#[cfg(all(test, feature = "dev-log"))]
pub(crate) fn capture_fixture(run: impl FnOnce()) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!("screen-fix-devlog-test-{}-{}",
        std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink::capture(run, path.clone())));
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    if let Err(payload) = outcome {
        eprintln!("{text}");
        std::panic::resume_unwind(payload);
    }
    text
}

#[cfg(all(test, feature = "dev-log"))]
#[test]
fn fixture_sink_isolates_accounting_and_flushes_short_and_failed_runs() {
    fn calls(text: &str) -> u64 {
        text.lines().filter_map(|line| line.split("log_io: calls=").nth(1))
            .map(|fields| fields.split_whitespace().next().unwrap().parse::<u64>().unwrap()).sum()
    }
    let first = capture_fixture(|| { write("fixture", format_args!("first")); });
    assert_eq!(calls(&first), 2, "{first}"); // payload and final transport summary
    assert!(first.contains("evicted_lines=0") && first.contains("first_overflow_us: None"));
    let failed = std::panic::catch_unwind(|| capture_fixture(|| {
        write("fixture", format_args!("before assertion"));
        panic!("fixture assertion");
    }));
    assert!(failed.is_err());
    let next = capture_fixture(|| {
        write("fixture", format_args!("next 1"));
        std::thread::spawn(inherit(|| write("fixture", format_args!("next 2")))).join().unwrap();
    });
    assert_eq!(calls(&next), 3, "{next}");
    assert!(!next.contains("before assertion"));
}

