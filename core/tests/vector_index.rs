// The vector graph (ADR 0020): built past its line, saved in a KWS5 snapshot and read back, used only while its
// recall measured on the collection's own searches holds, parked (and saved as parked) when it clearly does not.
use kurwa_core::vector::IndexOptions;
use kurwa_core::*;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 64 << 20 }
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

/// Points around 60 centres: what real embeddings look like to a graph (neighbours are clearly nearer).
fn clustered(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut r = Rng(seed);
    let centres: Vec<Vec<f32>> = (0..60).map(|_| (0..dim).map(|_| r.f()).collect()).collect();
    (0..n).map(|i| centres[(i * 7) % 60].iter().map(|x| x + r.f() * 0.35).collect()).collect()
}

fn put_all(s: &Store, vs: &[Vec<f32>], node_of: impl Fn(usize) -> String) {
    for (b, chunk) in vs.chunks(500).enumerate() {
        let docs = chunk
            .iter()
            .enumerate()
            .map(|(j, v)| {
                let i = b * 500 + j;
                (i as u64 + 1, DocIn { fields: vec![("node".into(), Val::Str(node_of(i).as_str().into()))], vector: Some(v.clone()), ..Default::default() })
            })
            .collect();
        s.put_many("v", docs).unwrap();
    }
}

fn ids(h: &[Hit]) -> Vec<u64> {
    h.iter().map(|h| h.id).collect()
}

fn snapshot_magic(d: &std::path::Path) -> Vec<u8> {
    std::fs::read(d.join("snapshot")).unwrap()[..4].to_vec()
}

#[test]
fn graph_past_its_line_saved_and_used_while_its_recall_holds() {
    let d = tempfile::tempdir().unwrap();
    let vs = clustered(3000, 32, 1);
    let vo = IndexOptions { graph_min: 1000, ..Default::default() };
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.set_vector_index(vo.clone()).unwrap();
        put_all(&s, &vs[..999], |i| format!("n{}", i % 10));
        assert_eq!(s.stats().vector_graphs, 0);
        s.compact().unwrap();
        // below the line nothing changes in the format
        assert_eq!(snapshot_magic(d.path()), b"KWS2");
        put_all(&s, &vs, |i| format!("n{}", i % 10));
        let st = s.stats();
        assert_eq!((st.vector_graphs, st.graph_nodes), (1, 3000));
        // the first 32 searches are samples (answered by the scan); then the graph answers, its recall measured
        let mut r = Rng(9);
        let mut hit = 0;
        for i in 0..400 {
            let q: Vec<f32> = vs[(i * 13) % 3000].iter().map(|x| x + r.f() * 0.2).collect();
            let got = ids(&s.search("v", &Query { vector: Some(q.clone()), k: 10, ..Default::default() }).unwrap());
            let want = ids(&s.search("v", &Query { vector: Some(q), k: 10, exact: true, ..Default::default() }).unwrap());
            hit += got.iter().filter(|x| want.contains(x)).count();
        }
        assert!(hit as f64 / 4000.0 >= 0.95, "recall {}", hit as f64 / 4000.0);
        let st = s.stats();
        assert_eq!(st.graphs_used, 1, "measured recall {}", st.graph_recall);
        assert!(st.graph_recall >= 0.95);
        // filtered: a large candidate set walks the graph, every hit passes the filter
        let f = vec![Filter::In("node".into(), vec![Val::Str("n3".into()), Val::Str("n4".into())])];
        let h = s.search("v", &Query { vector: Some(vs[5].clone()), k: 10, filters: f.clone(), ..Default::default() }).unwrap();
        assert_eq!(h.len(), 10);
        let kept = s.search("v", &Query { vector: Some(vs[5].clone()), k: 3000, filters: f, exact: true, ..Default::default() }).unwrap();
        assert!(h.iter().all(|x| kept.iter().any(|y| y.id == x.id)));
        // deletes and overwrites are never answered from their old rows
        for i in (1..=3000u64).step_by(9) {
            s.delete("v", i).unwrap();
        }
        let h = s.search("v", &Query { vector: Some(vs[0].clone()), k: 50, ..Default::default() }).unwrap();
        assert!(h.iter().all(|x| x.id % 9 != 1));
        s.compact().unwrap();
        assert_eq!(snapshot_magic(d.path()), b"KWS5");
    }
    // the graph comes back from the snapshot (no rebuild at open) and answers the same
    let s = Store::open(d.path(), opts()).unwrap();
    s.set_vector_index(vo).unwrap();
    let st = s.stats();
    assert_eq!(st.vector_graphs, 1);
    assert!(st.graph_nodes >= 2600);
    let h = s.search("v", &Query { vector: Some(vs[0].clone()), k: 10, ef: Some(200), ..Default::default() }).unwrap();
    let want = ids(&s.search("v", &Query { vector: Some(vs[0].clone()), k: 10, exact: true, ..Default::default() }).unwrap());
    assert!(ids(&h).iter().filter(|x| want.contains(x)).count() >= 9);
    // TTL: an expired record is never an answer of the graph
    s.put("v", 2, DocIn { vector: Some(vs[0].clone()), expires_at: 1, ..Default::default() }).unwrap();
    assert!(s.search("v", &Query { vector: Some(vs[0].clone()), k: 20, ef: Some(100), ..Default::default() }).unwrap().iter().all(|h| h.id != 2));
}

