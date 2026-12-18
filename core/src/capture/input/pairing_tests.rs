//! Compare the actual journal gate with the existing held-state rules.
//! All alternate matching is confined to this test module.
use super::*;
use super::super::ScanPrefix;
use crate::package::check_input_pairs;
use serde_json::{Value, json};

fn button(device: Option<u64>, logical: Button, physical: Option<Button>) -> HeldIdentity {
    HeldIdentity { device: device.map(DeviceId), holding: Holding::Button { logical, physical } }
}

fn key(device: Option<u64>, vk: u16, code: u8) -> HeldIdentity {
    HeldIdentity { device: device.map(DeviceId), holding: Holding::Key { vk,
        scan: Some(ScanCode { code, prefix: ScanPrefix::None }), modifier: None } }
}

fn row(id: HeldIdentity, down: bool, sync: bool) -> Value {
    let mut row = match id.holding {
        Holding::Key { vk, scan, .. } => json!({
            "kind":if down {"key_down"} else {"key_up"}, "vk":vk, "scan":scan.map(ScanCode::folded)
        }),
        Holding::Button { logical, physical } => json!({
            "kind":if down {"pointer_down"} else {"pointer_up"}, "button":logical,
            "button_physical":Evidence::from_option(physical, UnavailableReason::NotObserved)
        }),
        _ => unreachable!(),
    };
    row["device"] = json!(Evidence::from_option(id.device, UnavailableReason::NotObserved));
    if sync {
        row["synthetic"] = json!(true);
        row["boundary"] = json!("synchronization");
    }
    row
}

fn unique(open: &[HeldIdentity], up: HeldIdentity) -> Option<usize> {
    let mut candidates = open.iter().enumerate().filter(|(_, id)| compatible(**id, up));
    let (index, _) = candidates.next()?;
    candidates.next().is_none().then_some(index)
}

fn compare(down: HeldIdentity, up: HeldIdentity, sync_down: bool, sync_up: bool,
    expected_match: bool) {
    let rows = [(SessionTimeUs(1135), row(down, true, sync_down)),
        (SessionTimeUs(64664), row(up, false, sync_up))];
    let gate = check_input_pairs(&rows);
    let mut held = PublishedHeld::default();
    held.published(HeldEdge { identity: down, down: true });
    let release = HeldEdge { identity: up, down: false };
    let candidate = unique(&[down], up).is_some();
    assert_eq!(held.contains(release), candidate);
    held.published(release);
    assert_eq!(held.close(HeldBoundary::Stop, |_| true).is_empty(), candidate);
    assert_eq!((gate, candidate), (expected_match, expected_match), "{rows:?}");
}

#[test]
fn r17_pairing_start_and_reverse_sync() {
    // Includes the observed button 1, unknown -> device 4, at 1135/64664 us.
    let mut count = 0;
    for swapped in [false, true] {
        let edges = PhysicalHeld::default().synchronize(HeldSynchronization {
            modifiers: 0xff, physical_buttons: 0x1f, swapped, caps_lock: false, keys: [0; 4],
        });
        assert_eq!(edges.len(), 13);
        for edge in edges {
            assert!(edge.edge.down);
            let sync = edge.edge.identity;
            assert_eq!(sync.device, None);
            let mut observed = sync;
            observed.device = Some(DeviceId(4));
            if let Holding::Key { modifier: Some(m), scan, .. } = &mut observed.holding {
                let (prefix, code) = match *m {
                    Modifier::LeftShift => (ScanPrefix::None, 0x2a),
                    Modifier::RightShift => (ScanPrefix::None, 0x36),
                    Modifier::LeftCtrl => (ScanPrefix::None, 0x1d),
                    Modifier::RightCtrl => (ScanPrefix::E0, 0x1d),
                    Modifier::LeftAlt => (ScanPrefix::None, 0x38),
                    Modifier::RightAlt => (ScanPrefix::E0, 0x38),
                    Modifier::LeftWin => (ScanPrefix::E0, 0x5b),
                    Modifier::RightWin => (ScanPrefix::E0, 0x5c),
                };
                *scan = Some(ScanCode { prefix, code });
            }
            compare(sync, observed, true, false, true);
            compare(observed, sync, false, true, true);
            compare(observed, observed, false, false, true);
            count += 1;
        }
    }
    eprintln!("PERF_LAST phase=pairing_sync mismatches=0 cases={} controls={count}", 2 * count);
}

