use kurwa_core::*;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

fn doc(body: &str, fields: &[(&str, Val)], text: &str) -> DocIn {
    DocIn {
        body: body.as_bytes().to_vec(),
        fields: fields.iter().map(|(n, v)| (n.to_string(), v.clone())).collect(),
        text: if text.is_empty() { vec![] } else { vec![(1.0, text.to_string())] },
        ..Default::default()
    }
}

#[test]
fn records_indexes_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.put("facts", 1, doc("{\"a\":1}", &[("node", Val::Str("service:api".into())), ("at", Val::Int(100))], "deploy the api with helm")).unwrap();
        s.put("facts", 2, doc("{\"a\":2}", &[("node", Val::Str("service:web".into())), ("at", Val::Int(200))], "the web runs on nginx")).unwrap();
        s.put("facts", 3, doc("{\"a\":3}", &[("node", Val::Str("service:api".into())), ("at", Val::Int(300))], "api logs are in loki")).unwrap();
        assert_eq!(s.list("facts", "node", Some(Val::Str("service:api".into())), Some(Val::Str("service:api".into())), 10, false), vec![1, 3]);
        assert_eq!(s.list("facts", "at", Some(Val::Int(150)), None, 10, false), vec![2, 3]);
        assert_eq!(s.list("facts", "at", None, None, 10, true), vec![3, 2, 1]);
        // an update moves the record in its indexes
        s.put("facts", 1, doc("{\"a\":11}", &[("node", Val::Str("service:web".into())), ("at", Val::Int(400))], "deploy the web with helm")).unwrap();
        assert_eq!(s.list("facts", "node", Some(Val::Str("service:api".into())), Some(Val::Str("service:api".into())), 10, false), vec![3]);
        assert!(s.delete("facts", 2).unwrap());
        assert!(!s.delete("facts", 2).unwrap());
        s.sync().unwrap();
    }
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.get("facts", 1).unwrap().body, b"{\"a\":11}");
    assert!(s.get("facts", 2).is_none());
    assert_eq!(s.list("facts", "node", Some(Val::Str("service:web".into())), Some(Val::Str("service:web".into())), 10, false), vec![1]);
    let hits = s.search("facts", &Query { text: Some("helm deploy".into()), k: 5, ..Default::default() }).unwrap();
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);
}

#[test]
fn search_filters_vectors_and_fusion() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let put = |id: u64, node: &str, text: &str, v: [f32; 3]| {
        let mut x = doc("{}", &[("node", Val::Str(node.into())), ("exp", Val::Int(i64::MAX))], text);
        x.vector = Some(v.to_vec());
        s.put("k", id, x).unwrap();
    };
    put(1, "a", "restart the runner", [1.0, 0.0, 0.0]);
    put(2, "b", "restart the runner", [0.9, 0.1, 0.0]);
    put(3, "a", "certificates renew monthly", [0.0, 1.0, 0.0]);
    let only_a = vec![Filter::In("node".into(), vec![Val::Str("a".into())])];
    let h = s.search("k", &Query { text: Some("runner".into()), filters: only_a.clone(), k: 5, ..Default::default() }).unwrap();
    assert_eq!(h.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);
    let h = s.search("k", &Query { vector: Some(vec![0.0, 1.0, 0.1]), k: 2, ..Default::default() }).unwrap();
    assert_eq!(h[0].id, 3);
    assert!(h[0].cos.unwrap() > 0.99);
    let h = s.search("k", &Query { vector: Some(vec![1.0, 0.0, 0.0]), min_cos: Some(0.5), k: 9, ..Default::default() }).unwrap();
    assert_eq!(h.len(), 2);
    // both: rank fusion, and the item first in both lists wins
    let h = s.search("k", &Query { text: Some("runner".into()), vector: Some(vec![1.0, 0.0, 0.0]), k: 3, ..Default::default() }).unwrap();
    assert_eq!(h[0].id, 1);
    assert!(h[0].bm25.is_some() && h[0].cos.is_some());
    let range = vec![Filter::Range("exp".into(), Some(Val::Int(5)), None)];
    assert_eq!(s.search("k", &Query { text: Some("restart".into()), filters: range, k: 5, ..Default::default() }).unwrap().len(), 2);
    let mut bad = doc("{}", &[], "x");
    bad.vector = Some(vec![1.0, 2.0]);
    assert!(s.put("k", 9, bad).is_err());
}

#[test]
fn cache_ttl_and_scan() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.cache_set("q:ws:F1", b"one", 0).unwrap();
        s.cache_set("q:ws:F2", b"two", 60_000).unwrap();
        s.cache_set("q:ws:F3", b"gone", 1).unwrap();
        s.cache_set("r:other", b"x", 0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(s.cache_get("q:ws:F1").unwrap(), b"one");
        assert!(s.cache_get("q:ws:F3").is_none());
        let keys: Vec<String> = s.cache_scan("q:ws:", 10).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["q:ws:F1", "q:ws:F2"]);
        assert!(s.cache_del("q:ws:F1").unwrap());
        s.sync().unwrap();
    }
    let s = Store::open(d.path(), opts()).unwrap();
    assert!(s.cache_get("q:ws:F1").is_none());
    assert_eq!(s.cache_get("q:ws:F2").unwrap(), b"two");
    s.compact().unwrap();
    assert_eq!(s.stats().cache_entries, 2); // F2 and r:other; the expired one is not carried
}

