//! Unique keys (ADR 0017 §3): never two live records with one key — in one transaction, across transactions, from
//! many threads at once (checked against a sequential model in commit order), across reopen and compaction.

use kurwa_core::*;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn doc(fields: &[(&str, Val)]) -> DocIn {
    DocIn { body: b"{}".to_vec(), fields: fields.iter().map(|(n, v)| ((*n).into(), v.clone())).collect(), ..Default::default() }
}

fn s(v: &str) -> Val {
    Val::Str(v.into())
}

fn put(coll: &str, id: u64, d: DocIn) -> TxnOp {
    TxnOp::Put { coll: coll.into(), id: TxnId::Id(id), doc: d }
}

fn once_schema() -> Schema {
    Schema { version: 1, unique: vec![Unique { name: "once".into(), fields: vec!["ws".into(), "once".into()], unless: None }], ..Default::default() }
}

#[test]
fn unique_keys_in_puts_and_transactions() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("people.decisions", Some(once_schema())).unwrap();
        st.put("people.decisions", 1, doc(&[("ws", s("hs")), ("once", s("q-1"))])).unwrap();
        // another workspace, the same once: a different key
        st.put("people.decisions", 2, doc(&[("ws", s("ops")), ("once", s("q-1"))])).unwrap();
        // no once at all: not in the key
        st.put("people.decisions", 3, doc(&[("ws", s("hs"))])).unwrap();
        st.put("people.decisions", 4, doc(&[("ws", s("hs"))])).unwrap();
        match st.put("people.decisions", 5, doc(&[("ws", s("hs")), ("once", s("q-1"))])) {
            Err(Error::Conflict(m)) => assert!(m.contains("record 1"), "{m}"),
            x => panic!("{x:?}"),
        }
        assert!(st.get("people.decisions", 5).is_none());
        // a put_many with a conflict writes none of its records
        assert!(st.put_many("people.decisions", vec![(6, doc(&[("ws", s("hs")), ("once", s("q-6"))])), (7, doc(&[("ws", s("hs")), ("once", s("q-6"))]))]).is_err());
        assert!(st.get("people.decisions", 6).is_none());
        // the record itself may be written again with its key
        st.put("people.decisions", 1, doc(&[("ws", s("hs")), ("once", s("q-1")), ("status", s("answered"))])).unwrap();
        assert_eq!(st.get_unique("people.decisions", "once", &[s("hs"), s("q-1")]).unwrap().unwrap().id, 1);
        assert!(st.get_unique("people.decisions", "once", &[s("hs"), s("nope")]).unwrap().is_none());
        assert!(st.get_unique("people.decisions", "nope", &[s("hs")]).is_err());
        // within one transaction: free the key, then take it with another record
        let r = st.txn(vec![TxnOp::Delete { coll: "people.decisions".into(), id: 1 }, put("people.decisions", 8, doc(&[("ws", s("hs")), ("once", s("q-1"))]))], &[]).unwrap();
        assert!(r.ok, "{r:?}");
        // two records with one key in one transaction
        let r = st.txn(vec![put("people.decisions", 9, doc(&[("ws", s("hs")), ("once", s("q-9"))])), put("people.decisions", 10, doc(&[("ws", s("hs")), ("once", s("q-9"))]))], &[]).unwrap();
        assert!(!r.ok);
        assert_eq!(r.failed.as_ref().unwrap().kind, FailKind::Unique);
        assert_eq!(r.failed.unwrap().index, 1);
        assert!(st.get("people.decisions", 9).is_none());
        // a record moved to another key frees its old one in the same transaction
        let r = st.txn(vec![put("people.decisions", 8, doc(&[("ws", s("hs")), ("once", s("q-8"))])), put("people.decisions", 11, doc(&[("ws", s("hs")), ("once", s("q-1"))]))], &[]).unwrap();
        assert!(r.ok);
        // several values of a key field: wrong input
        assert!(matches!(st.put("people.decisions", 12, doc(&[("ws", s("hs")), ("once", s("a")), ("once", s("b"))])), Err(Error::Invalid(_))));
        st.compact().unwrap();
    }
    let st = Store::open(d.path(), never()).unwrap();
    assert_eq!(st.schema("people.decisions").unwrap(), once_schema());
    assert_eq!(st.get_unique("people.decisions", "once", &[s("hs"), s("q-1")]).unwrap().unwrap().id, 11);
    assert!(st.put("people.decisions", 13, doc(&[("ws", s("hs")), ("once", s("q-8"))])).is_err(), "the index is rebuilt on open");
}

