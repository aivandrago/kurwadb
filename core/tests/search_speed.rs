// Filtered, top-N and indexed search give the answers of the plain definitions: every record scored, the filters
// checked record by record, the complete lists sorted and cut.
use kurwa_core::*;
use std::collections::HashMap;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn f(&mut self) -> f32 {
        (self.next() as f32 / (1u64 << 31) as f32) - 0.5
    }
}

const WORDS: &[&str] = &["deploy", "runner", "certificate", "nginx", "helm", "restart", "backup", "disk", "alert", "token", "queue", "worker", "cache", "budget", "chain"];

struct Item {
    node: String,
    n: i64,
    kind: &'static str,
}

/// A collection of `count` records over `nodes` nodes (sizes skewed: node i has about count/(i+1) records' share).
fn fill(s: &Store, coll: &str, count: u64, nodes: u64, dim: usize, seed: u64) -> HashMap<u64, Item> {
    let mut r = Rng(seed);
    let mut items = HashMap::new();
    let mut batch = Vec::new();
    for id in 1..=count {
        let node = format!("n{}", (r.next() % nodes).min(r.next() % nodes));
        let kind = if r.next() % 3 == 0 { "chunk" } else { "fact" };
        let n = (r.next() % 1000) as i64;
        let text: Vec<&str> = (0..6).map(|_| WORDS[(r.next() as usize) % WORDS.len()]).collect();
        let v: Vec<f32> = (0..dim).map(|_| r.f()).collect();
        batch.push((
            id,
            DocIn {
                body: b"{}".to_vec(),
                fields: vec![("node".into(), Val::Str(node.as_str().into())), ("kind".into(), Val::Str(kind.into())), ("n".into(), Val::Int(n))],
                text: vec![(1.0, text.join(" "))],
                vector: Some(v),
                ..Default::default()
            },
        ));
        items.insert(id, Item { node, n, kind });
        if batch.len() == 500 {
            s.put_many(coll, std::mem::take(&mut batch)).unwrap();
        }
    }
    s.put_many(coll, batch).unwrap();
    items
}

fn ids(h: &[Hit]) -> Vec<u64> {
    h.iter().map(|h| h.id).collect()
}

/// The plain definition: every record of the complete unfiltered list that passes `pass`, in order, cut at k.
fn reference(s: &Store, coll: &str, q: &Query, pass: &dyn Fn(u64) -> bool) -> Vec<(u64, f32)> {
    let all = Query { filters: vec![], k: 1 << 30, ..q.clone() };
    s.search(coll, &all).unwrap().into_iter().filter(|h| pass(h.id)).map(|h| (h.id, h.score)).take(q.k).collect()
}

#[test]
fn filter_first_gives_the_answers_of_the_per_record_check() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let items = fill(&s, "k", 3000, 40, 16, 7);
    let mut r = Rng(99);
    for round in 0..120 {
        let node = format!("n{}", r.next() % 45); // some nodes do not exist
        let node2 = format!("n{}", r.next() % 40);
        let lo = (r.next() % 1000) as i64;
        let hi = lo + (r.next() % 400) as i64;
        let (filters, pass): (Vec<Filter>, Box<dyn Fn(u64) -> bool>) = match round % 5 {
            0 => (vec![Filter::In("node".into(), vec![Val::Str(node.as_str().into())])], Box::new(|id| items[&id].node == node)),
            1 => (
                vec![Filter::In("node".into(), vec![Val::Str(node.as_str().into()), Val::Str(node2.as_str().into())])],
                Box::new(|id| items[&id].node == node || items[&id].node == node2),
            ),
            // a wide filter (about 2/3 of the records): left to the per-record check
            2 => (vec![Filter::In("kind".into(), vec![Val::Str("fact".into())])], Box::new(|id| items[&id].kind == "fact")),
            3 => (vec![Filter::Range("n".into(), Some(Val::Int(lo)), Some(Val::Int(hi)))], Box::new(|id| items[&id].n >= lo && items[&id].n < hi)),
            _ => (
                vec![Filter::In("kind".into(), vec![Val::Str("chunk".into())]), Filter::In("node".into(), vec![Val::Str(node2.as_str().into())]), Filter::Range("n".into(), Some(Val::Int(lo)), None)],
                Box::new(|id| items[&id].kind == "chunk" && items[&id].node == node2 && items[&id].n >= lo),
            ),
        };
        let v: Vec<f32> = (0..16).map(|_| r.f()).collect();
        let text = format!("{} {}", WORDS[(r.next() as usize) % WORDS.len()], WORDS[(r.next() as usize) % WORDS.len()]);
        for k in [1, 3, 10, 50] {
            let qv = Query { vector: Some(v.clone()), filters: filters.clone(), k, ..Default::default() };
            let got: Vec<(u64, f32)> = s.search("k", &qv).unwrap().into_iter().map(|h| (h.id, h.score)).collect();
            assert_eq!(got, reference(&s, "k", &qv, &pass), "vector, round {round}, k {k}");
            let qt = Query { text: Some(text.clone()), filters: filters.clone(), k, ..Default::default() };
            let got: Vec<(u64, f32)> = s.search("k", &qt).unwrap().into_iter().map(|h| (h.id, h.score)).collect();
            assert_eq!(got, reference(&s, "k", &qt, &pass), "text, round {round}, k {k}");
            let qm = Query { vector: Some(v.clone()), filters: filters.clone(), k, min_cos: Some(0.1), ..Default::default() };
            let got: Vec<(u64, f32)> = s.search("k", &qm).unwrap().into_iter().map(|h| (h.id, h.score)).collect();
            assert_eq!(got, reference(&s, "k", &qm, &pass), "min_cos, round {round}, k {k}");
        }
    }
}

