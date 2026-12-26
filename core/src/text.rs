//! Full-text search: an in-memory inverted index with BM25 (k1 = 1.2, b = 0.75, the same constants as SQLite FTS5).
//!
//! Terms are lower-cased words of letters, digits and `_` (two characters or more, stop words dropped), stemmed with
//! the Snowball English stemmer (FTS5 `porter` does the same job). A document has one or more weighted parts
//! (a heading weighted 2, the text 1), like FTS5's per-column weights.
//!
//! Memory: terms are interned (a term is stored once), a posting is 8 bytes (document slot, weighted frequency), and a
//! document keeps the ids of its terms (4 bytes each) so that it can be removed without its text. The index is saved
//! whole in snapshots, so opening a store does not tokenize its documents again.

use std::collections::HashMap;

use rust_stemmers::{Algorithm, Stemmer};

use crate::enc::{R, W};
use crate::Error;

const K1: f32 = 1.2;
const B: f32 = 0.75;
const FREE: u64 = u64::MAX;

const STOP: &[&str] = &[
    "an", "to", "of", "in", "on", "is", "it", "be", "by", "at", "as", "or", "if", "do", "we", "me", "my", "no", "so", "up", "the", "and", "for", "with",
    "this", "that", "from", "are", "was", "not", "but", "you", "all", "can", "has", "have", "its", "our", "into", "out", "when", "what", "which", "will",
    "one", "there", "their", "then", "than", "also", "only", "how", "who", "why", "where",
];

pub struct Analyzer {
    stem: Stemmer,
}

impl Default for Analyzer {
    fn default() -> Self {
        Analyzer { stem: Stemmer::create(Algorithm::English) }
    }
}

/// A text that starts with this is already terms, separated by spaces (as another engine's tokenizer made them): taken
/// as given, nothing lower-cased, stemmed or dropped. A query of such terms is scored as SQLite FTS5 scores an OR of
/// them: every term as often as it is given, and FTS5's IDF (`ln((N - n + 0.5) / (n + 0.5))`, 1e-6 when not above 0).
pub const TERMS: char = '\u{1}';

impl Analyzer {
    /// The terms of a text, in order, repeats kept.
    pub fn terms(&self, text: &str) -> Vec<String> {
        if let Some(t) = text.strip_prefix(TERMS) {
            return t.split(' ').filter(|x| !x.is_empty()).map(str::to_string).collect();
        }
        let mut out = Vec::new();
        let mut w = String::new();
        let flush = |w: &mut String, out: &mut Vec<String>| {
            if w.chars().count() >= 2 && !STOP.contains(&w.as_str()) {
                out.push(self.stem.stem(w).into_owned());
            }
            w.clear();
        };
        for c in text.chars() {
            if c.is_alphanumeric() || c == '_' {
                for l in c.to_lowercase() {
                    w.push(l);
                }
            } else if !w.is_empty() {
                flush(&mut w, &mut out);
            }
        }
        if !w.is_empty() {
            flush(&mut w, &mut out);
        }
        out
    }
}

#[derive(Default)]
pub struct Index {
    vocab: HashMap<String, u32>,
    terms: Vec<String>,
    /// by term id: (document slot, weighted term frequency)
    post: Vec<Vec<(u32, f32)>>,
    /// by slot: the document id (FREE when the slot is free), its weighted length, its term ids
    ids: Vec<u64>,
    dl: Vec<f32>,
    of: Vec<Vec<u32>>,
    slot: HashMap<u64, u32>,
    free: Vec<u32>,
    total: f64,
}

impl Index {
    pub fn len(&self) -> usize {
        self.slot.len()
    }

    pub fn contains(&self, id: u64) -> bool {
        self.slot.contains_key(&id)
    }

    fn term_id(&mut self, t: String) -> u32 {
        if let Some(&i) = self.vocab.get(&t) {
            return i;
        }
        let i = self.terms.len() as u32;
        self.terms.push(t.clone());
        self.vocab.insert(t, i);
        self.post.push(Vec::new());
        i
    }

