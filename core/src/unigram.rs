//! The tokenizer of the multilingual static models (a Hugging Face `tokenizer.json` with a Unigram model, as
//! minishlab/potion-multilingual-128M has): normalize, join with `▁`, then the most probable split into pieces.
//! Only the normalizers such a file uses are known; a file with another one is refused, not read wrongly.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use crate::Error;

#[derive(Deserialize)]
struct FileModel {
    #[serde(rename = "type", default)]
    kind: String,
    unk_id: Option<u32>,
    #[serde(default)]
    byte_fallback: bool,
    vocab: Vec<(String, f64)>,
}
#[derive(Deserialize)]
struct FileTok {
    normalizer: Option<Value>,
    pre_tokenizer: Option<Value>,
    model: FileModel,
}

enum Norm {
    Map(CharMap),
    Replace(String, String),
    /// Runs of white space (or, false, of plain spaces) become one space.
    Spaces(bool),
    Strip(bool, bool),
}

pub struct Unigram {
    norms: Vec<Norm>,
    /// All pieces one after another; piece i is `at[i]..at[i + 1]`.
    blob: Vec<u8>,
    at: Vec<u32>,
    scores: Vec<f32>,
    /// The ids by the bytes of their pieces.
    order: Vec<u32>,
    /// The pieces of one character, and by their first two characters where the longer ones are in `order`.
    one: HashMap<char, u32>,
    two: HashMap<(char, char), (u32, u32)>,
    unk: u32,
    unk_score: f64,
    /// The median length of a piece, in characters.
    pub median: usize,
}

fn no(what: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("tokenizer.json: {what} is not supported"))
}

impl Unigram {
    pub fn parse(raw: &[u8]) -> Result<Unigram, Error> {
        let f: FileTok = serde_json::from_slice(raw).map_err(|e| Error::Invalid(format!("tokenizer.json: {e}")))?;
        if f.model.kind != "Unigram" || f.model.byte_fallback {
            return Err(no(format!("a {:?} model{}", f.model.kind, if f.model.byte_fallback { " with byte fallback" } else { "" })));
        }
        let p = f.pre_tokenizer.unwrap_or(Value::Null);
        if p["type"] != "Metaspace" || p["replacement"] != "\u{2581}" || p["prepend_scheme"] != "always" || p["split"] != false {
            return Err(no(format!("the pre-tokenizer {p}")));
        }
        let mut norms = Vec::new();
        if let Some(n) = &f.normalizer {
            normalizers(n, &mut norms)?;
        }
        let vocab = f.model.vocab;
        let unk = f.model.unk_id.filter(|u| (*u as usize) < vocab.len()).ok_or_else(|| no("a model without an unknown piece"))?;
        let mut blob = Vec::with_capacity(vocab.iter().map(|x| x.0.len()).sum());
        let mut at = Vec::with_capacity(vocab.len() + 1);
        at.push(0);
        for (t, _) in &vocab {
            blob.extend_from_slice(t.as_bytes());
            at.push(blob.len() as u32);
        }
        let mut lens: Vec<usize> = vocab.iter().map(|x| x.0.chars().count()).collect();
        lens.sort_unstable();
        let mut order: Vec<u32> = (0..vocab.len() as u32).filter(|&i| !vocab[i as usize].0.is_empty()).collect();
        order.sort_unstable_by(|a, b| vocab[*a as usize].0.as_bytes().cmp(vocab[*b as usize].0.as_bytes()));
        let mut one = HashMap::new();
        let mut two: HashMap<(char, char), (u32, u32)> = HashMap::new();
        for (at, &id) in order.iter().enumerate() {
            let mut cs = vocab[id as usize].0.chars();
            match (cs.next(), cs.next()) {
                (Some(a), Some(b)) => two.entry((a, b)).or_insert((at as u32, 0)).1 = at as u32 + 1,
                (Some(a), None) => _ = one.insert(a, id),
                _ => {}
            }
        }
        let min = vocab.iter().map(|x| x.1).fold(f64::INFINITY, f64::min);
        Ok(Unigram { norms, blob, at, scores: vocab.iter().map(|x| x.1 as f32).collect(), order, one, two, unk, unk_score: min - 10.0, median: lens[lens.len() / 2].max(1) })
    }

    pub fn len(&self) -> usize {
        self.scores.len()
    }

    fn piece(&self, id: u32) -> &[u8] {
        &self.blob[self.at[id as usize] as usize..self.at[id as usize + 1] as usize]
    }