#[test]
fn counters_refuse_over_limit_atomically() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let item = |n: &str, delta, limit| CounterItem { name: n.into(), delta, limit, expires_at: None };
    let r = s.counter_add(&[item("task:T1", 400, Some(1000)), item("day:2026-12-20", 400, Some(500))]).unwrap();
    assert!(r.ok);
    // the day budget would go over: neither counter moves
    let r = s.counter_add(&[item("task:T1", 200, Some(1000)), item("day:2026-12-20", 200, Some(500))]).unwrap();
    assert!(!r.ok);
    assert_eq!(r.refused, Some(1));
    assert_eq!(s.counter_get("task:T1"), 400);
    assert_eq!(s.counter_get("day:2026-12-20"), 400);
    // the same counter twice in one add counts twice
    let r = s.counter_add(&[item("x", 1, None), item("x", 2, Some(3))]).unwrap();
    assert!(r.ok && r.values == vec![1, 3]);
    // a window: after its end the counter starts from zero
    let now = now_ms();
    s.counter_add(&[CounterItem { name: "w".into(), delta: 5, limit: None, expires_at: Some(now + 30) }]).unwrap();
    assert_eq!(s.counter_get("w"), 5);
    std::thread::sleep(std::time::Duration::from_millis(40));
    assert_eq!(s.counter_get("w"), 0);
    assert!(s.counter_add(&[item("w", 2, Some(2))]).unwrap().ok);
}

#[test]
fn chain_appends_verifies_and_imports() {
    let d = tempfile::tempdir().unwrap();
    let rows: Vec<chain::Row>;
    {
        let s = Store::open(d.path(), opts()).unwrap();
        for i in 0..50 {
            s.chain_append("audit", 1000 + i, if i % 2 == 0 { Some(format!("T-{i}")) } else { None }, "core".into(), "task.created".into(), format!("{{\"n\":{i}}}")).unwrap();
        }
        assert!(s.chain_verify("audit").unwrap().ok);
        rows = s.chain_read("audit", 1, 100).unwrap();
        assert_eq!(rows.len(), 50);
        assert_eq!(s.chain_seq_at("audit", 1010).unwrap(), 11);
    }
    // a migration: the rows, imported into a second stream, keep their hashes
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.chain_len("audit").unwrap(), 50);
    for r in &rows {
        s.chain_import("copy", r.clone()).unwrap();
    }
    assert_eq!(s.chain_last("copy").unwrap(), s.chain_last("audit").unwrap());
    let mut bad = rows[0].clone();
    bad.seq = 51;
    bad.prev = rows[49].hash;
    assert!(s.chain_import("copy", bad).is_err()); // the hash covers seq
    assert!(s.chain_append("bad/name", 1, None, "a".into(), "k".into(), "null".into()).is_err());
    // pages from the middle, the end, past the end (one span read each)
    let seqs = |from, n| s.chain_read("audit", from, n).unwrap().iter().map(|r| r.seq).collect::<Vec<_>>();
    assert_eq!(seqs(4, 3), vec![4, 5, 6]);
    assert_eq!(seqs(49, 10), vec![49, 50]);
    assert!(seqs(51, 5).is_empty());
    assert_eq!(s.chain_read("audit", 20, 5).unwrap(), rows[19..24].to_vec());
}

#[test]
fn chain_tamper_is_found() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        for i in 0..5 {
            s.chain_append("audit", i, None, "core".into(), "k".into(), format!("{{\"v\":\"value-{i}\"}}")).unwrap();
        }
    }
    let p = d.path().join("chain-audit.log");
    let mut b = std::fs::read(&p).unwrap();
    let at = b.windows(7).position(|w| w == b"value-2").unwrap();
    b[at + 6] = b'9';
    // keep the frame checksum valid, so only the hash chain can see it
    let mut off = 0usize;
    while off < b.len() {
        let len = u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) as usize;
        if len == 0 {
            break; // the zeroed space after the log
        }
        let crc = crc32fast::hash(&b[off + 8..off + 8 + len]);
        b[off + 4..off + 8].copy_from_slice(&crc.to_le_bytes());
        off += 8 + len;
    }
    std::fs::write(&p, b).unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let v = s.chain_verify("audit").unwrap();
    assert!(!v.ok);
    assert_eq!(v.broken_at, Some(3));
}

