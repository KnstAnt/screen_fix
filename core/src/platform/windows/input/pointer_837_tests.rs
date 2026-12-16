//! Matched inputs after receipt classification. The fixture supplies the app,
//! non-text focus and boundary. Production code builds rows and selects actions.
use super::*;
use super::super::super::{still_rows, stills};
use crate::{
    capture::{
        input::{HeldSynchronization, NormalizedInput, PhysicalHeld, ProvisionalInputChange,
            test_support::{collected, hook_key, hook_pointer, observe_packet, pending, raw_key, raw_pointer}},
        observation::ProvisionalInputObservation,
    },
    protocol::{AdmissionEpoch, ClockOrigin, QpcFrequency, GeometryEpoch, GeometryId, MonitorId, ObservationId, WindowId, ipc::ProcessInstance},
};
use std::num::{NonZeroU32, NonZeroU64};
use crate::session::AdmissionBoundary;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control { Mouse, Key, Shift, Ctrl }

fn packets(control: Control, down: bool) -> (InputSample, InputSample) {
    let (vk, scan) = match control {
        Control::Mouse => {
            let mut raw = raw_pointer();
            raw.device = Some(DeviceId(4));
            raw.button_flags = if down { 1 } else { 2 };
            return (InputSample::RawPointer(raw), hook_pointer(if down { 0x0201 } else { 0x0202 }, 0));
        }
        Control::Key => (0x41u16, 0x1eu16),
        Control::Shift => (0xa0, 0x2a),
        Control::Ctrl => (0xa2, 0x1d),
    };
    (raw_key(vk, scan, if down { 0 } else { 1 }),
        hook_key(vk.into(), scan.into(), if down { 0 } else { 0x80 }))
}

fn receipt(tick: i64) -> Receipt {
    Receipt {
        clock: ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) },
        boundary: AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(0), time: SessionTimeUs(0) },
        qpc: QpcTick(tick), tick_anchor: None,
    }
}

// Inspect the published pointer row before the next down can mask stale state.
fn movement(gate: &Gate, physical: &mut PhysicalHeld, proof: ForegroundAtReceipt, tick: i64) -> Value {
    let mut raw = raw_pointer();
    raw.device = Some(DeviceId(4));
    raw.x = 1;
    let mut packet = collected(InputSample::RawPointer(raw), tick, None);
    packet.foreground_at_receipt = Some(proof);
    let input = observe_packet(physical, packet);
    assert_eq!(input.held_motion, input.held.buttons != 0);
    let mut row = json!({"kind":"pointer_move"});
    assert!(gate.decorate(&mut row, &input, None, true, proof, None, None, None, receipt(tick)).is_ok());
    row
}

#[test]
fn r17_click_837_release_outside_approved_app() { replay(Control::Mouse); }

#[test]
fn r17_click_837_keyboard_pairing() { replay(Control::Key); }

#[test]
fn r17_click_837_modifier_pairing() {
    replay(Control::Shift);
    replay(Control::Ctrl);
}

