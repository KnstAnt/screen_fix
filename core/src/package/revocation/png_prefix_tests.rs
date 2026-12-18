//! Compare only the permission step of live PNG correction, after withdrawals
//! and epoch/fence checks. No change to production selection or final replay.
use super::{Directory, span};
use crate::{
    package::{journal::Flush, metadata::SelectedSourceKind, revocation::{
        domains::Domain, history::{Permission, PermissionBatch, PngPrefix}, journal::{Owner, Provisional},
        raw::{Raw, Read, Source}, timeline::Bounds,
    }},
    protocol::{ClockOrigin, QpcFrequency, QpcTick, SessionTimeUs},
};
use std::{io, num::NonZeroU64, time::Instant};

fn bounds(lo: i64, hi: i64) -> Bounds {
    Bounds::new(SessionTimeUs(lo), SessionTimeUs(hi)).unwrap()
}

fn clock() -> ClockOrigin {
    ClockOrigin { origin_qpc: QpcTick(0), qpc_frequency: QpcFrequency(NonZeroU64::new(1_000_000).unwrap()) }
}

fn snapshot(before: i64, after: i64, since: Option<i64>) -> Source {
    Source::Snapshot {
        read: Read { clock: clock(), before: QpcTick(before), after: QpcTick(after) },
        admission: 1, permission: since.map(|at| bounds(at, after)), generation: since.map(|at| at as u64 + 1),
    }
}

fn append(owner: &Owner<Raw>, at: i64, source: Source) {
    assert!(owner.recorder().append(Raw { legacy_frequency: None, revision: 0,
        observer_qpc: QpcTick(0), received: QpcTick(at), source }));
}

fn full(dir: &Directory, prefix: &Provisional<Raw>, domain: Domain, captures: &[Bounds]) -> io::Result<Vec<bool>> {
    prefix.with_source(clock(), &dir.path("source"), &|| Ok(()), |source| {
        source.with_resolved(domain.epoch, &dir.path("resolved"), &|| Ok(()), |ordered| {
            let seeds = captures.iter().copied().map(Permission::Capture).collect();
            let batch = PermissionBatch::for_live_requests(domain, ordered, seeds, &|| Ok(()))?;
            captures.iter().map(|&b| batch.permits(domain.epoch, domain.source, Permission::Capture(b))).collect()
        })
    })
}

fn shortcut(state: &mut PngPrefix, prefix: &Provisional<Raw>, domain: Domain,
    captures: &[Bounds]) -> io::Result<Option<Vec<bool>>> {
    let mut seeds: Vec<_> = captures.iter().copied().map(Permission::Capture).collect();
    let Some(batch) = state.batch(clock(), prefix, domain, &mut seeds, &|| Ok(()))? else { return Ok(None); };
    // This helper reports a hit only when the entire reference case is covered.
    if !seeds.is_empty() { return Ok(None); }
    captures.iter().map(|&b| batch.permits(domain.epoch, domain.source, Permission::Capture(b)))
        .collect::<io::Result<Vec<_>>>().map(Some)
}