#[test]
fn a_graph_below_its_recall_is_parked_and_stays_parked_after_open() {
    let d = tempfile::tempdir().unwrap();
    // uniform random vectors and a starved graph: its recall is far below the line
    let mut r = Rng(3);
    let vs: Vec<Vec<f32>> = (0..3000).map(|_| (0..48).map(|_| r.f()).collect()).collect();
    let vo = IndexOptions { graph_min: 1000, params: hnsw::Params { m: 3, ef_construction: 6, ef_search: 10 }, sample_every: 4, prefilter_min: 0, ..Default::default() };
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.set_vector_index(vo.clone()).unwrap();
        put_all(&s, &vs, |_| "a".into());
        assert_eq!(s.stats().vector_graphs, 1);
        // 32 samples, then one search in 4: 224 samples
        for i in 0..800 {
            let h = s.search("v", &Query { vector: Some(vs[(i * 7) % 3000].iter().map(|x| -x).collect()), k: 10, ..Default::default() }).unwrap();
            // while the graph does not answer, every search is the scan's answer
            let want = s.search("v", &Query { vector: Some(vs[(i * 7) % 3000].iter().map(|x| -x).collect()), k: 10, exact: true, ..Default::default() }).unwrap();
            assert_eq!(ids(&h), ids(&want));
        }
        let st = s.stats();
        assert_eq!(st.graphs_used, 0);
        assert!(st.graph_recall < 0.85, "{}", st.graph_recall);
        // parked at the next write
        s.put("v", 9999, DocIn { vector: Some(vs[1].clone()), ..Default::default() }).unwrap();
        let st = s.stats();
        assert_eq!((st.vector_graphs, st.graphs_parked), (0, 1));
        s.compact().unwrap();
        assert_eq!(snapshot_magic(d.path()), b"KWS5");
    }
    let s = Store::open(d.path(), opts()).unwrap();
    s.set_vector_index(vo).unwrap();
    let st = s.stats();
    assert_eq!((st.vector_graphs, st.graphs_parked), (0, 1), "parked survives an open (no rebuild)");
}

#[test]
fn a_snapshot_with_unknown_flags_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let vs = clustered(1200, 8, 5);
    {
        let s = Store::open(d.path(), opts()).unwrap();
        s.set_vector_index(IndexOptions { graph_min: 1000, ..Default::default() }).unwrap();
        put_all(&s, &vs, |_| "a".into());
        s.compact().unwrap();
    }
    let p = d.path().join("snapshot");
    let mut b = std::fs::read(&p).unwrap();
    assert_eq!(&b[..4], b"KWS5");
    // flags after magic, generation and lsn; the crc is redone so only the flag is wrong
    b[20] |= 4;
    let n = b.len() - 4;
    let crc = crc32fast::hash(&b[..n]);
    b[n..].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&p, &b).unwrap();
    let e = Store::open(d.path(), opts()).err().expect("refused");
    assert!(e.to_string().contains("flags"), "{e}");
}

