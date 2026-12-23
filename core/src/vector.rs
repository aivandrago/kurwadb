//! Vector similarity: a flat index of unit vectors, scanned in full.
//!
//! At the sizes of one operator's knowledge (hundreds to tens of thousands of items) a full scan is exact up to the
//! quantization and takes microseconds to a few milliseconds; a graph index (HNSW) would cost memory, build time and
//! recall for no gain. PERFORMANCE.md has the measured times.
//!
//! A stored vector is quantized to 8 bits with its own scale (a quarter of the memory of f32; the cosine moves by less
//! than 0.01, measured in the tests). The query stays f32.

use std::collections::HashMap;

use crate::enc::{R, W};
use crate::Error;

#[derive(Default)]
pub struct Flat {
    pub dim: usize,
    data: Vec<i8>,
    scale: Vec<f32>,
    ids: Vec<u64>,
    slot: HashMap<u64, usize>,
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

impl Flat {
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// The stored vector (de-quantized).
    pub fn get(&self, id: u64) -> Option<Vec<f32>> {
        self.slot.get(&id).map(|&s| self.data[s * self.dim..(s + 1) * self.dim].iter().map(|&q| q as f32 * self.scale[s]).collect())
    }

    /// Store a vector (normalized here). The first vector sets the dimension of the index.
    pub fn put(&mut self, id: u64, v: &[f32]) -> Result<(), String> {
        if v.is_empty() {
            return Err("an empty vector".into());
        }
        if self.ids.is_empty() && self.dim != v.len() {
            self.dim = v.len();
            self.data.clear();
        }
        if v.len() != self.dim {
            return Err(format!("a vector of {} numbers in an index of {}", v.len(), self.dim));
        }
        let mut u = v.to_vec();
        normalize(&mut u);
        let (q, sc) = quantize(&u);
        self.put_raw(id, &q, sc);
        Ok(())
    }

    fn put_raw(&mut self, id: u64, q: &[i8], sc: f32) {
        match self.slot.get(&id) {
            Some(&s) => {
                self.data[s * self.dim..(s + 1) * self.dim].copy_from_slice(q);
                self.scale[s] = sc;
            }
            None => {
                self.slot.insert(id, self.ids.len());
                self.ids.push(id);
                self.data.extend_from_slice(q);
                self.scale.push(sc);
            }
        }
    }

    pub fn remove(&mut self, id: u64) {
        let Some(s) = self.slot.remove(&id) else { return };
        let last = self.ids.len() - 1;
        if s != last {
            let moved = self.ids[last];
            self.ids[s] = moved;
            self.scale[s] = self.scale[last];
            self.slot.insert(moved, s);
            let (head, tail) = self.data.split_at_mut(last * self.dim);
            head[s * self.dim..(s + 1) * self.dim].copy_from_slice(&tail[..self.dim]);
        }
        self.ids.pop();
        self.scale.pop();
        self.data.truncate(last * self.dim);
    }

    /// Cosine similarity of every vector that passes `keep` (the query is normalized here).
    pub fn scan(&self, q: &[f32], keep: &dyn Fn(u64) -> bool) -> Result<Vec<(u64, f32)>, String> {
        if self.ids.is_empty() {
            return Ok(vec![]);
        }
        if q.len() != self.dim {
            return Err(format!("a query of {} numbers in an index of {}", q.len(), self.dim));
        }
        let mut u = q.to_vec();
        normalize(&mut u);
        let mut out = Vec::new();
        for (s, id) in self.ids.iter().enumerate() {
            if keep(*id) {
                out.push((*id, dotq(&u, &self.data[s * self.dim..(s + 1) * self.dim]) * self.scale[s]));
            }
        }
        Ok(out)
    }

    pub fn encode(&self, w: &mut W) {
        w.uv(self.dim as u64).uv(self.ids.len() as u64);
        for (s, id) in self.ids.iter().enumerate() {
            w.u64(*id).f32(self.scale[s]);
            w.raw(&self.data[s * self.dim..(s + 1) * self.dim].iter().map(|&x| x as u8).collect::<Vec<u8>>());
        }
    }

    pub fn decode(r: &mut R) -> Result<Flat, Error> {
        let mut f = Flat { dim: r.uv()? as usize, ..Default::default() };
        let n = r.uv()? as usize;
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
    fn dot_matches_naive() {
        let a: Vec<f32> = (0..37).map(|i| i as f32 * 0.1).collect();
        let b: Vec<f32> = (0..37).map(|i| 1.0 - i as f32 * 0.01).collect();
        let naive: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((dotf(&a, &b) - naive).abs() < 1e-3);
    }
}
