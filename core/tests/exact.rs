// The finer half of the vectors (ADR 0023): a search orders its results as the f32 vectors do, before and after a
// compaction and a reopen; without the file, or with a damaged one, it is the 8-bit search. And a hybrid search gives
// the same answer with its halves run at the same time.
use kurwa_core::readonly::ReadOptions;
use kurwa_core::*;

const DIM: usize = 64;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 64 << 20 }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn unit(&mut self) -> Vec<f32> {
        let mut v: Vec<f32> = (0..DIM).map(|_| (self.next() as f32 / (1u64 << 31) as f32) - 0.5).collect();
        vector::normalize(&mut v);
        v
    }
}

/// Vectors so close to each other that 8 bits do not order them.
fn close(n: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut r = Rng(seed);
    let c = r.unit();
    (0..n)
        .map(|_| {
            let mut v: Vec<f32> = c.iter().zip(r.unit()).map(|(a, b)| a + b * 0.05).collect();
            vector::normalize(&mut v);
            v
        })
        .collect()
}

fn put(s: &Store, from: usize, vs: &[Vec<f32>]) {
    let docs = vs
        .iter()
        .enumerate()
        .map(|(i, v)| ((from + i) as u64 + 1, DocIn { text: vec![(1.0, format!("word{} common{}", i % 50, i % 3))], vector: Some(v.clone()), ..Default::default() }))
        .collect();
    s.put_many("v", docs).unwrap();
}

/// The best `k` by the f32 vectors themselves.
fn truth(live: &[(u64, Vec<f32>)], q: &[f32], k: usize) -> Vec<u64> {
    let mut v: Vec<(u64, f32)> = live.iter().map(|(id, x)| (*id, vector::dotf(x, q))).collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().take(k).map(|x| x.0).collect()
}

fn recall(search: &dyn Fn(&Query) -> Vec<Hit>, live: &[(u64, Vec<f32>)], qs: &[Vec<f32>]) -> f32 {
    let mut hit = 0;
    for q in qs {
        let got = search(&Query { vector: Some(q.clone()), k: 10, ..Default::default() });
        let want = truth(live, q, 10);
        hit += got.iter().filter(|h| want.contains(&h.id)).count();
        for h in &got {
            let x = &live.iter().find(|x| x.0 == h.id).unwrap().1;
            assert!((h.cos.unwrap() - vector::dotf(x, q)).abs() < 0.005);
        }
    }
    hit as f32 / (qs.len() * 10) as f32
}

fn exact_files(d: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with("exact-")).collect()
}

