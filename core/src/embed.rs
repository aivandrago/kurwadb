//! Text embeddings in the host process, from a static (model2vec) model: a table of one vector per word piece.
//! A text's vector is the mean of its pieces' vectors, scaled to length 1. There is no neural network to run, so one
//! text takes microseconds on one core, and the table is memory-mapped: only the rows of pieces that occur are read.
//!
//! A model is a directory with `vocab.txt` (one word piece a line; the line is its id) and `model.safetensors`
//! (one F32 or F16 tensor, `[pieces, dim]`), e.g. minishlab/potion-base-8M (MIT licence, 256 numbers, 30 MB).
//! The tokenizer is BERT's (uncased): clean, split CJK, strip accents, lower case, split on spaces and punctuation,
//! then greedy longest-match WordPiece with `##` continuations; unknown pieces are dropped, as model2vec does.
//!
//! A directory whose `tokenizer.json` has a Unigram model (minishlab/potion-multilingual-128M: 101 languages, MIT
//! licence, 256 numbers, 512 MB) is read with that tokenizer instead; it needs no `vocab.txt`.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use memmap2::Mmap;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use crate::unigram::Unigram;
use crate::Error;

enum Dtype {
    F32,
    F16,
}

enum Tok {
    /// The pieces, and the unknown one.
    WordPiece(HashMap<String, u32>, Option<u32>),
    Unigram(Box<Unigram>),
}

pub struct Embedder {
    tok: Tok,
    map: Mmap,
    offset: usize,
    rows: usize,
    pub dim: usize,
    dtype: Dtype,
    max_chars: usize,
    max_tokens: usize,
}

fn f16_to_f32(h: u16) -> f32 {
    let s = ((h >> 15) & 1) as u32;
    let e = ((h >> 10) & 0x1f) as u32;
    let m = (h & 0x3ff) as u32;
    let bits = if e == 0 {
        if m == 0 {
            s << 31
        } else {
            // subnormal: normalize
            let mut e2 = 127 - 15 + 1;
            let mut m2 = m;
            while m2 & 0x400 == 0 {
                m2 <<= 1;
                e2 -= 1;
            }
            (s << 31) | ((e2 as u32) << 23) | ((m2 & 0x3ff) << 13)
        }
    } else if e == 0x1f {
        (s << 31) | (0xff << 23) | (m << 13)
    } else {
        (s << 31) | ((e + 127 - 15) << 23) | (m << 13)
    };
    f32::from_bits(bits)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0x2A700..=0x2B73F | 0x2B740..=0x2B81F | 0x2B820..=0x2CEAF | 0xF900..=0xFAFF | 0x2F800..=0x2FA1F)
}

fn is_punct(c: char) -> bool {
    c.is_ascii_punctuation() || (!c.is_ascii() && !c.is_alphanumeric() && !c.is_whitespace() && !is_combining_mark(c))
}

/// The tokenizer of a model's directory, how many pieces it has, and their median length.
fn tokenizer(dir: &Path) -> Result<(Tok, usize, usize), Error> {
    let vp = dir.join("vocab.txt");
    let tp = dir.join("tokenizer.json");
    // a WordPiece model may come with both files; vocab.txt is enough for it
    let raw = if tp.exists() { std::fs::read(&tp).map_err(|e| Error::io(&tp, e))? } else { vec![] };
    if !raw.is_empty() && (!vp.exists() || is_unigram(&raw)) {
        let t = Unigram::parse(&raw)?;
        let (n, median) = (t.len(), t.median);
        return Ok((Tok::Unigram(Box::new(t)), n, median));
    }
    let text = std::fs::read_to_string(&vp).map_err(|e| Error::io(&vp, e))?;
    let tokens: Vec<&str> = text.lines().collect();
    let vocab: HashMap<String, u32> = tokens.iter().enumerate().map(|(i, t)| (t.to_string(), i as u32)).collect();
    let mut lens: Vec<usize> = tokens.iter().map(|t| t.chars().count()).collect();
    lens.sort_unstable();
    let median = lens.get(lens.len() / 2).copied().unwrap_or(4).max(1);
    let unk = vocab.get("[UNK]").copied();
    Ok((Tok::WordPiece(vocab, unk), tokens.len(), median))
}

