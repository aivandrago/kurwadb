//! Composite indexes (ADR 0017 §3): equality on leading fields, a range on the next, ascending and descending, kept
//! in step with puts and deletes, rebuilt on open; checked against a filter-and-sort model.

use kurwa_core::*;
use proptest::prelude::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn s(v: &str) -> Val {
    Val::Str(v.into())
}

fn item(ws: &str, status: &str, updated: i64) -> DocIn {
    DocIn { body: b"{}".to_vec(), fields: vec![("ws".into(), s(ws)), ("status".into(), s(status)), ("updated".into(), Val::Int(updated))], ..Default::default() }
}

fn schema() -> Schema {
    Schema { version: 1, indexes: vec![Index { name: "open".into(), fields: vec!["ws".into(), "status".into(), "updated".into()] }], ..Default::default() }
}

#[test]
fn workspace_status_updated() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.put("w", 1, item("hs", "open", 100)).unwrap();
        st.put("w", 2, item("hs", "open", 300)).unwrap();
        st.schema_set("w", Some(schema())).unwrap(); // built from the records already there
        st.put("w", 3, item("hs", "done", 200)).unwrap();
        st.put("w", 4, item("ops", "open", 50)).unwrap();
        st.put("w", 5, item("hs", "open", 200)).unwrap();
        st.put("w", 6, DocIn { body: b"{}".to_vec(), fields: vec![("ws".into(), s("hs"))], ..Default::default() }).unwrap(); // not in the index
        let li = |p: &[Val], lo: Option<Val>, hi: Option<Val>, limit, desc| st.list_index("w", "open", p, lo, hi, limit, desc).unwrap();
        assert_eq!(li(&[s("hs"), s("open")], None, None, 10, false), vec![1, 5, 2]);
        assert_eq!(li(&[s("hs"), s("open")], None, None, 2, true), vec![2, 5], "newest first");
        assert_eq!(li(&[s("hs"), s("open")], Some(Val::Int(150)), None, 10, false), vec![5, 2]);
        assert_eq!(li(&[s("hs"), s("open")], Some(Val::Int(100)), Some(Val::Int(200)), 10, false), vec![1, 5]);
        assert_eq!(li(&[s("hs")], None, None, 10, false), vec![3, 1, 5, 2], "done before open, by updated");
        assert_eq!(li(&[s("hs")], Some(s("open")), Some(s("open")), 10, true), vec![2, 5, 1]);
        assert_eq!(li(&[], None, None, 10, false), vec![3, 1, 5, 2, 4]);
        // a moved record moves in the index; a deleted one leaves it
        st.put("w", 1, item("hs", "done", 400)).unwrap();
        st.delete("w", 2).unwrap();
        assert_eq!(li(&[s("hs"), s("open")], None, None, 10, false), vec![5]);
        assert_eq!(li(&[s("hs"), s("done")], None, None, 10, true), vec![1, 3]);
        assert!(st.list_index("w", "nope", &[], None, None, 10, false).is_err());
        assert!(st.list_index("w", "open", &[s("a"), s("b"), Val::Int(1)], Some(Val::Int(1)), None, 10, false).is_err());
        // several values of an index field: wrong input
        let mut two = item("hs", "open", 1);
        two.fields.push(("status".into(), s("done")));
        assert!(matches!(st.put("w", 9, two), Err(Error::Invalid(_))));
        st.compact().unwrap();
    }
    let st = Store::open(d.path(), never()).unwrap();
    assert_eq!(st.list_index("w", "open", &[s("hs"), s("done")], None, None, 10, true).unwrap(), vec![1, 3], "rebuilt on open");
}

#[derive(Debug, Clone)]
enum C {
    Put(u8, u8, u8, i8),
    Del(u8),
}

fn c_op() -> impl Strategy<Value = C> {
    prop_oneof![4 => (0u8..12, 0u8..3, 0u8..3, -5i8..5).prop_map(|(i, a, b, t)| C::Put(i, a, b, t)), 1 => (0u8..12).prop_map(C::Del)]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    /// Every query shape against a model that filters and sorts all records.
    #[test]
    fn composite_matches_a_model(ops in proptest::collection::vec(c_op(), 1..50), pa in 0u8..3, pb in 0u8..3, lo in proptest::option::of(-5i64..5), hi in proptest::option::of(-5i64..5), desc in any::<bool>(), limit in 1usize..15) {
        let d = tempfile::tempdir().unwrap();
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("c", Some(Schema { indexes: vec![Index { name: "x".into(), fields: vec!["a".into(), "b".into(), "t".into()] }], ..Default::default() })).unwrap();
        let mut m: std::collections::BTreeMap<u8, (u8, u8, i64)> = Default::default();
        for o in &ops {
            match o {
                C::Put(i, a, b, t) => {
                    st.put("c", *i as u64, DocIn { body: b"{}".to_vec(), fields: vec![("a".into(), Val::Int(*a as i64)), ("b".into(), s(&format!("b{b}"))), ("t".into(), Val::Int(*t as i64))], ..Default::default() }).unwrap();
                    m.insert(*i, (*a, *b, *t as i64));
                }
                C::Del(i) => {
                    st.delete("c", *i as u64).unwrap();
                    m.remove(i);
                }
            }
        }
        let run = |prefix: &[Val], lo: Option<Val>, hi: Option<Val>| st.list_index("c", "x", prefix, lo, hi, limit, desc).unwrap();
        let sorted = |mut v: Vec<(Vec<Val>, u64)>| {
            v.sort();
            if desc { v.reverse(); }
            v.into_iter().map(|(_, id)| id).take(limit).collect::<Vec<u64>>()
        };
        let all: Vec<(Vec<Val>, u64)> = m.iter().map(|(i, (a, b, t))| (vec![Val::Int(*a as i64), s(&format!("b{b}")), Val::Int(*t)], *i as u64)).collect();
        // (a, b) and a range on t
        let want = sorted(all.iter().filter(|(k, _)| k[0] == Val::Int(pa as i64) && k[1] == s(&format!("b{pb}")) && lo.is_none_or(|l| k[2] >= Val::Int(l)) && hi.is_none_or(|h| k[2] <= Val::Int(h))).cloned().collect());
        prop_assert_eq!(run(&[Val::Int(pa as i64), s(&format!("b{pb}"))], lo.map(Val::Int), hi.map(Val::Int)), want);
        // a alone
        let want = sorted(all.iter().filter(|(k, _)| k[0] == Val::Int(pa as i64)).cloned().collect());
        prop_assert_eq!(run(&[Val::Int(pa as i64)], None, None), want);
        // a range on the first field
        let want = sorted(all.iter().filter(|(k, _)| lo.is_none_or(|l| k[0] >= Val::Int(l)) && hi.is_none_or(|h| k[0] <= Val::Int(h))).cloned().collect());
        prop_assert_eq!(run(&[], lo.map(Val::Int), hi.map(Val::Int)), want);
    }
}
