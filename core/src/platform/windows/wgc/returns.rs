//! Source frames and their pool stay on the capture thread.
use super::{FaultHandler, NativeCapture, ProbeError};
use std::cell::RefCell;

pub(super) struct Owner {
    pub native: NativeCapture,
    fault: RefCell<Option<ProbeError>>,
    handler: Option<FaultHandler>,
    #[cfg(feature = "dev-log")]
    timings: RefCell<ReturnTimings>,
}

impl Owner {
    pub fn new(native: NativeCapture, handler: Option<FaultHandler>) -> Self {
        Self { native, fault: RefCell::new(None), handler,
            #[cfg(feature = "dev-log")] timings: RefCell::default(),
        }
    }

    pub fn record(&self, error: ProbeError) {
        if self.fault.borrow().is_none() {
            if let Some(handler) = &self.handler {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&error)));
            }
            *self.fault.borrow_mut() = Some(error);
        }
    }

    pub fn check(&self) -> Result<(), ProbeError> {
        self.fault.borrow_mut().take().map_or(Ok(()), Err)
    }
}

#[cfg(feature = "dev-log")]
#[derive(Default)]
struct ReturnTimings {
    last: Option<std::time::Instant>,
    monitor: u32,
    generation: u64,
    count: u64,
    close_total_us: u128,
    release_total_us: u128,
    close_max_us: u128,
    release_max_us: u128,
}

#[cfg(feature = "dev-log")]
impl Owner {
    pub fn record_return(&self, monitor: crate::protocol::MonitorId, generation: u64,
        close: std::time::Duration, release: std::time::Duration, failed: bool,
    ) {
        let mut stats = self.timings.borrow_mut();
        if stats.generation != generation { stats.flush(false); }
        stats.monitor = monitor.0;
        stats.generation = generation;
        stats.count += 1;
        stats.close_total_us += close.as_micros();
        stats.release_total_us += release.as_micros();
        stats.close_max_us = stats.close_max_us.max(close.as_micros());
        stats.release_max_us = stats.release_max_us.max(release.as_micros());
        if failed || stats.last.is_none_or(|last| last.elapsed().as_secs() >= 1) {
            stats.flush(failed);
        }
    }
}

#[cfg(feature = "dev-log")]
impl ReturnTimings {
    fn flush(&mut self, failed: bool) {
        if self.count == 0 { return; }
        crate::devlog::devlog!("wgc_return", "monitor={} generation={} count={} close_max_us={} interface_release_max_us={} failed={} close_total_us={} interface_release_total_us={}",
            self.monitor, self.generation, self.count, self.close_max_us, self.release_max_us, failed,
            self.close_total_us, self.release_total_us);
        self.last = Some(std::time::Instant::now());
        self.count = 0;
        self.close_max_us = 0;
        self.release_max_us = 0;
        self.close_total_us = 0;
        self.release_total_us = 0;
    }
}

#[cfg(feature = "dev-log")]
impl Drop for ReturnTimings {
    fn drop(&mut self) { self.flush(false); }
}
