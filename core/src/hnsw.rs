//! A navigable small-world graph over the rows of a vector index (HNSW, Malkov and Yashunin 2016), built only when a
//! collection has many vectors (ADR 0020): below the line a full scan is exact and fast enough.
//!
//! Nodes are the rows of `vector::Flat` (stable while the graph exists). Level 0 keeps up to `2 m` neighbors a node in
//! one flat array; the few nodes above level 0 keep their upper lists in a map. Neighbors are chosen with the paper's
//! heuristic (a candidate is kept when it is closer to the new node than to every neighbor kept so far), and the
//! list is filled up with the closest of the rest, which helps tightly clustered data. A deleted row stays in the
//! graph as a way through (it is never returned) until the graph is rebuilt.
//!
//! Similarity is the cosine of the int8 rows (the same numbers the full scan uses), so a hit's score does not
//! depend on the path that found it.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use crate::enc::{R, W};
use crate::vector::Prepared;
use crate::Error;

const NONE: u32 = u32::MAX;
/// Level of a row that is not in the graph.
const OUT: u8 = u8::MAX;

/// What the graph needs of the vectors: cosine of a (normalized) query and a row, and of two rows.
pub trait Space {
    fn sim_q(&self, q: &Prepared, row: u32) -> f32;
    fn sim_rows(&self, a: u32, b: u32) -> f32;
}

/// (similarity, row): ordered by similarity, then the lower row first.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct C(pub f32, pub u32);
impl Eq for C {}
impl PartialOrd for C {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for C {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0).then(o.1.cmp(&self.1))
    }
}

/// The same, reversed: a min-heap of the results, its root the worst kept.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rev(std::cmp::Reverse<C>);

#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    /// Neighbors a node above level 0 (level 0: twice as many).
    pub m: usize,
    /// Candidates kept while inserting.
    pub ef_construction: usize,
    /// Candidates kept while searching (at least k).
    pub ef_search: usize,
}

impl Default for Params {
    fn default() -> Self {
        Params { m: 16, ef_construction: 100, ef_search: 96 }
    }
}

pub struct Graph {
    pub p: Params,
    m0: usize,
    level: Vec<u8>,
    l0: Vec<u32>,
    n0: Vec<u8>,
    up: HashMap<u32, Vec<Vec<u32>>>,
    entry: u32,
    top: u8,
    dead: Vec<u64>,
    pub deleted: usize,
    pub nodes: usize,
    rng: u64,
}

/// A bit a row, made for one search.
struct Bits(Vec<u64>);
impl Bits {
    fn new(n: usize) -> Self {
        Bits(vec![0; n.div_ceil(64)])
    }
    #[inline]
    fn set(&mut self, i: u32) -> bool {
        let (w, b) = ((i >> 6) as usize, 1u64 << (i & 63));
        let was = self.0[w] & b != 0;
        self.0[w] |= b;
        was
    }
}

impl Graph {
    pub fn new(p: Params) -> Self {
        let m0 = p.m * 2;
        Graph { p, m0, level: vec![], l0: vec![], n0: vec![], up: HashMap::new(), entry: NONE, top: 0, dead: vec![], deleted: 0, nodes: 0, rng: 0x9E37_79B9_7F4A_7C15 }
    }

    /// Bytes held (the level-0 array, the upper lists, levels and marks).
    pub fn bytes(&self) -> usize {
        self.l0.len() * 4 + self.n0.len() + self.level.len() + self.dead.len() * 8 + self.up.values().map(|v| 16 + v.iter().map(|l| 24 + l.len() * 4).sum::<usize>()).sum::<usize>()
    }

    fn grow(&mut self, rows: usize) {
        if self.level.len() < rows {
            self.level.resize(rows, OUT);
            self.n0.resize(rows, 0);
            self.l0.resize(rows * self.m0, NONE);
            self.dead.resize(rows.div_ceil(64), 0);
        }
    }

    #[inline]
    fn is_dead(&self, r: u32) -> bool {
        self.dead[(r >> 6) as usize] & (1u64 << (r & 63)) != 0
    }

    pub fn contains(&self, r: u32) -> bool {
        (r as usize) < self.level.len() && self.level[r as usize] != OUT && !self.is_dead(r)
    }

    /// Whether row `r` is a node of the graph, dead or alive (its row must not be reused).
    pub fn holds(&self, r: u32) -> bool {
        (r as usize) < self.level.len() && self.level[r as usize] != OUT
    }

    fn neighbors(&self, r: u32, lvl: u8) -> &[u32] {
        if lvl == 0 {
            let o = r as usize * self.m0;
            &self.l0[o..o + self.n0[r as usize] as usize]
        } else {
            &self.up[&r][lvl as usize - 1]
        }
    }

