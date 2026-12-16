//! Feature-only observation of the existing context poll. No extra foreground reads. Optional QPC samples do not affect decisions.
use std::time::Instant;

#[derive(Default)]
pub(super) struct History { sequence: u64, end: Option<Instant>, published: Option<Instant>, tail_us: Option<u128> }
impl History {
    pub fn begin(&mut self) -> Trace<'_> {
        let now = Instant::now();
        self.sequence = self.sequence.saturating_add(1);
        Trace { sequence: self.sequence, start: now, checkpoint: now,
            outside_poll_us: self.end.map(|end| now.duration_since(end).as_micros()),
            previous_tail_us: self.tail_us, previous_publish: self.published, history: self, publish: None,
            stages: [("", 0); 16], count: 0, notices: 0, lost: 0, interrupted: false, complete: false }
    }
}
pub(super) struct Trace<'a> {
    history: &'a mut History, sequence: u64, start: Instant, checkpoint: Instant,
    outside_poll_us: Option<u128>, previous_tail_us: Option<u128>, previous_publish: Option<Instant>, publish: Option<Instant>,
    stages: [(&'static str, u128); 16], count: usize, notices: usize, lost: u64, interrupted: bool, complete: bool,
}
impl Trace<'_> {
    pub fn mark(&mut self, stage: &'static str) {
        let now = Instant::now();
        if self.count < self.stages.len() {
            self.stages[self.count] = (stage, now.duration_since(self.checkpoint).as_micros());
            self.count += 1;
        }
        self.checkpoint = now;
    }
    pub fn published(&mut self, notices: usize, lost: u64, interrupted: bool) {
        self.mark("publish_policy");
        self.publish = Some(self.checkpoint);
        self.notices = notices; self.lost = lost; self.interrupted = interrupted;
    }
    pub fn notice_latency(&self, index: usize, event: &'static str, source: Option<(i64, i64)>, callback: Option<i64>,
        drained: Option<i64>, policy_return: Option<i64>, batch_interrupted: bool, lost: u64) {
        let delivery = delay_bounds(source, callback);
        let total = delay_bounds(source, policy_return);
        crate::devlog::devlog!("approval_event_latency", "poll={} notice_index={} event={} source_to_callback_us={:?} callback_to_drain_us={:?} drain_to_policy_return_us={:?} callback_to_policy_return_us={:?} source_to_policy_return_us={:?} batch_interrupted={} batch_notices_lost={} callback_us={:?} poll_source_us={:?}",
            self.sequence, index, event, delivery, elapsed(callback, drained), elapsed(drained, policy_return),
            elapsed(callback, policy_return), total, batch_interrupted, lost, callback, source);
    }
    pub fn finish(&mut self) { self.mark("tail"); self.complete = true; }
}
// Source time is an uncertainty interval, not an exact QPC timestamp. Preserve
// negative bounds (clock uncertainty); absent/invalid evidence stays unknown.
fn delay_bounds(source: Option<(i64, i64)>, end: Option<i64>) -> Option<(i128, i128)> {
    let (lo, hi) = source?;
    if lo > hi { return None; }
    let end = i128::from(end?);
    Some((end - i128::from(hi), end - i128::from(lo)))
}
fn elapsed(start: Option<i64>, end: Option<i64>) -> Option<i128> {
    Some(i128::from(end?) - i128::from(start?))
}
impl Drop for Trace<'_> {
    fn drop(&mut self) {
        let end = Instant::now();
        let total = end.duration_since(self.start).as_micros();
        let gap = self.previous_publish.zip(self.publish).map(|(old, now)| now.duration_since(old).as_micros());
        {
            let state = &mut self.history;
            state.end = Some(end);
            state.published = self.publish.or(state.published);
            state.tail_us = self.publish.map(|at| end.duration_since(at).as_micros());
        }
        // Thresholded full records: fast routine polls do not write per-iteration lines.
        if total >= 5_000 || gap.is_some_and(|us| us >= 40_000) || !self.complete || self.interrupted {
            crate::devlog::devlog!("approval_refresh", "poll={} complete={} total_us={} previous_tail_us={:?} outside_poll_us={:?} policy_return_gap_us={:?} notices={} notices_lost={} interrupted={} unmeasured_tail_us={} stages_us={:?}",
                self.sequence, self.complete, total, self.previous_tail_us, self.outside_poll_us, gap,
                self.notices, self.lost, self.interrupted, end.duration_since(self.checkpoint).as_micros(), &self.stages[..self.count]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_latency_keeps_clock_uncertainty_and_missing_evidence() {
        assert_eq!(delay_bounds(Some((90, 110)), Some(105)), Some((-5, 15)));
        assert_eq!(delay_bounds(None, Some(105)), None);
        assert_eq!(delay_bounds(Some((110, 90)), Some(105)), None);
        let mut history = History::default();
        let log = crate::devlog::capture_fixture(|| {
            let mut trace = history.begin();
            trace.notice_latency(2, "foreground", Some((90, 110)), Some(120), Some(150), Some(170), false, 0);
            trace.notice_latency(3, "desktop_switch", None, Some(120), None, None, true, 1);
            trace.finish();
        });
        assert!(log.contains("source_to_callback_us=Some((10, 30))"));
        assert!(log.contains("callback_to_drain_us=Some(30)"));
        assert!(log.contains("drain_to_policy_return_us=Some(20)"));
        assert!(log.contains("source_to_policy_return_us=Some((60, 80))"));
        assert!(log.contains("source_to_callback_us=None"));
        assert!(log.contains("callback_us=Some(120) poll_source_us=Some((90, 110))"));
        assert!(log.contains("callback_us=Some(120) poll_source_us=None"));
        assert!(!log.contains("window="));
        assert!(!log.contains("source_tick="));
    }
    #[test]
    fn refresh_log_reports_partial_poll_without_private_payload() {
        let mut history = History::default();
        let log = crate::devlog::capture_fixture(|| {
            let mut trace = history.begin();
            trace.mark("read_foreground");
            // Scope exit before finish models the existing early error return.
        });
        assert!(log.contains("approval_refresh: poll=1 complete=false"));
        assert!(log.contains("read_foreground"));
        assert!(log.contains("outside_poll_us=None"));
        assert!(!log.contains("window="));
        assert!(!log.contains("process="));
        assert!(history.end.is_some());
    }
}
