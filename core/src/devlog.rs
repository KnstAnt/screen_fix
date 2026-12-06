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
//! `t_us` is `-` until `set_origin` at Start and is on the journals' clock.

use std::{borrow::Cow, fmt::Arguments, path::Path, time::{Duration, Instant}};

use crate::{config::ResolvedCaptureConfig, protocol::{QpcFrequency, QpcTick}};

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
        fmt,
        fs::File,
        io::{LineWriter, Write},
        sync::{Mutex, atomic::{AtomicI64, AtomicU64, Ordering}},
        time::{SystemTime, UNIX_EPOCH},
    };

    pub(super) static SINK: Mutex<Option<LineWriter<File>>> = Mutex::new(None);
    #[derive(Default)]
    struct Stats { since: Option<std::time::Instant>, count: u64, lock_us: u128, lock_max_us: u128,
        write_us: u128, write_max_us: u128, failed_lines: u64 }
    static STATS: Mutex<Stats> = Mutex::new(Stats { since: None, count: 0, lock_us: 0, lock_max_us: 0,
        write_us: 0, write_max_us: 0, failed_lines: 0 });
    pub(super) fn reset_stats() { *STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Stats::default(); }
    pub(super) fn stats(file: &mut LineWriter<File>, force: bool) {
        let mut stats = STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let elapsed = stats.since.map(|since| since.elapsed()).unwrap_or_default();
        if stats.count == 0 || !force && elapsed < std::time::Duration::from_secs(1) { return; }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        if writeln!(file, "{}.{:06} t_us={} [devlog] log_io: calls={} window_us={} lock_us={} lock_max_us={} write_us={} write_max_us={} failed_lines={}",
            now.as_secs(), now.subsec_micros(), session_time(), stats.count, elapsed.as_micros(), stats.lock_us,
            stats.lock_max_us, stats.write_us, stats.write_max_us, stats.failed_lines).is_ok() {
            *stats = Stats::default();
        } else {
            if stats.failed_lines == 0 { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log write failed; recording policy is unchanged\n")); }
            stats.failed_lines += 1;
        }
    }
    // Tests temporarily own both the file and its accounting window. Restoring
    // only SINK would attribute a previous fixture's unflushed tail to this one.
    #[cfg(test)]
    pub(super) struct FixtureSink { previous: Option<LineWriter<File>>, stats: Stats }
    #[cfg(test)]
    impl FixtureSink {
        pub(super) fn new(file: File) -> Self {
            let mut sink = SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stats = STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Self { previous: sink.replace(LineWriter::new(file)), stats: std::mem::take(&mut *stats) }
        }
    }
    #[cfg(test)]
    impl Drop for FixtureSink {
        fn drop(&mut self) {
            let mut sink = SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(file) = sink.as_mut() { stats(file, true); }
            let current = std::mem::replace(&mut *sink, self.previous.take());
            *STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = std::mem::take(&mut self.stats);
            drop(sink);
            drop(current);
        }
    }
    /// The session clock origin; a zero frequency means no origin yet.
    pub(super) static ORIGIN_QPC: AtomicI64 = AtomicI64::new(0);
    pub(super) static FREQUENCY: AtomicU64 = AtomicU64::new(0);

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

    /// The session clock origin and frequency, once set.
    fn origin() -> Option<(i64, u64)> {
        let frequency = FREQUENCY.load(Ordering::Acquire);
        (frequency != 0).then(|| (ORIGIN_QPC.load(Ordering::Relaxed), frequency))
    }

    fn scale(qpc: i64, (origin, frequency): (i64, u64)) -> i128 {
        (i128::from(qpc) - i128::from(origin)) * 1_000_000 / i128::from(frequency)
    }

    /// The session time of a QPC value, once the origin is set.
    pub(super) fn session_us(qpc: i64) -> Option<i128> {
        origin().map(|origin| scale(qpc, origin))
    }

    /// The session time of now; no QPC read before Start.
    fn session_time() -> SessionTime {
        SessionTime(origin().and_then(|origin| {
            crate::platform::windows::clock::qpc().ok().map(|now| scale(now.0, origin))
        }))
    }

    pub(super) fn line(tag: &str, message: std::fmt::Arguments<'_>) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let t_us = session_time();
        let thread = std::thread::current();
        let waiting = std::time::Instant::now();
        let mut sink = SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock_us = waiting.elapsed().as_micros();
        if let Some(file) = sink.as_mut() {
            let writing = std::time::Instant::now();
            let (secs, micros) = (now.as_secs(), now.subsec_micros());
            let result = match thread.name() {
                Some(name) => writeln!(file, "{secs}.{micros:06} t_us={t_us} [{name}] {tag}: {message}"),
                None => writeln!(file, "{secs}.{micros:06} t_us={t_us} [{:?}] {tag}: {message}", thread.id()),
            };
            let write_us = writing.elapsed().as_micros();
            {
                let mut stats = STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                stats.since.get_or_insert(waiting); stats.count += 1;
                stats.lock_us += lock_us; stats.lock_max_us = stats.lock_max_us.max(lock_us);
                stats.write_us += write_us; stats.write_max_us = stats.write_max_us.max(write_us);
                if result.is_err() {
                    if stats.failed_lines == 0 { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log write failed; recording policy is unchanged\n")); }
                    stats.failed_lines += 1;
                }
            }
            stats(file, false);
        }
    }
}

/// Start `dev.log` in a newly created attempt directory, replacing any
/// previous sink, and log the attempt configuration without paths or
/// executable names.
pub(crate) fn open(_attempt: &Path, _config: &ResolvedCaptureConfig) {
    #[cfg(feature = "dev-log")]
    {
        use std::sync::atomic::Ordering;
        let file = match std::fs::File::create(_attempt.join(FILE_NAME)) {
            Ok(file) => Some(std::io::LineWriter::new(file)),
            Err(error) => { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log could not be opened: {error}\n")); None }
        };
        *sink::SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = file;
        sink::FREQUENCY.store(0, Ordering::Release);
        sink::reset_stats();
        let profile = _config.profile();
        write("devlog", format_args!(
            "opened build={} features=[dev-log] debug_assertions={} monitors={} profile_revision={} fps={} clipboard={:?} pen_hid={} approved_executables={} calibrations={}",
            env!("CARGO_PKG_VERSION"), cfg!(debug_assertions), _config.monitors().len(), profile.revision(),
            profile.capture_pace().frames_per_second(), profile.clipboard(), profile.pen_hid(),
            profile.approved_identities().len(), _config.calibrations().len(),
        ));
    }
}

/// Stamp later lines with the session time of the clock created at Start.
pub(crate) fn set_origin(_origin: QpcTick, _frequency: QpcFrequency) {
    #[cfg(feature = "dev-log")]
    {
        use std::sync::atomic::Ordering;
        sink::ORIGIN_QPC.store(_origin.0, Ordering::Relaxed);
        sink::FREQUENCY.store(_frequency.0.get(), Ordering::Release);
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

/// Flush and close the current attempt's `dev.log`.
pub(crate) fn close() {
    #[cfg(feature = "dev-log")]
    {
        write("devlog", format_args!("closed"));
        sink::FREQUENCY.store(0, std::sync::atomic::Ordering::Release);
        let file = sink::SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(mut file) = file {
            sink::stats(&mut file, true);
            if let Err(error) = std::io::Write::flush(&mut file) {
                let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log final flush failed: {error}\n"));
            }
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
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = SERIAL.lock().unwrap();
    let path = std::env::temp_dir().join(format!("screen-fix-devlog-test-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let file = std::fs::File::create(&path).unwrap();
    let active = sink::FixtureSink::new(file);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    drop(active); // Force the final partial window before restoring the old sink.
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    drop(_serial); // An asserted failure must not poison later independent fixtures.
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
    assert_eq!(calls(&first), 1, "{first}");
    let failed = std::panic::catch_unwind(|| capture_fixture(|| {
        write("fixture", format_args!("before assertion"));
        panic!("fixture assertion");
    }));
    assert!(failed.is_err());
    let next = capture_fixture(|| {
        write("fixture", format_args!("next 1"));
        write("fixture", format_args!("next 2"));
    });
    assert_eq!(calls(&next), 2, "{next}");
    assert!(!next.contains("before assertion"));
}