    fn set_neighbors(&mut self, r: u32, lvl: u8, v: &[u32]) {
        if lvl == 0 {
            let o = r as usize * self.m0;
            self.l0[o..o + v.len()].copy_from_slice(v);
            self.n0[r as usize] = v.len() as u8;
        } else {
            let l = &mut self.up.get_mut(&r).unwrap()[lvl as usize - 1];
            l.clear();
            l.extend_from_slice(v);
        }
    }

    fn random_level(&mut self) -> u8 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let u = ((self.rng >> 11) as f64 + 1.0) / (1u64 << 53) as f64;
        let ml = 1.0 / (self.p.m as f64).ln();
        ((-u.ln() * ml).floor() as u64).min(30) as u8
    }

    /// The `ef` best rows of level `lvl` reached from `eps`, best first. Only rows that pass `ok` are results; every
    /// row is a way through.
    fn layer(&self, sp: &dyn Space, q: &Prepared, eps: &[C], ef: usize, lvl: u8, seen: &mut Bits, ok: &dyn Fn(u32) -> bool) -> Vec<C> {
        let mut cand: BinaryHeap<C> = BinaryHeap::new();
        let mut res: BinaryHeap<Rev> = BinaryHeap::new();
        for &e in eps {
            seen.set(e.1);
            cand.push(e);
            if ok(e.1) {
                res.push(Rev(std::cmp::Reverse(e)));
            }
        }
        while res.len() > ef {
            res.pop();
        }
        while let Some(c) = cand.pop() {
            if res.len() >= ef && c.0 < res.peek().unwrap().0 .0 .0 {
                break;
            }
            for &nb in self.neighbors(c.1, lvl) {
                if seen.set(nb) {
                    continue;
                }
                let s = sp.sim_q(q, nb);
                if res.len() < ef || s > res.peek().unwrap().0 .0 .0 {
                    cand.push(C(s, nb));
                    if ok(nb) {
                        res.push(Rev(std::cmp::Reverse(C(s, nb))));
                        if res.len() > ef {
                            res.pop();
                        }
                    }
                }
            }
        }
        let mut v: Vec<C> = res.into_iter().map(|r| r.0 .0).collect();
        v.sort_by(|a, b| b.cmp(a));
        v
    }

    /// Greedy descent from the entry to level `to` (exclusive), the best row a level.
    fn descend(&self, sp: &dyn Space, q: &Prepared, to: u8) -> C {
        let mut cur = C(sp.sim_q(q, self.entry), self.entry);
        let mut lvl = self.top;
        while lvl > to {
            loop {
                let mut moved = false;
                for &nb in self.neighbors(cur.1, lvl) {
                    let s = sp.sim_q(q, nb);
                    if s > cur.0 {
                        cur = C(s, nb);
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            lvl -= 1;
        }
        cur
    }

    /// The paper's neighbor heuristic over candidates (best first), filled up to `m` with the closest of the rest.
    fn select(sp: &dyn Space, cands: &[C], m: usize) -> Vec<u32> {
        let mut out: Vec<C> = Vec::with_capacity(m);
        let mut rest: Vec<u32> = Vec::new();
        for &c in cands {
            if out.len() >= m {
                break;
            }
            if out.iter().all(|r| sp.sim_rows(c.1, r.1) < c.0) {
                out.push(c);
            } else {
                rest.push(c.1);
            }
        }
        let mut v: Vec<u32> = out.into_iter().map(|c| c.1).collect();
        for r in rest {
            if v.len() >= m {
                break;
            }
            v.push(r);
        }
        v
    }

    /// Add row `r` (its normalized vector `q`) to the graph.
    pub fn insert(&mut self, sp: &dyn Space, r: u32, q: &Prepared) {
        self.grow(r as usize + 1);
        if self.level[r as usize] != OUT {
            return;
        }
        let l = self.random_level();
        self.level[r as usize] = l;
        self.n0[r as usize] = 0;
        if l > 0 {
            self.up.insert(r, vec![Vec::new(); l as usize]);
        }
        self.nodes += 1;
        if self.entry == NONE {
            self.entry = r;
            self.top = l;
            return;
        }
        let rows = self.level.len();
        let mut ep = vec![self.descend(sp, q, l.min(self.top))];
        let ef = self.p.ef_construction;
        let mut lvl = l.min(self.top) as i32;
        while lvl >= 0 {
            let lv = lvl as u8;
            let mut seen = Bits::new(rows);
            seen.set(r);
            let w = self.layer(sp, q, &ep, ef, lv, &mut seen, &|x| !self.is_dead(x));
            let cap = if lv == 0 { self.m0 } else { self.p.m };
            let nbs = Self::select(sp, &w, self.p.m.min(cap));
            self.set_neighbors(r, lv, &nbs);
            for &nb in &nbs {
                let cur = self.neighbors(nb, lv);
                if cur.len() < cap {
                    let mut v = cur.to_vec();
                    v.push(r);
                    self.set_neighbors(nb, lv, &v);
                } else {
                    let mut cs: Vec<C> = cur.iter().map(|&x| C(sp.sim_rows(nb, x), x)).collect();
                    cs.push(C(sp.sim_rows(nb, r), r));
                    cs.sort_by(|a, b| b.cmp(a));
                    let v = Self::select(sp, &cs, cap);
                    self.set_neighbors(nb, lv, &v);
                }
            }
            if !w.is_empty() {
                ep = w;
            }
            lvl -= 1;
        }
        if l > self.top {
            self.top = l;
            self.entry = r;
        }
    }

    /// Row `r` is deleted: never a result again; it stays a way through until a rebuild.
    pub fn remove(&mut self, r: u32) {
        if self.contains(r) {
            self.dead[(r >> 6) as usize] |= 1u64 << (r & 63);
            self.deleted += 1;
        }
    }

    /// The `k` best rows that pass `ok`, best first, with `ef` candidates (at least k).
    pub fn search(&self, sp: &dyn Space, q: &Prepared, k: usize, ef: usize, ok: &dyn Fn(u32) -> bool) -> Vec<C> {
        if self.entry == NONE || k == 0 {
            return vec![];
        }
        let ep = self.descend(sp, q, 0);
        let mut seen = Bits::new(self.level.len());
        let mut v = self.layer(sp, q, &[ep], ef.max(k), 0, &mut seen, &|x| !self.is_dead(x) && ok(x));
        v.truncate(k);
        v
    }

    /// The graph with rows renumbered (`map[old] = new`, NONE: dropped): what a snapshot keeps. Dead rows are dropped
    /// with their links.
    pub fn encode(&self, w: &mut W, map: &[u32]) {
        let live = |r: u32| (r as usize) < map.len() && map[r as usize] != NONE && !self.is_dead(r);
        w.uv(self.p.m as u64).uv(self.p.ef_construction as u64).uv(self.p.ef_search as u64);
        let mut entry = if self.entry != NONE && live(self.entry) { self.entry } else { NONE };
        let mut top = self.top;
        if entry == NONE {
            // the highest live node
            top = 0;
            for (r, &l) in self.level.iter().enumerate() {
                if l != OUT && live(r as u32) && (entry == NONE || l > top) {
                    entry = r as u32;
                    top = l;
                }
            }
        }
        w.u32(if entry == NONE { NONE } else { map[entry as usize] }).u8(top);
        let n = map.iter().filter(|x| **x != NONE).count();
        w.uv(n as u64);
        let mut order: Vec<(u32, u32)> = map.iter().enumerate().filter(|(_, &nw)| nw != NONE).map(|(o, &nw)| (nw, o as u32)).collect();
        order.sort_unstable();
        for (_, o) in order {
            let lv = if self.holds(o) && live(o) { self.level[o as usize] } else { OUT };
            w.u8(lv);
            if lv == OUT {
                continue;
            }
            for l in 0..=lv {
                let nb: Vec<u32> = self.neighbors(o, l).iter().filter(|&&x| live(x)).map(|&x| map[x as usize]).collect();
                w.uv(nb.len() as u64);
                for x in nb {
                    w.u32(x);
                }
            }
        }
    }

    pub fn decode(r: &mut R, rows: usize) -> Result<Graph, Error> {
        let bad = |m: &str| Error::Corrupt(format!("vector graph: {m}"));
        let p = Params { m: r.uv()? as usize, ef_construction: r.uv()? as usize, ef_search: r.uv()? as usize };
        if p.m < 2 || p.m > 120 {
            return Err(bad("neighbors out of range"));
        }
        let mut g = Graph::new(p);
        g.entry = r.u32()?;
        g.top = r.u8()?;
        let n = r.uv()? as usize;
        if n != rows || (g.entry != NONE && g.entry as usize >= n) {
            return Err(bad("rows do not match the vectors"));
        }
        g.grow(n);
        for row in 0..n as u32 {
            let lv = r.u8()?;
            g.level[row as usize] = lv;
            if lv == OUT {
                continue;
            }
            g.nodes += 1;
            if lv > 0 {
                g.up.insert(row, vec![Vec::new(); lv as usize]);
            }
            for l in 0..=lv {
                let c = r.uv()? as usize;
                let cap = if l == 0 { g.m0 } else { g.p.m };
                if c > cap {
                    return Err(bad("too many neighbors"));
                }
                let mut v = Vec::with_capacity(c);
                for _ in 0..c {
                    let x = r.u32()?;
                    if x as usize >= n {
                        return Err(bad("a neighbor outside the rows"));
                    }
                    v.push(x);
                }
                g.set_neighbors(row, l, &v);
            }
        }
        if g.entry != NONE && (g.level[g.entry as usize] == OUT || g.level[g.entry as usize] != g.top) {
            return Err(bad("the entry is not the top node"));
        }
        Ok(g)
    }
}
