//! Opening a store read-only: no lock, no writes, a consistent picture while the writer goes on.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kurwa_core::readonly::ReadOptions;
use kurwa_core::*;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

fn doc(body: &str, ws: &str, text: &str) -> DocIn {
    DocIn { body: body.as_bytes().to_vec(), fields: vec![("ws".into(), Val::Str(ws.into()))], text: vec![(1.0, text.to_string())], ..Default::default() }
}

/// Every file of the directory with its bytes.
fn files(d: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(d).unwrap().flatten().map(|e| (e.file_name().to_string_lossy().to_string(), std::fs::read(e.path()).unwrap())).collect()
}

#[test]
fn reads_while_the_writer_has_it_open_and_changes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let w = Store::open(d.path(), opts()).unwrap();
    w.put("facts:hs", 1, doc("{\"a\":1}", "hs", "deploy the api with helm")).unwrap();
    w.put("facts:hs", 2, doc("{\"a\":2}", "hs", "the web runs on nginx")).unwrap();
    w.cache_set("meta:hs:mode", b"vectors-2", 0).unwrap();
    w.counter_add(&[CounterItem { name: "spend:day:1".into(), delta: 5, limit: None, expires_at: None }]).unwrap();
    w.chain_append("audit", 100, None, "dop".into(), "fact.add".into(), "{\"id\":1}".into()).unwrap();
    w.compact().unwrap();
    w.put("facts:hs", 2, doc("{\"a\":22}", "hs", "the web runs on caddy")).unwrap();
    w.put("facts:hs", 3, doc("{\"a\":3}", "ops", "logs are in loki")).unwrap();
    assert!(w.delete("facts:hs", 1).unwrap());
    w.sync().unwrap();
    let before = files(d.path());

    let (r, rep) = Store::open_read_only(d.path(), ReadOptions { history: true, ..Default::default() }).unwrap();
    assert!(r.is_read_only());
    assert_eq!(rep.generation, 1);
    assert_eq!(rep.wal_frames, 3);
    let lc = &rep.log["facts:hs"];
    assert_eq!((lc.puts, lc.overwrites, lc.deletes), (2, 1, 1));
    assert_eq!(r.ids("facts:hs"), vec![2, 3]);
    assert_eq!(r.get("facts:hs", 2).unwrap().body, b"{\"a\":22}");
    assert_eq!(r.cache_get("meta:hs:mode").unwrap(), b"vectors-2");
    assert_eq!(r.counter_get("spend:day:1"), 5);
    assert_eq!(r.chain_len("audit").unwrap(), 1);
    assert!(r.chain_verify("audit").unwrap().ok);
    let hits = r.search("facts:hs", &Query { text: Some("caddy".into()), k: 3, ..Default::default() }).unwrap();
    assert_eq!(hits[0].id, 2);
    // the versions of record 2: the snapshot's, then the log's
    let h = &rep.history[&("facts:hs".to_string(), 2)];
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].frame, None);
    assert_eq!(h[0].doc.as_ref().unwrap().body, b"{\"a\":2}");
    assert_eq!(h[1].doc.as_ref().unwrap().body, b"{\"a\":22}");
    let h1 = &rep.history[&("facts:hs".to_string(), 1)];
    assert!(h1.last().unwrap().doc.is_none(), "record 1 ends deleted");
    // introspection
    let info = r.collection_info("facts:hs").unwrap();
    assert_eq!((info.records, info.text_docs, info.index_entries), (2, 2, 2));
    assert!(info.snapshot_record_bytes > 0 && info.snapshot_text_index_bytes > 0);
    assert_eq!(r.field_values("facts:hs", "ws"), vec![(Val::Str("hs".into()), 1), (Val::Str("ops".into()), 1)]);
    assert_eq!(r.cache_entries("meta:", None, 10, false).len(), 1);
    assert_eq!(r.counters().len(), 1);
    assert_eq!(r.chains()[0].rows, 1);

    // every write is refused, and nothing on disk changed
    assert!(r.put("facts:hs", 9, doc("{}", "hs", "x")).is_err());
    assert!(r.cache_set("k", b"v", 0).is_err());
    assert!(r.counter_add(&[CounterItem { name: "c".into(), delta: 1, limit: None, expires_at: None }]).is_err());
    assert!(r.chain_append("audit", 1, None, "a".into(), "k".into(), "null".into()).is_err());
    assert!(r.chain_len("other").is_err(), "an unknown chain is not created");
    assert!(r.compact().is_err());
    assert!(r.sync().is_err());
    drop(r);
    assert_eq!(files(d.path()), before, "a read-only open writes nothing");

    // the writer still holds its lock and goes on writing
    assert!(matches!(Store::open(d.path(), opts()), Err(Error::Locked(_))));
    w.put("facts:hs", 4, doc("{\"a\":4}", "hs", "four")).unwrap();
    w.sync().unwrap();
    let (r2, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
    assert_eq!(r2.ids("facts:hs"), vec![2, 3, 4]);
}

