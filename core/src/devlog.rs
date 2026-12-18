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

use std::{fmt::Arguments, path::Path};
#[cfg(feature = "dev-log")]
use std::{borrow::Cow, time::{Duration, Instant}};

use crate::{config::ResolvedCaptureConfig, protocol::QpcTick};
#[cfg(feature = "dev-log")]
use crate::protocol::ClockOrigin;

/// Whether the development log is compiled in.
pub(crate) const ENABLED: bool = cfg!(feature = "dev-log");

/// The file name inside the attempt directory.
#[cfg_attr(not(feature = "dev-log"), allow(dead_code))]
const FILE_NAME: &str = "dev.log";

/// Send a single line or append it to an owner report with
/// `devlog!(batch; "tag", "format", args...)` inside a dev-log block.
macro_rules! devlog {
    ($batch:ident; $tag:expr, $($arg:tt)+) => {
        $batch.push($tag, format_args!($($arg)+))
    };
    ($tag:expr, $($arg:tt)+) => {
        if $crate::devlog::ENABLED {
            $crate::devlog::write($tag, format_args!($($arg)+));
        }
    };
}
pub(crate) use devlog;

/// Existing bounded transports without FIFO counters. Relaxed snapshots are
/// observational only. A concurrent receive can precede send accounting.
#[cfg(feature = "dev-log")]
pub(crate) mod traffic {
    use std::{sync::atomic::{AtomicU64, Ordering::Relaxed}, time::Duration};

    #[derive(Default)]
    pub(crate) struct Counts {
        pub attempts: AtomicU64,
        pub accepted: AtomicU64,
        pub received: AtomicU64,
        pub replaced: AtomicU64,
        pub full: AtomicU64,
        pub abandoned: AtomicU64,
        pub closed: AtomicU64,
        peak: AtomicU64,
        receive_age: AtomicU64,
        replace_age: AtomicU64,
    }

    fn sample(counter: &AtomicU64, age: Duration) {
        counter.fetch_max(u64::try_from(age.as_micros()).unwrap_or(u64::MAX).saturating_add(1), Relaxed);
    }

    impl Counts {
        pub fn depth(&self) -> Option<u64> {
            self.accepted.load(Relaxed).checked_sub(self.received.load(Relaxed))?.checked_sub(self.replaced.load(Relaxed))?.checked_sub(self.abandoned.load(Relaxed))
        }

        pub fn peak(&self, depth: u64) { self.peak.fetch_max(depth, Relaxed); }

        pub fn received(&self, age: Duration) {
            self.received.fetch_add(1, Relaxed);
            sample(&self.receive_age, age);
        }

        pub fn replaced(&self, age: Duration) {
            self.replaced.fetch_add(1, Relaxed);
            sample(&self.replace_age, age);
        }

        pub fn report_into(&self, batch: &mut super::Batch, channel: &str, operation: &str, at: &str, capacity: usize) {
            let age = |v: &AtomicU64| v.load(Relaxed).checked_sub(1);
            super::devlog!(batch; "fifo", "channel={channel} operation={operation} snapshot={at} capacity={capacity} initial=0 depth={:?} observed_peak={} attempts={} accepted={} received={} replaced={} merged=0 full={} closed={} abandoned={} received_max_us={:?} replaced_max_us={:?}",
                self.depth(), self.peak.load(Relaxed), self.attempts.load(Relaxed), self.accepted.load(Relaxed),
                self.received.load(Relaxed), self.replaced.load(Relaxed), self.full.load(Relaxed),
                self.closed.load(Relaxed), self.abandoned.load(Relaxed), age(&self.receive_age), age(&self.replace_age));
        }
    }
}

#[cfg(feature = "dev-log")]
mod sink {
    use std::{
        cell::RefCell, fmt, fs::File, io::{LineWriter, Write}, path::PathBuf,
        thread, time::{SystemTime, UNIX_EPOCH},
    };
    use screen_fix_native_observation::fifo;
    use std::sync::{Arc, atomic::{AtomicU64, Ordering::Relaxed}};

    pub(super) const ATTEMPT_CAPACITY: usize = 256;
    use super::{ClockOrigin, QpcTick};
    use crate::{session::AdmissionBoundary, protocol::QpcFrequency};

    // Keep producer UTC, thread identity and original tick even if the
    // writer was not yet created. Only the existing Start line carries
    // the boundary and frequency. No Debug text is parsed as a clock.
    pub(super) struct Line {
        utc: std::time::Duration,
        at: Option<QpcTick>,
        body: String,
        start: Option<(AdmissionBoundary, QpcFrequency)>,
    }

    // Ordinary lines stay inline. Only final counter reports allocate a vector.
    pub(super) enum Packet { One(Line), Report(Vec<Line>) }

    impl Packet {
        fn each(self, mut consume: impl FnMut(Line)) {
            match self {
                Self::One(line) => consume(line),
                Self::Report(lines) => lines.into_iter().for_each(consume),
            }
        }
    }

    #[derive(Default)]
    pub(crate) struct Batch(Vec<Line>);

    pub(crate) fn batch(build: impl FnOnce(&mut Batch)) {
        let mut batch = Batch::default();
        build(&mut batch);
        batch.send();
    }

    impl Batch {
        pub(crate) fn push(&mut self, tag: &str, message: fmt::Arguments<'_>) {
            self.0.push(Line::new(tag, message));
        }

