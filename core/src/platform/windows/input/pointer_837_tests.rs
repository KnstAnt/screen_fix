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

// The packet prehistory is synthetic. Only the public receipt times of #237
// and #238 come from the trace. Admission is supplied as in the #837 fixture.
#[cfg(feature = "dev-log")]
mod click237 {
    use super::*;
    use crate::capture::input::{InputMatcher, InputStep};
    use crate::protocol::{PhysicalPoint, SourceSequence};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Delivery { Both, RawOnly, HookOnly, Neither }

    #[derive(Debug, Clone, Copy)]
    enum Prior { Clean, Private(Delivery), SyncDown, SyncUp, OtherDevice, ReportedGap }

    fn replay237(prior: Prior, reverse: bool, expect_repeat: bool, expected_prior: &str) {
        let target = GeometryId { monitor: MonitorId(0), epoch: GeometryEpoch(1) };
        let route = (Evidence::Observed(target.monitor), Evidence::Observed(target));
        let approved = ForegroundAtReceipt { window: WindowId(1), focus: None,
            process: ProcessInstance { pid: NonZeroU32::MIN, creation_filetime: 1 } };
        let outside = ForegroundAtReceipt { window: WindowId(2), focus: None,
            process: ProcessInstance { pid: NonZeroU32::new(2).unwrap(), creation_filetime: 2 } };
        let (mut lanes, _journal) = still_rows::StillJournal::new(2, Default::default());
        let (tx, mut owner) = stills::Stills::new(lanes.pop().unwrap(), Default::default());
        let mut requests = ProvisionalRequests::new(BTreeMap::from([(target.monitor, tx)]), lanes.pop().unwrap());
        let mut gate = Gate::new(Vec::new());
        let mut physical = PhysicalHeld::default();
        let mut matcher = InputMatcher::new();
        let sync = HeldSynchronization { modifiers: 0, physical_buttons: 0,
            swapped: false, caps_lock: false, keys: [0; 4] };
        assert!(physical.synchronize(sync).is_empty());
        let mut serial = 0u64;
        let mut feed = |matcher: &mut InputMatcher, tick: i64, down: bool, delivery: Delivery, device: u64,
                        proof: ForegroundAtReceipt, requests: &mut ProvisionalRequests| {
            let (mut raw, hook) = packets(Control::Mouse, down);
            if let InputSample::RawPointer(ref mut p) = raw { p.device = Some(DeviceId(device)); }
            for is_raw in [!reverse, reverse] {
                if delivery == Delivery::Neither || (is_raw && delivery == Delivery::HookOnly)
                    || (!is_raw && delivery == Delivery::RawOnly) { continue; }
                let at = if is_raw { tick } else { tick + 80 };
                let mut packet = collected(if is_raw { raw.clone() } else { hook.clone() }, at, None);
                serial += 1;
                packet.receipt.sequence = SourceSequence(serial);
                packet.position_at_receipt = Some(PhysicalPoint { x: 100, y: 100 });
                packet.swapped_buttons = Some(false);
                if is_raw { packet.foreground_at_receipt = Some(proof); }
                let time = RecordTime { recv_t_us: SessionTimeUs(at), source_t_us: None,
                    source_uncertainty_us: None, coarse: None };
                matcher.push(packet, AdmissionEpoch(1), time, None, |_| None, |_| route, route,
                    |change| requests.stage(change, None, &[])).unwrap();
            }
            let bound = SessionTimeUs(tick + 40_000);
            for p in Producer::ALL { matcher.progress(p, bound); }
            let row = matcher.ready(bound).map(|step| {
                let InputStep::Record(row) = step else { panic!("unexpected non-record") };
                assert_eq!(row.correlation, if delivery == Delivery::Both {
                    Correlation::Matched
                } else { Correlation::Unmatched });
                row
            });
            assert_eq!(row.is_some(), delivery != Delivery::Neither);
            assert!(matcher.ready(bound).is_none());
            row
        };
        if matches!(prior, Prior::SyncDown | Prior::SyncUp) {
            assert_eq!(physical.synchronize(HeldSynchronization { physical_buttons: 1, ..sync }).len(), 1);
            if matches!(prior, Prior::SyncUp) { assert_eq!(physical.synchronize(sync).len(), 1); }
        }
        if matches!(prior, Prior::Private(_) | Prior::OtherDevice | Prior::ReportedGap) {
            let device = if matches!(prior, Prior::OtherDevice) { 5 } else { 4 };
            let release = if let Prior::Private(d) = prior { d } else { Delivery::Neither };
            for (at, down, mode) in [(2_000_000, true, Delivery::Both), (2_100_000, false, release)] {
                let Some(row) = feed(&mut matcher, at, down, mode, device, outside, &mut requests) else { continue };
                let input = physical.observe(NormalizedInput::new(row, false, |_, _| None));
                gate.suppress_input(input, SuppressionClass::NotApproved, false, SessionTimeUs(at),
                    |_| {}, &mut requests);
                assert!(owner.take_test_opening().is_none());
            }
        }
        if matches!(prior, Prior::ReportedGap) {
            // Exercise the held-state part of Receiver::apply_gap before resync.
            // There are no earlier public holds to close in this fixture.
            let at = SessionTimeUs(2_200_000);
            matcher.gap(crate::capture::input::InputGap::logical(Producer::RawInput,
                LossReason::NativeQueueOverflow, at));
            let bound = SessionTimeUs(at.0 + 1);
            for p in Producer::ALL { matcher.progress(p, bound); }
            let Some(InputStep::Gap(gap)) = matcher.ready(bound) else { panic!("missing producer gap") };
            assert_eq!(gap.producer, Producer::RawInput);
            physical.invalidate();
            assert!(!gate.held.buttons_down());
        }
        // A subsequent clean pair must recover PreAction and Next in every case.
        for (i, tick) in [10_517_723, 10_565_797, 11_197_802, 11_237_813].into_iter().enumerate() {
            let down = i % 2 == 0;
            let row = feed(&mut matcher, tick, down, Delivery::Both, 4, approved, &mut requests).unwrap();
            let input = physical.observe(NormalizedInput::new(row, false, |_, _| None));
            let edge = input.edge.unwrap();
            assert_eq!((edge.down, edge.identity.device), (down, Some(DeviceId(4))));
            let Action::Button { logical, .. } = input.first().action else { panic!("not a button") };
            let public_before = gate.held.contains(edge);
            let mut draft = gate.button_draft(&input, logical, down, false, None);
            assert!(gate.held.finish_suppression().is_empty());
            let time = gate.decorate(&mut draft.row, &input, None, draft.publish_edge, approved,
                None, None, None, receipt(tick)).ok().expect("approved pointer");
            assert_eq!(time.recv_t_us, SessionTimeUs(tick));
            let expected_link = i >= 2 || !expect_repeat;
            assert_eq!(public_before, !down && expected_link);
            if down {
                if i == 0 && matches!(prior, Prior::ReportedGap) {
                    assert!(matches!(input.repeat, Evidence::Uncertain { value: false, .. }));
                } else {
                    assert_eq!(input.repeat.observed(), Some(!expected_link));
                }
                if expected_link { assert!(!draft.row.as_object().unwrap().contains_key("repeat")); }
                else { assert_eq!(draft.row.get("repeat"), Some(&Value::Null)); }
                if i == 0 { assert_eq!(format!("{:?}", input.button_prior), expected_prior); }
            } else {
                assert_eq!(draft.row["press_unavailable"] == true, !expected_link);
            }
            let kind = if down { ProvisionalInputKind::PreAction } else { ProvisionalInputKind::Next };
            let chosen = draft.permit_observation.then(|| requests.choose(&input, route.1, approved, kind)).flatten();
            requests.retire_except(&input, chosen);
            let linked = draft.permit_observation && requests.complete_action(chosen, route.1, Some(target.monitor),
                approved, edge.identity.device, time, kind, input.first().admission,
                matched_hardware_down(&input, approved)).is_some();
            assert_eq!((draft.permit_observation, linked), (expected_link, expected_link));
            let decision = button_decision(&draft.row, draft.permit_observation, linked);
            assert_eq!(decision, if linked { "linked" } else if down { "repeat_without_public_down" }
                else { "up_without_public_down" });
            if draft.publish_edge { gate.held.published(edge); }
            let opening = owner.take_test_opening();
            assert_eq!(opening.map(|item| item.kind), expected_link.then_some(kind));
            assert!(owner.take_test_opening().is_none());
            if i < 2 {
                eprintln!("PERF_LAST phase=click_237 prior={prior:?} reversed={reverse} down={down} physical_prior={:?} held_before={public_before} decision={decision}",
                    input.button_prior);
            }
        }
        assert!(!gate.held.buttons_down());
    }

    #[test]
    fn r17_click_237_change_of_admission() {
        replay237(Prior::Clean, false, false, "None");
        replay237(Prior::Private(Delivery::Both), false, false, "None");
        replay237(Prior::OtherDevice, false, false, "None");
    }

    #[test]
    fn r17_click_237_missing_release_witnesses() {
        for reverse in [false, true] {
            replay237(Prior::Private(Delivery::RawOnly), reverse, false, "None");
            replay237(Prior::Private(Delivery::HookOnly), reverse, false, "None");
            replay237(Prior::Private(Delivery::Neither), reverse, true, "Exact");
        }
    }

    #[test]
    fn r17_click_237_reported_gap_before_resync() {
        replay237(Prior::ReportedGap, false, false, "None");
    }

    #[test]
    fn r17_click_237_synchronization() {
        replay237(Prior::SyncDown, false, true, "Anonymous");
        replay237(Prior::SyncUp, false, false, "None");
    }
}
