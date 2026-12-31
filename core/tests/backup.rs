//! `Store::backup`: a verified copy taken beside the writer.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kurwa_core::*;

fn opts(compact_bytes: u64) -> Options {
    Options { durability: Durability::Never, compact_bytes }
}

fn put(coll: &str, id: u64, body: String) -> TxnOp {
    TxnOp::Put { coll: coll.into(), id: TxnId::Id(id), doc: DocIn { body: body.into_bytes(), ..Default::default() } }
}

fn row(stream: &str, n: u64) -> TxnOp {
    TxnOp::ChainAppend { stream: stream.into(), at: 1_700_000_000_000 + n as i64, task: None, actor: "core".into(), kind: "k".into(), data: format!("{n}") }
}

fn files(d: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(d).unwrap().flatten().map(|e| (e.file_name().to_string_lossy().to_string(), std::fs::read(e.path()).unwrap())).collect()
}

#[test]
fn a_copy_beside_the_writer_that_changes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts(16 << 20)).unwrap();
    s.schema_set("cold", Some(Schema { cold_bodies: true, ..Default::default() })).unwrap();
    for n in 1..=20 {
        s.txn(vec![put("a", n, format!("{{\"n\":{n}}}")), put("cold", n, "x".repeat(300)), row("audit", n)], &[]).unwrap();
    }
    s.compact().unwrap();
    s.txn(vec![put("a", 21, "{\"n\":21}".into()), row("audit", 21)], &[]).unwrap();
    s.chain_checkpoint("audit", 5, None, true).unwrap();
    let before = files(d.path());
    let into = out.path().join("copy");
    let rep = Store::backup(d.path(), &into).unwrap();
    assert_eq!((rep.records, rep.chains, rep.attempts), (41, 1, 1));
    assert!(files(d.path()) == before, "the store's directory is as it was");
    let names: Vec<&str> = rep.files.iter().map(|(n, _)| n.as_str()).collect();
    assert!(!names.contains(&"LOCK") && !into.join("LOCK").exists());
    assert!(names.iter().any(|n| n.starts_with("bodies-")) && names.iter().any(|n| n.ends_with(".arch")), "{names:?}");
    let c = Store::open(&into, opts(16 << 20)).unwrap();
    assert_eq!(c.ids("a").len(), 21);
    assert_eq!(c.get("cold", 7).unwrap().body, vec![b'x'; 300]);
    assert_eq!(c.chain_last("audit").unwrap(), s.chain_last("audit").unwrap());
    // the copy is a store of its own
    c.txn(vec![row("audit", 22)], &[]).unwrap();
}

/// A record, a second collection and a chain row in every transaction: in each copy all three say the same number,
/// while the log is compacted all the time, rows are also appended outside transactions and checkpoints cut the chain.
#[test]
fn every_copy_of_a_busy_store_is_one_moment() {
    let d = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts(64 << 10)).unwrap();
    s.txn(vec![put("a", 1, "1".into()), put("b", 1, "1".into()), row("audit", 1), row("mix", 1)], &[]).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let h = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut n = 1u64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                s.txn(vec![put("a", 1, n.to_string()), put("b", 1, n.to_string()), put("fill", n % 50, "y".repeat(200)), row("audit", n), row("mix", n)], &[]).unwrap();
                s.chain_append("mix", n as i64, None, "core".into(), "direct".into(), "{}".into()).unwrap();
                if n % 500 == 0 {
                    s.chain_checkpoint("mix", n, None, false).unwrap();
                }
                if n % 20 == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            n
        })
    };
    let end = Instant::now() + Duration::from_secs(8);
    let (mut copies, mut again, mut last) = (0, 0, 0u64);
    while Instant::now() < end {
        let into = out.path().join(format!("c{copies}"));
        let rep = Store::backup(d.path(), &into).unwrap();
        again += rep.attempts - 1;
        let c = Store::open(&into, opts(16 << 20)).unwrap();
        let num = |coll: &str| String::from_utf8(c.get(coll, 1).unwrap().body).unwrap().parse::<u64>().unwrap();
        let n = num("a");
        assert_eq!(n, num("b"));
        assert_eq!(n, c.chain_last("audit").unwrap().0, "the chain and the records of one moment");
        assert!(n >= last);
        last = n;
        drop(c);
        std::fs::remove_dir_all(&into).unwrap();
        copies += 1;
    }
    stop.store(true, Ordering::Relaxed);
    let n = h.join().unwrap();
    println!("{copies} copies while {n} transactions were written, {again} taken again");
    assert!(copies >= 10 && last > 100);
}

#[test]
fn refusals_leave_nothing_behind() {
    let d = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    assert!(Store::backup(d.path(), out.path()).unwrap_err().to_string().contains("no store"));
    let s = Store::open(d.path(), opts(16 << 20)).unwrap();
    s.txn(vec![put("a", 1, "1".into()), row("audit", 1), row("audit", 2)], &[]).unwrap();
    s.compact().unwrap();
    assert!(Store::backup(d.path(), d.path().join("in")).unwrap_err().to_string().contains("inside"));
    std::fs::write(out.path().join("mine"), "x").unwrap();
    assert!(Store::backup(d.path(), out.path()).unwrap_err().to_string().contains("not empty"));
    assert_eq!(std::fs::read(out.path().join("mine")).unwrap(), b"x");
    // a store that is damaged gives an error, not a backup
    drop(s);
    let sp = d.path().join("snapshot");
    let mut b = std::fs::read(&sp).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0xff;
    std::fs::write(&sp, b).unwrap();
    let into = out.path().join("c");
    assert!(matches!(Store::backup(d.path(), &into), Err(Error::Corrupt(_))));
    assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0);
}

#[test]
fn says_whether_a_writer_has_it_open() {
    let d = tempfile::tempdir().unwrap();
    assert!(!Store::is_locked(d.path()).unwrap());
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    let s = Store::open(d.path(), opts(16 << 20)).unwrap();
    assert!(Store::is_locked(d.path()).unwrap());
    drop(s);
    assert!(!Store::is_locked(d.path()).unwrap());
}

#[test]
fn the_finer_half_of_the_vectors_is_copied_too() {
    let d = tempfile::tempdir().unwrap();
    let (dir, copy) = (d.path().join("s"), d.path().join("copy"));
    let s = Store::open(&dir, opts(64 << 20)).unwrap();
    let vec_of = |i: u64| -> Vec<f32> { (0..32u64).map(|j| ((i * 37 + j * j * 11) % 101) as f32 - 50.0).collect() };
    for i in 1..=200 {
        s.put("v", i, DocIn { vector: Some(vec_of(i)), ..Default::default() }).unwrap();
    }
    s.compact().unwrap();
    // one more in the log only
    s.put("v", 201, DocIn { vector: Some(vec_of(201)), ..Default::default() }).unwrap();
    let r = Store::backup(&dir, &copy).unwrap();
    assert!(r.files.iter().any(|f| f.0.starts_with("exact-")), "{:?}", r.files);
    let c = Store::open(&copy, opts(64 << 20)).unwrap();
    assert_eq!(c.stats().vector_exact_bytes, 200 * 36);
    for i in [1, 100, 201] {
        let q = Query { vector: Some(vec_of(i)), k: 3, ..Default::default() };
        let hits = |s: &Store| s.search("v", &q).unwrap().iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>();
        assert_eq!(hits(&s), hits(&c));
    }
}
