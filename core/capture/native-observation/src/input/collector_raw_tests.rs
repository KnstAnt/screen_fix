use super::*;
use super::super::raw::read_series;

// Virtual read completion times only. No claims about wall-clock IPC latency.
#[test]
fn r17_collector_portions_order_and_delay() {
    for hz in [125u64, 250, 500, 1000, 2000, 4000, 8000] {
        let period = 1_000_000 / hz;
        for n in [1usize, 4, 513, 4096] {
            let expected: Vec<_> = (0..n).map(|id| (id, id as u64 * period)).collect();
            let (tx, mut rx) = fifo::channel_with_capacity(Default::default(), RAW_QUEUE_CAPACITY);
            let mut cursor = 0;
            let mut batch = Vec::new();
            let mut first = None;
            let mut peak = 0;
            let mut reads = 0;
            read_series(&mut cursor, &mut batch, false, || false, |i, out, current| {
                assert_eq!(current, *i == 0);
                assert!(out.is_empty());
                reads += 1;
                if *i == n { return Ok(false); }
                let end = (*i + if current { 1 } else { 32 }).min(n);
                out.extend_from_slice(&expected[*i..end]);
                *i = end;
                Ok(true)
            }, |i, out| {
                assert_eq!(out.last().map(|row| row.0), Some(*i - 1));
                first.get_or_insert(*i);
                peak = peak.max(out.len());
                for row in out.drain(..) { tx.send(row); }
                Ok(())
            }).unwrap();
            assert_eq!(first, Some(1));
            assert_eq!(reads, 2 + (n - 1).div_ceil(32));
            assert!(peak <= 32);
            assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>(), expected);
            eprintln!("PERF_LAST phase=collector_raw scope=synthetic mode=shipping hz={hz} rows={n} first_at_rows={} peak_rows={peak}", first.unwrap());
        }
    }
}

#[test]
fn r17_collector_stop_between_portions() {
    let stop = std::cell::Cell::new(false);
    let mut reads = 0;
    read_series(&mut reads, &mut Vec::new(), false, || stop.get(), |n, batch, _| {
        *n += 1;
        assert!(*n <= 2);
        batch.push(*n);
        Ok(true)
    }, |n, batch| {
        if *n == 2 { stop.set(true); }
        batch.clear();
        Ok(())
    }).unwrap();
    assert_eq!(reads, 2);
}

#[test]
fn r17_collector_read_failure_keeps_published_prefix() {
    let mut sent = vec![];
    let result = read_series(&mut (), &mut Vec::new(), false, || false, |_, out, current| {
        if !current { return Err(NativeError::without_code(HelperFailureStage::MessageLoop)); }
        out.push(1);
        Ok(true)
    }, |_, out| { sent.append(out); Ok(()) });
    assert!(result.is_err());
    assert_eq!(sent, [1]);
}

#[test]
fn r17_collector_scoped_read_keeps_whole_batch() {
    // The scoped owner checks the original grant only after native cleanup.
    for failed in [false, true] {
        let mut batch = Vec::new();
        let result = read_series(&mut 0usize, &mut batch, true, || false, |i, out, current| {
            assert_eq!(current, *i == 0);
            if *i == 3 {
                if failed { return Err(NativeError::without_code(HelperFailureStage::MessageLoop)); }
                return Ok(false);
            }
            out.push(*i);
            *i += 1;
            Ok(true)
        }, |_, _| panic!("scoped input escaped before the closing check"));
        assert_eq!(result.is_err(), failed);
        assert_eq!(batch, [0, 1, 2]);
    }
}

#[test]
fn r17_collector_empty_decoded_portion_and_delivery_error() {
    let mut sent = Vec::new();
    let mut reads = 0;
    let result = read_series(&mut reads, &mut Vec::new(), false, || false, |i, out, _| {
        *i += 1;
        match *i {
            1 => out.push(1),
            2 => {} // A native buffer existed but decoded to no records.
            3 => out.extend([2, 3]),
            4 => out.push(4),
            _ => panic!("read past failed delivery"),
        }
        Ok(true)
    }, |i, out| {
        if *i == 4 { return Err(NativeError::without_code(HelperFailureStage::Transport)); }
        sent.append(out);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(reads, 4);
    assert_eq!(sent, [1, 2, 3]);
}