        pub(crate) fn send(self) {
            if self.0.is_empty() { return; }
            let _ = PRODUCER.try_with(|slot| {
                if let Some(attempt) = slot.borrow().as_ref() {
                    // Transport counts packets. Count the additional lines once per
                    // report so even a report displaced by a callback is accounted for.
                    attempt.extra_lines.fetch_add(self.0.len() as u64 - 1, Relaxed);
                    attempt.sender.send(Packet::Report(self.0));
                }
            });
        }
    }

    #[derive(Clone)]
    struct Producer {
        extra_lines: Arc<AtomicU64>,
        sender: Arc<fifo::Sender<Packet>>,
        clock: Option<ClockOrigin>,
    }

    thread_local! {
        static PRODUCER: RefCell<Option<Producer>> = const { RefCell::new(None) };
    }

    pub(super) fn begin(capacity: usize) -> super::LogInput {
        let (sender, receiver) = fifo::channel_with_capacity(Default::default(), capacity);
        let extra_lines = Arc::new(AtomicU64::new(0));
        PRODUCER.with(|slot| slot.replace(Some(Producer {
            sender: Arc::new(sender), clock: None, extra_lines: extra_lines.clone(),
        })));
        super::LogInput { receiver, extra_lines }
    }

    pub(super) fn release_attempt() {
        PRODUCER.with(|slot| slot.take());
    }

    #[cfg(test)]
    #[test]
    fn attempt_exit_releases_the_local_sender_before_thread_exit() {
        for panic in [false, true] {
            let (scope, input) = super::begin_attempt();
            assert!(!input.receiver.is_closed());
            let finished = std::panic::catch_unwind(move || {
                let _scope = scope;
                if panic { panic!("aborted attempt"); }
            });
            assert_eq!(finished.is_err(), panic);
            assert!(input.receiver.is_closed());
            assert!(PRODUCER.with(|slot| slot.borrow().is_none()));
        }
    }

    /// Native callbacks do not inherit our TLS. A failed OS unregister can
    /// retain the callback context, so it must not keep the writer alive.
    #[derive(Default)]
    pub(crate) struct CallbackLog(std::sync::Weak<fifo::Sender<Packet>>);

    impl CallbackLog {
        pub(crate) fn current() -> Self {
            PRODUCER.with(|slot| slot.borrow().as_ref()
                .map(|p| Self(std::sync::Arc::downgrade(&p.sender))).unwrap_or_default())
        }

        pub(crate) fn dropped(&self, message: fmt::Arguments<'_>) {
            if let Some(sender) = self.0.upgrade() {
                sender.send(Packet::One(Line::new("fifo", message)));
            }
        }
    }

    #[cfg(test)]
    impl super::LogInput {
        pub(crate) fn fixture_line(&mut self) -> Option<String> {
            let packet = self.receiver.try_recv().ok()?;
            let mut rows = Vec::new();
            packet.each(|line| rows.push(line.render(&mut None)));
            Some(rows.join("\n"))
        }
    }

