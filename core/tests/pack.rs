//! The context pack (ADR 0006): must-haves first, budget, fusion with class weights, dedupe, external rankings,
//! determinism; and a property test against the budget.

use kurwa_core::*;
use proptest::prelude::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn s(x: &str) -> Val {
    Val::Str(x.into())
}

fn fact(node: &str, status: &str, text: &str, v: Option<Vec<f32>>, tokens: Option<i64>) -> DocIn {
    let mut fields = vec![("node".into(), s(node)), ("status".into(), s(status))];
    if let Some(t) = tokens {
        fields.push(("tokens".into(), Val::Int(t)));
    }
    DocIn { body: b"{}".to_vec(), fields, text: vec![(1.0, text.into())], vector: v, ..Default::default() }
}

fn unit(i: usize, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0; dim];
    v[i % dim] = 1.0;
    v
}

fn base() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let st = Store::open(d.path(), never()).unwrap();
    // task facts (must), own service facts, an ancestor and a dependency, a near-duplicate pair
    st.put("facts", 1, fact("task:1", "confirmed", "scratch note: the deploy of api failed at step three", Some(unit(0, 16)), None)).unwrap();
    st.put("facts", 2, fact("svc:api", "confirmed", "api deploy uses a canary with five percent of traffic", Some(unit(1, 16)), None)).unwrap();
    st.put("facts", 3, fact("svc:api", "confirmed", "api deploy uses a canary with five percent of traffic!", Some(unit(1, 16)), None)).unwrap();
    st.put("facts", 4, fact("org", "confirmed", "deploy freeze on fridays for every service", Some(unit(2, 16)), None)).unwrap();
    st.put("facts", 5, fact("svc:db", "confirmed", "the database restarts take two minutes during a deploy", Some(unit(3, 16)), None)).unwrap();
    st.put("facts", 6, fact("svc:api", "retired", "old deploy process with manual steps", Some(unit(4, 16)), None)).unwrap();
    st.put("facts", 7, fact("svc:other", "confirmed", "deploy of an unrelated service", Some(unit(5, 16)), None)).unwrap();
    for i in 0..5u64 {
        st.put("chunks", 100 + i, DocIn { fields: vec![("node".into(), s("svc:api"))], text: vec![(1.0, format!("readme section {i} about the deploy pipeline and its stages"))], vector: Some(unit(6 + i as usize, 16)), ..Default::default() }).unwrap();
    }
    (d, st)
}

fn query() -> PackQuery {
    PackQuery {
        text: "deploy canary".into(),
        vector: Some(unit(1, 16)),
        scope: vec![(s("task:1"), Class::Task), (s("svc:api"), Class::Own), (s("org"), Class::Ancestor), (s("svc:db"), Class::Dependency)],
        must: vec![PackMust { coll: "facts".into(), kind: "fact".into(), filters: vec![Filter::In("node".into(), vec![s("task:1")]), Filter::In("status".into(), vec![s("confirmed")])], limit: 0 }],
        sources: vec![
            PackSource { coll: "facts".into(), kind: "fact".into(), text: true, vector: true, filters: vec![Filter::In("status".into(), vec![s("confirmed")])], ..Default::default() },
            PackSource { coll: "chunks".into(), kind: "chunk".into(), vector: true, external: Some(vec![104, 103, 999]), ..Default::default() },
        ],
        budget_tokens: 2000,
        ..Default::default()
    }
}

#[test]
fn must_first_scope_dedupe_external_and_hash() {
    let (_d, st) = base();
    let p = st.pack(&query()).unwrap();
    let ids: Vec<(String, u64)> = p.items.iter().map(|i| (i.coll.clone(), i.id)).collect();
    assert_eq!(ids[0], ("facts".into(), 1), "the must-have first");
    assert_eq!(p.items[0].why, Why::Must);
    assert_eq!(p.items[0].class, Class::Task);
    assert!(!ids.contains(&("facts".into(), 6)), "filtered out (retired)");
    assert!(!ids.contains(&("facts".into(), 7)), "outside the scope");
    // 2 and 3 have the same vector: one of them is a duplicate of the other
    assert_eq!(ids.iter().filter(|(c, i)| c == "facts" && (*i == 2 || *i == 3)).count(), 1, "{ids:?}");
    assert_eq!(p.dups.len(), 1);
    assert!(ids.contains(&("facts".into(), 4)) && ids.contains(&("facts".into(), 5)));
    let ext: Vec<&PackItem> = p.items.iter().filter(|i| i.coll == "chunks" && (i.id == 104 || i.id == 103)).collect();
    assert_eq!(ext.len(), 2, "the external ranking's items (999 does not exist)");
    assert!(!ids.contains(&("chunks".into(), 999)));
    assert!(p.items.iter().any(|i| i.why == Why::Fused), "found by two rankings");
    assert_eq!(p.tokens, p.items.iter().map(|i| i.tokens).sum::<u32>());
    assert!(!p.over && p.tokens <= p.budget);
    // the canary fact outranks the dependency's (class weights 1.0 against 0.6)
    let pos = |id: u64| ids.iter().position(|x| *x == ("facts".to_string(), id)).unwrap();
    let canary = if ids.contains(&("facts".into(), 2)) { 2 } else { 3 };
    assert!(pos(canary) < pos(5));
    // deterministic; the hash follows the versions
    assert_eq!(st.pack(&query()).unwrap(), p);
    st.put("facts", 4, fact("org", "confirmed", "deploy freeze on fridays for every service, also holidays", Some(unit(2, 16)), None)).unwrap();
    let p2 = st.pack(&query()).unwrap();
    assert_eq!(p2.items.len(), p.items.len());
    assert_ne!(p2.hash, p.hash, "a new version of a packed record changes the hash");
}

