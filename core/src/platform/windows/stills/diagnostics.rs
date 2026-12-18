//! Bounded, aggregate-only diagnostics. No frame/input IDs or private times.
#[cfg(any(feature = "dev-log", test))]
#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Event {
    Promote,
    EvictUnconfirmed,
    EvictSelected,
}
#[cfg(any(feature = "dev-log", test))]
const NAMES: [&str; 3] = ["promote", "evict_unconfirmed", "evict_selected"];

pub(super) struct Diagnostics {
    // One bit for the newest metadata entry. Do not retain any frame or ID.
    #[cfg(feature = "dev-log")]
    pub(super) newest_released_by_ban: bool,
    #[cfg(feature = "dev-log")]
    runs: [crate::devlog::RunLog; NAMES.len()],
}
impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            #[cfg(feature = "dev-log")]
            newest_released_by_ban: false,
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
        assert_eq!(NAMES[Event::Promote as usize], "promote");
        assert_eq!(NAMES[Event::EvictUnconfirmed as usize], "evict_unconfirmed");
        assert_eq!(NAMES[Event::EvictSelected as usize], "evict_selected");
        assert_eq!(detail(Some(20)), "ram_used=20 ram_limit=20 gpu_limit=4");
        assert!(!NAMES.iter().any(|name| name.contains("key") || name.contains("text")));
    }
    #[cfg(feature = "dev-log")]
    #[test]
    fn enabled_diagnostics_write_first_repeat_summary_and_flush() {
        let output = crate::devlog::capture_fixture(|| {
            let mut diagnostics = Diagnostics::default();
            for event in [Event::Promote, Event::EvictUnconfirmed, Event::EvictSelected] {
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
        assert_eq!(std::mem::size_of::<super::super::DropLog>(), 0);
        let mut log = Diagnostics::default();
        log.note(Event::Promote, Some(20));
        log.flush();
    }
}
