//! Vector similarity: unit vectors quantized to 8 bits, scanned in full; past a size, binary codes pre-filter the
//! scan; optionally a graph.
//!
//! At the sizes of one operator's knowledge (hundreds to a few thousand items) a full scan is exact up to the
//! quantization and takes microseconds. From `IndexOptions::prefilter_min` vectors (5 000 by default) a collection
//! also keeps a binary code of each vector (`codes.rs`, ADR 0020): a search scores the codes, rescores the best few
//! thousand rows with the 8-bit rows and keeps its recall, measured on its own searches, at `min_recall` by widening
//! that set. An HNSW graph (`hnsw.rs`) is built only when `graph_min` is set; it answers only while its measured
//! recall holds. A filtered search with few candidates always scans them. PERFORMANCE.md and
//! docs/BENCHMARKS-compare.md have the measured times.
//!
//! The best few results are scored again with 8 more bits a number, kept in a mapped file (`exact.rs`, ADR 0023).
//!
//! A stored vector is quantized to 8 bits with its own scale (a quarter of the memory of f32; the cosine moves by less
//! than 0.01, measured in the tests). The query stays f32. Rows are stable: a deleted record frees its row for the
//! next one (never a row the graph still holds), so the graph can name rows.

use std::collections::HashMap;

use crate::codes::Codes;
use crate::enc::{R, W};
use crate::hnsw::{self, Graph, Space};
use crate::Error;

/// The id of a row that holds no record.
pub const FREE: u64 = u64::MAX;

/// When a collection gets binary codes or a vector graph, and their parameters (ADR 0020).
#[derive(Clone, Debug, PartialEq)]
pub struct IndexOptions {
    /// Binary codes pre-filter the scan from this many vectors (0: never); below it every search is a full scan.
    pub prefilter_min: usize,
    /// The graph is built when a collection has this many vectors (0, the default: never).
    pub graph_min: usize,
    pub params: hnsw::Params,
    /// A filtered search scans its candidates instead of walking the graph when they are at most this many.
    pub exact_max: usize,
    /// The graph answers only while its recall@10 against the full scan, measured on the collection's own searches
    /// (`Watch`), is at least this; otherwise searches scan.
    pub min_recall: f32,
    /// Every this many searches (and each of the first 32 after a build) is answered by the full scan and also by the
    /// pre-filter or the graph, to measure their recall.
    pub sample_every: u32,
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions { prefilter_min: 5000, graph_min: 0, params: hnsw::Params::default(), exact_max: 4000, min_recall: 0.95, sample_every: 256 }
    }
}

/// The binary codes with their recall watch: the rows rescored are `max(100 × depth, rows / 32) << widen`, and
/// `widen` grows by one whenever 8 samples measure a recall below `min_recall`.
pub struct Prefilter {
    pub codes: Codes,
    pub watch: Watch,
    pub widen: std::sync::atomic::AtomicU32,
}

/// The graph's recall, measured on the searches made (ADR 0020 §3): a sample of them is answered by the full scan and
/// also searched in the graph. The estimate is a moving average over the last ~32 samples; the graph answers only
/// once 16 samples say it reaches `min_recall`, and stops as soon as they say it does not.
#[derive(Default)]
pub struct Watch {
    searches: std::sync::atomic::AtomicU32,
    samples: std::sync::atomic::AtomicU32,
    /// recall × 1e6, a moving average
    recall: std::sync::atomic::AtomicU32,
}

impl Watch {
    fn reset(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.searches.store(0, Relaxed);
        self.reset_samples();
    }
    /// Forget the samples, not the count of searches (the next samples come at the usual pace).
    fn reset_samples(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.samples.store(0, Relaxed);
        self.recall.store(0, Relaxed);
    }
    /// Whether this search is a sample.
    fn sample(&self, every: u32) -> bool {
        let n = self.searches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        n < 32 || n % every.max(1) == 0
    }
    fn record(&self, r: f32) {
        use std::sync::atomic::Ordering::Relaxed;
        let n = self.samples.fetch_add(1, Relaxed);
        let old = self.recall.load(Relaxed) as f64 / 1e6;
        let a = 1.0 / ((n + 1).min(32) as f64);
        self.recall.store(((old * (1.0 - a) + r as f64 * a) * 1e6) as u32, Relaxed);
    }
    /// (samples, recall estimate)
    pub fn state(&self) -> (u32, f32) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.samples.load(Relaxed), self.recall.load(Relaxed) as f32 / 1e6)
    }
}

