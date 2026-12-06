//! Bounded, aggregate-only diagnostics. No frame/input IDs or private times.
#[cfg(any(feature = "dev-log", test))]
#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Event {
    Spill,
    #[cfg(feature = "dev-log")]
    Promote,
    #[cfg(feature = "dev-log")]
    EvictUnconfirmed,
    #[cfg(feature = "dev-log")]
    EvictSelected,
    #[cfg(feature = "dev-log")]
    RejectUnconfirmed,
    #[cfg(feature = "dev-log")]
    RejectSelected,
    #[cfg(feature = "dev-log")]
    GpuWait,
    #[cfg(feature = "dev-log")]
    ReadbackWait,
    #[cfg(feature = "dev-log")]
    ReadbackSubmit,
    #[cfg(feature = "dev-log")]
    RetiredOwnerWait,
}
#[cfg(any(feature = "dev-log", test))]
const NAMES: [&str; 10] = ["spill", "promote", "evict_unconfirmed", "evict_selected",
    "reject_unconfirmed", "reject_selected", "gpu_wait", "readback_wait", "readback_submit",
    "retired_owner_wait"];

pub(super) struct Diagnostics {
    #[cfg(feature = "dev-log")]
    runs: [crate::devlog::RunLog; 10],
}
impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            #[cfg(feature = "dev-log")]
            runs: NAMES.map(|name| crate::devlog::RunLog::new("still_buffer", name)),
        }
    }
}
impl Diagnostics {
    #[cfg(any(feature = "dev-log", test))]
    pub fn note(&mut self, _event: Event, _ram: Option<usize>) {
        #[cfg(feature = "dev-log")]
        self.runs[_event as usize].note(|| detail(_ram));
    }
    pub fn flush(&mut self) {
        #[cfg(feature = "dev-log")]
        for run in &mut self.runs { run.summarize(); }
    }
}
#[cfg(any(feature = "dev-log", test))]
fn detail(ram: Option<usize>) -> String {
    format!("ram_used={} ram_limit=20 gpu_limit=4", ram.map_or_else(|| "unknown".to_owned(), |ram| ram.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_log_vocabulary_has_no_private_payload() {
        assert_eq!(NAMES.len(), 10);
        assert_eq!(detail(Some(20)), "ram_used=20 ram_limit=20 gpu_limit=4");
        assert!(!NAMES.iter().any(|name| name.contains("key") || name.contains("text")));
    }
    #[cfg(feature = "dev-log")]
    #[test]
    fn enabled_diagnostics_write_first_repeat_summary_and_flush() {
        let output = crate::devlog::capture_fixture(|| {
            let mut diagnostics = Diagnostics::default();
            for event in [Event::Spill, Event::Promote, Event::EvictUnconfirmed, Event::EvictSelected,
                Event::RejectUnconfirmed, Event::RejectSelected, Event::GpuWait, Event::ReadbackWait,
                Event::ReadbackSubmit, Event::RetiredOwnerWait]
            {
                diagnostics.note(event, Some(20));
                diagnostics.note(event, Some(20));
            }
            diagnostics.flush();
        });
        for name in NAMES {
            assert!(output.contains(&format!("still_buffer: {name}: ram_used=20")));
            assert!(output.contains(&format!("still_buffer: {name} since last summary: 1")));
        }
        assert!(!output.contains("frame_id="));
        assert!(!output.contains("event_ref="));
    }

    #[cfg(not(feature = "dev-log"))]
    #[test]
    fn disabled_diagnostics_have_no_runtime_state() {
        assert_eq!(std::mem::size_of::<Diagnostics>(), 0);
        let mut log = Diagnostics::default();
        log.note(Event::Spill, Some(20));
        log.flush();
    }
}