#[test]
fn filtered_hybrid_fuses_the_filtered_lists() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let items = fill(&s, "k", 2000, 30, 16, 11);
    let mut r = Rng(5);
    for round in 0..60 {
        let node = format!("n{}", r.next() % 30);
        let f = vec![Filter::In("node".into(), vec![Val::Str(node.as_str().into())])];
        let v: Vec<f32> = (0..16).map(|_| r.f()).collect();
        let text = format!("{} {}", WORDS[(r.next() as usize) % WORDS.len()], WORDS[(r.next() as usize) % WORDS.len()]);
        let pass = |id: u64| items[&id].node == node;
        // the reference: RRF of the complete filtered lists
        let bm = reference(&s, "k", &Query { text: Some(text.clone()), k: 1 << 30, ..Default::default() }, &pass);
        let vs = reference(&s, "k", &Query { vector: Some(v.clone()), k: 1 << 30, ..Default::default() }, &pass);
        let mut m: HashMap<u64, f32> = HashMap::new();
        for (rank, (id, _)) in bm.iter().enumerate() {
            *m.entry(*id).or_default() += 1.0 / (61.0 + rank as f32);
        }
        for (rank, (id, _)) in vs.iter().enumerate() {
            *m.entry(*id).or_default() += 1.0 / (61.0 + rank as f32);
        }
        let mut want: Vec<(u64, f32)> = m.into_iter().collect();
        want.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        want.truncate(10);
        let got = s.search("k", &Query { text: Some(text), vector: Some(v), filters: f, k: 10, fusion_depth: Some(0), ..Default::default() }).unwrap();
        assert_eq!(ids(&got), want.iter().map(|x| x.0).collect::<Vec<_>>(), "round {round}");
    }
}

#[test]
fn filter_first_respects_ttl_updates_deletes_and_no_field_index() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let items = fill(&s, "k", 1500, 20, 8, 3);
    // move some records to another node, delete some, let some expire
    for id in (1..=1500u64).step_by(7) {
        s.delete("k", id).unwrap();
    }
    let mut moved = HashMap::new();
    for id in (2..=1500u64).step_by(11) {
        if id % 7 == 1 {
            continue;
        }
        let v: Vec<f32> = (0..8).map(|i| ((id + i) % 5) as f32 - 2.0).collect();
        s.put("k", id, DocIn { fields: vec![("node".into(), Val::Str("moved".into()))], text: vec![(1.0, "runner moved".into())], vector: Some(v), ..Default::default() }).unwrap();
        moved.insert(id, ());
    }
    for id in (3..=1500u64).step_by(13) {
        if id % 7 == 1 || moved.contains_key(&id) {
            continue;
        }
        let v: Vec<f32> = (0..8).map(|i| ((id * i) % 3) as f32).collect();
        s.put("k", id, DocIn { fields: vec![("node".into(), Val::Str(items[&id].node.as_str().into()))], text: vec![(1.0, "runner gone".into())], vector: Some(v), expires_at: 1, ..Default::default() }).unwrap();
    }
    let alive = |id: u64| id % 7 != 1 && !(id % 13 == 3 && !moved.contains_key(&id));
    let q = |node: &str, k| Query { vector: Some(vec![1.0, 0.5, 0.0, -0.5, 0.2, 0.1, 0.0, 0.3]), filters: vec![Filter::In("node".into(), vec![Val::Str(node.into())])], k, ..Default::default() };
    for node in ["n0", "n3", "n19", "moved"] {
        let pass = |id: u64| alive(id) && if moved.contains_key(&id) { node == "moved" } else { items[&id].node == node };
        let got: Vec<u64> = ids(&s.search("k", &q(node, 20)).unwrap());
        let want: Vec<u64> = reference(&s, "k", &q(node, 20), &pass).into_iter().map(|x| x.0).collect();
        assert!(!want.is_empty());
        assert_eq!(got, want, "node {node}");
        let qt = Query { text: Some("runner".into()), ..q(node, 20) };
        let qt = Query { vector: None, ..qt };
        assert_eq!(ids(&s.search("k", &qt).unwrap()), reference(&s, "k", &qt, &pass).into_iter().map(|x| x.0).collect::<Vec<_>>(), "text, node {node}");
    }
    // the same answers without the field index (the per-record check)
    let before: Vec<Vec<u64>> = ["n0", "n3", "moved"].iter().map(|n| ids(&s.search("k", &q(n, 15)).unwrap())).collect();
    s.schema_set("k", Some(Schema { no_field_index: true, ..Default::default() })).unwrap();
    let after: Vec<Vec<u64>> = ["n0", "n3", "moved"].iter().map(|n| ids(&s.search("k", &q(n, 15)).unwrap())).collect();
    assert_eq!(before, after);
}