    pub(super) fn inherit<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
        let attempt = PRODUCER.with(|slot| slot.borrow().clone());
        move || {
            PRODUCER.with(|slot| slot.replace(attempt));
            work()
        }
    }

    pub(super) fn start(path: PathBuf, input: super::LogInput) -> Option<thread::JoinHandle<()>> {
        let super::LogInput { receiver: mut input, extra_lines } = input;
        thread::Builder::new().name("dev-log".into()).spawn(move || {
            let recording = path.file_name() == Some(std::ffi::OsStr::new(super::FILE_NAME));
            let file = match File::create(path) {
                Ok(file) => file,
                Err(error) => { let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic log could not be opened: {error}"); return; }
            };
            let mut log = LogFile { file: LineWriter::new(file), stats: Stats::default(), clock: None, failed_lines: 0, stop: recording.then(StopSummary::default) };
            let mut received = 0u64;
            input.bind();
            loop {
                while let Ok(packet) = input.try_recv() {
                    packet.each(|line| {
                        received += 1;
                        if (line.start.is_some() || log.clock.is_some()) && line.at.is_none()
                            && let Some(stop) = &mut log.stop {
                            stop.gaps.insert("log_qpc".into());
                        }
                        let text = line.render(&mut log.clock);
                        append(&mut log, &text);
                    });
                }
                if input.is_closed() && input.is_empty() { break; }
                input.wait(None);
            }
            // The final line goes straight to the writer after the last sender
            // has gone. It is an I/O call but never a submission to this FIFO.
            let counts = input.counts();
            let submitted = counts.submitted + extra_lines.load(Relaxed);
            let evicted = submitted.saturating_sub(received + counts.disconnected);
            let line = format_line("devlog", format_args!("evicted_lines={evicted} transport={counts:?}"),
                log.clock);
            append(&mut log, &line);
            finish(log, counts, submitted, received);
        }).map_err(|error| { let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic writer could not start: {error}"); }).ok()
    }

    #[derive(Default)]
    struct Stats { since: Option<std::time::Instant>, count: u64,
        write_us: u128, write_max_us: u128, failed_lines: u64 }
    // The existing writer sees every delivered phase, including those from
    // detached owners after a controller timeout. No work on producer paths.
    #[derive(Default)]
    struct StopSummary {
        rows: usize,
        bytes: usize,
        phases: std::collections::BTreeMap<String, String>,
        started: std::collections::BTreeMap<String, String>,
        released: std::collections::BTreeMap<String, String>,
        gaps: std::collections::BTreeSet<String>,
    }

    fn field<'a>(line: &'a str, key: &str) -> &'a str {
        line.split_ascii_whitespace().filter_map(|word| word.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value)).unwrap_or("NA")
    }

    fn tick(value: &str) -> Option<i64> {
        let qpc = value.strip_prefix("Some(").and_then(|v| v.strip_suffix(')')).unwrap_or(value);
        qpc.strip_prefix("QpcTick(")?.strip_suffix(')')?.parse().ok()
    }

    impl StopSummary {
        fn observe(&mut self, line: &str) {
            let Some((prefix, body)) = line.split_once("] ") else { return };
            if body.starts_with("stop: phase=") || body.starts_with("manifest: phase=")
                || matches!(body.strip_prefix("approval_repair: ").map(|row| field(row, "action")),
                    Some("stage_video" | "stage_stills" | "closed_history" | "closed_png" | "overflow_compare" | "reuse_staged")) {
                self.rows += 1;
                self.bytes += body.len();
            }
            if let Some(data) = body.strip_prefix("approval_repair: action=reuse_staged ")
                && field(data, "same_prefix") == "true"
            {
                self.phases.insert("reuse_staged".into(), data.to_owned());
                return;
            }
            let Some(row) = body.strip_prefix("stop: phase=").or_else(|| {
                // Initial Incomplete and journal replacements are not final publication.
                if self.phases.contains_key("prepare_manifest") { body.strip_prefix("manifest: phase=") }
                else { None }
            }) else { return };
            let Some((phase, data)) = row.split_once(' ') else { return };
            if tick(field(data, "qpc")).is_none() { self.gaps.insert(format!("{phase}.qpc")); }
            let flags: &[&str] = match phase {
                "controller_return" => &["requested", "ok", "start_available"],
                "result_sent" => &["sent", "start_available"],
                "media_owner_released" | "metadata_released" | "metadata_timeout" => &["start_available"],
                "repair_decision" => &["requested", "png_ready"],
                "monitor_wait" => &["input_prefix"],
                "fallback_close" => &["foreground", "evidence"],
                "compare_end" => &["second_pass"],
                "install_begin" => &["overflow_cleanup"],
                "admission_closed" => &["sampled"],
                "metadata_join_end" | "journal_end" | "monitor_return" | "record_return" | "repair_end"
                | "inventory_end" | "publication_end" | "authorize_complete" | "replace_end"
                | "orphan_cleanup_end" | "fallback_seal_end" | "overflow_cleanup_end" => &["ok"],
                _ => &[],
            };
            for key in flags {
                if field(data, key).parse::<bool>().is_err() { self.gaps.insert(format!("{phase}.{key}")); }
            }
            if matches!(phase, "media_owner_started" | "media_owner_released") {
                let id = field(data, "id");
                let ids = if phase == "media_owner_started" { &mut self.started } else { &mut self.released };
                let role = prefix.rsplit_once('[').map_or("", |(_, name)| name);
                if role.is_empty() || !id.starts_with("ThreadId(") || ids.insert(id.to_owned(), role.to_owned()).is_some() {
                    self.gaps.insert(phase.into());
                }
                return;
            }
            let key = if matches!(phase, "journal_begin" | "journal_end") {
                format!("{phase}.{}", field(data, "stream"))
            } else { phase.to_owned() };
            self.phases.insert(key, data.to_owned());
        }

        fn check_delivery(&mut self, counts: fifo::Counts, failed_lines: u64) {
            if counts.evicted != 0 || counts.disconnected != 0 || counts.depth != 0 || counts.submitted != counts.received {
                self.gaps.insert("transport".into());
            }
            if failed_lines != 0 { self.gaps.insert("io".into()); }
        }

        fn summary(self) -> String {
            let Self { phases, started, released, mut gaps, rows, bytes } = self;
            let has = |p: &str| phases.contains_key(p);
            let get = |p: &str, k: &str| field(phases.get(p).map_or("", String::as_str), k);
            let yes = |p: &str, k: &str| get(p, k) == "true";
            let mut require = |list: &str| {
                for phase in list.split_ascii_whitespace() {
                    if !has(phase) { gaps.insert(phase.into()); }
                }
            };
            require("wait_metadata metadata_released controller_return result_sent");
            let timeout = has("metadata_timeout");
            if !timeout { require("metadata_join_begin metadata_join_end"); }
            let outcome = get("controller_return", "outcome");
            let complete = outcome == "Some(Complete)";
            if complete || has("record_begin") {
                require("record_begin record_return repair_decision fallback_close live_drop_begin orphan_cleanup_begin orphan_cleanup_end");
                require("journal_begin.Input journal_end.Input journal_begin.Context journal_end.Context journal_begin.Stills journal_end.Stills");
                if !timeout || has("prepare_manifest") { require("prepare_manifest inventory_begin inventory_end publication_end"); }
                if complete || yes("record_return", "ok") || has("monitor_wait") {
                    require("monitor_wait monitor_return lanes_released still_wait still_return frames_finish_begin frames_finish_end");
                }
            }
            if complete || yes("controller_return", "requested") { require("admission_closed"); }
            if yes("fallback_close", "foreground") { require("fallback_foreground_end"); }
            if yes("fallback_close", "evidence") { require("fallback_seal fallback_seal_end"); }
            if complete || yes("repair_decision", "requested") { require("repair_end");
                if yes("repair_decision", "png_ready") { require("repair_wait"); } }
            if complete || yes("repair_end", "ok") {
                require("live_finish_begin live_finish_end preliminary_begin preliminary_end observer_begin observer_end foreground_finish_begin foreground_released seal_begin seal_end install_begin png_cleanup_begin png_cleanup_end install_end validate_begin validate_end");
                if yes("compare_end", "second_pass") { require("second_begin second_end"); }
                if yes("install_begin", "overflow_cleanup") { require("overflow_cleanup_begin overflow_cleanup_end"); }
            }
            if has("compare_end") { require("compare_begin seal_begin seal_end preliminary_begin preliminary_end"); }
            if has("seal_end") { require("seal_begin foreground_finish_begin foreground_released observer_begin observer_end"); }
            if has("observer_begin") { require("preliminary_begin preliminary_end"); }
            if has("validate_end") { require("validate_begin install_begin install_end"); }
            let reused = has("reuse_staged");
            if reused {
                require("preliminary_begin preliminary_end seal_begin seal_end");
            } else if complete || yes("repair_end", "ok") || has("install_begin") {
                require("compare_begin compare_end");
            }
            if has("second_end") { require("second_begin"); }
            if complete || has("authorize_complete") { require("wait_authorization"); }
            if complete || has("wait_authorization") && !timeout { require("authorize_complete"); }
            if complete || yes("publication_end", "ok") || has("replace_begin") { require("replace_begin replace_end"); }
            if has("publication_end") && !matches!(get("publication_end", "disposition"),
                "None" | "Some(Recorded)" | "Some(StoppedBeforeFirstFrame)" | "Some(ApprovalSuppressed)"
                | "Some(VideoUnavailable)" | "Some(InputUnavailable)" | "Some(Failed)") { gaps.insert("disposition".into()); }
            if started != released || complete && started.is_empty() { gaps.insert("media_owners".into()); }
            if !matches!(outcome, "Some(Complete)" | "Some(Incomplete)" | "Some(Cancelled)" | "None")
                || yes("controller_return", "ok") == (outcome == "None") { gaps.insert("outcome".into()); }
            if yes("controller_return", "requested") && get("controller_return", "request_qpc")
                .strip_prefix("Some(").and_then(|v| v.strip_suffix(')')).and_then(|v| v.parse::<i64>().ok()).is_none() {
                gaps.insert("request_qpc".into());
            }
            if complete && (!yes("admission_closed", "sampled") || !get("admission_closed", "stop").starts_with("Some(")
                || !get("admission_closed", "closed").starts_with("Some(") || !yes("authorize_complete", "ok")
                || !yes("replace_end", "ok") || !yes("repair_end", "ok")) { gaps.insert("complete".into()); }
            if has("observer_end") {
                let sample = (tick(get("observer_begin", "stop")), tick(get("observer_begin", "qpc")),
                    tick(get("observer_end", "qpc")), get("observer_begin", "frequency").parse::<u64>(),
                    get("observer_begin", "remaining_ticks").parse::<i128>());
                if !matches!(sample, (Some(stop), Some(begin), Some(end), Ok(hz), Ok(left))
                    if hz > 0 && end >= begin && i128::from(end)-i128::from(stop) >= i128::from(hz)
                    && left == (i128::from(stop)+i128::from(hz)-i128::from(begin)).max(0)) {
                    gaps.insert("observer_minimum".into());
                }
            }
            let sealed = get("seal_end", "revision");
            let provisional = get("preliminary_end", "revision");
            if reused && (has("compare_begin") || has("compare_end") || sealed.parse::<u64>().is_err()
                || provisional != sealed || get("reuse_staged", "revision") != sealed) {
                gaps.insert("reuse_staged".into());
            }
            for phase in ["compare_begin", "compare_end"] {
                if has(phase) && (sealed.parse::<u64>().is_err() || provisional.parse::<u64>().is_err()
                    || sealed != get(phase, "sealed") || provisional != get(phase, "provisional")) {
                    gaps.insert("revisions".into());
                }
            }
            if has("compare_end") && (sealed.parse::<u64>().ok() < provisional.parse::<u64>().ok()
                || yes("compare_end", "second_pass") && provisional == sealed)
                || has("second_begin") && !yes("compare_end", "second_pass")
                || has("second_end") && (get("second_end", "revision") != sealed
                    || get("second_end", "images_in") != get("preliminary_end", "images_out")) {
                gaps.insert("second_pass".into());
            }
            for (phase, fields) in [
                ("preliminary_end", "revision source_bytes prepare_us stage_us images_in images_out"),
                ("second_end", "revision prepare_us stage_us images_in images_out"),
                ("compare_end", "compare_us"),
                ("png_cleanup_end", "inventory kept removed resident elapsed_us"),
            ] {
                if has(phase) && fields.split_ascii_whitespace().any(|key| get(phase, key).parse::<u64>().is_err()) {
                    gaps.insert(format!("{phase}.metrics"));
                }
            }
            if has("seal_end") && get("seal_end", "source_bytes").strip_prefix("Some(")
                .and_then(|v| v.strip_suffix(')')).and_then(|v| v.parse::<u64>().ok()).is_none() {
                gaps.insert("seal_bytes".into());
            }
            if has("validate_end") && get("validate_end", "revision") != sealed
                || yes("authorize_complete", "ok") && get("authorize_complete", "revision") != format!("Some({sealed})") {
                gaps.insert("verified_revision".into());
            }
            format!("fields={} rows={rows} bytes={bytes} outcome={outcome} requested={} timeout={timeout} repair={} second={} authorization={} replaced={} media_started={} media_released={} start_available={} sent={} gaps={}",
                if gaps.is_empty() { "present" } else { "incomplete" }, get("controller_return", "requested"),
                get("repair_end", "ok"), if reused { "false" } else { get("compare_end", "second_pass") }, get("authorize_complete", "ok"),
                get("replace_end", "ok"), started.len(), released.len(), get("controller_return", "start_available"),
                get("result_sent", "sent"), if gaps.is_empty() { "none".into() } else { gaps.into_iter().collect::<Vec<_>>().join(",") })
        }
    }

    #[cfg(test)]
    #[test]
    fn r17_stop_tracks_real_owners_and_keeps_delivery_failures() {
        let complete = |release: Option<&str>| {
            let mut stop = StopSummary::default();
            for phase in "record_begin wait_metadata monitor_wait monitor_return still_wait lanes_released
                still_return frames_finish_begin frames_finish_end record_return repair_decision repair_wait
                live_finish_begin live_finish_end preliminary_begin observer_end foreground_finish_begin
                foreground_released seal_begin install_begin png_cleanup_begin install_end validate_begin
                repair_end fallback_close live_drop_begin orphan_cleanup_begin orphan_cleanup_end
                prepare_manifest inventory_begin inventory_end wait_authorization metadata_released
                metadata_join_begin metadata_join_end result_sent".split_ascii_whitespace() {
                stop.observe(&format!("[fixture] stop: phase={phase} qpc=QpcTick(1) ok=true sent=true start_available=true requested=true png_ready=true input_prefix=true foreground=false evidence=false overflow_cleanup=false"));
            }
            for stream in ["Input", "Stills", "Context"] {
                for phase in ["journal_begin", "journal_end"] {
                    stop.observe(&format!("[journals] stop: phase={phase} qpc=QpcTick(1) stream={stream} ok=true"));
                }
            }
            for data in [
                "admission_closed sampled=true stop=Some(QpcTick(0)) closed=Some(QpcTick(0))",
                "preliminary_end revision=2 source_bytes=50 prepare_us=1 stage_us=1 images_in=1 images_out=1",
                "observer_begin stop=QpcTick(0) frequency=1 remaining_ticks=0",
                "seal_end revision=2 source_bytes=Some(50)",
                "compare_begin provisional=2 sealed=2",
                "compare_end provisional=2 sealed=2 second_pass=false compare_us=1",
                "png_cleanup_end inventory=1 kept=1 removed=0 resident=0 elapsed_us=1",
                "validate_end revision=2", "authorize_complete revision=Some(2) ok=true",
                "publication_end disposition=Some(Recorded) ok=true",
                "controller_return outcome=Some(Complete) requested=true request_qpc=Some(0) ok=true start_available=true",
            ] {
                stop.observe(&format!("[fixture] stop: phase={data} qpc=QpcTick(1)"));
            }
            stop.observe("[fixture] manifest: phase=replace_begin qpc=QpcTick(1)");
            stop.observe("[fixture] manifest: phase=replace_end qpc=QpcTick(1) ok=true");
            for (id, name) in ["journals", "live-media-repair", "capture", "video-monitor-0",
                "recording-diagnostic-report", "native-png"].into_iter().enumerate() {
                stop.observe(&format!("[{name}] stop: phase=media_owner_started id=ThreadId({id}) qpc=QpcTick(1)"));
                if let Some(role) = if name == "native-png" { release } else { Some(name) } {
                    stop.observe(&format!("[{role}] stop: phase=media_owner_released id=ThreadId({id}) qpc=QpcTick(2) start_available=false"));
                }
            }
            stop
        };
        let report = complete(Some("native-png")).summary();
        assert_eq!(field(&report, "gaps"), "none", "{report}");
        for (marker, expected) in [
            ("revision=2 same_prefix=true", "none"),
            ("revision=3 same_prefix=true", "reuse_staged"),
            ("revision=2", "compare_begin,compare_end"),
        ] {
            let mut stop = complete(Some("native-png"));
            stop.phases.remove("compare_begin");
            stop.phases.remove("compare_end");
            stop.observe(&format!("[fixture] approval_repair: action=reuse_staged {marker}"));
            let report = stop.summary();
            assert_eq!(field(&report, "gaps"), expected, "{report}");
            if expected == "none" { assert_eq!(field(&report, "second"), "false"); }
        }
        for release in [None, Some("capture")] {
            assert_eq!(field(&complete(release).summary(), "gaps"), "media_owners");
        }
        let (sender, receiver) = fifo::channel_with_capacity(Default::default(), 1);
        sender.send(1);
        sender.send(2);
        let mut stop = complete(Some("native-png"));
        stop.check_delivery(receiver.counts(), 1);
        assert_eq!(field(&stop.summary(), "gaps"), "io,transport");
    }

    struct LogFile {
        stop: Option<StopSummary>,
        file: LineWriter<File>,
        stats: Stats,
        // Per-window counters reset after log_io. Retain the attempt total.
        failed_lines: u64,
        clock: Option<ClockOrigin>,
    }

    fn report(log: &mut LogFile, force: bool) {
        let LogFile { file, stats, clock, failed_lines, .. } = log;
        let elapsed = stats.since.map(|since| since.elapsed()).unwrap_or_default();
        if stats.count == 0 || !force && elapsed < std::time::Duration::from_secs(1) { return; }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        if writeln!(file, "{}.{:06} t_us={} [devlog] log_io: calls={} window_us={} write_us={} write_max_us={} failed_lines={}",
            now.as_secs(), now.subsec_micros(), session_time(*clock), stats.count, elapsed.as_micros(), stats.write_us, stats.write_max_us, stats.failed_lines).is_ok() {
            *stats = Stats::default();
        } else {
            if stats.failed_lines == 0 { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("screen-fix: diagnostic log write failed; recording policy is unchanged\n")); }
            stats.failed_lines += 1;
            *failed_lines += 1;
        }
    }

    fn finish(mut log: LogFile, counts: fifo::Counts, submitted: u64, received: u64) {
        if let Some(mut stop) = log.stop.take() {
            stop.check_delivery(counts, log.failed_lines);
            if log.clock.is_none() && stop.phases.get("admission_closed").is_some_and(|row|
                field(row, "stop").starts_with("Some(") || field(row, "closed").starts_with("Some(")) {
                stop.gaps.insert("start_clock".into());
            }
            let line = format_line("stop_summary", format_args!("{}", stop.summary()), log.clock);
            append(&mut log, &line);
        }
        report(&mut log, true);
        // A terminal record outside the FIFO and window statistics uses the
        // existing final flush. A write/flush failure also reaches stderr.
        // Only accept the runner's numeric timestamp and stage, never arbitrary
        // text inherited from the desktop environment.
        let run = std::env::var("SCREEN_FIX_RUN_ID").ok().filter(|id| {
            let Some(suffix) = id.strip_prefix("event-pipeline-") else { return false };
            let mut parts = suffix.split('-');
            matches!((parts.next(), parts.next(), parts.next(), parts.next()),
                (Some(day), Some(time), Some(stage), None) if day.len() == 8 && time.len() == 6
                    && !stage.is_empty() && stage.len() <= 10
                    && day.bytes().chain(time.bytes()).chain(stage.bytes()).all(|byte| byte.is_ascii_digit()))
        });
        let lost = submitted.saturating_sub(received);
        let line = format_line("devlog_end", format_args!(
            "run_id={} lost_lines={lost} failed_lines={} submitted={} received={} remaining={}",
            run.as_deref().unwrap_or("N/A"), log.failed_lines, submitted, received, counts.depth),
            log.clock);
        if let Err(error) = writeln!(log.file, "{line}").and_then(|_| log.file.flush()) {
            let _ = writeln!(std::io::stderr(), "screen-fix: diagnostic log final flush failed: {error}");
        }
    }

    #[cfg(test)]
    pub(super) fn capture(run: impl FnOnce(), path: PathBuf) {
        let prior = PRODUCER.with(|slot| slot.take());
        // Content fixtures assert all emitted diagnostics, including bursts larger than a production lane.
        let writer = start(path, begin(4096)).expect("start diagnostic fixture");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        PRODUCER.with(|slot| slot.replace(prior));
        let _ = writeln!(std::io::stderr(), "PERF_LAST phase=devlog_producers_released");
        let drained = writer.join();
        if result.is_ok() { drained.expect("drain diagnostic fixture"); }
        if let Err(payload) = result { std::panic::resume_unwind(payload); }
    }

    #[cfg(test)]
    #[test]
    fn producer_outlives_controller_and_finishes_its_original_log() {
        use std::sync::mpsc;
        let path = std::env::temp_dir().join(format!("screen-fix-late-log-{}", std::process::id()));
        let (scope, input) = super::begin_attempt();
        assert_eq!(session_us(101), None);
        mark_start(AdmissionBoundary { qpc: QpcTick(100), epoch: crate::protocol::AdmissionEpoch(1),
            time: crate::protocol::SessionTimeUs(0) }, QpcFrequency(std::num::NonZeroU64::MIN));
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
        drop(scope);
        let (second, mut next) = super::begin_attempt();
        assert_eq!(session_us(201), None);
        mark_start(AdmissionBoundary { qpc: QpcTick(200), epoch: crate::protocol::AdmissionEpoch(1),
            time: crate::protocol::SessionTimeUs(0) }, QpcFrequency(std::num::NonZeroU64::MIN));
        line("fixture", format_args!("second attempt"));
        release.send(()).unwrap();
        producer.join().unwrap().join().unwrap();
        assert_eq!(session_us(201), Some(1_000_000));
        drop(second);
        assert!(next.receiver.is_closed());
        assert!(next.fixture_line().unwrap().contains("phase Starting -> Recording"));
        assert!(next.fixture_line().unwrap().contains("second attempt"));
        assert!(next.fixture_line().is_none());
        let output = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!output.contains("second attempt"));
        assert!(output.contains("after controller exit"));
        assert!(output.contains("before directory creation"));
        assert!(output.find("before directory creation").unwrap() < output.find("after controller exit").unwrap());
    }

    #[test]
    fn r17_devlog_owner_reports_preserve_order_and_line_counts() {
        let (scope, input) = super::begin_attempt();
        batch(|_| {});
        assert_eq!(input.receiver.counts().submitted, 0);
        // No writer yet. Reproduce the eleven-line close report under pressure.
        for owner in 0..256 {
            batch(|rows| {
                for op in 0..11 {
                    super::devlog!(rows; "fifo", "owner={owner} op={op}");
                }
            });
        }
        let counts = input.receiver.counts();
        assert_eq!((counts.capacity, counts.depth, counts.evicted), (256, 256, 0));
        drop(scope);
        let path = std::env::temp_dir().join(format!("screen-fix-batch-{}", std::process::id()));
        start(path.clone(), input).unwrap().join().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut rows = text.lines().filter_map(|row| row.split_once("] fifo: ").map(|(_, body)| body));
        for owner in 0..256 {
            for op in 0..11 {
                assert_eq!(rows.next().unwrap(), format!("owner={owner} op={op}"));
            }
        }
        assert!(rows.next().is_none());
        assert!(text.contains("evicted_lines=0 transport=Counts { submitted: 256, received: 256,"));
        assert!(text.lines().last().unwrap().ends_with("lost_lines=0 failed_lines=0 submitted=2816 received=2816 remaining=0"));
    }

    #[test]
    fn r17_devlog_eviction_counts_all_lines_of_oldest_report() {
        let input = begin(2);
        batch(|rows| {
            for n in 0..11 { super::devlog!(rows; "fifo", "old={n}"); }
        });
        batch(|rows| {
            super::devlog!(rows; "fifo", "kept=first");
            super::devlog!(rows; "fifo", "kept=second");
        });
        CallbackLog::current().dropped(format_args!("kept=callback"));
        release_attempt();
        let path = std::env::temp_dir().join(format!("screen-fix-batch-loss-{}", std::process::id()));
        start(path.clone(), input).unwrap().join().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!text.contains("fifo: old="));
        assert!(text.find("kept=first").unwrap() < text.find("kept=second").unwrap());
        assert!(text.find("kept=second").unwrap() < text.find("kept=callback").unwrap());
        assert!(text.contains("evicted_lines=11 transport=Counts { submitted: 3, received: 2, evicted: 1,"));
        assert!(text.lines().last().unwrap().ends_with("lost_lines=11 failed_lines=0 submitted=14 received=3 remaining=0"));
    }

    #[cfg(test)]
    #[test]
    fn early_lines_use_the_attempt_fifo_and_account_for_eviction() {
        let path = std::env::temp_dir().join(format!("screen-fix-early-log-{}", std::process::id()));
        let input = begin(2);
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
        let end = text.lines().last().unwrap();
        assert!(end.contains("devlog_end: run_id=") && end.contains("lost_lines=1 failed_lines=0 submitted=3 received=2 remaining=0"));
        assert!(text.find("fixture: newest").unwrap() < text.find("evicted_lines=1").unwrap());
        assert!(text.contains("capacity: 2") && text.contains("observed_peak: 2"));
        assert!(text.contains("submitted: 3") && text.contains("received: 2"));
    }

    #[test]
    fn writer_uses_original_ticks_and_requires_its_start_line() {
        let boundary = AdmissionBoundary { qpc: QpcTick(100), epoch: crate::protocol::AdmissionEpoch(1),
            time: crate::protocol::SessionTimeUs(0) };
        let hz = QpcFrequency(std::num::NonZeroU64::new(10_000_000).unwrap());
        for case in ["cancelled", "lost", "started", "cancelled_again"] {
            let input = begin(if case == "lost" { 1 } else { fifo::CAPACITY });
            assert_eq!(session_us(120), None);
            let submit = |name: &str, tick| {
                let mut sample = Line::new("fixture", format_args!("{name}"));
                sample.at = tick;
                PRODUCER.with(|slot| slot.borrow().as_ref().unwrap().sender.send(Packet::One(sample)));
            };
            if case != "lost" { submit("early", Some(QpcTick(99))); }
            if matches!(case, "started" | "lost") {
                mark_start(boundary, hz);
                assert_eq!(session_us(99), Some(-1));
                assert_eq!(session_us(120), Some(2));
            }
            if case == "started" {
                submit("delayed", Some(QpcTick(99)));
                submit("clock_error", None);
            }
            submit("last", Some(QpcTick(120)));
            PRODUCER.with(|slot| slot.take());
            let path = std::env::temp_dir().join(format!("screen-fix-clock-{case}-{}", std::process::id()));
            start(path.clone(), input).unwrap().join().unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let time = |name: &str| text.lines().find(|line| line.ends_with(name)).unwrap()
                .split_ascii_whitespace().nth(1).unwrap();
            if case != "lost" { assert_eq!(time("fixture: early"), "t_us=-"); }
            if case == "started" {
                assert!(text.contains("session: phase Starting -> Recording opened="));
                assert!(text.contains("qpc_frequency=10000000"));
                assert_eq!(time("fixture: delayed"), "t_us=-");
                assert_eq!(time("fixture: clock_error"), "t_us=-");
                assert_eq!(time("fixture: last"), "t_us=2");
            } else {
                assert!(!text.contains("phase Starting -> Recording"));
                assert_eq!(time("fixture: last"), "t_us=-");
            }
            if case == "lost" { assert!(text.contains("lost_lines=1 failed_lines=0 submitted=2 received=1 remaining=0")); }
            assert_eq!(session_us(120), None);
        }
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
        PRODUCER.with(|slot| slot.borrow().as_ref()?.clock.map(|origin| scale(qpc, origin)))
    }

    /// The session time of now; no QPC read before Start.
    fn session_time(origin: Option<ClockOrigin>) -> SessionTime {
        SessionTime(origin.and_then(|origin| {
            crate::platform::windows::clock::qpc().ok().map(|now| scale(now.0, origin))
        }))
    }

    pub(crate) fn bind_clock(origin: ClockOrigin) {
        let _ = PRODUCER.try_with(|slot| {
            if let Some(attempt) = slot.borrow_mut().as_mut() {
                attempt.clock.get_or_insert(origin);
            }
        });
    }

    pub(crate) fn mark_start(boundary: AdmissionBoundary, frequency: QpcFrequency) {
        bind_clock(ClockOrigin { origin_qpc: boundary.qpc, qpc_frequency: frequency });
        let _ = PRODUCER.try_with(|slot| {
            if let Some(attempt) = slot.borrow().as_ref() {
                let mut line = Line::new("session", format_args!("phase Starting -> Recording"));
                line.start = Some((boundary, frequency));
                attempt.sender.send(Packet::One(line));
            }
        });
    }

    pub(super) fn line(tag: &str, message: fmt::Arguments<'_>) {
        let _ = PRODUCER.try_with(|slot| {
            if let Some(attempt) = slot.borrow().as_ref() {
                attempt.sender.send(Packet::One(Line::new(tag, message)));
            }
        });
    }

    impl Line {
        fn new(tag: &str, message: fmt::Arguments<'_>) -> Self {
            let utc = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let at = crate::platform::windows::clock::qpc().ok();
            let thread = std::thread::current();
            let body = match thread.name() {
                Some(name) => format!("[{name}] {tag}: {message}"),
                None => format!("[{:?}] {tag}: {message}", thread.id()),
            };
            Self { utc, at, body, start: None }
        }

        fn render(mut self, clock: &mut Option<ClockOrigin>) -> String {
            if let Some((boundary, frequency)) = self.start {
                use std::fmt::Write as _;
                clock.get_or_insert(ClockOrigin { origin_qpc: boundary.qpc, qpc_frequency: frequency });
                let _ = write!(self.body, " opened={boundary:?} qpc_frequency={}", frequency.0);
            }
            // A pre-Start producer may enqueue after the marker. Never
            // substitute the writer's receive tick or date that early line.
            let t_us = SessionTime((*clock).zip(self.at).and_then(|(origin, at)|
                (at >= origin.origin_qpc).then(|| scale(at.0, origin))));
            format!("{}.{:06} t_us={t_us} {}", self.utc.as_secs(), self.utc.subsec_micros(), self.body)
        }
    }

    fn format_line(tag: &str, message: fmt::Arguments<'_>, mut origin: Option<ClockOrigin>) -> String {
        Line::new(tag, message).render(&mut origin)
    }

    fn append(log: &mut LogFile, line: &str) {
        if let Some(stop) = &mut log.stop { stop.observe(line); }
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
            log.failed_lines += 1;
        }
        report(log, false);
    }

}