#[test]
fn a_write_in_flight_ends_the_log_and_is_left_alone() {
    let d = tempfile::tempdir().unwrap();
    {
        let w = Store::open(d.path(), opts()).unwrap();
        w.put("c", 1, doc("{\"a\":1}", "hs", "one")).unwrap();
        w.sync().unwrap();
    }
    // a frame header that promises more than is there: what a reader may see while a write is half done
    let wal = d.path().join("wal-00000000.log");
    let b = std::fs::read(&wal).unwrap();
    let end = {
        // the end of the last whole frame: the first zero header
        let mut p = 0usize;
        while p + 8 <= b.len() {
            let len = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
            if len == 0 {
                break;
            }
            p += 8 + len;
        }
        p
    };
    let mut torn = b.clone();
    torn[end..end + 4].copy_from_slice(&(100u32).to_le_bytes());
    torn[end + 4..end + 12].copy_from_slice(&[7u8; 8]);
    std::fs::write(&wal, &torn).unwrap();
    let (r, rep) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
    assert_eq!(r.ids("c"), vec![1]);
    assert!(rep.wal_tail_bytes > 0);
    drop(r);
    assert_eq!(std::fs::read(&wal).unwrap(), torn, "the reader does not cut the tail");
}

#[test]
fn damage_is_reported_not_skipped() {
    let d = tempfile::tempdir().unwrap();
    {
        let w = Store::open(d.path(), opts()).unwrap();
        w.put("c", 1, doc("{\"a\":1}", "hs", "one")).unwrap();
        w.compact().unwrap();
    }
    let sp = d.path().join("snapshot");
    let mut b = std::fs::read(&sp).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0xff;
    std::fs::write(&sp, &b).unwrap();
    assert!(matches!(Store::open_read_only(d.path(), ReadOptions { retries: 2, ..Default::default() }), Err(Error::Corrupt(_))));
    assert!(matches!(Store::open_read_only(d.path().join("missing"), ReadOptions::default()), Err(Error::Io(_))));
}

/// A writer that keeps writing pairs of records (so a consistent state always has an even count) and compacting
/// often; readers open it over and over meanwhile. Every open succeeds, sees an even count that never goes back, and
/// the writer's store opens cleanly afterwards with everything in it.
#[test]
fn readers_never_see_a_half_state_while_the_writer_compacts() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let dir = dir.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let w = Store::open(&dir, Options { durability: Durability::Never, compact_bytes: 4 << 10 }).unwrap();
            let mut id = 0u64;
            while !stop.load(Ordering::Relaxed) && id < 4000 {
                w.put_many("pairs", vec![(id, doc("{\"x\":1}", "hs", "alpha beta")), (id + 1, doc("{\"x\":2}", "hs", "gamma delta"))]).unwrap();
                w.chain_append("audit", id as i64, None, "w".into(), "pair".into(), "null".into()).unwrap();
                id += 2;
            }
            id
        })
    };
    let mut last = 0usize;
    let mut opens = 0;
    while !writer.is_finished() || opens < 20 {
        let (r, _) = Store::open_read_only(&dir, ReadOptions::default()).unwrap();
        let n = r.count("pairs");
        assert_eq!(n % 2, 0, "a put_many is seen whole or not at all");
        assert!(n >= last, "the picture never goes back ({n} after {last})");
        assert!(r.chain_verify("audit").map(|v| v.ok).unwrap_or(true));
        last = n;
        opens += 1;
        if opens > 2000 {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let written = writer.join().unwrap();
    let s = Store::open(&dir, opts()).unwrap();
    assert_eq!(s.count("pairs") as u64, written);
    assert!(s.chain_verify("audit").unwrap().ok);
    assert!(opens >= 20);
}
