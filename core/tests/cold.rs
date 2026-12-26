//! Record bodies on disk (ADR 0017 §5.1 need 1): `cold_bodies` collections keep their bodies in a memory-mapped
//! segment written at compaction; memory keeps their place.

use std::collections::HashMap;

use kurwa_core::readonly::ReadOptions;
use kurwa_core::*;
use proptest::prelude::*;

/// The delta bound is one for the process: tests that put cold bodies run one at a time.
static DELTA: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    DELTA.lock().unwrap_or_else(|e| e.into_inner())
}

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

fn cold_schema() -> Schema {
    Schema { version: 1, cold_bodies: true, indexes: vec![Index { name: "by_task".into(), fields: vec!["task".into(), "seq".into()] }], unique: vec![Unique { name: "ref".into(), fields: vec!["ref".into()], unless: None }], ..Default::default() }
}

fn rec(i: u64, body: &str) -> DocIn {
    DocIn { body: body.as_bytes().to_vec(), fields: vec![("task".into(), Val::Str(format!("t{}", i % 5).into())), ("seq".into(), Val::Int(i as i64)), ("ref".into(), Val::Int(i as i64))], ..Default::default() }
}

fn body(i: u64, v: u32) -> String {
    format!("{{\"seq\":{i},\"v\":{v},\"text\":\"{}\"}}", "é".repeat((i % 37) as usize * 10))
}

fn magic(d: &std::path::Path) -> String {
    String::from_utf8(std::fs::read(d.join("snapshot")).unwrap()[0..4].to_vec()).unwrap()
}

fn segs(d: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with("bodies-")).collect();
    v.sort();
    v
}

#[test]
fn bodies_move_to_the_segment_and_read_back() {
    let _one = one_at_a_time();
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.schema_set("ev", Some(cold_schema())).unwrap();
        s.put("plain", 1, DocIn { body: b"kept in memory".to_vec(), ..Default::default() }).unwrap();
        s.put_many("ev", (1..=500).map(|i| (i, rec(i, &body(i, 0)))).collect()).unwrap();
        assert!(s.stats().cold_ram_bytes > 0);
        assert_eq!(s.stats().cold_bytes, 0);
        s.compact().unwrap();
        let st = s.stats();
        assert_eq!(st.cold_ram_bytes, 0);
        assert!(st.cold_bytes > 500 * 10, "{st:?}");
        assert_eq!(magic(d.path()), "KWS4");
        assert_eq!(segs(d.path()), vec![format!("bodies-{:08}.seg", st.generation)]);
        // every read gives the body from the segment
        assert_eq!(s.get("ev", 7).unwrap().body, body(7, 0).as_bytes());
        assert_eq!(s.get_unique("ev", "ref", &[Val::Int(9)]).unwrap().unwrap().body, body(9, 0).as_bytes());
        let mut got = vec![];
        s.bodies_each("ev", &[3, 999, 4], |id, b| got.push((id, b.to_vec())));
        assert_eq!(got, vec![(3, body(3, 0).into_bytes()), (4, body(4, 0).into_bytes())]);
        let mut got = vec![];
        s.list_index_bodies("ev", "by_task", &[Val::Str("t1".into())], None, None, 3, false, |id, b| got.push((id, b.to_vec()))).unwrap();
        assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 6, 11]);
        assert_eq!(got[2].1, body(11, 0).as_bytes());
        // writes after the segment: in memory until the next compaction
        s.put("ev", 7, rec(7, &body(7, 1))).unwrap();
        assert!(s.delete("ev", 8).unwrap());
        s.put("ev", 501, rec(501, &body(501, 1))).unwrap();
        assert_eq!(s.get("ev", 7).unwrap().body, body(7, 1).as_bytes());
        assert!(s.get("ev", 8).is_none());
        assert!(s.stats().cold_ram_bytes > 0);
        s.sync().unwrap();
    }
    // reopen: the snapshot + segment, then the log (the delta)
    {
        let s = Store::open(d.path(), opts()).unwrap();
        assert_eq!(s.get("ev", 7).unwrap().body, body(7, 1).as_bytes());
        assert_eq!(s.get("ev", 6).unwrap().body, body(6, 0).as_bytes());
        assert_eq!(s.get("ev", 501).unwrap().body, body(501, 1).as_bytes());
        assert!(s.get("ev", 8).is_none());
        assert_eq!(s.get("plain", 1).unwrap().body, b"kept in memory");
        // a read-only open while the writer has it open sees the same bodies
        let (ro, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
        assert_eq!(ro.get("ev", 6).unwrap().body, body(6, 0).as_bytes());
        assert_eq!(ro.get("ev", 7).unwrap().body, body(7, 1).as_bytes());
        s.compact().unwrap();
        // the reader keeps its map of the old segment after the writer unlinked it
        assert_eq!(ro.get("ev", 6).unwrap().body, body(6, 0).as_bytes());
        assert_eq!(segs(d.path()).len(), 1);
        assert_eq!(s.count("ev"), 500);
    }
    // a cold collection made plain again: bodies back in memory, the snapshot is KWS3 and the segment goes
    {
        let s = Store::open(d.path(), opts()).unwrap();
        let mut sc = cold_schema();
        sc.cold_bodies = false;
        s.schema_set("ev", Some(sc)).unwrap();
        assert_eq!(s.get("ev", 6).unwrap().body, body(6, 0).as_bytes());
        s.compact().unwrap();
        assert_eq!(magic(d.path()), "KWS3");
        assert!(segs(d.path()).is_empty());
        assert_eq!(s.get("ev", 6).unwrap().body, body(6, 0).as_bytes());
        assert_eq!(s.stats().cold_bytes, 0);
    }
}

