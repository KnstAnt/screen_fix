use super::*;
use serde_json::json;
use crate::protocol::AdmissionEpoch;
use std::time::Instant as Clock;

const MIN: i64 = 60_000_000;
fn cut(start: i64, end: i64, keys_only: bool) -> InputRange {
    InputRange { start:at(start), end:at(end), keys_only, epoch:AdmissionEpoch(1) }
}
fn point(id: u64, t: i64) -> Value {
    json!({"kind":"element","admission_epoch":1,"recv_t_us":t,"request_id":id,
        "started_t_us":t-5,"completed_t_us":t-1,"approved":true,
        "uia":{"name":"fixture","ancestor_names":["fixture"]}})
}
fn offer(file: &mut JournalFile, row: Value) {
    file.begin_context_minute();
    file.data(at(row["recv_t_us"].as_i64().unwrap()), &serde_json::to_vec(&row).unwrap(), &RowTally::Plain).unwrap();
}
fn publish(file: &mut JournalFile, now: Option<i64>, cuts: &[InputRange]) -> TestResult {
    file.write_input(now.map(|n| at(n-MIN)), &mut cuts.to_vec(), None)?;
    Ok(())
}
fn read_lines(path: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(path).unwrap().lines().map(|line|serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn r17_ctx10_shared_link_and_independent_withdrawal() -> TestResult {
    let dir = Scratch::new("ctx10-share")?;
    for (n,(a,b,keys,keep_click,keep_read)) in [
        (99,100,false,true,true),(100,101,false,false,true),(105,106,false,true,false),
        (109,110,false,true,false),(110,111,false,true,true),(99,111,true,true,true),
    ].into_iter().enumerate() {
        let ip = dir.0.join(format!("i{n}"));
        let cp = dir.0.join(format!("c{n}"));
        let mut input = JournalFile::create(StreamId::Input,ip.clone())?;
        let mut context = JournalFile::create(StreamId::Context,cp.clone())?;
        for t in [100,120] {
            let row = json!({"kind":"pointer_down","admission_epoch":1,"recv_t_us":t,
                "button":(if t==100 {1} else {2}),"element":{"request_id":27}});
            input.data(at(t),&serde_json::to_vec(&row)?,&RowTally::Plain)?;
        }
        offer(&mut context,point(27,110));
        let mut ranges = [cut(a,b,keys)];
        input.write_input(Some(at(121)),&mut ranges,None)?;
        publish(&mut context,Some(MIN+121),&ranges)?;
        input.finish()?;
        context.finish()?;
        let actions = read_lines(&ip);
        let reads = read_lines(&cp);
        assert_eq!((actions.len(),reads.len()),(2,1));
        assert_eq!(actions[0]["element"]["request_id"]==27,keep_click);
        if !keep_click { assert_eq!(actions[0],json!({"seq":1})); }
        assert_eq!(actions[1]["element"]["request_id"],27);
        assert_eq!(reads[0]["approved"],keep_read);
        assert_eq!(reads[0].to_string().contains("fixture"),keep_read);
        if keep_read { assert_eq!(reads[0]["request_id"],27); }
        else { assert!(reads[0].get("request_id").is_none()); }
        eprintln!("PERF_LAST phase=ctx10_links cut=[{a},{b}) keys_only={keys} click={keep_click} read={keep_read} unresolved_survivor={}",!keep_read);
    }
    Ok(())
}

#[test]
fn r17_ctx10_minute_pause_resume_stop() -> TestResult {
    let dir = Scratch::new("ctx10-pause")?;
    for stop_first in [false,true] {
        let path = dir.0.join(format!("c{stop_first}"));
        let mut file = JournalFile::create(StreamId::Context,path.clone())?;
        let mut focus = point(2,110);
        focus["kind"]=json!("focus");
        offer(&mut file,point(1,110));
        offer(&mut file,focus);
        offer(&mut file,json!({"kind":"pause","recv_t_us":111,"admission_epoch":1}));
        offer(&mut file,json!({"kind":"resume","recv_t_us":130,"admission_epoch":2}));
        let mut resumed = point(3,140);
        resumed["admission_epoch"]=json!(2);
        offer(&mut file,resumed);
        let cuts = [cut(105,110,true),cut(111,150,false)];
        if !stop_first {
            for now in [MIN+109,MIN+110,MIN+111,MIN+111] {
                publish(&mut file,Some(now),&cuts)?;
                assert_eq!(file.written_rows()-file.input.as_ref().unwrap().rows.len() as u64,if now>MIN+110 {2} else {0});
            }
        }
        file.flush(Flush::Os)?;
        assert_eq!(read_lines(&path).len(),if stop_first {0} else {2});
        publish(&mut file,None,&cuts)?;
        file.finish()?;
        let rows=read_lines(&path);
        assert_eq!(rows.len(),5);
        for (n,row) in rows.iter().enumerate() {assert_eq!(row["seq"],(n+1) as u64);}
        assert_eq!(rows[0]["request_id"],1);
        assert_eq!(rows[1]["approved"],false);
        assert!(!rows[1].to_string().contains("fixture"));
        assert_eq!(rows[2]["kind"],"pause");
        assert_eq!(rows[3]["kind"],"resume");
        assert_eq!(rows[4]["request_id"],3);
    }
    Ok(())
}

#[test]
fn r17_ctx10_long_history() -> TestResult {
    let dir = Scratch::new("ctx10-history")?;
    let mut baseline = Vec::new();
    for minute in [false,true] {
        let path = dir.0.join(format!("c{minute}"));
        let mut file = JournalFile::create(StreamId::Context,path.clone())?;
        let (mut peak,mut peak_bytes,mut sweep_us)=(0,0,0u128);
        let start = Clock::now();
        for batch in 0..24 {
            for tick in 0..6_i64 {
                for j in tick*100..((tick+1)*100).min(512) {
                    let t = batch*MIN+10+j*100_000;
                    let row = point((batch*512+j) as u64,t);
                    if minute {offer(&mut file,row);}
                    else {file.data(at(t),&serde_json::to_vec(&row)?,&RowTally::Plain)?;}
                }
                if let Some(buf) = &file.input {
                    peak=peak.max(buf.rows.len());
                    peak_bytes=peak_bytes.max(buf.rows.iter().map(|(_,b,_)|b.len()).sum::<usize>());
                }
                let step=Clock::now();
                if minute {publish(&mut file,Some(batch*MIN+(tick+1)*10_000_000),&[])?;}
                file.flush(Flush::Buffered)?;
                sweep_us+=step.elapsed().as_micros();
            }
        }
        assert_eq!(peak,if minute {612} else {0});
        publish(&mut file,None,&[])?;
        assert_eq!(file.written_rows(),12_288);
        file.finish()?;
        let elapsed_us=start.elapsed().as_micros();
        let bytes=fs::read(path)?;
        if minute {assert!(baseline==bytes,"output differs without withdrawals");} else {baseline=bytes;}
        eprintln!("PERF_LAST phase=ctx10_history scope=fixture minute={minute} rows=12288 peak_rows={peak} peak_payload_bytes={peak_bytes} sweep_us={sweep_us} elapsed_us={elapsed_us}");
    }
    Ok(())
}

#[test]
fn r17_ctx10_input_registration_without_reply() -> TestResult {
    let dir = Scratch::new("ctx10-input")?;
    for linked in [false,true] {
        let path = dir.0.join(format!("input{linked}"));
        let mut file = JournalFile::create(StreamId::Input,path.clone())?;
        let mut samples = Vec::with_capacity(4096);
        for j in 0..4096 {
            let t=100+j;
            let mut row=json!({"kind":(if j%2==0 {"pointer_down"} else {"pointer_up"}),
                "recv_t_us":t,"button":1,"admission_epoch":1});
            if linked && j%2==0 {row["element"]=json!({"request_id":27});}
            let bytes=serde_json::to_vec(&row)?;
            let start=Clock::now();
            file.data(at(t),&bytes,&RowTally::Plain)?;
            samples.push(start.elapsed().as_nanos());
            assert_eq!(file.written_rows(),(j+1) as u64);
        }
        assert_eq!(file.input.as_ref().unwrap().rows.len(),4096);
        file.write_input(None,&mut [],None)?;
        file.finish()?;
        let rows=read_lines(&path);
        assert_eq!(rows.len(),4096);
        for (i,row) in rows.iter().enumerate() {
            assert_eq!(row["seq"],i as u64+1);
            assert_eq!(row["recv_t_us"],i as u64+100);
            assert_eq!(row["element"]["request_id"]==27,linked && i%2==0);
        }
        samples.sort_unstable();
        eprintln!("PERF_LAST phase=ctx10_input scope=journal_registration linked={linked} n=4096 p50_ns={} p95_ns={} max_ns={}",samples[2047],samples[3891],samples[4095]);
    }
    Ok(())
}

#[test]
fn r17_ctx10_context_fifo_minute_and_close() -> TestResult {
    let dir = Scratch::new("ctx10-fifo")?;
    for boundary in [false, true] {
        let path = dir.0.join(format!("context-{boundary}"));
        let (mut context, owner) = JournalOwner::spawn(StreamId::Context, path.clone(), |e| panic!("{e}"))?;
        if boundary { context.submit_boundary(at(110), [point(27,110)])?; }
        else { context.try_submit(at(110), point(27,110))?; }
        context.try_submit(at(111), point(28,111))?;
        context.input_minute(at(111), vec![cut(105,106,false)])?;
        context.submit_boundary(at(112), [json!({"kind":"pause"})])?;
        context.revoke_input(vec![cut(110,111,false)], None);
        context.seal(at(112))?;
        assert_eq!(owner.finish()?.rows, 3);
        let rows = read_lines(&path);
        for (i, row) in rows[..2].iter().enumerate() {
            assert_eq!(row["seq"], i+1);
            assert_eq!(row["approved"], false);
            assert!(row.get("request_id").is_none() && row.get("uia").is_none());
        }
        assert_eq!(rows[2]["kind"], "pause");
    }
    Ok(())
}
