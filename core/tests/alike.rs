//! `Store::alike` (ADR 0022): the records whose words are closest to a text.

use std::collections::BTreeSet;

use kurwa_core::*;
use proptest::prelude::*;

fn rec(node: &str, text: &str) -> DocIn {
    DocIn { body: b"{}".to_vec(), fields: vec![("node".into(), Val::Str(node.into()))], text: vec![(1.0, text.into())], ..Default::default() }
}

fn ids(v: &[(u64, f32)]) -> Vec<u64> {
    v.iter().map(|x| x.0).collect()
}

const FACTS: [(&str, &str); 6] = [
    ("ops", "Backups of the database run every night at 02:00 and are kept for 14 days."),
    ("ops", "The database is restored with the restore script; ask the owner first."),
    ("web", "Backups of the database run every night at 02:00 and are kept for 14 days."),
    ("ops", "Релизы выкладываются только в пятницу после обеда."),
    ("ops", "Pull request 231 was merged and is live."),
    ("ops", "Pull request 246 was merged and is live."),
];

fn facts() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let st = Store::open(d.path(), Options::default()).unwrap();
    st.put_many("f", FACTS.iter().enumerate().map(|(i, (n, t))| (i as u64 + 1, rec(n, t))).collect()).unwrap();
    (d, st)
}

#[test]
fn the_same_words_are_one_and_a_rewording_comes_first() {
    let (d, st) = facts();
    // order, case, punctuation, endings and repeats do not count
    let same = st.alike("f", "every night the Backups of the DATABASE run, at 02:00; kept: 14 day, 14 days", &[], 3, 0.0);
    assert_eq!(ids(&same)[..2], [1, 3]);
    assert_eq!(same[0].1, 1.0);
    let near = st.alike("f", "The nightly database backups are kept 14 days", &[Filter::In("node".into(), vec![Val::Str("ops".into())])], 3, 0.0);
    assert_eq!(near[0].0, 1);
    assert!(near[0].1 > 0.3 && near[0].1 < 1.0 && !ids(&near).contains(&3), "{near:?}");
    // Russian words count as they are
    assert_eq!(ids(&st.alike("f", "Релизы выкладываются в пятницу", &[], 1, 0.3)), [4]);
    // close, and still two facts: what the score cannot tell, so nothing is refused by it
    let pr = st.alike("f", FACTS[4].1, &[], 3, 0.0);
    assert_eq!((pr[0].0, pr[0].1, pr[1].0), (5, 1.0, 6));
    assert!(pr[1].1 > 0.4 && pr[1].1 < 1.0, "{pr:?}");
    // nothing shared, nothing asked, no such collection
    assert!(st.alike("f", "kubernetes ingress", &[], 3, 0.0).is_empty());
    assert!(st.alike("f", "  the of ", &[], 3, 0.0).is_empty() && st.alike("f", "database", &[], 0, 0.0).is_empty() && st.alike("none", "database", &[], 3, 0.0).is_empty());
    // the line
    assert_eq!(ids(&st.alike("f", FACTS[0].1, &[], 9, 0.99)), [1, 3]);
    // the same answers from a reopened store
    drop(st);
    let st = Store::open(d.path(), Options::default()).unwrap();
    assert_eq!(st.alike("f", FACTS[4].1, &[], 3, 0.0), pr);
}

#[test]
fn deleted_and_expired_records_are_not_found() {
    let (_d, st) = facts();
    st.delete("f", 1).unwrap();
    st.put("f", 3, DocIn { expires_at: 1, ..rec("web", FACTS[2].1) }).unwrap();
    assert!(st.alike("f", FACTS[0].1, &[], 9, 0.9).is_empty());
}

fn text() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(0u8..12, 1..8)
}
fn words(v: &[u8]) -> String {
    v.iter().map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Against the definition, over sets of words: shared weight / weight of either, rarity as in BM25.
    #[test]
    fn as_defined(docs in prop::collection::vec(text(), 1..20), gone in prop::collection::vec(any::<bool>(), 20), q in text()) {
        let d = tempfile::tempdir().unwrap();
        let st = Store::open(d.path(), Options::default()).unwrap();
        st.put_many("c", docs.iter().enumerate().map(|(i, t)| (i as u64, rec("n", &words(t)))).collect()).unwrap();
        for i in 0..docs.len() { if gone[i] { st.delete("c", i as u64).unwrap(); } }
        let set = |v: &[u8]| v.iter().copied().collect::<BTreeSet<u8>>();
        let live: Vec<(u64, BTreeSet<u8>)> = docs.iter().enumerate().filter(|(i, _)| !gone[*i]).map(|(i, t)| (i as u64, set(t))).collect();
        let w = |t: &u8| { let df = live.iter().filter(|x| x.1.contains(t)).count() as f64; ((live.len() as f64 - df + 0.5) / (df + 0.5) + 1.0).ln() };
        let q_ = set(&q);
        let mut want: Vec<(u64, f64)> = live.iter().filter(|x| !x.1.is_disjoint(&q_)).map(|(i, t)| (*i, t.intersection(&q_).map(w).sum::<f64>() / t.union(&q_).map(w).sum::<f64>())).collect();
        want.sort_by(|a, b| a.0.cmp(&b.0));
        let all = st.alike("c", &words(&q), &[], 100, 0.0);
        prop_assert!(all.windows(2).all(|x| x[0].1 > x[1].1 || (x[0].1 == x[1].1 && x[0].0 < x[1].0)));
        let mut got = all.clone();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        prop_assert_eq!(got.len(), want.len());
        for (g, x) in got.iter().zip(&want) {
            prop_assert_eq!(g.0, x.0);
            prop_assert!((g.1 as f64 - x.1).abs() < 1e-5, "{:?} {:?}", g, x);
        }
        for x in &live { if x.1 == q_ { prop_assert!(got.contains(&(x.0, 1.0))); } }
        prop_assert_eq!(st.alike("c", &words(&q), &[], 2, 0.0), all.into_iter().take(2).collect::<Vec<_>>());
    }
}