#[derive(Default)]
pub struct Flat {
    pub dim: usize,
    data: Vec<i8>,
    scale: Vec<f32>,
    /// By row: the record id, FREE when the row holds none.
    ids: Vec<u64>,
    slot: HashMap<u64, usize>,
    /// Rows to reuse (never a row the graph still holds).
    free: Vec<usize>,
    live: usize,
    graph: Option<Graph>,
    opts: IndexOptions,
    pub watch: Watch,
    prefilter: Option<Prefilter>,
    /// The graph was dropped because its measured recall was too low, at this many vectors (0: not parked); it is
    /// built again when the collection has twice as many. Saved in the snapshot.
    parked: usize,
    park: std::sync::atomic::AtomicBool,
    fine: Fine,
}

/// What the 8-bit rows lost, 8 more bits a number (`exact`): on disk for the rows of the last compaction, in memory
/// for those written since. A row has the ones in memory, if any, else the ones on disk.
#[derive(Default)]
struct Fine {
    base: Option<crate::exact::Base>,
    /// By row of memory, the row of the file (None: the same).
    at: Option<Vec<u32>>,
    new: HashMap<usize, Box<[i8]>>,
}

/// How far a cosine of an 8-bit row can be from the exact one, with room to spare: a caller's `min` is applied after
/// the exact score, so the first pass must not drop a row this close to it.
pub const ROUGH: f32 = 0.01;

/// A query ready for scoring: normalized, and as 16-bit integers with one scale, so that a row's cosine is an integer
/// dot product (`dot16`; a cosine moves by less than 1e-4 against the f32 query, measured in the tests).
pub struct Prepared {
    pub f: Vec<f32>,
    q: Vec<i16>,
    s: f32,
}

impl Prepared {
    /// From a normalized vector.
    pub fn new(u: Vec<f32>) -> Prepared {
        let m = u.iter().fold(0f32, |m, x| m.max(x.abs()));
        let s = if m > 0.0 { m / 32767.0 } else { 1.0 };
        let q = u.iter().map(|x| (x / s).round().clamp(-32767.0, 32767.0) as i16).collect();
        Prepared { f: u, q, s }
    }
}

/// The vectors as the graph sees them.
struct Rows<'a>(&'a Flat);
impl Space for Rows<'_> {
    #[inline]
    fn sim_q(&self, q: &Prepared, row: u32) -> f32 {
        self.0.cos_at(q, row as usize)
    }
    #[inline]
    fn sim_rows(&self, a: u32, b: u32) -> f32 {
        let d = self.0.dim;
        let (a, b) = (a as usize, b as usize);
        dot8(&self.0.data[a * d..(a + 1) * d], &self.0.data[b * d..(b + 1) * d]) as f32 * self.0.scale[a] * self.0.scale[b]
    }
}

/// A row of 8-bit numbers times a query of 16-bit ones, summed in 32 bits (127 × 32767 × 512 numbers still fits).
#[inline]
fn dot16(a: &[i8], b: &[i16]) -> i32 {
    let mut acc = [0i32; 16];
    let (ca, ra) = a.split_at(a.len() - a.len() % 16);
    let (cb, rb) = b.split_at(ca.len());
    for (x, y) in ca.chunks_exact(16).zip(cb.chunks_exact(16)) {
        for i in 0..16 {
            acc[i] += x[i] as i32 * y[i] as i32;
        }
    }
    let mut s: i32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += *x as i32 * *y as i32;
    }
    s
}

#[inline]
fn dot8(a: &[i8], b: &[i8]) -> i32 {
    let mut acc = [0i32; 16];
    let (ca, ra) = a.split_at(a.len() - a.len() % 16);
    let (cb, rb) = b.split_at(ca.len());
    for (x, y) in ca.chunks_exact(16).zip(cb.chunks_exact(16)) {
        for i in 0..16 {
            acc[i] += x[i] as i32 * y[i] as i32;
        }
    }
    let mut s: i32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += *x as i32 * *y as i32;
    }
    s
}

/// Scale to length 1 (a zero vector stays zero and never matches).
pub fn normalize(v: &mut [f32]) {
    let n = dotf(v, v).sqrt();
    if n > 0.0 {
        for x in v.iter_mut() {
            *x /= n;
        }
    }
}