#[test]
fn r17_png_prefix_matches_full_with_late_bans_and_uncertainty() -> io::Result<()> {
    let dir = Directory::new();
    let owner = Owner::<Raw>::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let mut state = PngPrefix::default();
    let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, 100) };
    let mut compare = |captures: &[Bounds], fast: bool| -> io::Result<Vec<bool>> {
        let prefix = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
        let revision = prefix.revision();
        let actual = shortcut(&mut state, &prefix, domain, captures)?;
        assert_eq!(actual.is_some(), fast, "revision {revision}");
        let reference = full(&dir, &prefix, domain, captures)?;
        // A miss delegates to the reference. Check the expected decisions at
        // the call site instead of comparing two identical full replays.
        if let Some(actual) = actual {
            assert_eq!(reference, actual, "unsafe shortcut at revision {revision}");
        }
        Ok(reference)
    };
    let old = [bounds(7, 9), bounds(10, 10), bounds(9, 10), bounds(11, 12)];
    append(&owner, 5, snapshot(4, 5, Some(0)));
    append(&owner, 20, snapshot(19, 20, Some(0)));
    assert_eq!(compare(&old, true)?, [true; 4]);
    append(&owner, 21, Source::Boundary { admission: 2, at: QpcTick(8), allowed: false });
    assert_eq!(compare(&old, true)?, [true; 4]);
    let transition = |at, prohibited| Source::Transition { foreground: true, prohibited,
        source_tick: None, anchor: None, bounds: Some((QpcTick(at), QpcTick(at))) };
    append(&owner, 30, transition(10, Some(true)));
    assert_eq!(compare(&old, false)?, [true, false, false, false]);
    append(&owner, 35, snapshot(34, 35, Some(10)));
    assert_eq!(compare(&[bounds(35, 35)], false)?, [false]);
    append(&owner, 40, snapshot(38, 40, Some(36)));
    assert_eq!(compare(&[bounds(40, 40), bounds(41, 99)], true)?, [true, true]);
    assert_eq!(compare(&[bounds(40, 40), bounds(99, 100)], false)?, [true, false]);
    append(&owner, 45, transition(41, Some(false)));
    compare(&[bounds(42, 44)], true)?;
    append(&owner, 50, transition(41, None));
    assert_eq!(compare(&[bounds(42, 44)], false)?, [false]);
    append(&owner, 55, snapshot(54, 55, None));
    assert_eq!(compare(&[bounds(55, 55)], false)?, [false]);
    append(&owner, 60, Source::Barrier);
    append(&owner, 62, snapshot(60, 62, Some(61)));
    assert_eq!(compare(&[bounds(62, 62)], false)?, [false]);
    append(&owner, 65, snapshot(64, 65, Some(61)));
    compare(&[bounds(65, 65)], true)?;
    // LossSpan records first and last lost receipts. A single loss has
    // identical endpoints. Two losses here span the inclusive range 66..=70.
    append(&owner, 70, Source::Loss { first: QpcTick(66), count: 2 });
    let edge = [bounds(65, 65), bounds(65, 66), bounds(66, 66), bounds(68, 68),
        bounds(70, 70), bounds(71, 71)];
    // The prohibition remains in force after 70 until a fresh grant.
    assert_eq!(compare(&edge, false)?, [true, false, false, false, false, false]);
    append(&owner, 75, snapshot(73, 75, Some(71)));
    assert_eq!(compare(&[bounds(75, 76)], true)?, [true]);
    assert_eq!(compare(&[bounds(70, 70), bounds(75, 76)], false)?, [false, true]);
    append(&owner, 80, Source::Boundary { admission: 1, at: QpcTick(74), allowed: false });
    assert_eq!(compare(&[bounds(75, 76)], false)?, [false]);
    owner.seal()?;
    Ok(())
}

