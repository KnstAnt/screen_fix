//! Diagnostic only. No desktop switch, input injection or session mutation.
use super::*;
use std::{hint::black_box, time::{Duration, Instant}};
use windows_sys::Win32::{
    Foundation::GetLastError,
    System::{
        RemoteDesktop::{ProcessIdToSessionId, WTSActive, WTSDisconnected, WTSFreeMemory,
            WTSINFOEXW, WTSQuerySessionInformationW, WTS_SESSIONSTATE_LOCK,
            WTS_SESSIONSTATE_UNLOCK, WTSSessionInfoEx},
        StationsAndDesktops::UOI_IO,
        Threading::GetCurrentProcessId,
    },
};

fn io_flag(success: bool, receiving: i32) -> bool {
    success && receiving != 0
}

// Keep the access-checked input handle alive while querying the thread desktop.
fn candidate<I, T>(open: impl FnOnce() -> Option<I>, owner: impl FnOnce() -> Option<T>,
    query: impl FnOnce(T) -> (bool, i32)) -> bool {
    let Some(_input) = open() else { return false };
    let Some(thread) = owner() else { return false };
    let (ok, receiving) = query(thread);
    io_flag(ok, receiving)
}

fn direct(mut error: impl FnMut(&'static str, u32)) -> bool {
    // Capture the first failing call immediately, before Desktop::drop.
    let failed = std::cell::Cell::new(None);
    let ok = candidate(
        || {
            let input = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
            if input.is_null() {
                failed.set(Some(("open", unsafe { GetLastError() })));
                return None;
            }
            Some(Desktop(input))
        },
        || {
            let thread = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
            if thread.is_null() {
                failed.set(Some(("thread", unsafe { GetLastError() })));
                return None;
            }
            Some(thread)
        },
        |thread| {
            let mut active = 0i32;
            let success = unsafe { GetUserObjectInformationW(thread as HANDLE, UOI_IO,
                (&mut active as *mut i32).cast(), size_of::<i32>() as u32, null_mut()) };
            if success == 0 { failed.set(Some(("io", unsafe { GetLastError() }))); }
            (success != 0, active)
        });
    if let Some((stage, code)) = failed.get() { error(stage, code); }
    ok
}

fn io() -> bool { direct(|_, _| {}) }

#[test]
fn r17_desktop_matrix() {
    // Synthetic API outcomes. A disconnected session does not determine UOI_IO.
    // The WTS tests below measure both possibilities on the actual OS.
    for (case, open, thread, same, flag, expected) in [
        ("active", true,true,Some(true),Some(true),(true,true)),
        ("other", true,true,Some(false),Some(false),(false,false)),
        ("open_denied", false,true,Some(true),Some(true),(false,false)),
        ("thread_unavailable", true,false,Some(true),Some(true),(false,false)),
        ("name_failed", true,true,None,Some(true),(false,true)),
        ("io_failed", true,true,Some(true),None,(true,false)),
        ("switch_away_after_open", true,true,Some(true),Some(false),(true,false)),
        ("switch_back_after_open", true,true,Some(false),Some(true),(false,true)),
        ("disconnected_io_off", true,true,Some(true),Some(false),(true,false)),
        ("disconnected_io_on", true,true,Some(true),Some(true),(true,true)),
    ] {
        let baseline = open && thread && same == Some(true);
        let mut queried = false;
        let result = candidate(|| open.then_some(()), || thread.then_some(()), |()| {
            queried = true;
            // Deliberately leave a nonzero output on API failure.
            (flag.is_some(), i32::from(flag.unwrap_or(true)))
        });
        assert_eq!(queried, open && thread);
        assert_eq!((baseline,result), expected, "{case}");
        eprintln!("PERF_LAST phase=desktop_model case={case} names={baseline} io={result}");
    }
}

#[test]
fn r17_desktop_recovery() {
    // No new switch notification after access recovers.
    let states = [(true,true), (false,true), (false,true), (true,true), (true,false), (true,true)];
    let actual = states.map(|(access,active)| candidate(|| access.then_some(()),
        || Some(()), |()| (true, i32::from(active))));
    assert_eq!(actual, [true,false,false,true,false,true]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State { Unlocked, Locked, Disconnected, Unknown }

fn session_id() -> u32 {
    let mut id = 0;
    assert_ne!(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) }, 0);
    id
}

fn state(id: u32) -> State {
    let mut buffer = null_mut();
    let mut length = 0;
    if unsafe { WTSQuerySessionInformationW(null_mut(), id, WTSSessionInfoEx,
        &mut buffer, &mut length) } == 0 || buffer.is_null() { return State::Unknown; }
    let mut result = State::Unknown;
    if length as usize >= size_of::<WTSINFOEXW>() {
        let info = unsafe { buffer.cast::<WTSINFOEXW>().read_unaligned() };
        if info.Level == 1 {
            let data = unsafe { info.Data.WTSInfoExLevel1 };
            if data.SessionId == id {
                if data.SessionState == WTSDisconnected { result = State::Disconnected; }
                else if data.SessionState == WTSActive {
                    if data.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32 { result = State::Unlocked; }
                    else if data.SessionFlags == WTS_SESSIONSTATE_LOCK as i32 { result = State::Locked; }
                }
            }
        }
    }
    unsafe { WTSFreeMemory(buffer.cast()) };
    result
}

#[test]
#[ignore = "Windows interactive desktop, keep unlocked throughout"]
fn r17_desktop_perf() {
    let id = session_id();
    assert_eq!(state(id), State::Unlocked);
    let names: fn() -> bool = on_input_desktop;
    let active: fn() -> bool = io;
    for (run, (mode, probe)) in [("names",names),("io",active),("io",active),("names",names)]
        .into_iter().enumerate() {
        for _ in 0..128 { black_box(probe()); }
        let mut times = Vec::with_capacity(4096);
        let mut accepted = 0usize;
        for _ in 0..4096 {
            let start = Instant::now();
            let ok = black_box(probe());
            let ns = start.elapsed().as_nanos();
            times.push(ns);
            accepted += usize::from(ok);
        }
        times.sort_unstable();
        let n = times.len();
        let p = |rank: usize| times[(n*rank).div_ceil(100)-1];
        eprintln!("PERF_LAST phase=desktop_perf run={run} mode={mode} n={n} accepted={accepted} p50_ns={} p95_ns={} p99_ns={} max_ns={}",p(50),p(95),p(99),p(100));
        assert_eq!(state(id), State::Unlocked);
        assert_eq!(accepted,n,"{mode}: expected an accessible interactive desktop");
    }
}

fn live(target: State, seconds: u64) {
    let id = session_id();
    assert_eq!(state(id), State::Unlocked, "start from an unlocked interactive session");
    assert!(on_input_desktop() && io(), "both probes must start on the input desktop");
    eprintln!("LIVE target={target:?} timeout_s={seconds}. Lock or disconnect now, stay away for 5 s, then return to this session.");
    let begin = Instant::now();
    let mut previous = None;
    let mut samples = 0usize;
    let mut streak = 0usize;
    let mut recovered = 0usize;
    let mut pairs = [0usize; 4];
    let mut denied = 0usize;
    let mut failures = 0usize;
    let mut unstable = 0usize;
    while begin.elapsed() < Duration::from_secs(seconds) {
        let before = state(id);
        let mut failure = None;
        let mut probe = || direct(|stage, code| failure = Some((stage,code)));
        // Alternate order. A transition can occur between the two native calls.
        let (names,active) = if samples % 2 == 0 {
            (on_input_desktop(), probe())
        } else {
            let active = probe();
            (on_input_desktop(), active)
        };
        samples += 1;
        let after = state(id);
        let observed = (before,after,names,active,failure);
        if previous != Some(observed) {
            eprintln!("PERF_LAST phase=desktop_change elapsed_ms={} before={before:?} after={after:?} names={names} io={active} error={failure:?}",begin.elapsed().as_millis());
            previous = Some(observed);
        }
        if before != after { unstable += 1; }
        if before == target && after == target {
            streak += 1;
            // Keep transition samples in the trace, outside the stable-state totals.
            if streak >= 5 {
                pairs[usize::from(names)*2 + usize::from(active)] += 1;
                failures += usize::from(failure.is_some());
                denied += usize::from(matches!(failure, Some((_,5))));
            }
        } else { streak = 0; }
        if pairs.iter().sum::<usize>() >= 5 && before == State::Unlocked
            && after == State::Unlocked && names && active {
            recovered += 1;
            if recovered == 5 { break; }
        } else { recovered = 0; }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("PERF_LAST phase=desktop_live target={target:?} samples={samples} unstable={unstable} both_false={} io_only={} names_only={} both_true={} io_path_errors={failures} denied={denied} recovered={recovered}",
        pairs[0],pairs[1],pairs[2],pairs[3]);
    assert!(pairs.iter().sum::<usize>() >= 5, "no sustained WTS {target:?} interval observed");
    assert_eq!(recovered,5,"both probes must recover on return to the original desktop");
    if target == State::Locked {
        assert_eq!(pairs[1]+pairs[3], 0, "candidate accepted a locked session");
        assert_eq!(pairs[2], 0, "baseline accepted a locked session");
    }
    // Disconnection is not a desktop switch contract. Report observations
    // without assuming that either desktop probe proves WTS connectivity.
}

#[test]
#[ignore = "manual: Win+L, wait 5 seconds and unlock"]
fn r17_desktop_lock() { live(State::Locked, 60); }

#[test]
#[ignore = "manual: disconnect RDP, wait 5 seconds and reconnect to the same session"]
fn r17_desktop_rdp() { live(State::Disconnected, 120); }
