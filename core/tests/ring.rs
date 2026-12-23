//! Ring collections (ADR 0017 §3): the newest `keep` records of each group, trimmed in the same write; checked
//! against a model through compaction and reopen.

use kurwa_core::*;
use proptest::prelude::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn run(component: &str) -> DocIn {
    DocIn { body: b"{}".to_vec(), fields: vec![("component".into(), Val::Str(component.into()))], ..Default::default() }
}

fn ring(keep: u64) -> Schema {
    Schema { keep_last: Some(Ring { by: vec!["component".into()], keep }), ..Default::default() }
}

#[test]
fn last_n_runs_per_component() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("tele.poller_run", Some(ring(3))).unwrap();
        for id in 1..=5 {
            st.put("tele.poller_run", id, run("intake")).unwrap();
        }
        st.put("tele.poller_run", 6, run("checks")).unwrap();
        assert_eq!(st.ids("tele.poller_run"), vec![3, 4, 5, 6], "the 3 newest of intake, the one of checks");
        // several puts of one group in one transaction are trimmed together
        let ops = (10..14).map(|id| TxnOp::Put { coll: "tele.poller_run".into(), id: TxnId::Id(id), doc: run("checks") }).collect();
        assert!(st.txn(ops, &[]).unwrap().ok);
        assert_eq!(st.ids("tele.poller_run"), vec![3, 4, 5, 11, 12, 13]);
        // a record without the group field is never trimmed
        st.put("tele.poller_run", 100, DocIn { body: b"{}".to_vec(), ..Default::default() }).unwrap();
        assert!(st.get("tele.poller_run", 100).is_some());
        assert!(st.schema_set("x", Some(ring(0))).is_err());
        st.compact().unwrap();
    }
    let st = Store::open(d.path(), never()).unwrap();
    st.put("tele.poller_run", 7, run("intake")).unwrap();
    assert_eq!(st.ids("tele.poller_run"), vec![4, 5, 7, 11, 12, 13, 100], "the ring is rebuilt on open");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn rings_match_a_model(ops in proptest::collection::vec((0u8..40, 0u8..3, any::<bool>()), 1..80), keep in 1u64..5) {
        let d = tempfile::tempdir().unwrap();
        let mut st = Some(Store::open(d.path(), never()).unwrap());
        st.as_ref().unwrap().schema_set("r", Some(Schema { keep_last: Some(Ring { by: vec!["g".into()], keep }), ..Default::default() })).unwrap();
        let mut m: std::collections::BTreeMap<u8, u8> = Default::default();
        for (n, (id, g, del)) in ops.iter().enumerate() {
            let s = st.as_ref().unwrap();
            if *del {
                s.delete("r", *id as u64).unwrap();
                m.remove(id);
            } else {
                s.put("r", *id as u64, DocIn { body: b"{}".to_vec(), fields: vec![("g".into(), Val::Int(*g as i64))], ..Default::default() }).unwrap();
                m.insert(*id, *g);
                let mut in_g: Vec<u8> = m.iter().filter(|(_, x)| *x == g).map(|(i, _)| *i).collect();
                while in_g.len() as u64 > keep {
                    m.remove(&in_g.remove(0));
                }
            }
            prop_assert_eq!(s.ids("r"), m.keys().map(|i| *i as u64).collect::<Vec<_>>());
            if n % 17 == 16 {
                s.compact().unwrap();
                drop(st.take());
                st = Some(Store::open(d.path(), never()).unwrap());
            }
        }
    }
}
