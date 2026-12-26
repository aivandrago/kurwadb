//! Reopen within memory (ADR 0016 §13): a compaction writes the snapshot as it encodes it, and an open reads it
//! mapped, front to back, releasing what it has read. The state after a compaction and a reopen is the state before,
//! for stores larger than one read step (8 MiB), with cold bodies, text, vectors, key sets and counters.

use kurwa_core::*;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 40 }
}

fn dump(s: &Store) -> String {
    let mut o = String::new();
    for c in ["hot", "cold"] {
        for id in s.ids(c) {
            let d = s.get(c, id).unwrap();
            o.push_str(&format!("{c} {id} v{} {} {:?} {:?}\n", d.version, d.body.len(), d.fields, d.text));
        }
        let hits = s.search(c, &Query { text: Some("disk alert 77".into()), k: 5, ..Default::default() }).unwrap();
        o.push_str(&format!("{c} search {:?}\n", hits.iter().map(|h| h.id).collect::<Vec<_>>()));
        let v: Vec<f32> = (0..16).map(|j| ((j * 7) % 5) as f32 - 2.0).collect();
        let hits = s.search(c, &Query { vector: Some(v), k: 5, ..Default::default() }).unwrap();
        o.push_str(&format!("{c} vector {:?}\n", hits.iter().map(|h| h.id).collect::<Vec<_>>()));
    }
    o.push_str(&format!("counter {} set {:?}\n", s.counter_get("c"), s.set_get("seen", b"k-17").map(|e| e.at)));
    let st = s.stats();
    o.push_str(&format!("docs {} vectors {} lsn {}\n", st.docs, st.vectors, st.lsn));
    o
}

#[test]
fn a_large_store_round_trips_through_compaction_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path(), opts()).unwrap();
    s.schema_set("cold", Some(Schema { version: 1, cold_bodies: true, ..Default::default() })).unwrap();
    let pad = "z".repeat(1500);
    for b in 0..12u64 {
        for c in ["hot", "cold"] {
            let docs = (0..500)
                .map(|i| {
                    let id = b * 500 + i;
                    let v: Vec<f32> = (0..16).map(|j| (((id + j) * 7) % 5) as f32 - 2.0).collect();
                    (id, DocIn { body: format!("{{\"id\":{id},\"p\":\"{pad}\"}}").into_bytes(), fields: vec![("g".into(), Val::Int((id % 9) as i64))], text: vec![(1.0, format!("disk alert {id} on node {}", id % 13))], vector: Some(v), ..Default::default() })
                })
                .collect();
            s.put_many(c, docs).unwrap();
        }
    }
    s.counter_add(&[CounterItem { name: "c".into(), delta: 42, limit: None, expires_at: None }]).unwrap();
    for k in 0..100 {
        s.set_mark("seen", format!("k-{k}").as_bytes(), 1000 + k, 0, 1000).unwrap();
    }
    let before = dump(&s);
    s.compact().unwrap();
    assert!(std::fs::metadata(d.path().join("snapshot")).unwrap().len() > 8 << 20, "the snapshot is larger than one read step");
    assert_eq!(before, dump(&s), "after the compaction");
    s.close().unwrap();
    let mut s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(before, dump(&s), "after a reopen");
    // writes after the snapshot replay from the log on the next open
    s.put_many("hot", vec![(99_999, DocIn { body: b"late".to_vec(), ..Default::default() })]).unwrap();
    let late = dump(&s);
    s.close().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(late, dump(&s), "after a reopen that replays the log");
}