fn replay(control: Control) {
    let approved = ForegroundAtReceipt { window: WindowId(1), focus: None,
        process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } };
    let other = ForegroundAtReceipt { window: WindowId(2),
        process: ProcessInstance { pid: NonZeroU32::new(2).unwrap(), creation_filetime: 2 }, focus: None };
    let target = GeometryId { monitor: MonitorId(1), epoch: GeometryEpoch(1) };
    for (case, release) in [("approved", Some(approved)), ("outside", Some(other)),
        ("direct", Some(other)), ("repress", Some(other)), ("stop", Some(other)),
        ("focus_closed", Some(other)), ("no_release", None), ("drag", None)] {
        if case == "drag" && control != Control::Mouse { continue; }
        let (mut lanes, _journal) = still_rows::StillJournal::new(2, Default::default());
        let (tx, mut owner) = stills::Stills::new(lanes.pop().unwrap(), Default::default());
        let mut requests = ProvisionalRequests::new(BTreeMap::from([(target.monitor, tx)]), lanes.pop().unwrap());
        let mut gate = Gate::new(Vec::new());
        let mut physical = PhysicalHeld::default();
        let mut suppressed = Vec::new();
        let mut rows = Vec::new();
        assert!(physical.synchronize(HeldSynchronization { modifiers: 0, physical_buttons: 0,
            swapped: false, caps_lock: false, keys: [0; 4] }).is_empty());
        let mut stale = false;
        let mut lost = false;
        let repress = case == "repress";
        // Down times are from #769 and #837. The intervening up is synthetic.
        for (n, tick, down, foreground) in [(1, 45_745_756, true, Some(approved)),
            (2, 46_000_000, false, release), (5, 46_500_000, true, repress.then_some(other)),
            (3, 49_401_488, true, Some(approved)),
            (4, 49_500_000, false, Some(approved))]
        {
            if n == 3 {
                if case == "drag" {
                    let mut raw = raw_pointer();
                    raw.device = Some(DeviceId(4));
                    raw.x = 2;
                    let mut packet = collected(InputSample::RawPointer(raw), 46_000_000, None);
                    packet.foreground_at_receipt = Some(other);
                    let motion = observe_packet(&mut physical, packet);
                    assert!(motion.held_motion);
                    gate.suppress_input(motion, SuppressionClass::NotApproved, false, SessionTimeUs(46_000_000),
                        |at| suppressed.push(at), &mut requests);
                }
                if case == "stop" {
                    let closed = gate.held.close(HeldBoundary::Stop, |_| true);
                    assert_eq!(closed.len(), 1);
                    for edge in closed {
                        assert_eq!(edge.reason, HeldBoundary::Stop);
                        rows.push((SessionTimeUs(47_000_000), held_row(edge, receipt(47_000_000))));
                    }
                    assert!(gate.held.finish_suppression().is_empty());
                    break;
                }
                if matches!(case, "focus_closed" | "drag") {
                    let closed = gate.held.close(HeldBoundary::FocusChanged, |id| Selection::KeyVisit.contains(id));
                    assert_eq!(closed.len(), (control != Control::Mouse) as usize);
                    for edge in closed {
                        rows.push((SessionTimeUs(47_000_000), held_row(edge, receipt(47_000_000))));
                    }
                }
                if !suppressed.is_empty() {
                    rows.push((SessionTimeUs(48_000_000), json!({"kind":"suppressed_interval",
                        "reason":"non_approved_app","start_t_us":45_900_000,"end_t_us":48_000_000,"input_suppressed":suppressed.len()})));
                }
                if case != "direct" {
                    let closed = gate.held.finish_suppression();
                    assert_eq!(closed.len(), (case == "outside" || repress
                        || case == "focus_closed" && control == Control::Mouse) as usize);
                    for edge in closed {
                        let row = held_row(edge, receipt(49_000_000));
                        assert_eq!(row["boundary"], "suppression_end");
                        assert_eq!(row["synthetic"], true);
                        assert!(row.get("origin").is_none() && row.get("tick_ms").is_none());
                        rows.push((SessionTimeUs(49_000_000), row));
                    }
                    let row = movement(&gate, &mut physical, approved, 49_000_000);
                    let state = physical.snapshot();
                    let expected_buttons = json!(buttons_in(state.buttons));
                    let expected_mods = json!(modifiers_in(state.modifiers));
                    stale = !repress && (row["held"] != expected_buttons || row["mods"] != expected_mods);
                    eprintln!("PERF_LAST phase=held_837 control={control:?} case={case} physical_held={expected_buttons} held={} physical_mods={expected_mods} mods={} stale={stale}",
                        row["held"], row["mods"]);
                    if repress {
                        assert_eq!(row["held"], json!([]));
                        assert_eq!(row["mods"], json!([]));
                    } else { assert!(!stale); }
                    rows.push((SessionTimeUs(49_000_000), row));
                    if case == "drag" { continue; }
                }
            }
            let Some(proof) = foreground else { continue };
            let (raw, witness) = packets(control, down);
            let mut packet = collected(raw, tick, None);
            packet.foreground_at_receipt = Some(proof);
            let mut first = pending(packet);
            let mut hook = pending(collected(witness, tick + 300, None));
            let kind = if down { ProvisionalInputKind::PreAction } else { ProvisionalInputKind::Next };
            let request = ProvisionalInputObservation { id: ObservationId(n), admission: first.admission,
                time: first.time, kind, geometry: Evidence::Observed(target), device: Some(DeviceId(if control == Control::Mouse { 4 } else { 1 })),
                foreground_at_receipt: Some(proof) };
            for slot in [&mut first, &mut hook] {
                slot.geometry = request.geometry;
                slot.monitor = Evidence::Observed(target.monitor);
            }
            first.observation = Some(request.id);
            requests.stage(ProvisionalInputChange::Opened(request), None, &[]);
            let correlated = CorrelatedInput { first, partners: vec![hook], correlation: Correlation::Matched,
                promotion: None, cluster: None, absorbed: Vec::new() };
            let input = physical.observe(NormalizedInput::new(correlated, false, |_, _| None));
            let edge = input.edge.expect("matched input edge");
            assert_eq!(edge.down, down);
            assert_eq!(edge.identity.device, request.device);
            if control == Control::Mouse { assert_eq!(physical.snapshot().buttons != 0, down); }
            if matches!(control, Control::Shift | Control::Ctrl) { assert_eq!(physical.snapshot().modifiers != 0, down); }
            if proof.process != approved.process {
                gate.suppress_input(input, SuppressionClass::NotApproved, false, request.time.recv_t_us,
                    |at| suppressed.push(at), &mut requests);
                assert!(owner.take_test_opening().is_none());
                continue;
            }
            let held_before = gate.held.contains(edge);
            let mut draft = match input.first().action {
                Action::Button { logical, .. } => gate.button_draft(&input, logical, down, false, None),
                Action::Key(key) => {
                    let visit = VisitKey { proof, generation: Some(FocusGeneration(if n >= 3 && case == "focus_closed" { 2 } else { 1 })) };
                    gate.key_draft(&input, key, proof, visit, TextTarget::NonText, ImeState::Unknown,
                        |_| panic!("unexpected IME output")).ok().flatten().expect("non-text key row")
                }
                _ => panic!("expected mouse button or key"),
            };
            let closed = gate.held.finish_suppression();
            assert_eq!(closed.len(), (case == "direct" && n == 3) as usize);
            for edge in closed {
                assert_eq!(edge.reason, HeldBoundary::SuppressionEnd);
                rows.push((request.time.recv_t_us, held_row(edge, receipt(tick))));
            }
            assert!(gate.decorate(&mut draft.row, &input, None, draft.publish_edge, proof, None, None, None, receipt(tick)).is_ok());
            if !down { assert_eq!(draft.row["press_unavailable"] == true, repress); }
            if let Some(knowledge) = draft.modifier_knowledge { gate.modifier_knowledge = knowledge; }
            let linked = if draft.permit_observation {
                let chosen = requests.choose(&input, request.geometry, proof, kind);
                assert_eq!(chosen, Some(request.id));
                requests.retire_except(&input, chosen);
                let raw_click = matched_hardware_down(&input, proof);
                assert_eq!(raw_click, control == Control::Mouse && down);
                requests.complete_action(chosen, request.geometry, Some(target.monitor), proof,
                    request.device, request.time, kind, request.admission, raw_click).is_some()
            } else {
                requests.retire_except(&input, None);
                false
            };
            if draft.publish_edge { gate.held.published(edge); }
            let opening = owner.take_test_opening();
            assert_eq!(opening.is_some(), linked);
            if let Some(item) = opening {
                assert_eq!((item.id, item.kind, item.time), (request.id, kind, request.time));
            }
            assert!(owner.take_test_opening().is_none());
            if n == 3 {
                let repeat = input.repeat.observed().expect("known physical state after the first press");
                let reproduced = !repeat && held_before && !linked;
                lost = !repeat && !linked;
                if repress {
                    assert!(!held_before && !linked && !draft.publish_edge);
                    assert!(draft.row.get("repeat").is_some_and(Value::is_null));
                } else if control != Control::Mouse || repeat {
                    assert_eq!(draft.row["repeat"], Value::Bool(repeat));
                }
                eprintln!("PERF_LAST phase=click_837 control={control:?} case={case} physical_repeat={repeat} journal_repeat={} held_before={held_before} permit_observation={} pre_action={linked} reproduced={reproduced}", draft.row["repeat"], draft.permit_observation);
                assert_eq!(repeat, release.is_none() || repress);
                assert_eq!(linked, draft.permit_observation);
                if !repeat { assert!(!held_before && linked && draft.publish_edge); }
                if case == "no_release" { assert!(held_before && !linked); }
            } else {
                assert_eq!(linked, !(repress && n == 4));
            }
            rows.push((request.time.recv_t_us, draft.row));
        }
        assert_eq!(gate.held.modifiers_and_buttons(), (0, 0));
        let paired = crate::package::check_input_pairs(&rows);
        rows.retain(|(_, row)| row["kind"] != "suppressed_interval");
        let strict = crate::package::check_input_pairs(&rows);
        eprintln!("PERF_LAST phase=pair_837 control={control:?} case={case} gate3={paired} without_interval={strict} stale={stale} pre_action_lost={lost}");
        assert!(paired && strict && !lost);
        let mut expected = Vec::new();
        if matches!(case, "outside" | "direct" | "focus_closed" | "stop" | "drag" | "repress") {
            expected.push(SessionTimeUs(46_000_000));
        }
        if repress { expected.push(SessionTimeUs(46_500_000)); }
        assert_eq!(suppressed, expected);
    }
}

#[path = "raw_registration.rs"]
mod raw_registration;

#[cfg(all(test, feature="dev-log"))]
pub(in crate::platform::windows) use raw_registration::compare_native_gate;
