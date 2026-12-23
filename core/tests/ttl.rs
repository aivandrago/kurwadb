//! Record TTL (ADR 0017 §3): an expired record is invisible to every read at once, frees its unique keys, is not
//! carried into a snapshot, and needs no timer (the clock is read at read time).
//!
//! These tests move the store's clock (`set_clock`), which is global to the process: they run one at a time.

use kurwa_core::*;
use proptest::prelude::*;
use std::sync::Mutex;

static CLOCK: Mutex<()> = Mutex::new(());
const T0: i64 = 1_800_000_000_000;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn doc(fields: &[(&str, Val)], text: &str, expires_at: i64) -> DocIn {
    DocIn {
        body: b"{}".to_vec(),
        fields: fields.iter().map(|(n, v)| (n.to_string(), v.clone())).collect(),
        text: if text.is_empty() { vec![] } else { vec![(1.0, text.into())] },
        expires_at,
        ..Default::default()
    }
}

fn s(v: &str) -> Val {
    Val::Str(v.into())
}

#[test]
fn expired_records_are_invisible_everywhere() {
    let _g = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_clock(T0);
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        // seen: (source, id) once, kept a day
        st.schema_set("fx.seen", Some(Schema { version: 1, unique: vec![Unique { name: "key".into(), fields: vec!["key".into()], unless: None }], ttl_ms: 86_400_000, ..Default::default() })).unwrap();
        st.put("fx.seen", 1, doc(&[("key", s("gitea\u{0}42"))], "", 0)).unwrap();
        assert_eq!(st.get("fx.seen", 1).unwrap().expires_at, T0 + 86_400_000, "the schema's retention");
        st.put("c", 1, doc(&[("k", s("a"))], "restart the runner", T0 + 1000)).unwrap();
        st.put("c", 2, doc(&[("k", s("a"))], "restart the runner", 0)).unwrap();
        assert_eq!(st.count("c"), 2);
        assert!(st.stats().v3, "an expiring record needs the format that keeps expiries");
        // inserting the same event again while it is live: refused
        assert!(matches!(st.put("fx.seen", 2, doc(&[("key", s("gitea\u{0}42"))], "", 0)), Err(Error::Conflict(_))));

        set_clock(T0 + 1000);
        assert!(st.get("c", 1).is_none(), "expired at its expiry");
        assert_eq!(st.count("c"), 1);
        assert_eq!(st.ids("c"), vec![2]);
        assert_eq!(st.list("c", "k", Some(s("a")), Some(s("a")), 10, false), vec![2]);
        assert_eq!(st.list("c", "k", None, None, 10, true), vec![2]);
        assert_eq!(st.search("c", &Query { text: Some("runner".into()), k: 5, ..Default::default() }).unwrap().iter().map(|h| h.id).collect::<Vec<_>>(), vec![2]);
        assert!(!st.txn(vec![], &[Cond::Exists { coll: "c".into(), id: 1 }]).unwrap().ok);
        assert!(st.txn(vec![], &[Cond::Absent { coll: "c".into(), id: 1 }]).unwrap().ok);

        set_clock(T0 + 86_400_000);
        assert!(st.get_unique("fx.seen", "key", &[s("gitea\u{0}42")]).unwrap().is_none());
        // after expiry the key is free again: the same event is new
        st.put("fx.seen", 2, doc(&[("key", s("gitea\u{0}42"))], "", 0)).unwrap();
        assert_eq!(st.get_unique("fx.seen", "key", &[s("gitea\u{0}42")]).unwrap().unwrap().id, 2);
        // the expired holder going away later does not take the key from the new one
        st.compact().unwrap();
        assert_eq!(st.get_unique("fx.seen", "key", &[s("gitea\u{0}42")]).unwrap().unwrap().id, 2);
        assert!(st.put("fx.seen", 3, doc(&[("key", s("gitea\u{0}42"))], "", 0)).is_err());
        assert_eq!(st.stats().docs, 2, "the compaction removed the expired records");
        // a record put again without an expiry stops expiring
        st.put("c", 2, doc(&[("k", s("a"))], "", T0 + 86_400_000 + 5)).unwrap();
        st.put("c", 2, doc(&[("k", s("a"))], "", 0)).unwrap();
    }
    set_clock(T0 + 86_400_000 + 10);
    {
        let st = Store::open(d.path(), never()).unwrap();
        assert!(st.get("c", 2).is_some());
        assert_eq!(st.get("fx.seen", 2).unwrap().expires_at, T0 + 2 * 86_400_000, "expiry kept across reopen");
        st.compact().unwrap();
    }
    set_clock(T0 + 3 * 86_400_000);
    let st = Store::open(d.path(), never()).unwrap();
    assert_eq!(st.count("fx.seen"), 0);
    assert!(st.ids("fx.seen").is_empty());
    let (ro, _) = Store::open_read_only(d.path(), Default::default()).unwrap();
    assert!(ro.ids_after("fx.seen", None, 10).is_empty());
    drop(ro);
    set_clock(0);
}