#[cfg(feature = "dev-log")]
pub(crate) struct LogInput {
    receiver: screen_fix_native_observation::fifo::Receiver<sink::Packet>,
    extra_lines: std::sync::Arc<std::sync::atomic::AtomicU64>,
}
#[cfg(not(feature = "dev-log"))]
pub(crate) type LogInput = ();

#[cfg(feature = "dev-log")]
pub(crate) use sink::{Batch, CallbackLog, batch, bind_clock, mark_start};

// End the local producer even on early return or unwind. Other threads retain
// their own senders until their work for this attempt ends.
pub(crate) struct AttemptLog(std::marker::PhantomData<std::rc::Rc<()>>);

#[cfg(feature = "dev-log")]
impl Drop for AttemptLog {
    fn drop(&mut self) {
        sink::release_attempt();
    }
}

pub(crate) fn begin_attempt() -> (AttemptLog, LogInput) {
    #[cfg(feature = "dev-log")]
    let input = sink::begin(sink::ATTEMPT_CAPACITY);
    #[cfg(not(feature = "dev-log"))]
    let input = ();
    (AttemptLog(std::marker::PhantomData), input)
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
            "opened build={} features=[dev-log] debug_assertions={} monitors={} profile_revision={} fps={} clipboard={:?} pen_hid={} approved_executables={} calibrations={} png_compression={:?}",
            env!("CARGO_PKG_VERSION"), cfg!(debug_assertions), _config.monitors().len(), profile.revision(),
            profile.capture_pace().frames_per_second(), profile.clipboard(), profile.pen_hid(),
            profile.approved_identities().len(), _config.calibrations().len(), profile.png_compression(),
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
/// The pending count is also printed on drop.
#[cfg(feature = "dev-log")]
pub(crate) struct RunLog {
    tag: &'static str,
    what: Cow<'static, str>,
    count: u64,
    window_start: Option<Instant>,
    previous: Option<Instant>,
}

#[cfg(feature = "dev-log")]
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

#[cfg(feature = "dev-log")]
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
    let text = std::fs::read_to_string(&path);
    let cleanup = std::fs::remove_file(path);
    if let Err(payload) = outcome {
        if let Ok(partial) = text { let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{partial}\n")); }
        std::panic::resume_unwind(payload);
    }
    let text = text.expect("read diagnostic fixture");
    cleanup.expect("remove diagnostic fixture");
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
    assert!(first.lines().last().unwrap().contains("lost_lines=0 failed_lines=0 submitted=1 received=1 remaining=0"));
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