#[inline]
pub fn dotf(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (ca, ra) = a.split_at(a.len() - a.len() % 8);
    let (cb, rb) = b.split_at(ca.len());
    for (x, y) in ca.chunks_exact(8).zip(cb.chunks_exact(8)) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += x * y;
    }
    s
}

#[inline]
fn dotq(a: &[f32], b: &[i8]) -> f32 {
    let mut acc = [0f32; 8];
    let (ca, ra) = a.split_at(a.len() - a.len() % 8);
    let (cb, rb) = b.split_at(ca.len());
    for (x, y) in ca.chunks_exact(8).zip(cb.chunks_exact(8)) {
        for i in 0..8 {
            acc[i] += x[i] * y[i] as f32;
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += x * *y as f32;
    }
    s
}

fn quantize(u: &[f32]) -> (Vec<i8>, f32) {
    let m = u.iter().fold(0f32, |m, x| m.max(x.abs()));
    if m == 0.0 {
        return (vec![0; u.len()], 0.0);
    }
    let s = m / 127.0;
    (u.iter().map(|x| (x / s).round().clamp(-127.0, 127.0) as i8).collect(), s)
}

/// What `quantize` lost of `u`, in steps of `sc / 254`.
fn rest(u: &[f32], q: &[i8], sc: f32) -> Box<[i8]> {
    if sc == 0.0 {
        return vec![0; u.len()].into();
    }
    u.iter().zip(q).map(|(x, q)| ((x - *q as f32 * sc) / sc * 254.0).round().clamp(-127.0, 127.0) as i8).collect()
}

impl Flat {
    /// Vectors held.
    pub fn len(&self) -> usize {
        self.live
    }

    /// Rows, free ones included: the range of `id_at` (FREE for a free row).
    pub fn rows(&self) -> usize {
        self.ids.len()
    }

    /// Set the index options; the graph is built, rebuilt or dropped by them now.
    pub fn set_options(&mut self, o: IndexOptions) {
        if o != self.opts {
            self.opts = o;
            self.settle();
        }
    }

    /// The vector count at which the graph was parked (0: it is not).
    pub fn parked(&self) -> usize {
        self.parked
    }

    pub fn options(&self) -> &IndexOptions {
        &self.opts
    }

    /// The graph, if the collection has one.
    pub fn graph(&self) -> Option<&Graph> {
        self.graph.as_ref()
    }

    /// The binary pre-filter, if the collection has one.
    pub fn prefilter(&self) -> Option<&Prefilter> {
        self.prefilter.as_ref()
    }

    /// Bytes of the vectors, their ids and their graph (the id map estimated at 24 bytes an entry).
    pub fn bytes(&self) -> usize {
        self.data.len()
            + self.scale.len() * 4
            + self.ids.len() * 8
            + self.slot.len() * 24
            + self.graph.as_ref().map_or(0, |g| g.bytes())
            + self.prefilter.as_ref().map_or(0, |p| p.codes.bytes())
            + self.fine.new.len() * (self.dim + 32)
            + self.fine.at.as_ref().map_or(0, |a| a.len() * 4)
    }

    /// Bytes of the finer half of the vectors on disk (mapped, read a row at a time).
    pub fn exact_bytes(&self) -> u64 {
        self.fine.base.as_ref().map_or(0, crate::exact::mapped)
    }

    /// The stored vector (de-quantized, with its finer half when there is one).
    pub fn get(&self, id: u64) -> Option<Vec<f32>> {
        let s = *self.slot.get(&id)?;
        let mut v = self.row_f32(s);
        if let Some(f) = self.fine_row(s) {
            v.iter_mut().zip(f).for_each(|(x, r)| *x += *r as f32 * self.scale[s] / 254.0);
        }
        Some(v)
    }

    fn fine_row(&self, s: usize) -> Option<&[i8]> {
        if let Some(q) = self.fine.new.get(&s) {
            return Some(q);
        }
        let i = match &self.fine.at {
            None => s,
            Some(a) => *a.get(s)? as usize,
        };
        self.fine.base.as_ref()?.row(i, self.ids[s])
    }

    /// Score the first `n` of a search's results (record id, cosine of the 8-bit row; best first) again with the finer
    /// half of their vectors, and put those in order.
    pub fn refine(&self, u: &Prepared, v: &mut [(u64, f32)], n: usize) {
        if self.fine.base.is_none() && self.fine.new.is_empty() {
            return;
        }
        let n = n.min(v.len());
        for x in &mut v[..n] {
            let Some(&s) = self.slot.get(&x.0) else { continue };
            if let Some(f) = self.fine_row(s) {
                x.1 += dot16(f, &u.q) as f32 * (u.s * self.scale[s] / 254.0);
            }
        }
        v[..n].sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    }

    /// The finer half for `exact::write`, the live rows in order; None when this index has none.
    pub(crate) fn exact_part<'a>(&'a self, name: &'a str) -> Option<crate::exact::Part<'a>> {
        if self.live == 0 || (self.fine.base.is_none() && self.fine.new.is_empty()) {
            return None;
        }
        let each = move |f: &mut dyn FnMut(u64, Option<&[i8]>) -> Result<(), Error>| {
            for (s, id) in self.ids.iter().enumerate().filter(|x| *x.1 != FREE) {
                f(*id, self.fine_row(s))?;
            }
            Ok(())
        };
        Some(crate::exact::Part { name, dim: self.dim, rows: self.live, each: Box::new(each) })
    }

    /// Take the finer half from a file that holds the live rows in order, and drop the ones in memory.
    pub(crate) fn set_exact(&mut self, base: Option<crate::exact::Base>) {
        self.fine = Fine::default();
        let Some(b) = base.filter(|b| b.rows == self.live && b.dim == self.dim) else { return };
        if self.live != self.ids.len() {
            let mut n = 0;
            let at = self.ids.iter().map(|id| if *id == FREE { u32::MAX } else { n += 1; n - 1 }).collect();
            self.fine.at = Some(at);
        }
        self.fine.base = Some(b);
    }

    fn row_f32(&self, s: usize) -> Vec<f32> {
        self.data[s * self.dim..(s + 1) * self.dim].iter().map(|&q| q as f32 * self.scale[s]).collect()
    }

    /// Store a vector (normalized here). The first vector sets the dimension of the index.
    pub fn put(&mut self, id: u64, v: &[f32]) -> Result<(), String> {
        if v.is_empty() {
            return Err("an empty vector".into());
        }
        if self.live == 0 && self.dim != v.len() {
            self.dim = v.len();
            self.clear_rows();
        }
        if v.len() != self.dim {
            return Err(format!("a vector of {} numbers in an index of {}", v.len(), self.dim));
        }
        let mut u = v.to_vec();
        normalize(&mut u);
        let (q, sc) = quantize(&u);
        let row = self.put_raw(id, &q, sc);
        self.fine.new.insert(row, rest(&u, &q, sc));
        if self.prefilter.is_some() {
            let v = self.row_f32(row);
            self.prefilter.as_mut().unwrap().codes.set(row, &v);
        }
        if let Some(mut g) = self.graph.take() {
            g.insert(&Rows(self), row as u32, &Prepared::new(u));
            self.graph = Some(g);
        }
        self.settle();
        Ok(())
    }

    fn clear_rows(&mut self) {
        self.data.clear();
        self.scale.clear();
        self.ids.clear();
        self.slot.clear();
        self.free.clear();
        self.live = 0;
        self.graph = None;
        self.prefilter = None;
        self.fine = Fine::default();
    }

    /// The row of `id` after the write. A row the graph holds is never written again: an overwrite moves the record
    /// to another row and leaves the old one as a dead node.
    fn put_raw(&mut self, id: u64, q: &[i8], sc: f32) -> usize {
        let d = self.dim;
        if let Some(&s) = self.slot.get(&id) {
            if !self.graph.as_ref().is_some_and(|g| g.holds(s as u32)) {
                self.data[s * d..(s + 1) * d].copy_from_slice(q);
                self.scale[s] = sc;
                return s;
            }
            self.graph.as_mut().unwrap().remove(s as u32);
            self.ids[s] = FREE;
            self.fine.new.remove(&s);
            self.slot.remove(&id);
            self.live -= 1;
        }
        let s = match self.free.pop() {
            Some(s) => {
                self.data[s * d..(s + 1) * d].copy_from_slice(q);
                self.scale[s] = sc;
                self.ids[s] = id;
                s
            }
            None => {
                self.ids.push(id);
                self.data.extend_from_slice(q);
                self.scale.push(sc);
                self.ids.len() - 1
            }
        };
        self.slot.insert(id, s);
        self.live += 1;
        s
    }

    pub fn remove(&mut self, id: u64) {
        let Some(s) = self.slot.remove(&id) else { return };
        self.ids[s] = FREE;
        self.fine.new.remove(&s);
        self.live -= 1;
        match self.graph.as_mut() {
            Some(g) if g.holds(s as u32) => g.remove(s as u32),
            _ => self.free.push(s),
        }
        if self.live == 0 {
            let dim = self.dim;
            self.clear_rows();
            self.dim = dim;
        } else {
            self.settle();
        }
    }

    /// Build, rebuild or drop the graph as the options and the size ask: built at `graph_min` vectors, dropped below
    /// half of it, rebuilt when a quarter of its nodes are dead (their rows are freed then) or its parameters change.
    pub fn settle(&mut self) {
        let m = self.opts.prefilter_min;
        let want = m > 0 && self.live >= if self.prefilter.is_some() { m / 2 } else { m };
        let drift = self.prefilter.as_ref().is_some_and(|p| self.live >= p.codes.built_at * 2 || self.live * 2 < p.codes.built_at);
        if !want {
            self.prefilter = None;
        } else if self.prefilter.is_none() || drift {
            self.build_codes();
        }
        if self.park.swap(false, std::sync::atomic::Ordering::Relaxed) && self.graph.is_some() {
            self.parked = self.live.max(1);
            self.graph = None;
            self.watch.reset();
            self.free = (0..self.ids.len()).rev().filter(|&s| self.ids[s] == FREE).collect();
        }
        let o = &self.opts;
        let want = o.graph_min > 0
            && self.live >= if self.graph.is_some() { o.graph_min / 2 } else { o.graph_min }
            && (self.parked == 0 || self.live >= self.parked.saturating_mul(2));
        let stale = self.graph.as_ref().is_some_and(|g| g.deleted * 4 > g.nodes.max(1) || g.p != o.params);
        if self.graph.is_some() == want && !stale {
            return;
        }
        self.graph = None;
        self.free = (0..self.ids.len()).rev().filter(|&s| self.ids[s] == FREE).collect();
        if want {
            self.build();
        }
    }

    /// Binary codes of every row, against the mean of the rows that hold a record now.
    fn build_codes(&mut self) {
        let d = self.dim;
        let mut mean = vec![0f64; d];
        for s in (0..self.ids.len()).filter(|&s| self.ids[s] != FREE) {
            let sc = self.scale[s] as f64;
            for (m, &x) in mean.iter_mut().zip(&self.data[s * d..(s + 1) * d]) {
                *m += x as f64 * sc;
            }
        }
        let n = self.live.max(1) as f64;
        let mut c = Codes::new(d, mean.into_iter().map(|m| (m / n) as f32).collect(), self.live);
        let mut v = vec![0f32; d];
        for s in 0..self.ids.len() {
            for (o, &x) in v.iter_mut().zip(&self.data[s * d..(s + 1) * d]) {
                *o = x as f32 * self.scale[s];
            }
            c.set(s, &v);
        }
        self.prefilter = Some(Prefilter { codes: c, watch: Watch::default(), widen: Default::default() });
    }

    /// The rows to rescore for a search of `depth` results: the best of the binary codes, among the rows set in
    /// `only` that pass `ok`. None when the collection has no codes, or when the rows asked are so many that a full
    /// scan costs about the same.
    pub fn prefilter_rows(&self, u: &Prepared, depth: usize, only: Option<&[u64]>, ok: &dyn Fn(usize) -> bool) -> Option<Vec<usize>> {
        let p = self.prefilter.as_ref()?;
        let widen = p.widen.load(std::sync::atomic::Ordering::Relaxed).min(30);
        let r = depth.saturating_mul(100).max(self.live / 32).checked_shl(widen).unwrap_or(usize::MAX);
        if r.saturating_mul(4) >= self.live {
            return None;
        }
        let q = p.codes.query(&u.f);
        Some(p.codes.top(&q, r, only, &|row| self.ids[row] != FREE && ok(row)))
    }

    /// Whether this search is a sample of the pre-filter's recall.
    pub fn prefilter_sample(&self) -> bool {
        self.prefilter.as_ref().is_some_and(|p| p.watch.sample(self.opts.sample_every))
    }

    /// Record a sample of the pre-filter: its answer against the scan's (record ids, best first); widen the rows it
    /// rescores when 8 samples say its recall@10 is below `min_recall`.
    pub fn prefilter_record(&self, got: &[u64], scan: &[u64]) {
        let Some(p) = self.prefilter.as_ref() else { return };
        let k = scan.len().min(10);
        if k == 0 {
            return;
        }
        let hit = got.iter().take(k).filter(|x| scan[..k].contains(x)).count();
        p.watch.record(hit as f32 / k as f32);
        let (n, r) = p.watch.state();
        if n >= 8 && r < self.opts.min_recall {
            p.widen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            p.watch.reset_samples();
        }
    }

    /// A new graph over every row that holds a record.
    fn build(&mut self) {
        self.watch.reset();
        let mut g = Graph::new(self.opts.params.clone());
        for s in 0..self.ids.len() {
            if self.ids[s] != FREE {
                let mut u = self.row_f32(s);
                normalize(&mut u);
                g.insert(&Rows(self), s as u32, &Prepared::new(u));
            }
        }
        self.graph = Some(g);
    }

    /// The `k` best rows by cosine to a prepared query, found through the graph, best first, among the rows that
    /// pass `ok`; None when the collection has no graph. `ef`: candidates kept (default the graph's `ef_search`).
    pub fn graph_top(&self, u: &Prepared, k: usize, ef: Option<usize>, ok: &dyn Fn(usize) -> bool) -> Option<Vec<(usize, f32)>> {
        let g = self.graph.as_ref()?;
        let ef = ef.unwrap_or(g.p.ef_search).max(k);
        Some(g.search(&Rows(self), u, k, ef, &|r| ok(r as usize)).into_iter().map(|c| (c.1 as usize, c.0)).collect())
    }

    /// Whether the graph answers now (its measured recall is high enough), and whether this search is a sample (answer
    /// by the scan, then `record` the graph's recall against it).
    pub fn graph_turn(&self) -> (bool, bool) {
        if self.graph.is_none() {
            return (false, false);
        }
        let sample = self.watch.sample(self.opts.sample_every);
        let (n, r) = self.watch.state();
        (n >= 16 && r >= self.opts.min_recall, sample)
    }

    /// Record a sample: the graph's answer against the scan's (record ids, best first; recall of the first 10).
    pub fn record(&self, graph: &[u64], scan: &[u64]) {
        let k = scan.len().min(10);
        if k == 0 {
            return;
        }
        let want = &scan[..k];
        let hit = graph.iter().take(k).filter(|x| want.contains(x)).count();
        self.watch.record(hit as f32 / k as f32);
        // clearly below the line after 64 samples: the graph costs and does not answer; drop it at the next write
        let (n, r) = self.watch.state();
        if n >= 64 && r < self.opts.min_recall - 0.10 {
            self.park.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The query normalized and quantized (`Prepared`), or why it does not fit this index.
    pub fn prepare(&self, q: &[f32]) -> Result<Prepared, String> {
        if q.len() != self.dim {
            return Err(format!("a query of {} numbers in an index of {}", q.len(), self.dim));
        }
        let mut u = q.to_vec();
        normalize(&mut u);
        Ok(Prepared::new(u))
    }

    /// The row of a record's vector.
    pub fn slot_of(&self, id: u64) -> Option<usize> {
        self.slot.get(&id).copied()
    }

    /// The record id of a row.
    #[inline]
    pub fn id_at(&self, s: usize) -> u64 {
        self.ids[s]
    }

    /// Cosine of a prepared query (`prepare`) and the vector of row `s`.
    #[inline]
    pub fn cos_at(&self, u: &Prepared, s: usize) -> f32 {
        dot16(&self.data[s * self.dim..(s + 1) * self.dim], &u.q) as f32 * (u.s * self.scale[s])
    }

    /// Cosine similarity of every vector that passes `keep` (the query is normalized here).
    pub fn scan(&self, q: &[f32], keep: &dyn Fn(u64) -> bool) -> Result<Vec<(u64, f32)>, String> {
        if self.live == 0 {
            return Ok(vec![]);
        }
        if q.len() != self.dim {
            return Err(format!("a query of {} numbers in an index of {}", q.len(), self.dim));
        }
        let mut u = q.to_vec();
        normalize(&mut u);
        let mut out = Vec::new();
        for (s, id) in self.ids.iter().enumerate() {
            if *id != FREE && keep(*id) {
                out.push((*id, dotq(&u, &self.data[s * self.dim..(s + 1) * self.dim]) * self.scale[s]));
            }
        }
        Ok(out)
    }


    pub fn encode(&self, w: &mut W) {
        w.uv(self.dim as u64).uv(self.live as u64);
        for (s, id) in self.ids.iter().enumerate() {
            if *id == FREE {
                continue;
            }
            w.u64(*id).f32(self.scale[s]);
            w.raw(&self.data[s * self.dim..(s + 1) * self.dim].iter().map(|&x| x as u8).collect::<Vec<u8>>());
        }
    }

    /// The graph in the numbering `decode` gives the rows (the live rows in order): a flag, then the graph.
    pub fn encode_graph(&self, w: &mut W) {
        match &self.graph {
            None if self.parked > 0 => {
                w.u8(2).uv(self.parked as u64);
            }
            None => {
                w.u8(0);
            }
            Some(g) => {
                w.u8(1);
                let mut map = vec![u32::MAX; self.ids.len()];
                let mut n = 0u32;
                for (s, id) in self.ids.iter().enumerate() {
                    if *id != FREE {
                        map[s] = n;
                        n += 1;
                    }
                }
                g.encode(w, &map);
            }
        }
    }

    /// Read what `encode_graph` wrote (right after `decode` of the same index).
    pub fn decode_graph(&mut self, r: &mut R) -> Result<(), Error> {
        match r.u8()? {
            0 => {}
            1 => self.graph = Some(Graph::decode(r, self.ids.len())?),
            2 => self.parked = r.uv()? as usize,
            x => return Err(Error::Corrupt(format!("vector graph: kind {x}"))),
        }
        Ok(())
    }

    /// Whether the snapshot must keep a graph section for this index (a graph, or a parked one).
    pub fn has_graph_state(&self) -> bool {
        self.graph.is_some() || self.parked > 0
    }

    pub fn decode(r: &mut R) -> Result<Flat, Error> {
        let mut f = Flat { dim: r.uv()? as usize, ..Default::default() };
        let n = r.uv()? as usize;
        f.data.reserve(n.min(1 << 24) * f.dim);
        for _ in 0..n {
            let id = r.u64()?;
            let sc = r.f32()?;
            let q: Vec<i8> = r.take(f.dim)?.iter().map(|&x| x as i8).collect();
            f.put_raw(id, &q, sc);
        }
        Ok(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_and_remove() {
        let mut f = Flat::default();
        f.put(1, &[1.0, 0.0, 0.0]).unwrap();
        f.put(2, &[0.0, 1.0, 0.0]).unwrap();
        f.put(3, &[0.9, 0.1, 0.0]).unwrap();
        let mut s = f.scan(&[1.0, 0.0, 0.0], &|_| true).unwrap();
        s.sort_by(|a, b| b.1.total_cmp(&a.1));
        assert_eq!(s[0].0, 1);
        assert_eq!(s[1].0, 3);
        f.remove(1);
        assert_eq!(f.len(), 2);
        assert!(f.get(1).is_none());
        assert!((f.get(3).unwrap()[0] - 0.9939).abs() < 1e-2);
        assert!(f.put(4, &[1.0, 2.0]).is_err());
        let mut w = W::default();
        f.encode(&mut w);
        let g = Flat::decode(&mut R::new(&w.0)).unwrap();
        assert_eq!(g.scan(&[0.0, 1.0, 0.0], &|_| true).unwrap(), f.scan(&[0.0, 1.0, 0.0], &|_| true).unwrap());
    }

    #[test]
    fn quantized_cosine_is_close() {
        // pseudo-random unit vectors of 256 numbers: the cosine from 8 bits differs from f32 by < 0.01
        let mut x = 12345u64;
        let mut rnd = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        let mut f = Flat::default();
        let vs: Vec<Vec<f32>> = (0..50).map(|_| (0..256).map(|_| rnd()).collect()).collect();
        for (i, v) in vs.iter().enumerate() {
            f.put(i as u64, v).unwrap();
        }
        let q: Vec<f32> = (0..256).map(|_| rnd()).collect();
        let mut qn = q.clone();
        normalize(&mut qn);
        for (id, c) in f.scan(&q, &|_| true).unwrap() {
            let mut v = vs[id as usize].clone();
            normalize(&mut v);
            assert!((c - dotf(&qn, &v)).abs() < 0.01, "{c} vs {}", dotf(&qn, &v));
        }
    }

    #[test]
    fn integer_query_cosine_is_the_f32_one() {
        let mut x = 99u64;
        let mut rnd = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        let mut f = Flat::default();
        for i in 0..200 {
            f.put(i, &(0..256).map(|_| rnd()).collect::<Vec<f32>>()).unwrap();
        }
        let q: Vec<f32> = (0..256).map(|_| rnd()).collect();
        let u = f.prepare(&q).unwrap();
        for (id, c) in f.scan(&q, &|_| true).unwrap() {
            let r = f.slot_of(id).unwrap();
            assert!((f.cos_at(&u, r) - c).abs() < 1e-4, "{} vs {c}", f.cos_at(&u, r));
        }
    }

    #[test]
    fn dot_matches_naive() {
        let a: Vec<f32> = (0..37).map(|i| i as f32 * 0.1).collect();
        let b: Vec<f32> = (0..37).map(|i| 1.0 - i as f32 * 0.01).collect();
        let naive: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((dotf(&a, &b) - naive).abs() < 1e-3);
    }

    #[test]
    fn rows_are_reused_and_the_graph_finds_the_scan_answers() {
        let mut x = 777u64;
        let mut rnd = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        let mut f = Flat::default();
        f.set_options(IndexOptions { graph_min: 300, ..Default::default() });
        let vs: Vec<Vec<f32>> = (0..2000).map(|_| (0..24).map(|_| rnd()).collect()).collect();
        for (i, v) in vs.iter().enumerate().take(299) {
            f.put(i as u64, v).unwrap();
        }
        assert!(f.graph().is_none());
        for (i, v) in vs.iter().enumerate().skip(299) {
            f.put(i as u64, v).unwrap();
        }
        assert_eq!(f.graph().unwrap().nodes, 2000);
        let recall = |f: &Flat| {
            let mut hit = 0;
            for qi in 0..50 {
                let q: Vec<f32> = (0..24).map(|j| ((qi * 7 + j) % 11) as f32 - 5.0).collect();
                let u = f.prepare(&q).unwrap();
                let mut all = f.scan(&q, &|_| true).unwrap();
                all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                let want: Vec<u64> = all.iter().take(10).map(|x| x.0).collect();
                let got: Vec<u64> = f.graph_top(&u, 10, Some(64), &|_| true).unwrap().into_iter().map(|(r, _)| f.id_at(r)).collect();
                hit += got.iter().filter(|g| want.contains(g)).count();
            }
            hit as f64 / 500.0
        };
        assert!(recall(&f) >= 0.95, "{}", recall(&f));
        // delete and overwrite: dead nodes never come back, overwritten records move to new rows
        for i in (0..2000u64).step_by(5) {
            f.remove(i);
        }
        for i in (1..2000u64).step_by(7).filter(|i| i % 5 != 0) {
            f.put(i, &vs[(i as usize * 13) % 2000]).unwrap();
        }
        let u = f.prepare(&vs[3]).unwrap();
        let got = f.graph_top(&u, 50, Some(100), &|_| true).unwrap();
        assert!(got.iter().all(|(r, _)| f.id_at(*r) != FREE && f.id_at(*r) % 5 != 0));
        assert!(recall(&f) >= 0.9, "{}", recall(&f));
        // the snapshot form: rows renumbered, the graph with them
        let mut w = W::default();
        f.encode(&mut w);
        f.encode_graph(&mut w);
        let mut r = R::new(&w.0);
        let mut g = Flat::decode(&mut r).unwrap();
        g.decode_graph(&mut r).unwrap();
        assert!(r.done());
        assert_eq!(g.len(), f.len());
        assert!(recall(&g) >= 0.9, "{}", recall(&g));
        // a quarter dead: rebuilt; below half the line: dropped and the rows freed
        for i in (1..2000u64).step_by(2) {
            f.remove(i);
        }
        assert!(f.graph().is_some_and(|g| g.deleted * 4 <= g.nodes));
        for i in 0..2000u64 {
            if i % 20 != 4 {
                f.remove(i);
            }
        }
        assert_eq!(f.len(), 100);
        assert!(f.graph().is_none());
        let rows = f.rows();
        for i in 5000..5100u64 {
            f.put(i, &vs[(i % 2000) as usize]).unwrap();
        }
        assert_eq!(f.rows(), rows);
    }
}