#[test]
fn budget_share_caps_and_over() {
    let (_d, st) = base();
    let mut q = query();
    q.budget_tokens = 30;
    let p = st.pack(&q).unwrap();
    assert!(p.tokens <= 30 && p.dropped > 0, "{p:?}");
    // the must-have alone over the budget: packed anyway, `over`
    q.budget_tokens = 5;
    let p = st.pack(&q).unwrap();
    assert!(p.over);
    assert_eq!(p.items.len(), 1);
    // a share of the budget for chunks, a cap per class
    let mut q = query();
    q.sources[1].share = Some(0.0);
    let p = st.pack(&q).unwrap();
    assert!(p.items.iter().all(|i| i.coll != "chunks"));
    let mut q = query();
    q.class_caps = [0, 1, 0, 0];
    let p = st.pack(&q).unwrap();
    assert_eq!(p.items.iter().filter(|i| i.class == Class::Own).count(), 1);
    // the tokens field wins over the text estimate
    st.put("facts", 2, fact("svc:api", "confirmed", "api deploy uses a canary with five percent of traffic", Some(unit(1, 16)), Some(777))).unwrap();
    let p = st.pack(&query()).unwrap();
    if let Some(i) = p.items.iter().find(|i| i.coll == "facts" && i.id == 2) {
        assert_eq!(i.tokens, 777);
    }
}

#[test]
fn simhash_dedupes_items_without_vectors() {
    let d = tempfile::tempdir().unwrap();
    let st = Store::open(d.path(), never()).unwrap();
    let t = "the payment service retries three times with a backoff of two seconds before it gives up";
    st.put("notes", 1, DocIn { text: vec![(1.0, t.into())], ..Default::default() }).unwrap();
    st.put("notes", 2, DocIn { text: vec![(1.0, format!("{t}."))], ..Default::default() }).unwrap();
    st.put("notes", 3, DocIn { text: vec![(1.0, "the payment service writes its audit rows to the ledger".into())], ..Default::default() }).unwrap();
    let q = PackQuery { text: "payment service".into(), sources: vec![PackSource { coll: "notes".into(), kind: "note".into(), text: true, ..Default::default() }], ..Default::default() };
    let p = st.pack(&q).unwrap();
    assert_eq!(p.items.len(), 2, "{p:?}");
    assert_eq!(p.dups.len(), 1);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// The budget is never exceeded when the must-haves fit; the must-haves come first, in id order; the same query
    /// gives the same pack.
    #[test]
    fn budget_and_order(n in 1usize..40, budget in 1u32..400, musts in 0usize..4, sizes in proptest::collection::vec(1i64..60, 40)) {
        let d = tempfile::tempdir().unwrap();
        let st = Store::open(d.path(), never()).unwrap();
        for i in 0..n {
            let node = if i < musts { "task" } else { "own" };
            st.put("r", i as u64 + 1, fact(node, "confirmed", &format!("word{} common text {}", i % 7, i), Some(unit(i, 6)), Some(sizes[i]))).unwrap();
        }
        let q = PackQuery {
            text: "common text".into(),
            vector: Some(unit(0, 6)),
            must: vec![PackMust { coll: "r".into(), kind: "r".into(), filters: vec![Filter::In("node".into(), vec![s("task")])], limit: 0 }],
            sources: vec![PackSource { coll: "r".into(), kind: "r".into(), text: true, vector: true, ..Default::default() }],
            budget_tokens: budget,
            ..Default::default()
        };
        let p = st.pack(&q).unwrap();
        let must_t: i64 = sizes[..musts.min(n)].iter().sum();
        if must_t <= budget as i64 {
            prop_assert!(p.tokens <= budget);
            prop_assert!(!p.over);
        } else {
            prop_assert!(p.over);
        }
        let m: Vec<u64> = p.items.iter().take_while(|i| i.why == Why::Must).map(|i| i.id).collect();
        prop_assert_eq!(m, (1..=musts.min(n) as u64).collect::<Vec<_>>());
        prop_assert!(p.items.iter().skip(musts.min(n)).all(|i| i.why != Why::Must));
        let mut seen = std::collections::HashSet::new();
        prop_assert!(p.items.iter().all(|i| seen.insert(i.id)), "no item twice");
        prop_assert_eq!(st.pack(&q).unwrap(), p);
    }
}