    pub fn put(&mut self, a: &Analyzer, id: u64, parts: &[(f32, String)]) {
        self.remove(id);
        let mut tf: HashMap<u32, f32> = HashMap::new();
        let mut len = 0f32;
        for (w, text) in parts {
            for t in a.terms(text) {
                let i = self.term_id(t);
                *tf.entry(i).or_default() += *w;
                len += *w;
            }
        }
        if tf.is_empty() {
            return;
        }
        let s = match self.free.pop() {
            Some(s) => s,
            None => {
                self.ids.push(FREE);
                self.dl.push(0.0);
                self.of.push(Vec::new());
                (self.ids.len() - 1) as u32
            }
        };
        let mut of: Vec<u32> = Vec::with_capacity(tf.len());
        for (t, f) in tf {
            self.post[t as usize].push((s, f));
            of.push(t);
        }
        self.ids[s as usize] = id;
        self.dl[s as usize] = len;
        self.of[s as usize] = of;
        self.slot.insert(id, s);
        self.total += len as f64;
    }

    pub fn remove(&mut self, id: u64) {
        let Some(s) = self.slot.remove(&id) else { return };
        for &t in &self.of[s as usize] {
            let p = &mut self.post[t as usize];
            if let Some(i) = p.iter().position(|(x, _)| *x == s) {
                p.swap_remove(i);
            }
        }
        self.total -= self.dl[s as usize] as f64;
        self.of[s as usize] = Vec::new();
        self.ids[s as usize] = FREE;
        self.dl[s as usize] = 0.0;
        self.free.push(s);
    }

    /// The slot of a document (see `scores_in`).
    pub fn slot_of(&self, id: u64) -> Option<u32> {
        self.slot.get(&id).copied()
    }

    /// The number of slots (free ones included): the size of a mask for `scores_in`.
    pub fn slots(&self) -> usize {
        self.ids.len()
    }

    /// BM25 scores (higher is better) of the documents that have any query term and pass `keep` (asked once a document).
    pub fn scores(&self, a: &Analyzer, query: &str, keep: &dyn Fn(u64) -> bool) -> Vec<(u64, f32)> {
        self.scores_in(a, query, None, keep)
    }

    /// `scores`, only over the slots set in `mask` (a bitmap, 64 slots a word): postings of other documents are
    /// skipped before they are scored, so a selective filter costs the postings walk and nothing more.
    pub fn scores_in(&self, a: &Analyzer, query: &str, mask: Option<&[u64]>, keep: &dyn Fn(u64) -> bool) -> Vec<(u64, f32)> {
        let n = self.slot.len();
        if n == 0 {
            return vec![];
        }
        let avg = ((self.total / n as f64) as f32).max(1e-6);
        let given = query.starts_with(TERMS);
        let mut terms: Vec<u32> = a.terms(query).iter().filter_map(|t| self.vocab.get(t).copied()).collect();
        if !given {
            terms.sort_unstable();
            terms.dedup();
        }
        let mut acc = vec![0f32; self.ids.len()];
        let mut touched: Vec<u32> = Vec::new();
        for t in terms {
            let p = &self.post[t as usize];
            if p.is_empty() {
                continue;
            }
            let df = p.len() as f32;
            let idf = if given {
                let x = ((n as f64 - df as f64 + 0.5) / (df as f64 + 0.5)).ln();
                if x <= 0.0 { 1e-6 } else { x as f32 }
            } else {
                ((n as f32 - df + 0.5) / (df + 0.5) + 1.0).ln()
            };
            for &(s, f) in p {
                if let Some(m) = mask {
                    if m[(s >> 6) as usize] & (1u64 << (s & 63)) == 0 {
                        continue;
                    }
                }
                let dl = self.dl[s as usize];
                let a = &mut acc[s as usize];
                if *a == 0.0 {
                    touched.push(s);
                }
                *a += idf * (f * (K1 + 1.0)) / (f + K1 * (1.0 - B + B * dl / avg));
            }
        }
        touched.into_iter().filter(|&s| keep(self.ids[s as usize])).map(|s| (self.ids[s as usize], acc[s as usize])).collect()
    }