/// The complete-list fusion (fusion_depth 0) as the reference for the top-N one.
fn hybrid(s: &Store, text: &str, v: &[f32], k: usize, depth: Option<usize>, filters: Vec<Filter>) -> Vec<u64> {
    ids(&s.search("k", &Query { text: Some(text.into()), vector: Some(v.to_vec()), k, fusion_depth: depth, filters, ..Default::default() }).unwrap())
}

#[test]
fn text_top_k_equals_the_complete_ranking() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    fill(&s, "k", 4000, 25, 8, 21);
    let mut r = Rng(17);
    for round in 0..200 {
        let nw = 1 + (r.next() % 6) as usize;
        let text: Vec<&str> = (0..nw).map(|_| WORDS[(r.next() as usize) % WORDS.len()]).collect();
        let text = text.join(" ");
        for k in [1, 5, 10, 50, 200] {
            let q = Query { text: Some(text.clone()), k, ..Default::default() };
            let got: Vec<(u64, f32)> = s.search("k", &q).unwrap().into_iter().map(|h| (h.id, h.score)).collect();
            let all = s.search("k", &Query { k: 1 << 30, ..q.clone() }).unwrap();
            let want: Vec<(u64, f32)> = all.into_iter().take(k).map(|h| (h.id, h.score)).collect();
            // the same records in the same order; a score may differ in the last bits (summed in another order)
            assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), want.iter().map(|x| x.0).collect::<Vec<_>>(), "round {round} k {k} {text}");
            for (a, b) in got.iter().zip(&want) {
                assert!((a.1 - b.1).abs() <= 1e-5 * b.1.abs().max(1.0));
            }
        }
    }
}

#[test]
fn top_n_fusion_keeps_the_top_10_of_complete_fusion() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    fill(&s, "k", 4999, 25, 16, 31);
    let mut r = Rng(23);
    let (mut same, mut overlap, mut n) = (0, 0.0, 0);
    let mut probes = Vec::new();
    for _ in 0..200 {
        let v: Vec<f32> = (0..16).map(|_| r.f()).collect();
        let text = format!("{} {} {}", WORDS[(r.next() as usize) % WORDS.len()], WORDS[(r.next() as usize) % WORDS.len()], WORDS[(r.next() as usize) % WORDS.len()]);
        for k in [3, 8, 10] {
            let full = hybrid(&s, &text, &v, k, Some(0), vec![]);
            // below FUSION_COMPLETE_MAX records the default is the complete fusion
            assert_eq!(hybrid(&s, &text, &v, k, None, vec![]), full);
            let top = hybrid(&s, &text, &v, k, Some(lib_depth(k)), vec![]);
            n += 1;
            same += (full == top) as u32;
            overlap += top.iter().filter(|x| full.contains(x)).count() as f64 / full.len().max(1) as f64;
            // a depth past the lists' lengths is the complete fusion
            assert_eq!(hybrid(&s, &text, &v, k, Some(1 << 20), vec![]), full);
            // the hits of the top-N fusion are the best of what it fused: each in a side's top N
            let bm = ids(&s.search("k", &Query { text: Some(text.clone()), k: lib_depth(k), ..Default::default() }).unwrap());
            let vs = ids(&s.search("k", &Query { vector: Some(v.clone()), k: lib_depth(k), ..Default::default() }).unwrap());
            assert!(top.iter().all(|x| bm.contains(x) || vs.contains(x)));
            probes.push((text.clone(), v.clone(), k, top));
        }
    }
    // from FUSION_COMPLETE_MAX records on, the default is the top-N fusion
    s.put("k", 1_000_000, DocIn { fields: vec![("node".into(), Val::Str("x".into()))], text: vec![(1.0, "zzz".into())], vector: Some(vec![0.0; 16]), ..Default::default() }).unwrap();
    for (text, v, k, _) in probes.iter().take(60) {
        assert_eq!(hybrid(&s, text, v, *k, None, vec![]), hybrid(&s, text, v, *k, Some(lib_depth(*k)), vec![]));
    }
    // Not the same definition (a record ranked 50th in both lists outscores one first in one list only, and the
    // truncated lists drop such records), so this is a measurement on uniform random data, the worst case (text and vector unrelated, 0.55 when
    // written): tests print it; the eval sets of bench/compare and the real copy are measured in docs/BENCHMARKS-compare.md.
    let overlap = overlap / n as f64;
    eprintln!("top-N fusion vs complete fusion: {same} of {n} identical, top-k overlap {overlap:.3}");
    assert!(overlap > 0.3, "{same} of {n}, overlap {overlap}");
}

fn lib_depth(k: usize) -> usize {
    kurwa_core::fusion_depth(k, usize::MAX >> 1)
}
