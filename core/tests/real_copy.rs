//! A check on a **copy** of a real store directory (never the live one), run by hand:
//!
//! ```text
//! KURWA_REAL_COPY=<copy dir> KURWA_REAL_STEP=<step> cargo test --release -p kurwa-core --test real_copy -- --ignored --nocapture
//! ```
//!
//! Steps: `digest` prints a SHA-256 over everything a read-only open sees (records with bodies, fields, text and
//! vectors; cache entries; counters; chain heads and rows) and the snapshot format; `plain` opens the copy for writing,
//! compacts and closes it, as a build that uses no phase-3 feature would; `upgrade` runs one transaction in a scratch
//! collection, compacts and closes. The digest leaves the scratch collection out, so it is the same before and after
//! both steps, and it uses only calls that older builds have too: the same file built from an older tree gives the
//! digest that build sees, to compare.

use kurwa_core::*;
use sha2::{Digest, Sha256};

const SCRATCH: &str = "p3.scratch";

fn digest(dir: &str) -> (String, String, String) {
    let (s, _) = Store::open_read_only(dir, Default::default()).expect("open read-only");
    let mut h = Sha256::new();
    let mut counts = Vec::new();
    for c in s.collections().into_iter().filter(|c| c != SCRATCH) {
        h.update(format!("coll {c}\n"));
        let mut after = None;
        let mut n = 0u64;
        loop {
            let ids = s.ids_after(&c, after, 1000);
            if ids.is_empty() {
                break;
            }
            for id in &ids {
                let d = s.get(&c, *id).unwrap();
                h.update(id.to_le_bytes());
                h.update(&d.body);
                for (f, v) in &d.fields {
                    h.update(format!("{f}={v:?};"));
                }
                for (w, t) in &d.text {
                    h.update(format!("{w}:{t};"));
                }
                if let Some(v) = s.vector_of(&c, *id) {
                    for x in v {
                        h.update(x.to_le_bytes());
                    }
                }
                n += 1;
            }
            after = ids.last().copied();
        }
        counts.push(format!("{c}={n}"));
    }
    let cache = s.cache_entries("", None, usize::MAX, false);
    for e in &cache {
        h.update(format!("cache {} {}\n", e.key, e.expires_at));
        h.update(s.cache_raw(&e.key).unwrap().0);
    }
    counts.push(format!("cache={}", cache.len()));
    let counters = s.counters();
    for c in &counters {
        h.update(format!("counter {} {} {}\n", c.name, c.value, c.expires_at));
    }
    counts.push(format!("counters={}", counters.len()));
    for ch in s.chains() {
        h.update(format!("chain {} {} {}\n", ch.name, ch.rows, chain::hex(&ch.head)));
        let v = s.chain_verify(&ch.name).unwrap();
        assert!(v.ok, "chain {} does not verify: {v:?}", ch.name);
        let mut from = 1;
        while from <= ch.rows {
            for r in s.chain_read(&ch.name, from, 4096).unwrap() {
                h.update(r.hash);
            }
            from += 4096;
        }
        counts.push(format!("chain {}={}", ch.name, ch.rows));
    }
    let magic = std::fs::read(std::path::Path::new(dir).join("snapshot")).map(|b| String::from_utf8_lossy(&b[0..4]).into_owned()).unwrap_or_else(|_| "none".into());
    (h.finalize().iter().map(|b| format!("{b:02x}")).collect(), counts.join(" "), magic)
}

#[test]
#[ignore]
fn real_copy() {
    let dir = std::env::var("KURWA_REAL_COPY").expect("KURWA_REAL_COPY: a copy of a store directory");
    let step = std::env::var("KURWA_REAL_STEP").unwrap_or_else(|_| "digest".into());
    match step.as_str() {
        "digest" => {}
        "plain" => {
            let mut s = Store::open(&dir, Options::default()).expect("open");
            s.compact().unwrap();
            s.close().unwrap();
        }
        "upgrade" => {
            let mut s = Store::open(&dir, Options::default()).expect("open");
            upgrade(&s);
            s.compact().unwrap();
            s.close().unwrap();
            let s = Store::open(&dir, Options::default()).expect("open after the upgrade");
            assert!(s.get(SCRATCH, 1).is_some());
        }
        x => panic!("unknown step {x}"),
    }
    let (d, counts, magic) = digest(&dir);
    println!("REAL step={step} format={magic} digest={d} {counts}");
}

#[cfg(not(kurwa_old))]
fn upgrade(s: &Store) {
    let r = s
        .txn(vec![TxnOp::Put { coll: SCRATCH.into(), id: TxnId::Id(1), doc: DocIn { body: b"{}".to_vec(), ..Default::default() } }], &[Cond::Absent { coll: SCRATCH.into(), id: 1 }])
        .unwrap();
    assert!(r.ok);
    assert!(s.stats().v3);
}

#[cfg(kurwa_old)]
fn upgrade(_: &Store) {
    panic!("an older build has no transactions");
}