#[test]
fn r17_diag_png_one_outlier_vs_full() -> io::Result<()> {
    let dir = Directory::new();
    let owner = Owner::<Raw>::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let mut state = PngPrefix::default();
    let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, 200) };
    append(&owner, 5, snapshot(4, 5, Some(0)));
    append(&owner, 70, Source::Loss { first: QpcTick(66), count: 2 });
    let missing = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    let recent: Vec<_> = (75..138).map(|t| bounds(t, t)).collect();
    assert!(shortcut(&mut state, &missing, domain, &recent)?.is_none());
    append(&owner, 75, snapshot(73, 75, Some(71)));
    let prefix = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    let fast = shortcut(&mut state, &prefix, domain, &recent)?.expect("fresh grant");
    assert_eq!(fast, vec![true; 63]);
    // The outlier can be outside the shortcut yet permitted by full replay.
    for (at, expected) in [(65, true), (66, false)] {
        let old = bounds(at, at);
        for index in [0, 31, 63] {
            let mut mixed = recent.clone();
            mixed.insert(index, old);
            let mut seeds: Vec<_> = mixed.iter().copied().map(Permission::Capture).collect();
            let batch = state.batch(clock(), &prefix, domain, &mut seeds, &|| Ok(()))?.expect("partial coverage");
            assert!(matches!(seeds.as_slice(), [Permission::Capture(b)] if *b == old));
            let covered = mixed.len() - seeds.len();
            #[cfg(feature = "dev-log")]
            {
                let mut counts = crate::package::revocation::history::FallbackCounts::default();
                state.describe_fallback(domain, &seeds, covered as u64, &mut counts);
                assert_eq!((counts.mixed, counts.covered_rows, counts.earlier_rows), (1, 63, 1));
            }
            let reference = full(&dir, &prefix, domain, &mixed)?;
            let single = full(&dir, &prefix, domain, &[old])?;
            assert_eq!(single, [expected]);
            for (i, &capture) in mixed.iter().enumerate() {
                let hit = batch.permits(domain.epoch, domain.source, Permission::Capture(capture))?;
                assert_eq!(hit, i != index);
                let allowed = if hit { true } else { single[0] };
                assert_eq!(allowed, reference[i], "at={at} index={index} row={i}");
            }
            eprintln!("PERF_LAST phase=png_mixed index={index} old_us={at} old_allowed={expected} fast_rows={covered} fallback_rows={}", seeds.len());
        }
    }
    // A later withdrawal invalidates even the previously fast subset.
    append(&owner, 150, Source::Boundary { admission: 1, at: QpcTick(74), allowed: false });
    let revoked = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    assert!(shortcut(&mut state, &revoked, domain, &recent)?.is_none());
    assert_eq!(full(&dir, &revoked, domain, &recent)?, vec![false; 63]);
    owner.seal()?;
    Ok(())
}

#[test]
fn r17_png_prefix_is_scoped_and_commits_only_complete_reads() -> io::Result<()> {
    let dir = Directory::new();
    let owner = Owner::<Raw>::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let mut state = PngPrefix::default();
    let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, 100) };
    let first = [bounds(10, 11)];
    append(&owner, 5, snapshot(4, 5, Some(0)));
    let old = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    assert_eq!(shortcut(&mut state, &old, domain, &first)?, Some(vec![true]));
    let elevated = Domain { source: SelectedSourceKind::Elevated, ..domain };
    assert!(shortcut(&mut state, &old, elevated, &first)?.is_none());
    let closed = Domain { span: span(0, 11), ..domain };
    assert!(shortcut(&mut state, &old, closed, &first)?.is_none());
    #[cfg(feature = "dev-log")]
    {
        let mut counts = crate::package::revocation::history::FallbackCounts::default();
        let mut mixed = vec![Permission::Capture(bounds(1, 2)), Permission::Capture(first[0]), Permission::Capture(bounds(99, 100))];
        assert!(state.batch(clock(), &old, domain, &mut mixed, &|| Ok(()))?.is_some());
        state.describe_fallback(domain, &mixed, 1, &mut counts);
        assert_eq!((counts.outside, counts.mixed, counts.covered_rows, counts.earlier_rows, counts.other_rows), (1, 1, 1, 1, 1));
        state.describe_fallback(elevated, &mixed, 0, &mut counts);
        assert_eq!(counts.other_scope, 1);
    }
    let batch = state.batch(clock(), &old, domain, &mut vec![Permission::Capture(first[0])], &|| Ok(()))?.unwrap();
    assert!(batch.permits(1, elevated.source, Permission::Capture(first[0])).is_err());
    append(&owner, 20, Source::Loss { first: QpcTick(9), count: 2 });
    let mut broken = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    broken.bytes -= 1;
    assert!(shortcut(&mut state, &broken, domain, &first).is_err());
    assert_eq!(shortcut(&mut state, &old, domain, &first)?, Some(vec![true]));
    let current = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    assert!(shortcut(&mut state, &current, domain, &first)?.is_none());
    #[cfg(feature = "dev-log")]
    {
        let mut counts = crate::package::revocation::history::FallbackCounts::default();
        state.describe_fallback(domain, &[Permission::Capture(first[0])], 0, &mut counts);
        assert_eq!(counts.no_grant, 1);
    }
    assert_eq!(full(&dir, &current, domain, &first)?, [false]);
    assert!(shortcut(&mut state, &old, domain, &first).is_err());

    let next = Domain { epoch: 2, span: span(100, 200), ..domain };
    let later = [bounds(120, 130)];
    let read = |at, since| Source::Snapshot {
        read: Read { clock: clock(), before: QpcTick(at), after: QpcTick(at) },
        admission: 2, permission: Some(bounds(since, at)), generation: Some(2),
    };
    append(&owner, 105, read(105, 0));
    let stale = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    assert!(shortcut(&mut state, &stale, next, &later)?.is_none());
    assert_eq!(full(&dir, &stale, next, &later)?, [false]);
    append(&owner, 110, read(110, 106));
    let fresh = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    let actual = shortcut(&mut state, &fresh, next, &later)?.unwrap();
    assert_eq!(actual, full(&dir, &fresh, next, &later)?);
    assert!(shortcut(&mut state, &fresh, domain, &first)?.is_none());
    assert_eq!(shortcut(&mut state, &fresh, next, &later)?, Some(actual));
    assert_eq!(state.opens(), 1);
    owner.seal()?;
    Ok(())
}