#[test]
fn binary_prefilter_keeps_its_recall_and_needs_no_format_change() {
    for dim in [256, 40] {
        let d = tempfile::tempdir().unwrap();
        let vs = clustered(8000, dim, 21);
        let mut r = Rng(17);
        let qs: Vec<Vec<f32>> = (0..300).map(|i| vs[(i * 26) % 8000].iter().map(|x| x + r.f() * 0.3).collect()).collect();
        {
            let s = Store::open(d.path(), opts()).unwrap();
            put_all(&s, &vs[..4999], |i| format!("n{}", i % 10));
            assert_eq!(s.stats().prefilters, 0);
            put_all(&s, &vs, |i| format!("n{}", i % 10));
            assert_eq!(s.stats().prefilters, 1);
            let mut hit = 0;
            for q in &qs {
                let got = ids(&s.search("v", &Query { vector: Some(q.clone()), k: 10, ..Default::default() }).unwrap());
                let want = ids(&s.search("v", &Query { vector: Some(q.clone()), k: 10, exact: true, ..Default::default() }).unwrap());
                hit += got.iter().filter(|x| want.contains(x)).count();
            }
            let recall = hit as f64 / 3000.0;
            eprintln!("dim {dim}: prefilter recall@10 vs the scan {recall:.3}, measured {}", s.stats().prefilter_recall);
            assert!(recall >= 0.95, "dim {dim}: recall {recall}");
            // a filter with many candidates goes through the codes too: every hit passes it
            let f = vec![Filter::In("node".into(), vec![Val::Str("n1".into()), Val::Str("n2".into()), Val::Str("n3".into()), Val::Str("n4".into()), Val::Str("n5".into()), Val::Str("n6".into())])];
            for q in qs.iter().take(20) {
                let h = s.search("v", &Query { vector: Some(q.clone()), k: 10, filters: f.clone(), ..Default::default() }).unwrap();
                assert_eq!(h.len(), 10);
                assert!(h.iter().all(|x| (1..=6).contains(&((x.id - 1) % 10))));
            }
            // deleted, overwritten and expired records are never answers
            for i in (1..=8000u64).step_by(7) {
                s.delete("v", i).unwrap();
            }
            s.put("v", 3, DocIn { vector: Some(qs[0].clone()), expires_at: 1, ..Default::default() }).unwrap();
            s.put("v", 5, DocIn { vector: Some(qs[0].clone()), ..Default::default() }).unwrap();
            let h = s.search("v", &Query { vector: Some(qs[0].clone()), k: 30, ..Default::default() }).unwrap();
            assert_eq!(h[0].id, 5);
            assert!(h.iter().all(|x| x.id % 7 != 1 && x.id != 3));
            s.compact().unwrap();
            assert_ne!(snapshot_magic(d.path()), b"KWS5", "codes are not saved");
        }
        // made again at open
        let s = Store::open(d.path(), opts()).unwrap();
        assert_eq!(s.stats().prefilters, 1);
        let h = s.search("v", &Query { vector: Some(qs[0].clone()), k: 10, ..Default::default() }).unwrap();
        assert_eq!(h[0].id, 5);
    }
}

#[test]
fn the_prefilter_widens_until_it_meets_its_recall() {
    let d = tempfile::tempdir().unwrap();
    // uniform random vectors: codes rank them poorly; a recall of 1.0 asked: it widens until it is the full scan
    let mut r = Rng(8);
    let vs: Vec<Vec<f32>> = (0..12000).map(|_| (0..64).map(|_| r.f()).collect()).collect();
    let s = Store::open(d.path(), opts()).unwrap();
    s.set_vector_index(IndexOptions { min_recall: 1.0, sample_every: 1, ..Default::default() }).unwrap();
    put_all(&s, &vs, |_| "a".into());
    let q = |i: usize| -> Vec<f32> { vs[(i * 37) % 12000].iter().map(|x| -x).collect() };
    for i in 0..200 {
        s.search("v", &Query { vector: Some(q(i)), k: 10, ..Default::default() }).unwrap();
    }
    for i in 0..50 {
        let got = ids(&s.search("v", &Query { vector: Some(q(i)), k: 10, ..Default::default() }).unwrap());
        let want = ids(&s.search("v", &Query { vector: Some(q(i)), k: 10, exact: true, ..Default::default() }).unwrap());
        assert_eq!(got, want);
    }
}

#[test]
#[ignore]
fn prefilter_speed() {
    let d = tempfile::tempdir().unwrap();
    let vs = clustered(106_000, 256, 11);
    let s = Store::open(d.path(), opts()).unwrap();
    put_all(&s, &vs, |i| format!("n{}", i % 10));
    let mut r = Rng(5);
    let qs: Vec<Vec<f32>> = (0..50).map(|i| vs[i * 2000].iter().map(|x| x + r.f()).collect()).collect();
    for exact in [true, false, true, false] {
        let t = std::time::Instant::now();
        for q in &qs {
            s.search("v", &Query { vector: Some(q.clone()), k: 10, exact, ..Default::default() }).unwrap();
        }
        eprintln!("exact {exact}: {:?} a search", t.elapsed() / qs.len() as u32);
    }
    let st = s.stats();
    eprintln!("prefilters {} recall {}", st.prefilters, st.prefilter_recall);
}