#[test]
fn partial_keys_and_schema_checks() {
    let d = tempfile::tempdir().unwrap();
    let st = Store::open(d.path(), never()).unwrap();
    // chat_about: one open context per (ws, by), any number of closed ones
    let about = Schema { version: 1, unique: vec![Unique { name: "about".into(), fields: vec!["ws".into(), "by".into()], unless: Some(("context".into(), s("closed"))) }], ..Default::default() };
    st.put("chat.about", 1, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("open"))])).unwrap();
    st.put("chat.about", 2, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("open"))])).unwrap();
    // the records there break the key: the schema is refused, nothing changes
    assert!(matches!(st.schema_set("chat.about", Some(about.clone())), Err(Error::Conflict(_))));
    assert!(st.schema("chat.about").is_none());
    st.put("chat.about", 2, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("closed"))])).unwrap();
    st.schema_set("chat.about", Some(about.clone())).unwrap();
    st.put("chat.about", 3, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("closed"))])).unwrap();
    assert!(st.put("chat.about", 4, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("open"))])).is_err());
    // closing the open one frees the key
    st.txn(vec![put("chat.about", 1, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("closed"))])), put("chat.about", 4, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("open"))]))], &[]).unwrap();
    assert_eq!(st.get_unique("chat.about", "about", &[s("hs"), s("ann")]).unwrap().unwrap().id, 4);
    // a schema in a transaction: before the writes to its collection, and only once
    assert!(st.txn(vec![put("c", 1, doc(&[])), TxnOp::Schema { coll: "c".into(), schema: Some(once_schema()) }], &[]).is_err());
    let r = st.txn(vec![TxnOp::Schema { coll: "c".into(), schema: Some(once_schema()) }, put("c", 1, doc(&[("ws", s("a")), ("once", s("x"))])), put("c", 2, doc(&[("ws", s("a")), ("once", s("x"))]))], &[]).unwrap();
    assert!(!r.ok, "the new key holds for the writes after it");
    assert!(st.schema("c").is_none(), "nothing of a refused transaction");
    // two keys of one name
    assert!(st.schema_set("c", Some(Schema { version: 1, unique: vec![once_schema().unique[0].clone(), once_schema().unique[0].clone()], ..Default::default() })).is_err());
    // removing the schema removes the key
    st.schema_set("chat.about", None).unwrap();
    st.put("chat.about", 5, doc(&[("ws", s("hs")), ("by", s("ann")), ("context", s("open"))])).unwrap();
    // dropping a collection's records keeps its schema
    st.schema_set("d", Some(once_schema())).unwrap();
    st.put("d", 1, doc(&[("ws", s("a")), ("once", s("x"))])).unwrap();
    st.drop_collection("d").unwrap();
    assert!(st.schema("d").is_some());
    st.put("d", 2, doc(&[("ws", s("a")), ("once", s("x"))])).unwrap();
    assert!(st.put("d", 3, doc(&[("ws", s("a")), ("once", s("x"))])).is_err());
}

#[derive(Debug, Clone)]
enum U {
    Put(u8, Option<u8>),
    Del(u8),
}

fn u_op() -> impl Strategy<Value = U> {
    prop_oneof![(0u8..8, proptest::option::of(0u8..4)).prop_map(|(i, k)| U::Put(i, k)), (0u8..8).prop_map(U::Del)]
}

/// The model: id → key. A transaction commits when, applied in order, no key ends up on two ids at any step.
fn model(m: &BTreeMap<u8, Option<u8>>, ops: &[U]) -> Option<BTreeMap<u8, Option<u8>>> {
    let mut n = m.clone();
    for o in ops {
        match o {
            U::Put(i, k) => {
                if let Some(k) = k {
                    if n.iter().any(|(j, kk)| j != i && *kk == Some(*k)) {
                        return None;
                    }
                }
                n.insert(*i, *k);
            }
            U::Del(i) => {
                n.remove(i);
            }
        }
    }
    Some(n)
}

fn ops_of(ops: &[U]) -> Vec<TxnOp> {
    ops.iter()
        .map(|o| match o {
            U::Put(i, k) => {
                let mut f = vec![("ws", s("w"))];
                if let Some(k) = k {
                    f.push(("k", Val::Int(*k as i64)));
                }
                put("u", *i as u64, doc(&f))
            }
            U::Del(i) => TxnOp::Delete { coll: "u".into(), id: *i as u64 },
        })
        .collect()
}

fn key_schema() -> Schema {
    Schema { version: 1, unique: vec![Unique { name: "k".into(), fields: vec!["ws".into(), "k".into()], unless: None }], ..Default::default() }
}

