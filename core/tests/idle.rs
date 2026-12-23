//! An open store that nobody uses costs no CPU (ADR 0017 §3 acceptance: 0 ms over 60 s): no timers, no polling —
//! expiry, rings and group commit act only when something is written or read.
//!
//! Slow (one minute), so not in the default run: `KURWA_IDLE_SECS=60 cargo test --release --test idle -- --ignored`.

use kurwa_core::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

fn cpu_ms(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let f: Vec<&str> = s.rsplit_once(')').unwrap().1.split_whitespace().collect();
    // utime and stime, fields 14 and 15 (1-based, counting pid and comm)
    let ticks: u64 = f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap();
    ticks * 1000 / 100
}

#[test]
#[ignore]
fn idle_store_uses_no_cpu() {
    let secs: u64 = std::env::var("KURWA_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let d = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "idle_child", "--nocapture", "--test-threads=1", "--ignored"])
        .env("KURWA_IDLE_DIR", d.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut l = String::new();
    while !l.contains("ready") {
        l.clear();
        assert!(out.read_line(&mut l).unwrap() > 0, "the child stopped");
    }
    std::thread::sleep(std::time::Duration::from_secs(2));
    let a = cpu_ms(child.id());
    std::thread::sleep(std::time::Duration::from_secs(secs));
    let b = cpu_ms(child.id());
    drop(child.stdin.take());
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(child.wait().unwrap().success());
    println!("IDLE cpu_ms={} over {secs} s (clock tick 10 ms)", b - a);
    assert_eq!(b - a, 0, "an idle store used CPU");
}

#[test]
#[ignore]
fn idle_child() {
    let Ok(dir) = std::env::var("KURWA_IDLE_DIR") else { return };
    // every phase-3 feature in use, with group commit: records that expire, a ring, a unique key, a sequence
    let s = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 1 << 20 }).unwrap();
    s.schema_set("r", Some(Schema { unique: vec![Unique { name: "k".into(), fields: vec!["k".into()], unless: None }], keep_last: Some(Ring { by: vec!["g".into()], keep: 50 }), ttl_ms: 3_000, ..Default::default() })).unwrap();
    for i in 0..500i64 {
        let r = s.txn(vec![TxnOp::Put { coll: "r".into(), id: TxnId::Seq("r".into()), doc: DocIn { body: b"{}".to_vec(), fields: vec![("k".into(), Val::Int(i)), ("g".into(), Val::Int(i % 7))], ..Default::default() } }], &[]).unwrap();
        assert!(r.ok);
    }
    s.cache_set("c", b"v", 1_000).unwrap();
    s.chain_append("audit", now_ms(), None, "idle".into(), "test".into(), "{}".into()).unwrap();
    let mut o = std::io::stdout().lock();
    writeln!(o, "ready").unwrap();
    o.flush().unwrap();
    drop(o);
    // wait, doing nothing, until the parent closes stdin
    let mut b = [0u8; 1];
    while std::io::stdin().read(&mut b).unwrap_or(0) > 0 {}
    drop(s);
}