    fn normalize(&self, text: &str) -> String {
        let mut s = text.to_string();
        for n in &self.norms {
            s = match n {
                Norm::Map(m) => m.apply(&s),
                Norm::Replace(from, to) => {
                    if s.contains(from.as_str()) {
                        s.replace(from.as_str(), to)
                    } else {
                        s
                    }
                }
                Norm::Spaces(any) => {
                    let mut o = String::with_capacity(s.len());
                    let mut run = false;
                    for c in s.chars() {
                        let sp = if *any { c.is_whitespace() } else { c == ' ' };
                        if !sp {
                            o.push(c);
                        } else if !run {
                            o.push(' ');
                        }
                        run = sp;
                    }
                    o
                }
                Norm::Strip(l, r) => {
                    let t = if *l { s.trim_start() } else { &s };
                    (if *r { t.trim_end() } else { t }).to_string()
                }
            };
        }
        s
    }

    /// The ids of the pieces of a text; what no piece covers is left out.
    pub fn ids(&self, text: &str) -> Vec<u32> {
        let n = self.normalize(text).replace(' ', "\u{2581}");
        if n.is_empty() {
            return vec![];
        }
        let s = if n.starts_with('\u{2581}') { n } else { format!("\u{2581}{n}") };
        let b = s.as_bytes();
        // by the byte a piece ends before: the best score to there, the piece, where the piece starts
        let mut best = vec![(0f64, 0u32, u32::MAX); b.len() + 1];
        fn reach(e: &mut (f64, u32, u32), score: f64, id: u32, from: usize) {
            if e.2 == u32::MAX || score > e.0 {
                *e = (score, id, from as u32);
            }
        }
        let mut cs = s.char_indices().peekable();
        while let Some((i, c)) = cs.next() {
            let here = best[i].0;
            match self.one.get(&c) {
                Some(&id) => reach(&mut best[i + c.len_utf8()], here + self.scores[id as usize] as f64, id, i),
                None => reach(&mut best[i + c.len_utf8()], here + self.unk_score, self.unk, i),
            }
            let Some(&(_, c2)) = cs.peek() else { break };
            let Some(&(lo, hi)) = self.two.get(&(c, c2)) else { continue };
            let (mut lo, mut hi) = (lo as usize, hi as usize);
            let mut d = c.len_utf8() + c2.len_utf8();
            // the pieces that begin with the first d bytes from here are order[lo..hi]; the one that ends there is first
            while lo < hi {
                let id = self.order[lo];
                if self.piece(id).len() == d {
                    reach(&mut best[i + d], here + self.scores[id as usize] as f64, id, i);
                    lo += 1;
                }
                let Some(&next) = b.get(i + d) else { break };
                let part = &self.order[lo..hi];
                let a = part.partition_point(|&x| self.piece(x)[d] < next);
                let z = a + part[a..].partition_point(|&x| self.piece(x)[d] == next);
                (lo, hi) = (lo + a, lo + z);
                d += 1;
            }
        }
        let mut out = Vec::new();
        let mut end = b.len();
        while end > 0 {
            let (_, id, start) = best[end];
            if id != self.unk {
                out.push(id);
            }
            end = start as usize;
        }
        out.reverse();
        out
    }
}

fn normalizers(v: &Value, out: &mut Vec<Norm>) -> Result<(), Error> {
    match v["type"].as_str() {
        Some("Sequence") => {
            for n in v["normalizers"].as_array().into_iter().flatten() {
                normalizers(n, out)?;
            }
        }
        Some("Precompiled") => out.push(Norm::Map(CharMap::parse(v["precompiled_charsmap"].as_str().unwrap_or("")).ok_or_else(|| Error::Invalid("tokenizer.json: the character map is damaged".into()))?)),
        Some("Strip") => out.push(Norm::Strip(v["strip_left"] == true, v["strip_right"] == true)),
        Some("Replace") => match (v["pattern"]["String"].as_str(), v["pattern"]["Regex"].as_str(), v["content"].as_str()) {
            (Some(from), _, Some(to)) if !from.is_empty() => out.push(Norm::Replace(from.into(), to.into())),
            (_, Some(" {2,}"), Some(" ")) => out.push(Norm::Spaces(false)),
            (_, Some("\\s+"), Some(" ")) => out.push(Norm::Spaces(true)),
            _ => return Err(no(v)),
        },
        _ => return Err(no(v)),
    }
    Ok(())
}

