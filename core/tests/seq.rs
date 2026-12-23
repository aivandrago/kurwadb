//! Sequences (ADR 0017 §3): ids from 1, never issued twice — across threads, reopen, compaction and SIGKILL.

use kurwa_core::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn rec() -> DocIn {
    DocIn { body: b"{}".to_vec(), ..Default::default() }
}

#[test]
fn sequences_in_and_out_of_transactions() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), never()).unwrap();
        assert_eq!(s.seq_last("decisions"), 0);
        assert_eq!(s.seq_next("decisions", 1).unwrap(), 1);
        assert_eq!(s.seq_next("decisions", 5).unwrap(), 2);
        assert_eq!(s.seq_last("decisions"), 6);
        assert!(s.seq_next("decisions", 0).is_err());
        assert!(s.seq_next("", 1).is_err());
        // a record whose id is the next value, and an event of it, in one transaction
        let r = s
            .txn(
                vec![TxnOp::Put { coll: "people.decisions".into(), id: TxnId::Seq("decisions".into()), doc: rec() }, TxnOp::SeqNext { name: "events".into(), n: 2 }, TxnOp::Put { coll: "people.decisions".into(), id: TxnId::Seq("decisions".into()), doc: rec() }],
                &[],
            )
            .unwrap();
        assert_eq!(r.outs, vec![TxnOut::Put { id: 7 }, TxnOut::Seq(1), TxnOut::Put { id: 8 }]);
        assert_eq!(s.ids("people.decisions"), vec![7, 8]);
        // a refused transaction takes nothing
        let r = s.txn(vec![TxnOp::Put { coll: "people.decisions".into(), id: TxnId::Seq("decisions".into()), doc: rec() }], &[Cond::Exists { coll: "x".into(), id: 1 }]).unwrap();
        assert!(!r.ok);
        assert_eq!(s.seq_last("decisions"), 8);
        s.compact().unwrap();
        assert_eq!(s.seq_next("decisions", 1).unwrap(), 9);
    }
    let s = Store::open(d.path(), never()).unwrap();
    assert_eq!(s.seq_last("decisions"), 9);
    assert_eq!(s.seq_last("events"), 2);
    assert_eq!(s.seq_next("decisions", 1).unwrap(), 10);
}

#[test]
fn values_are_unique_across_threads() {
    let d = tempfile::tempdir().unwrap();
    let s = std::sync::Arc::new(Store::open(d.path(), never()).unwrap());
    let all = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for t in 0..8 {
            let s = s.clone();
            let all = &all;
            sc.spawn(move || {
                let mut mine = Vec::new();
                for i in 0..200u64 {
                    let n = 1 + (i + t) % 3;
                    let first = s.seq_next("ids", n).unwrap();
                    mine.extend(first..first + n);
                }
                all.lock().unwrap().extend(mine);
            });
        }
    });
    let mut v = all.into_inner().unwrap();
    let n = v.len();
    v.sort();
    v.dedup();
    assert_eq!(v.len(), n, "a value was issued twice");
    assert_eq!(*v.last().unwrap(), s.seq_last("ids"));
    assert_eq!(v, (1..=n as u64).collect::<Vec<_>>(), "no gaps without crashes");
}

/// A writer killed with SIGKILL while it takes values: after every open the next value is above every value it
/// was given.
#[test]
fn never_reused_after_sigkill() {
    let d = tempfile::tempdir().unwrap();
    let mut max_given = 0u64;
    for round in 0..5 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "seq_crash_child", "--nocapture", "--test-threads=1"])
            .env("KURWA_SEQ_DIR", d.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut n = 0;
        while let Some(Ok(l)) = lines.next() {
            // the first one follows libtest's "test seq_crash_child ... " on the same line
            if let Some(v) = l.find("got ").map(|p| &l[p + 4..]) {
                max_given = max_given.max(v.parse().unwrap());
                n += 1;
                if n >= 50 + round * 31 {
                    break;
                }
            }
        }
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        let _ = child.wait();
        let s = Store::open(d.path(), never()).unwrap();
        assert!(s.seq_last("ids") >= max_given, "round {round}: last {} below a value given out ({max_given})", s.seq_last("ids"));
        assert!(s.seq_next("ids", 1).unwrap() > max_given);
    }
}

#[test]
fn seq_crash_child() {
    let Ok(dir) = std::env::var("KURWA_SEQ_DIR") else { return };
    let s = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 4 << 10 }).unwrap();
    loop {
        let v = s.seq_next("ids", 2).unwrap();
        // plain writes in between, so the log is compacted under the sequence too
        s.put("x", v, rec()).unwrap();
        let mut o = std::io::stdout().lock();
        writeln!(o, "got {}", v + 1).unwrap();
        o.flush().unwrap();
    }
}