fn is_unigram(tokenizer_json: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct M {
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct T {
        model: M,
    }
    serde_json::from_slice::<T>(tokenizer_json).is_ok_and(|t| t.model.kind.as_deref() == Some("Unigram"))
}

impl Embedder {
    pub fn load(dir: &Path) -> Result<Embedder, Error> {
        let (tok, pieces, median) = tokenizer(dir)?;
        let mp = dir.join("model.safetensors");
        let f = File::open(&mp).map_err(|e| Error::io(&mp, e))?;
        // Safety: the file is opened read-only and only read; a model file changed under a running process is not supported.
        let map = unsafe { Mmap::map(&f) }.map_err(|e| Error::io(&mp, e))?;
        // A text touches a few rows spread over the whole table: no read-ahead, only the pages it reads come in.
        let _ = map.advise(memmap2::Advice::Random);
        if map.len() < 8 {
            return Err(Error::Invalid(format!("{}: not a safetensors file", mp.display())));
        }
        let n = u64::from_le_bytes(map[0..8].try_into().unwrap()) as usize;
        let hdr: serde_json::Value = serde_json::from_slice(map.get(8..8 + n).ok_or_else(|| Error::Invalid("safetensors header is cut".into()))?)
            .map_err(|e| Error::Invalid(format!("safetensors header: {e}")))?;
        let obj = hdr.as_object().ok_or_else(|| Error::Invalid("safetensors header is not an object".into()))?;
        let (_, t) = obj
            .iter()
            .filter(|(k, _)| *k != "__metadata__")
            .find(|(k, _)| *k == "embeddings")
            .or_else(|| obj.iter().find(|(k, _)| *k != "__metadata__"))
            .ok_or_else(|| Error::Invalid("safetensors has no tensor".into()))?;
        let dtype = match t["dtype"].as_str() {
            Some("F32") => Dtype::F32,
            Some("F16") => Dtype::F16,
            d => return Err(Error::Invalid(format!("tensor type {d:?}: F32 or F16 is supported"))),
        };
        let shape: Vec<usize> = t["shape"].as_array().map(|a| a.iter().filter_map(|x| x.as_u64()).map(|x| x as usize).collect()).unwrap_or_default();
        let offs: Vec<usize> = t["data_offsets"].as_array().map(|a| a.iter().filter_map(|x| x.as_u64()).map(|x| x as usize).collect()).unwrap_or_default();
        if shape.len() != 2 || offs.len() != 2 {
            return Err(Error::Invalid("the tensor is not [pieces, dim]".into()));
        }
        let (rows, dim) = (shape[0], shape[1]);
        let width = match dtype {
            Dtype::F32 => 4,
            Dtype::F16 => 2,
        };
        let offset = 8 + n + offs[0];
        if offs[1] - offs[0] != rows * dim * width || offset + rows * dim * width > map.len() {
            return Err(Error::Invalid("the tensor size does not match its shape".into()));
        }
        if rows != pieces {
            return Err(Error::Invalid(format!("the tokenizer has {pieces} pieces and the model {rows}")));
        }
        Ok(Embedder { tok, map, offset, rows, dim, dtype, max_chars: 512 * median, max_tokens: 512 })
    }

    /// BERT normalization and pre-tokenization: the words and punctuation marks of a text.
    fn words(&self, text: &str) -> Vec<String> {
        let mut clean = String::with_capacity(text.len());
        for c in text.chars().take(self.max_chars) {
            if c == '\0' || c == '\u{fffd}' || (c.is_control() && !matches!(c, '\t' | '\n' | '\r')) {
                continue;
            }
            if c.is_whitespace() {
                clean.push(' ');
            } else if is_cjk(c) {
                clean.push(' ');
                clean.push(c);
                clean.push(' ');
            } else {
                clean.push(c);
            }
        }
        let stripped: String = clean.nfd().filter(|c| !is_combining_mark(*c)).collect::<String>().to_lowercase();
        let mut out = Vec::new();
        let mut w = String::new();
        for c in stripped.chars() {
            if c.is_whitespace() {
                if !w.is_empty() {
                    out.push(std::mem::take(&mut w));
                }
            } else if is_punct(c) {
                if !w.is_empty() {
                    out.push(std::mem::take(&mut w));
                }
                out.push(c.to_string());
            } else {
                w.push(c);
            }
        }
        if !w.is_empty() {
            out.push(w);
        }
        out
    }

    /// Word-piece ids of a text, unknown pieces dropped.
    pub fn ids(&self, text: &str) -> Vec<u32> {
        let (vocab, unk) = match &self.tok {
            Tok::WordPiece(v, u) => (v, *u),
            Tok::Unigram(t) => {
                let cut = text.char_indices().nth(self.max_chars).map_or(text.len(), |x| x.0);
                let mut ids = t.ids(&text[..cut]);
                ids.truncate(self.max_tokens);
                return ids;
            }
        };
        let mut ids = Vec::new();
        let mut piece = String::new();
        for w in self.words(text) {
            let chars: Vec<char> = w.chars().collect();
            if chars.len() > 100 {
                continue; // [UNK]
            }
            let mut start = 0;
            let mut word = Vec::new();
            let mut ok = true;
            while start < chars.len() {
                let mut end = chars.len();
                let mut found = None;
                while start < end {
                    piece.clear();
                    if start > 0 {
                        piece.push_str("##");
                    }
                    piece.extend(&chars[start..end]);
                    if let Some(&id) = vocab.get(&piece) {
                        found = Some(id);
                        break;
                    }
                    end -= 1;
                }
                match found {
                    Some(id) => {
                        word.push(id);
                        start = end;
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                ids.extend(word.into_iter().filter(|i| Some(*i) != unk));
            }
        }
        ids.truncate(self.max_tokens);
        ids
    }

    fn add_row(&self, id: u32, acc: &mut [f32]) {
        let id = id as usize;
        if id >= self.rows {
            return;
        }
        match self.dtype {
            Dtype::F32 => {
                let base = self.offset + id * self.dim * 4;
                let b = &self.map[base..base + self.dim * 4];
                for (a, x) in acc.iter_mut().zip(b.chunks_exact(4)) {
                    *a += f32::from_le_bytes([x[0], x[1], x[2], x[3]]);
                }
            }
            Dtype::F16 => {
                let base = self.offset + id * self.dim * 2;
                let b = &self.map[base..base + self.dim * 2];
                for (a, x) in acc.iter_mut().zip(b.chunks_exact(2)) {
                    *a += f16_to_f32(u16::from_le_bytes([x[0], x[1]]));
                }
            }
        }
    }

    /// The unit vector of a text (all zeros when it has no known word piece).
    /// Drop the model's resident pages (a bulk embed pages in much of the table); later texts bring back only theirs.
    pub fn release_pages(&self) {
        // Safety: the map is private and read-only; DONTNEED on a file-backed read-only map only drops clean pages,
        // which the next read faults in again from the file.
        let _ = unsafe { self.map.unchecked_advise(memmap2::UncheckedAdvice::DontNeed) };
    }

    pub fn embed(&self, text: &str) -> Vec<f32> {
        let ids = self.ids(text);
        let mut v = vec![0f32; self.dim];
        for &id in &ids {
            self.add_row(id, &mut v);
        }
        if !ids.is_empty() {
            for x in v.iter_mut() {
                *x /= ids.len() as f32;
            }
        }
        crate::vector::normalize(&mut v);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_values() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!((f16_to_f32(0x0001) - 5.96e-8).abs() < 1e-9);
    }
}