fn no_duplicates(st: &Store) -> Result<(), TestCaseError> {
    let mut seen = std::collections::HashSet::new();
    for id in st.ids("u") {
        let d = st.get("u", id).unwrap();
        if let Some((_, k)) = d.fields.iter().find(|(n, _)| &**n == "k") {
            prop_assert!(seen.insert(k.clone()), "key {k:?} twice");
            prop_assert_eq!(st.get_unique("u", "k", &[s("w"), k.clone()]).unwrap().unwrap().id, id);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    /// Random transactions against the model, through a compaction and a reopen.
    #[test]
    fn unique_matches_a_model(txns in proptest::collection::vec(proptest::collection::vec(u_op(), 1..5), 1..40)) {
        let d = tempfile::tempdir().unwrap();
        let mut m = BTreeMap::new();
        {
            let st = Store::open(d.path(), never()).unwrap();
            st.schema_set("u", Some(key_schema())).unwrap();
            for (i, ops) in txns.iter().enumerate() {
                let want = model(&m, ops);
                let r = st.txn(ops_of(ops), &[]).unwrap();
                prop_assert_eq!(r.ok, want.is_some(), "transaction {} {:?}", i, ops);
                if let Some(n) = want { m = n; }
                no_duplicates(&st)?;
                if i == txns.len() / 2 { st.compact().unwrap(); }
            }
        }
        let st = Store::open(d.path(), never()).unwrap();
        prop_assert_eq!(st.ids("u"), m.keys().map(|i| *i as u64).collect::<Vec<_>>());
        no_duplicates(&st)?;
    }
}

/// Model check of concurrent transactions: 8 threads race random transactions on a small key space. Every committed
/// transaction has its place in the write sequence; replayed one by one in that order on the sequential model, each
/// must commit, and every refused one must be refused by the model in the state of the sequence it saw. Then no key
/// is on two records.
#[test]
fn unique_under_concurrent_transactions_is_linearizable() {
    for seed in 0..6u64 {
        let d = tempfile::tempdir().unwrap();
        let st = Arc::new(Store::open(d.path(), never()).unwrap());
        st.schema_set("u", Some(key_schema())).unwrap();
        let base = st.stats().lsn;
        let log: Arc<Mutex<Vec<(u64, bool, Vec<U>)>>> = Arc::new(Mutex::new(vec![]));
        std::thread::scope(|sc| {
            for t in 0..8u64 {
                let st = st.clone();
                let log = log.clone();
                sc.spawn(move || {
                    let mut x = seed * 1_000_003 + t * 7919 + 1;
                    let mut rnd = |n: u64| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x % n
                    };
                    for _ in 0..300 {
                        let n = 1 + rnd(3) as usize;
                        let ops: Vec<U> = (0..n).map(|_| if rnd(4) == 0 { U::Del(rnd(8) as u8) } else { U::Put(rnd(8) as u8, if rnd(5) == 0 { None } else { Some(rnd(4) as u8) }) }).collect();
                        let r = st.txn(ops_of(&ops), &[]).unwrap();
                        log.lock().unwrap().push((r.lsn, r.ok, ops));
                    }
                });
            }
        });
        let mut log = Arc::try_unwrap(log).unwrap().into_inner().unwrap();
        // committed ones at their sequence; a refused one saw the state after the sequence it reports, so it comes
        // after the commit of that sequence
        log.sort_by_key(|(lsn, ok, _)| (*lsn, !*ok));
        let mut m = BTreeMap::new();
        let mut at = base;
        let mut committed = 0;
        for (lsn, ok, ops) in &log {
            if *ok {
                let want = model(&m, ops);
                assert!(want.is_some(), "seed {seed}: committed at {lsn} but the model refuses {ops:?}");
                // a transaction that changed nothing (deletes of absent records only) logs no frame
                if *lsn > at {
                    assert_eq!(*lsn, at + 1, "seed {seed}: a gap in the write sequence");
                    at = *lsn;
                }
                m = want.unwrap();
                committed += 1;
            } else {
                assert_eq!(*lsn, at, "seed {seed}: refused at {lsn}, the sequence is at {at}");
                assert!(model(&m, ops).is_none(), "seed {seed}: refused at {lsn} but the model commits {ops:?}");
            }
        }
        assert!(committed > 100, "seed {seed}: only {committed} committed");
        let ids: Vec<u64> = m.keys().map(|i| *i as u64).collect();
        assert_eq!(st.ids("u"), ids);
        for (i, k) in &m {
            let f = st.get("u", *i as u64).unwrap().fields;
            assert_eq!(f.iter().find(|(n, _)| &**n == "k").map(|(_, v)| v.clone()), k.map(|k| Val::Int(k as i64)));
        }
    }
}