#[test]
fn r17_png_prefix_rejects_a_mismatched_journal_sequence() -> io::Result<()> {
    let dir = Directory::new();
    let path = dir.path("native.jsonl");
    let owner = Owner::<Raw>::start(path.clone(), |_| {}).unwrap();
    append(&owner, 5, snapshot(4, 5, Some(0)));
    let prefix = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
    owner.seal()?;
    let original = std::fs::read_to_string(&path)?;
    let broken = original.replacen(r#""seq":1"#, r#""seq":2"#, 1);
    assert_ne!(original, broken);
    std::fs::write(&path, broken)?;
    let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, 100) };
    let mut state = PngPrefix::default();
    let captures = [bounds(10, 11)];
    assert!(full(&dir, &prefix, domain, &captures).is_err());
    assert!(shortcut(&mut state, &prefix, domain, &captures).is_err());
    std::fs::write(&path, original)?;
    assert_eq!(shortcut(&mut state, &prefix, domain, &captures)?, Some(vec![true]));
    Ok(())
}

#[test]
#[ignore = "manual comparison of repeated PNG permission batches"]
fn r17_png_prefix_cost_on_growing_history() -> io::Result<()> {
    let dir = Directory::new();
    let owner = Owner::<Raw>::start(dir.path("native.jsonl"), |_| {}).unwrap();
    let mut state = PngPrefix::default();
    let mut full_us = 0;
    let mut incremental_us = 0;
    let mut hits = 0;
    for batch in 0..12 {
        let start = batch * 128;
        for at in start..start + 128 { append(&owner, at, snapshot(at, at, Some(0))); }
        let prefix = owner.snapshot(Flush::Buffered, &|| Ok(()))?;
        let domain = Domain { epoch: 1, source: SelectedSourceKind::Ordinary, span: span(0, start + 128) };
        let captures: Vec<_> = (start..start + 64).map(|t| bounds(t, t + 1)).collect();
        let begin = Instant::now();
        let actual = if let Some(decisions) = shortcut(&mut state, &prefix, domain, &captures)? {
            hits += 1;
            decisions
        } else { full(&dir, &prefix, domain, &captures)? };
        incremental_us += begin.elapsed().as_micros();
        let begin = Instant::now();
        let expected = full(&dir, &prefix, domain, &captures)?;
        full_us += begin.elapsed().as_micros();
        assert_eq!(actual, expected, "batch {batch}");
    }
    assert_eq!(hits, 12);
    assert_eq!(state.normalized(), 1536);
    owner.seal()?;
    eprintln!("PERF_LAST phase=png_prefix rows=1536 batches=12 captures=768 hits={hits} full_us={full_us} incremental_us={incremental_us}");
    Ok(())
}

#[path = "png_io_tests.rs"]
mod io_comparison;