    pub fn encode(&self, w: &mut W) {
        w.uv(self.terms.len() as u64);
        for (t, p) in self.terms.iter().zip(&self.post) {
            w.str(t).uv(p.len() as u64);
            for (s, f) in p {
                w.uv(*s as u64).f32(*f);
            }
        }
        w.uv(self.ids.len() as u64);
        for (id, dl) in self.ids.iter().zip(&self.dl) {
            w.u64(*id).f32(*dl);
        }
    }

    pub fn decode(r: &mut R) -> Result<Index, Error> {
        let mut x = Index::default();
        let nt = r.uv()? as usize;
        let mut post = Vec::with_capacity(nt.min(1 << 24));
        for i in 0..nt {
            let t = r.str()?;
            x.vocab.insert(t.clone(), i as u32);
            x.terms.push(t);
            let np = r.uv()? as usize;
            let mut p = Vec::with_capacity(np.min(1 << 24));
            for _ in 0..np {
                p.push((r.uv()? as u32, r.f32()?));
            }
            post.push(p);
        }
        let ns = r.uv()? as usize;
        let mut counts = vec![0u32; ns.min(1 << 28)];
        for p in &post {
            for &(s, _) in p {
                *counts.get_mut(s as usize).ok_or_else(|| Error::Corrupt("a posting names no document".into()))? += 1;
            }
        }
        for (s, &c) in counts.iter().enumerate() {
            let id = r.u64()?;
            let dl = r.f32()?;
            x.ids.push(id);
            x.dl.push(dl);
            x.of.push(Vec::with_capacity(c as usize));
            if id == FREE {
                x.free.push(s as u32);
            } else {
                x.slot.insert(id, s as u32);
                x.total += dl as f64;
            }
        }
        for (t, p) in post.iter().enumerate() {
            for &(s, _) in p {
                x.of[s as usize].push(t as u32);
            }
        }
        x.post = post;
        Ok(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_are_stemmed_and_stop_words_dropped() {
        let a = Analyzer::default();
        assert_eq!(a.terms("The runners are restarting, the Runner restarted!"), vec!["runner", "restart", "runner", "restart"]);
    }

    #[test]
    fn rarer_terms_score_higher_and_the_index_round_trips() {
        let a = Analyzer::default();
        let mut i = Index::default();
        i.put(&a, 1, &[(1.0, "deploy the api to staging".into())]);
        i.put(&a, 2, &[(1.0, "deploy the worker".into())]);
        i.put(&a, 3, &[(1.0, "rotate the certificate of the api".into())]);
        let m = |v: Vec<(u64, f32)>| v.into_iter().collect::<HashMap<_, _>>();
        let s = m(i.scores(&a, "certificate api", &|_| true));
        assert!(s[&3] > s[&1]);
        assert!(!s.contains_key(&2));
        i.remove(3);
        assert!(!m(i.scores(&a, "certificate", &|_| true)).contains_key(&3));
        i.put(&a, 4, &[(2.0, "Runbook".into()), (1.0, "restart the worker".into())]);
        let mut w = W::default();
        i.encode(&mut w);
        let j = Index::decode(&mut R::new(&w.0)).unwrap();
        assert_eq!(j.len(), 3);
        assert_eq!(m(j.scores(&a, "worker runbook", &|_| true)), m(i.scores(&a, "worker runbook", &|_| true)));
        let mut j = j;
        j.remove(4);
        assert!(!m(j.scores(&a, "runbook", &|_| true)).contains_key(&4));
    }
}