#[test]
fn r17_pairing_ambiguous_devices_and_conflicts() {
    for a in [key(Some(4), 65, 0x1e), button(Some(4), Button::Left, Some(Button::Left))] {
        let b = HeldIdentity { device: Some(DeviceId(5)), ..a };
        let unknown = HeldIdentity { device: None, ..a };
        compare(a, b, false, false, false);
        compare(a, unknown, false, false, true);
        for open in [[a, b], [b, a]] {
            let mut held = PublishedHeld::default();
            for identity in open { held.published(HeldEdge { identity, down: true }); }
            let release = HeldEdge { identity: unknown, down: false };
            assert_eq!(unique(&open, unknown), None);
            assert!(!held.contains(release));
            held.published(release);
            assert_eq!(held.close(HeldBoundary::Stop, |_| true).len(), 2);
            let mut rows = vec![(SessionTimeUs(1), row(open[0], true, false)),
                (SessionTimeUs(2), row(open[1], true, false)),
                (SessionTimeUs(3), row(unknown, false, false)),
                (SessionTimeUs(4), row(b, false, false)),
                (SessionTimeUs(5), row(a, false, false))];
            assert!(!check_input_pairs(&rows));
            rows[2].1["press_unavailable"] = json!(true);
            assert!(check_input_pairs(&rows));
        }
    }
    // A code/device hit alone can contradict physical evidence.
    compare(key(Some(4), 13, 0x1c), HeldIdentity { device: Some(DeviceId(4)),
        holding: Holding::Key { vk: 13, scan: Some(ScanCode { prefix: ScanPrefix::E0, code: 0x1c }),
            modifier: None } }, false, false, false);
    let left = button(Some(4), Button::Left, Some(Button::Left));
    compare(left, button(Some(4), Button::Left, Some(Button::Right)), false, false, false);
    compare(left, button(Some(4), Button::Right, Some(Button::Left)), false, false, true);
    eprintln!("PERF_LAST phase=pairing_conflicts ambiguous_resolved=0 false_exact=0 missed_remap=0");
}

#[test]
fn r17_pairing_ordinary_key_and_repeats() {
    let mut keys = [0; 4];
    keys[1] = 2; // VK 65 held at Start, private knowledge only.
    let mut physical = PhysicalHeld::default();
    assert!(physical.synchronize(HeldSynchronization { keys, modifiers: 0, physical_buttons: 0,
        swapped: false, caps_lock: false }).is_empty());
    let a = key(Some(1), 65, 0x1e);
    let mut unknown = row(a, true, false);
    unknown["held_across_boundary"] = json!(true);
    unknown["repeat"] = Value::Null;
    let mut release = row(a, false, false);
    assert!(!check_input_pairs(&[(SessionTimeUs(1), unknown.clone()), (SessionTimeUs(2), release.clone())]));
    release["press_unavailable"] = json!(true);
    assert!(check_input_pairs(&[(SessionTimeUs(1), unknown), (SessionTimeUs(2), release)]));
    for id in [a, button(Some(4), Button::Left, Some(Button::Left))] {
        let mut repeat = row(id, true, false);
        repeat["repeat"] = json!(true);
        let mut rows = vec![(SessionTimeUs(1), row(id, true, false)),
            (SessionTimeUs(2), repeat), (SessionTimeUs(3), row(id, false, false))];
        assert!(check_input_pairs(&rows));
        rows[1].1["repeat"] = json!(false);
        assert!(!check_input_pairs(&rows));
    }
}
