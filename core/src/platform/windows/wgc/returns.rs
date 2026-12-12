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
    count: u64,
    close_max_us: u128,
    release_max_us: u128,
}

#[cfg(feature = "dev-log")]
impl Owner {
    pub fn record_return(&self, monitor: crate::protocol::MonitorId, generation: u64,
        close: std::time::Duration, release: std::time::Duration, failed: bool,
    ) {
        let mut stats = self.timings.borrow_mut();
        stats.count += 1;
        stats.close_max_us = stats.close_max_us.max(close.as_micros());
        stats.release_max_us = stats.release_max_us.max(release.as_micros());
        if failed || stats.last.map_or(true, |last| last.elapsed().as_secs() >= 1) {
            crate::devlog::devlog!("wgc_return", "monitor={} generation={} count={} close_max_us={} interface_release_max_us={} failed={}",
                monitor.0, generation, stats.count, stats.close_max_us, stats.release_max_us, failed);
            *stats = ReturnTimings { last: Some(std::time::Instant::now()), ..Default::default() };
        }
    }
}