#[test]
fn compaction_keeps_everything() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), Options { durability: Durability::Always, compact_bytes: 4096 }).unwrap();
        for i in 0..300u64 {
            let mut x = doc(&format!("{{\"i\":{i}}}"), &[("k", Val::Int((i % 7) as i64))], &format!("item number {i} of the test"));
            x.vector = Some(vec![i as f32, 1.0, 2.0, 3.0]);
            s.put("c", i, x).unwrap();
        }
        for i in 0..100u64 {
            s.delete("c", i * 3).unwrap();
        }
        s.counter_add(&[CounterItem { name: "n".into(), delta: 7, limit: None, expires_at: None }]).unwrap();
        assert!(s.stats().generation > 1);
    }
    let s = Store::open(d.path(), opts()).unwrap();
    let st = s.stats();
    assert_eq!(st.docs, 200);
    assert_eq!(st.vectors, 200);
    assert_eq!(s.counter_get("n"), 7);
    assert_eq!(s.list("c", "k", Some(Val::Int(1)), Some(Val::Int(1)), 1000, false).len(), s.ids("c").iter().filter(|i| *i % 7 == 1).count());
    let wals: Vec<_> = std::fs::read_dir(d.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("wal-")).collect();
    assert_eq!(wals.len(), 1);
}

#[test]
fn one_process_per_directory() {
    let d = tempfile::tempdir().unwrap();
    let _a = Store::open(d.path(), opts()).unwrap();
    match Store::open(d.path(), opts()) {
        Err(Error::Locked(_)) => {}
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("opened twice"),
    }
}

#[test]
fn closed_store_refuses() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path(), Options::default()).unwrap();
    s.cache_set("a", b"1", 0).unwrap();
    s.close().unwrap();
    assert_eq!(s.cache_set("a", b"1", 0), Err(Error::Closed));
    assert!(s.counter_add(&[CounterItem { name: "n".into(), delta: 1, limit: None, expires_at: None }]).is_err());
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.cache_get("a").unwrap(), b"1");
}

#[test]
fn damage_in_the_middle_is_refused() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        for i in 0..10 {
            s.cache_set(&format!("k{i}"), b"value", 0).unwrap();
        }
        s.sync().unwrap();
    }
    let p = d.path().join("wal-00000000.log");
    let mut b = std::fs::read(&p).unwrap();
    b[12] ^= 0xff; // inside the first frame, with frames after it
    std::fs::write(&p, b).unwrap();
    assert!(matches!(Store::open(d.path(), opts()), Err(Error::Corrupt(_))));
}

/// A writer killed with SIGKILL in the middle of durable writes: every counter add and chain row it was told
/// succeeded is there after reopening, and the chain verifies.
#[test]
fn crash_recovery_after_kill() {
    let d = tempfile::tempdir().unwrap();
    for round in 0..3 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("KURWA_CRASH_DIR", d.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let mut last = None;
        let mut lines = BufReader::new(out).lines();
        let mut n = 0;
        while let Some(Ok(l)) = lines.next() {
            if let Some(v) = l.strip_prefix("ack ") {
                last = Some(v.parse::<i64>().unwrap());
                n += 1;
                if n == 150 + round * 37 {
                    break;
                }
            }
        }
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        let _ = child.wait();
        let s = Store::open(d.path(), opts()).unwrap();
        let v = s.counter_get("acks");
        assert!(v >= last.unwrap(), "counter {v} lost an acknowledged add {}", last.unwrap());
        let ver = s.chain_verify("audit").unwrap();
        assert!(ver.ok, "{ver:?}");
        assert!(ver.rows as i64 + round as i64 >= last.unwrap(), "chain rows {} for ack {}", ver.rows, last.unwrap());
        // the records written by group commit may lose their last window, never their order
        let ids = s.ids("notes");
        if let Some(max) = ids.last() {
            assert_eq!(ids.len() as u64, *max + 1, "a hole in the records: {} of {}", ids.len(), max + 1);
        }
    }
}

#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("KURWA_CRASH_DIR") else { return };
    let s = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 64 << 10 }).unwrap();
    let mut next = s.ids("notes").last().map_or(0, |x| x + 1);
    loop {
        let r = s.counter_add(&[CounterItem { name: "acks".into(), delta: 1, limit: None, expires_at: None }]).unwrap();
        s.chain_append("audit", now_ms(), None, "test".into(), "ack".into(), format!("{{\"n\":{}}}", r.values[0])).unwrap();
        s.put("notes", next, doc("{}", &[("n", Val::Int(next as i64))], "a note written by the crash test")).unwrap();
        next += 1;
        println!("ack {}", r.values[0]);
    }
}

#[test]
fn given_terms_are_indexed_as_given_and_scored_like_fts5() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let t = |x: &str| format!("\u{1}{x}");
    // "the" and "deploys" stay as given: no stop words, no stemming
    s.put("c", 1, doc("{}", &[], &t("the deploy of the runner"))).unwrap();
    s.put("c", 2, doc("{}", &[], &t("deploys"))).unwrap();
    s.put("c", 3, doc("{}", &[], &t("the"))).unwrap();
    let ids = |q: &str| s.search("c", &Query { text: Some(t(q)), k: 10, ..Default::default() }).unwrap().iter().map(|h| h.id).collect::<Vec<_>>();
    assert_eq!(ids("deploys"), vec![2]);
    assert_eq!(ids("deploy"), vec![1]);
    // in 2 of 3 rows: FTS5's IDF is then 1e-6, still a match; the shorter row first
    assert_eq!(ids("the"), vec![3, 1]);
    assert_eq!(ids("deploy runner")[0], 1);
}
