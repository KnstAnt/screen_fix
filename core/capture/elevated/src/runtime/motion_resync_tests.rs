//! Synthetic 1 MHz QPC. No desktop, process, real input or wall-clock sleeps.
use super::{scope_decision, ScopeDecision};
use screen_fix_protocol::{PhysicalPoint, ipc::{InputSample, RawPointer, HookPointer, HookKey, RawKey}};
use crate::runtime::grant::report_order_tests::resync_probe;
use screen_fix_protocol::{MessageTickMs, QpcTick, SourceSequence, WindowId,
    ipc::{CollectedInput, FocusAtReceipt, ForegroundAtReceipt, ProcessInstance, Receipt}};
use std::num::NonZeroU32;

const START: i64 = 1_000_000;

fn foreground() -> ForegroundAtReceipt {
    ForegroundAtReceipt {
        window: WindowId(1),
        process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 },
        focus: Some(FocusAtReceipt { window: WindowId(2), thread: NonZeroU32::MIN,
            keyboard_layout: 1, password_style: Some(false) }),
    }
}

fn packet(sample: InputSample, at: i64, tick: Option<MessageTickMs>) -> CollectedInput {
    CollectedInput {
        receipt: Receipt { sequence: SourceSequence(1), qpc: QpcTick(at), message_tick_ms: tick },
        foreground_at_receipt: sample.producer().raw_input().then(foreground),
        position_at_receipt: None, swapped_buttons: None, absolute_desktop: None, sample,
    }
}

#[derive(Default, Debug)]
struct Stream {
    accepted: usize,
    suppressed: usize,
    losses: usize,
    inactive: usize,
    streak: usize,
    longest: usize,
    first: Option<i64>,
}

fn motion(button_flags: u16) -> InputSample {
    InputSample::RawPointer(RawPointer { device: None, move_flags: 0, button_flags, button_data: 0,
        raw_buttons: 0, x: 1, y: -2, extra_information: 0 })
}

fn hook(message: u32) -> InputSample {
    InputSample::HookPointer(HookPointer { point: PhysicalPoint { x: 10, y: 20 },
        mouse_data: 0, flags: 0, message, extra_information: 0 })
}

fn run(sample: &InputSample, events: impl IntoIterator<Item = i64>, sample_us: i64, ack_us: i64) -> Stream {
    let mut resync = resync_probe();
    let mut stats = Stream::default();
    let mut floor = START;
    for offset in events {
        let at = START + offset;
        if at < floor + ack_us {
            stats.inactive += 1;
            continue;
        }
        let input = packet(sample.clone(), at, Some(MessageTickMs((offset / 1_000) as u32)));
        match scope_decision(&input, QpcTick(floor), foreground()) {
            ScopeDecision::Accept => {
                stats.first.get_or_insert(offset);
                stats.accepted += 1;
                stats.streak = 0;
            }
            ScopeDecision::BeforeSnapshot => stats.suppressed += 1,
            ScopeDecision::Resync => {
                resync(input.receipt.qpc);
                stats.losses += 1;
                stats.streak += 1;
                stats.longest = stats.longest.max(stats.streak);
                floor = at + sample_us;
            }
        }
    }
    stats
}

#[test]
fn r17_elevated_motion_continuous() {
    for (kind, packet) in [("raw", motion(0)), ("hook", hook(0x0200))] {
        for hz in [125_i64, 250, 500, 1000, 2000, 4000, 8000] {
            let period = 1_000_000 / hz;
            for ack in [1_000, 4_000, 20_000] {
                let events = (1..=hz).map(|k| k * period);
                let stats = run(&packet, events.clone(), 2_000, ack);
                let first = events.clone().find(|&t| t >= ack);
                eprintln!("PERF_LAST phase=elevated_motion scope=modeled kind={kind} hz={hz} sample_us=2000 ack_us={ack} accepted={} inactive={} suppressed={} resync={} longest={} first_us={:?}",
                    stats.accepted, stats.inactive, stats.suppressed, stats.losses, stats.longest, stats.first);
                assert_eq!(stats.accepted + stats.inactive + stats.suppressed, hz as usize);
                assert_eq!(stats.suppressed, 0);
                assert_eq!((stats.losses, stats.longest), (0, 0));
                assert_eq!(stats.first, first);
                assert_eq!(stats.accepted, ((1_000_000 - first.unwrap()) / period + 1) as usize);
            }
        }
    }
}