#[test]
fn as_exact_as_f32_in_memory_on_disk_and_after_deletes() {
    let d = tempfile::tempdir().unwrap();
    let vs = close(1500, 3);
    let qs = close(40, 9);
    let mut live: Vec<(u64, Vec<f32>)> = vs.iter().take(1000).enumerate().map(|(i, v)| (i as u64 + 1, v.clone())).collect();
    let s = Store::open(d.path(), opts()).unwrap();
    put(&s, 0, &vs[..1000]);
    let run = |s: &Store, live: &[(u64, Vec<f32>)]| recall(&|q| s.search("v", q).unwrap(), live, &qs);
    assert!(run(&s, &live) > 0.99, "in memory");
    s.compact().unwrap();
    assert_eq!(s.stats().vector_exact_bytes, 1000 * (DIM as u64 + 4));
    assert!(run(&s, &live) > 0.99, "on disk");
    // holes, reused rows and overwritten records, before and after the next compaction
    for id in (1..=1000u64).step_by(3) {
        s.delete("v", id).unwrap();
    }
    live.retain(|x| x.0 % 3 != 1);
    assert!(run(&s, &live) > 0.99, "holes");
    s.compact().unwrap();
    assert!(run(&s, &live) > 0.99, "holes, compacted");
    put(&s, 1000, &vs[1000..1200]);
    live.extend(vs[1000..1200].iter().enumerate().map(|(i, v)| (1001 + i as u64, v.clone())));
    put(&s, 1, &vs[1200..1201]);
    live.iter_mut().find(|x| x.0 == 2).unwrap().1 = vs[1200].clone();
    assert!(run(&s, &live) > 0.99, "rows used again");
    drop(s);
    let s = Store::open(d.path(), opts()).unwrap();
    assert!(run(&s, &live) > 0.99, "after a reopen with a log");
    s.compact().unwrap();
    let files = exact_files(d.path());
    assert_eq!(files, vec![format!("exact-{:08}.seg", s.stats().generation)]);
    drop(s);

    // beside the writer, and with no file at all: the 8-bit search, which cannot order these
    let (r, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
    let v = r.vector_of("v", 2).unwrap();
    assert!(v.iter().zip(&vs[1200]).all(|(a, b)| (a - b).abs() < 1e-5));
    let p = d.path().join(&files[0]);
    let whole = std::fs::read(&p).unwrap();
    std::fs::remove_file(&p).unwrap();
    let rough = {
        let s = Store::open(d.path(), opts()).unwrap();
        assert_eq!(s.stats().vector_exact_bytes, 0);
        run(&s, &live)
    };
    assert!(rough < 0.98, "the test's vectors are too easy: {rough}");

    // damaged rows are scored by their 8 bits; the others stay exact
    let mut bad = whole.clone();
    let n = bad.len();
    for i in (n / 2..n).step_by(20) {
        bad[i] ^= 0x55;
    }
    std::fs::write(&p, &bad).unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    assert!(run(&s, &live) >= rough - 0.02);
    drop(s);
    // a file of another snapshot is not used
    bad = whole;
    bad[12] ^= 1;
    std::fs::write(&p, &bad).unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.stats().vector_exact_bytes, 0);
}

#[test]
fn a_lowest_cosine_is_checked_exactly() {
    let d = tempfile::tempdir().unwrap();
    let vs = close(300, 5);
    let s = Store::open(d.path(), opts()).unwrap();
    put(&s, 0, &vs);
    let q = &vs[0];
    let mut cos: Vec<f32> = vs.iter().map(|v| vector::dotf(v, q)).collect();
    cos.sort_by(|a, b| b.total_cmp(a));
    // the widest gap among the first ones: the two sides of it are further apart than f32 rounding
    let n = (1..9).max_by(|a, b| (cos[a - 1] - cos[*a]).total_cmp(&(cos[b - 1] - cos[*b]))).unwrap();
    let min = (cos[n - 1] + cos[n]) / 2.0;
    let h = s.search("v", &Query { vector: Some(q.clone()), k: 10, min_cos: Some(min), ..Default::default() }).unwrap();
    assert_eq!(h.len(), n);
    for (h, c) in h.iter().zip(&cos) {
        assert!((h.cos.unwrap() - c).abs() < 2e-5, "{:?} {c}", h.cos);
    }
}

#[test]
fn halves_at_the_same_time_give_the_same_answer() {
    let d = tempfile::tempdir().unwrap();
    let mut r = Rng(11);
    let vs: Vec<Vec<f32>> = (0..6000).map(|_| r.unit()).collect();
    let s = Store::open(d.path(), opts()).unwrap();
    put(&s, 0, &vs);
    let all = |s: &Store| -> Vec<Vec<Hit>> {
        (0..30).map(|i| s.search("v", &Query { text: Some(format!("word{i} common1")), vector: Some(vs[i * 7].clone()), k: 10, ..Default::default() }).unwrap()).collect()
    };
    set_parallel_min(usize::MAX);
    let one = all(&s);
    set_parallel_min(1);
    let two = all(&s);
    set_parallel_min(20_000);
    for (a, b) in one.iter().zip(&two) {
        assert_eq!(a.len(), 10);
        assert_eq!(a.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>(), b.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>());
    }
}