#[test]
fn a_damaged_or_missing_segment_is_refused() {
    let _one = one_at_a_time();
    let d = tempfile::tempdir().unwrap();
    let seg;
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.schema_set("ev", Some(cold_schema())).unwrap();
        s.put_many("ev", (1..=50).map(|i| (i, rec(i, &body(i, 0)))).collect()).unwrap();
        s.compact().unwrap();
        seg = d.path().join(format!("bodies-{:08}.seg", s.stats().generation));
    }
    let good = std::fs::read(&seg).unwrap();
    let mut bad = good.clone();
    let n = bad.len() / 2;
    bad[n] ^= 0x20;
    std::fs::write(&seg, &bad).unwrap();
    assert!(matches!(Store::open(d.path(), opts()), Err(Error::Corrupt(_))));
    std::fs::write(&seg, &good[..good.len() - 1]).unwrap();
    assert!(matches!(Store::open(d.path(), opts()), Err(Error::Corrupt(_))));
    std::fs::remove_file(&seg).unwrap();
    assert!(Store::open(d.path(), opts()).is_err());
    std::fs::write(&seg, &good).unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.get("ev", 50).unwrap().body, body(50, 0).as_bytes());
}

#[test]
fn a_store_without_cold_collections_keeps_its_format_and_bodies_in_memory_trigger_a_compaction() {
    let _one = one_at_a_time();
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    s.schema_set("plain", Some(Schema { version: 1, ..Default::default() })).unwrap();
    s.put("plain", 1, DocIn { body: b"x".to_vec(), ..Default::default() }).unwrap();
    s.compact().unwrap();
    assert_eq!(magic(d.path()), "KWS3");
    assert!(segs(d.path()).is_empty());
    // sealed values stay in memory: the two options together are refused
    assert!(s.schema_set("both", Some(Schema { sealed: true, cold_bodies: true, ..Default::default() })).is_err());
    // bodies written to a cold collection beyond the delta bound start a compaction by themselves
    set_cold_delta(64 << 10);
    s.schema_set("ev", Some(cold_schema())).unwrap();
    let g0 = s.stats().generation;
    s.put_many("ev", (1..=400).map(|i| (i, rec(i, &"z".repeat(400)))).collect()).unwrap();
    for i in 401..=420 {
        s.put("ev", i, rec(i, &"z".repeat(400))).unwrap();
    }
    let st = s.stats();
    assert!(st.generation > g0, "{st:?}");
    assert!(st.cold_ram_bytes <= 64 << 10, "{st:?}");
    assert_eq!(s.get("ev", 1).unwrap().body, "z".repeat(400).as_bytes());
    set_cold_delta(4 << 20);
}

#[derive(Debug, Clone)]
enum Step {
    Put(u64, u32),
    Del(u64),
    Compact,
    Reopen,
    Cold(bool),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0u64..60, 0u32..1000).prop_map(|(i, v)| Step::Put(i, v)),
        2 => (0u64..60).prop_map(Step::Del),
        1 => Just(Step::Compact),
        1 => Just(Step::Reopen),
        1 => any::<bool>().prop_map(Step::Cold),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]
    #[test]
    fn bodies_match_a_model_through_compaction_reopen_and_schema_changes(steps in prop::collection::vec(step(), 1..80)) {
        let _one = one_at_a_time();
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path(), opts()).unwrap();
        s.schema_set("ev", Some(cold_schema())).unwrap();
        let mut model: HashMap<u64, String> = HashMap::new();
        for st in steps {
            match st {
                Step::Put(i, v) => {
                    // the unique key `ref` = id: never taken by another record
                    let b = body(i, v);
                    s.put("ev", i, rec(i, &b)).unwrap();
                    model.insert(i, b);
                }
                Step::Del(i) => {
                    prop_assert_eq!(s.delete("ev", i).unwrap(), model.remove(&i).is_some());
                }
                Step::Compact => s.compact().unwrap(),
                Step::Reopen => {
                    drop(s);
                    s = Store::open(d.path(), opts()).unwrap();
                }
                Step::Cold(on) => {
                    let mut sc = cold_schema();
                    sc.cold_bodies = on;
                    s.schema_set("ev", Some(sc)).unwrap();
                }
            }
            for i in 0..60u64 {
                let got = s.get("ev", i).map(|x| String::from_utf8(x.body).unwrap());
                prop_assert_eq!(got.as_ref(), model.get(&i), "record {}", i);
            }
        }
        let ids: Vec<u64> = (0..60).collect();
        let mut n = 0;
        s.bodies_each("ev", &ids, |id, b| { assert_eq!(std::str::from_utf8(b).unwrap(), model[&id]); n += 1; });
        prop_assert_eq!(n, model.len());
        drop(s);
        let (ro, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
        for (i, b) in &model {
            prop_assert_eq!(ro.get("ev", *i).map(|x| x.body), Some(b.clone().into_bytes()));
        }
    }
}
