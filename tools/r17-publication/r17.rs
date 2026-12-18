// Only compiled in the isolated comparison build.
use crate::protocol::{QpcFrequency, QpcTick};
use std::collections::BTreeMap;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum Mode { Current, Gate, Control, Both }

impl Mode {
    pub(crate) fn read() -> Self {
        match std::env::var("SCREEN_FIX_R17_PUBLICATION").as_deref() {
            Ok("Gate") => Self::Gate,
            Ok("Control") => Self::Control,
            Ok("Both") => Self::Both,
            _ => Self::Current,
        }
    }
    pub(crate) fn controls(self) -> bool { matches!(self, Self::Control | Self::Both) }
    fn hold(self, elapsed: i64) -> bool {
        matches!(self, Self::Current | Self::Control) && elapsed < 100_000
    }
    pub(crate) fn key_wait(self, elapsed: i64, pending: bool, max: i64) -> bool {
        self.hold(elapsed) || pending && elapsed < max
    }
    pub(crate) fn text_wait(self, elapsed: i64, certified: bool) -> bool {
        self.hold(elapsed) || !certified
    }
}

pub(crate) struct Samples {
    pub(crate) mode: Mode,
    times: BTreeMap<&'static str, Vec<u64>>,
    skipped: usize,
}

impl Default for Samples {
    fn default() -> Self {
        Self { mode: Mode::read(), times: BTreeMap::new(), skipped: 0 }
    }
}

impl Samples {
    pub(crate) fn record(&mut self, kind: &'static str, start: QpcTick, freq: QpcFrequency) {
        let Ok(end) = crate::platform::windows::clock::qpc() else { self.skipped += 1; return };
        let bucket = self.times.entry(kind).or_default();
        if end < start || bucket.len() >= 65536 { self.skipped += 1; return }
        bucket.push(((end.0 - start.0) as u128 * 1_000_000 / u128::from(freq.0.get())) as u64);
    }
}

impl Drop for Samples {
    fn drop(&mut self) {
        for (stage, times) in &mut self.times {
            let n = times.len();
            if n == 0 { continue }
            times.sort_unstable();
            let p = |pct: usize| times[(n*pct-1)/100];
            eprintln!("PERF_LAST phase=publication_live mode={:?} stage={stage} n={n} p50_us={} p95_us={} p99_us={} max_us={} owner_skipped={}",
                self.mode,p(50),p(95),p(99),times[n-1],self.skipped);
        }
    }
}