#[test]
fn expiry_and_plain_writes_keep_the_old_format_until_used() {
    let _g = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_clock(0);
    let d = tempfile::tempdir().unwrap();
    let st = Store::open(d.path(), never()).unwrap();
    st.put("c", 1, doc(&[], "", 0)).unwrap();
    st.compact().unwrap();
    assert_eq!(&std::fs::read(d.path().join("snapshot")).unwrap()[0..4], b"KWS2");
    assert!(st.put("c", 2, doc(&[], "", -5)).is_err());
}

#[derive(Debug, Clone)]
enum T {
    Put(u8, u8),
    Del(u8),
    Tick(u8),
    Compact,
    Reopen,
}

fn t_op() -> impl Strategy<Value = T> {
    prop_oneof![4 => (0u8..10, 0u8..6).prop_map(|(i, e)| T::Put(i, e)), 1 => (0u8..10).prop_map(T::Del), 2 => (0u8..4).prop_map(T::Tick), 1 => Just(T::Compact), 1 => Just(T::Reopen)]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Puts with expiries (0: never, else a few ticks ahead), deletes, the clock moving, compactions and reopens:
    /// what every read shows is the model's live records.
    #[test]
    fn ttl_matches_a_model(ops in proptest::collection::vec(t_op(), 1..60)) {
        let _g = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let d = tempfile::tempdir().unwrap();
        let mut now = T0;
        set_clock(now);
        let mut m: std::collections::BTreeMap<u8, i64> = Default::default();
        let mut st = Some(Store::open(d.path(), never()).unwrap());
        for o in &ops {
            let s = st.as_ref().unwrap();
            match o {
                T::Put(i, e) => {
                    let exp = if *e == 0 { 0 } else { now + *e as i64 * 10 };
                    s.put("c", *i as u64, doc(&[("g", Val::Int((*i % 3) as i64))], "word", exp)).unwrap();
                    m.insert(*i, exp);
                }
                T::Del(i) => {
                    s.delete("c", *i as u64).unwrap();
                    m.remove(i);
                }
                T::Tick(n) => {
                    now += *n as i64 * 10;
                    set_clock(now);
                }
                T::Compact => s.compact().unwrap(),
                T::Reopen => {
                    drop(st.take());
                    st = Some(Store::open(d.path(), never()).unwrap());
                }
            }
            let s = st.as_ref().unwrap();
            let live: Vec<u64> = m.iter().filter(|(_, e)| **e == 0 || **e > now).map(|(i, _)| *i as u64).collect();
            prop_assert_eq!(s.ids("c"), live.clone());
            prop_assert_eq!(s.count("c"), live.len());
            let mut listed = s.list("c", "g", None, None, 100, false);
            listed.sort();
            prop_assert_eq!(listed, live.clone());
            let mut found: Vec<u64> = s.search("c", &Query { text: Some("word".into()), k: 100, ..Default::default() }).unwrap().iter().map(|h| h.id).collect();
            found.sort();
            prop_assert_eq!(found, live.clone());
            for i in 0..10u64 {
                prop_assert_eq!(s.get("c", i).is_some(), live.contains(&i));
            }
        }
        drop(st);
        set_clock(0);
    }
}