#[test]
fn r17_elevated_split_sample_boundary() {
    for delta in [-1, 0, 1, 15_999, 16_000, 16_001, 32_000] {
        let input = packet(motion(0), START + delta, None);
        let expected = if delta <= 0 { ScopeDecision::BeforeSnapshot } else { ScopeDecision::Accept };
        assert_eq!(scope_decision(&input, QpcTick(START), foreground()), expected);
    }
}

#[test]
fn r17_elevated_motion_boundary_and_tick_age() {
    for sample in [motion(0), hook(0x200)] {
        for tick in [None, Some(MessageTickMs(u32::MAX)), Some(MessageTickMs(0)), Some(MessageTickMs(16))] {
            let mut input = packet(sample.clone(), START, tick);
            assert_eq!(scope_decision(&input, QpcTick(START), foreground()), ScopeDecision::BeforeSnapshot);
            input.receipt.qpc = QpcTick(START + 1);
            assert_eq!(scope_decision(&input, QpcTick(START), foreground()), ScopeDecision::Accept);
        }
    }
}

#[test]
fn r17_elevated_motion_pause_and_recovery() {
    let stream = (1..=200).map(|k| k * 1_000);
    let continuous = run(&motion(0), stream.clone(), 2_000, 1_000);
    let pause = run(&motion(0), stream.clone().filter(|&t| t <= 80_000 || t >= 121_000), 2_000, 1_000);
    let quiet = run(&motion(0), stream.filter(|&t| t >= 121_000), 2_000, 1_000);
    eprintln!("PERF_LAST phase=elevated_motion_recovery scope=modeled continuous={continuous:?} pause={pause:?} quiet={quiet:?}");
    assert_eq!((continuous.losses, pause.losses, quiet.losses), (0, 0, 0));
    assert_eq!(continuous.first, Some(1_000));
    assert_eq!(pause.first, continuous.first);
    assert_eq!((continuous.accepted, pause.accepted, quiet.accepted), (200, 160, 80));
    assert_eq!(quiet.first, Some(121_000));
}

#[test]
fn r17_elevated_motion_drag_wheel_and_mixed() {
    use ScopeDecision::*;
    let decision = |s: &InputSample| scope_decision(&packet(s.clone(), 101, None), QpcTick(100), foreground());
    let mut drag = motion(0);
    if let InputSample::RawPointer(p) = &mut drag { p.raw_buttons = 1; }
    let mut absolute = motion(0);
    if let InputSample::RawPointer(p) = &mut absolute { p.move_flags = 1; p.x = 0; p.y = 0; }
    for sample in [drag, absolute, motion(0x400), motion(0x800), hook(0x200), hook(0x20a), hook(0x20e)] {
        assert_eq!(decision(&sample), Accept);
    }
    for bit in 0..10 {
        for wheel in [0, 0x400, 0x800] {
            assert_eq!(decision(&motion((1 << bit) | wheel)), Accept);
        }
    }
    for message in [0x201, 0x202, 0x204, 0x205, 0x207, 0x208, 0x20b, 0x20c] {
        assert_eq!(decision(&hook(message)), Accept);
    }
    let mixed = run(&motion(1), [1_000, 30_000], 2_000, 1_000);
    assert_eq!((mixed.losses, mixed.suppressed, mixed.first), (0, 0, Some(1_000)));
}

#[test]
fn r17_elevated_motion_scope_and_keyboard() {
    use ScopeDecision::*;
    let check = |sample: InputSample| {
        let mut input = packet(sample, START + 1, Some(MessageTickMs(0)));
        let decide = |p: &CollectedInput| scope_decision(p, QpcTick(START), foreground());
        assert_eq!(decide(&input), Accept);
        if input.sample.producer().raw_input() {
            let mut other = foreground();
            other.process.creation_filetime += 1;
            for proof in [None, Some(other), Some(ForegroundAtReceipt { window: WindowId(3), ..foreground() }),
                Some(ForegroundAtReceipt { focus: None, ..foreground() })] {
                input.foreground_at_receipt = proof;
                assert_eq!(decide(&input), Resync);
            }
        }
        input.receipt.qpc = QpcTick(START);
        assert_eq!(decide(&input), BeforeSnapshot);
    };
    for sample in [motion(0), hook(0x200), motion(0x400), motion(1)] { check(sample); }
    for flags in [0, 1] {
        let key = InputSample::RawKey(RawKey { device: None, virtual_key: 0xa0, make_code: 0x2a, flags, message: 0, extra_information: 0 });
        check(key);
    }
    for (message, flags) in [(0x100, 0), (0x101, 0x80)] {
        let key = InputSample::HookKey(HookKey { virtual_key: 0xa0, scan_code: 0x2a, flags, message, extra_information: 0 });
        check(key);
    }
}