/// SentencePiece's compiled character map: a double-array trie from bytes to a place in a list of replacements.
struct CharMap {
    trie: Vec<u32>,
    text: Vec<u8>,
}

impl CharMap {
    fn parse(b64: &str) -> Option<CharMap> {
        let raw = base64(b64)?;
        let n = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as usize;
        let trie: Vec<u32> = raw.get(4..4usize.checked_add(n)?)?.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let text = raw[4 + n..].to_vec();
        std::str::from_utf8(&text).ok()?;
        (!trie.is_empty()).then_some(CharMap { trie, text })
    }

    /// The replacement for the shortest beginning of `s` that the map has (as the Hugging Face tokenizer takes it).
    fn find(&self, s: &str) -> Option<&str> {
        let offset = |u: u32| ((u >> 10) << ((u & (1 << 9)) >> 6)) as usize;
        let mut at = offset(self.trie[0]);
        for &c in s.as_bytes() {
            if c == 0 {
                return None;
            }
            at ^= c as usize;
            let u = *self.trie.get(at)?;
            if u & ((1 << 31) | 0xff) != c as u32 {
                return None;
            }
            at ^= offset(u);
            if (u >> 8) & 1 == 1 {
                let from = (*self.trie.get(at)? & 0x7fff_ffff) as usize;
                let t = self.text.get(from..)?;
                return std::str::from_utf8(&t[..t.iter().position(|x| *x == 0).unwrap_or(t.len())]).ok();
            }
        }
        None
    }

    fn apply(&self, s: &str) -> String {
        let mut o = String::with_capacity(s.len());
        for g in s.graphemes(true) {
            if g.len() < 6 {
                if let Some(t) = self.find(g) {
                    o.push_str(t);
                    continue;
                }
            }
            let mut buf = [0u8; 4];
            for c in g.chars() {
                match self.find(c.encode_utf8(&mut buf)) {
                    Some(t) => o.push_str(t),
                    None => o.push(c),
                }
            }
        }
        o
    }
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny(norm: &str) -> Result<Unigram, Error> {
        let j = format!(
            r#"{{"normalizer":{norm},"pre_tokenizer":{{"type":"Metaspace","replacement":"▁","prepend_scheme":"always","split":false}},
            "model":{{"type":"Unigram","unk_id":0,"byte_fallback":false,"vocab":[["[UNK]",-9.0],["▁",-3.0],["▁бэк",-4.0],["ап",-4.0],["▁бэкап",-6.0],["ы",-2.0],["▁a",-3.0],["b",-3.0],["▁ab",-7.0]]}}}}"#
        );
        Unigram::parse(j.as_bytes())
    }

    #[test]
    fn the_most_probable_split_wins_and_unknown_characters_are_left_out() {
        let t = tiny(r#"{"type":"Sequence","normalizers":[{"type":"Replace","pattern":{"String":","},"content":" , "},{"type":"Replace","pattern":{"Regex":"\\s+"},"content":" "},{"type":"Strip","strip_left":true,"strip_right":true}]}"#).unwrap();
        assert_eq!(t.ids("  бэкапы\n\tab "), vec![4, 5, 6, 7]);
        assert_eq!(t.ids("ab,漢b"), vec![6, 7, 1, 1, 7]);
        assert_eq!(t.ids(" \n "), Vec::<u32>::new());
        assert_eq!(t.ids(""), Vec::<u32>::new());
    }

    #[test]
    #[ignore = "timing, by hand: KURWA_TOKENIZER=tokenizer.json"]
    fn timing() {
        let t = Unigram::parse(&std::fs::read(std::env::var("KURWA_TOKENIZER").unwrap()).unwrap()).unwrap();
        let text = "Резервные копии делаются каждую ночь: backup runs at 02:20, см. `runbooks/backup.md` (проверено). ".repeat(200);
        let at = std::time::Instant::now();
        let n = t.normalize(&text);
        let mid = at.elapsed();
        let ids = t.ids(&text);
        println!("{} characters: normalize {mid:?}, all {:?}, {} normalized, {} pieces", text.chars().count(), at.elapsed() - mid, n.len(), ids.len());
    }

    #[test]
    fn a_file_it_does_not_know_is_refused() {
        assert!(tiny(r#"{"type":"Lowercase"}"#).is_err());
        assert!(tiny(r#"{"type":"Precompiled","precompiled_charsmap":"AAAA"}"#).is_err());
        assert!(tiny("null").is_ok());
    }
}
