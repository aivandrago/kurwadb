//! Binary codes of the vectors for a pre-filter (ADR 0020 §2, tier B of ADR 0009): one bit a number, the sign of the
//! vector minus the mean of the collection's vectors. A search scores every code against the query kept at 4 bits a
//! number (asymmetric: four bit planes, so a row costs `4 × words` AND + popcount), keeps the best `R` rows, and
//! rescores only those with the 8-bit rows. Codes live in RAM only and are made again at open (they are a function of
//! the rows and the mean), so they change nothing on disk.

/// The codes of one index.
pub struct Codes {
    /// u64 words a row.
    pub words: usize,
    mean: Vec<f32>,
    bits: Vec<u64>,
    ones: Vec<u16>,
    /// Vectors when the mean was taken: the codes are made again when the collection has doubled or halved since.
    pub built_at: usize,
}

/// A query for `Codes::top`: four bit planes of the query minus the mean, quantized to 4 bits.
pub struct Query {
    planes: Vec<u64>,
    /// score = ones × `base` + Σ 2^p popcount(code & plane p), in units of the quantization step, × 1024
    base: i64,
}

impl Codes {
    pub fn new(dim: usize, mean: Vec<f32>, built_at: usize) -> Codes {
        Codes { words: dim.div_ceil(64), mean, bits: vec![], ones: vec![], built_at }
    }

    pub fn bytes(&self) -> usize {
        self.bits.len() * 8 + self.ones.len() * 2 + self.mean.len() * 4
    }

    /// Set the code of row `r` from its vector (normalized); rows past the end are added.
    pub fn set(&mut self, r: usize, v: &[f32]) {
        let w = self.words;
        if self.ones.len() <= r {
            self.bits.resize((r + 1) * w, 0);
            self.ones.resize(r + 1, 0);
        }
        let code = &mut self.bits[r * w..(r + 1) * w];
        code.fill(0);
        for (d, (x, m)) in v.iter().zip(&self.mean).enumerate() {
            if x - m > 0.0 {
                code[d >> 6] |= 1u64 << (d & 63);
            }
        }
        self.ones[r] = code.iter().map(|x| x.count_ones() as u16).sum();
    }

    /// The query (normalized) as bit planes.
    pub fn query(&self, u: &[f32]) -> Query {
        let w = self.words;
        let c: Vec<f32> = u.iter().zip(&self.mean).map(|(x, m)| x - m).collect();
        let (lo, hi) = c.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(l, h), &x| (l.min(x), h.max(x)));
        let step = ((hi - lo) / 15.0).max(1e-12);
        let mut planes = vec![0u64; 4 * w];
        for (d, x) in c.iter().enumerate() {
            let q = ((x - lo) / step).round().clamp(0.0, 15.0) as u32;
            for p in 0..4 {
                if q >> p & 1 != 0 {
                    planes[p * w + (d >> 6)] |= 1u64 << (d & 63);
                }
            }
        }
        // Σ c_d·bit_d ≈ lo·ones + step·Σ q_d·bit_d: ranked by (lo/step)·ones + Σ q_d·bit_d
        Query { planes, base: ((lo / step) * 1024.0).round() as i64 }
    }

    /// The `r` rows with the best codes against `q`, among the rows set in `only` (a bitmap over rows; None: all) that
    /// pass `ok` (asked only of a row good enough to be kept). Unordered.
    pub fn top(&self, q: &Query, r: usize, only: Option<&[u64]>, ok: &dyn Fn(usize) -> bool) -> Vec<usize> {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("popcnt") {
                // SAFETY: the CPU has the popcnt instruction (checked just above).
                return unsafe { self.top_popcnt(q, r, only, ok) };
            }
        }
        self.top_any(q, r, only, ok)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "popcnt")]
    unsafe fn top_popcnt(&self, q: &Query, r: usize, only: Option<&[u64]>, ok: &dyn Fn(usize) -> bool) -> Vec<usize> {
        self.top_any(q, r, only, ok)
    }

    /// Two passes: every row's score (and a histogram of them), then the rows in the best buckets that hold at least
    /// `r` (a few more than `r` come back when a bucket is split; the rescoring is exact, so that only helps recall).
    #[inline(always)]
    fn top_any(&self, q: &Query, r: usize, only: Option<&[u64]>, ok: &dyn Fn(usize) -> bool) -> Vec<usize> {
        let w = self.words;
        let n = self.ones.len();
        if r == 0 || n == 0 {
            return vec![];
        }
        let mut keys = vec![i32::MIN; n];
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        let pl = &q.planes;
        let base = q.base.clamp(-(1 << 20), 1 << 20) as i32;
        let mut put = |row: usize, s: u32| {
            if only.is_some_and(|b| b.get(row >> 6).is_none_or(|x| x & (1u64 << (row & 63)) == 0)) {
                return;
            }
            // |base| ≤ 2^20 and ones ≤ 2^11 (a dimension of at most 2 048 for codes), s·1024 ≤ 2^25: fits in i32
            let k = base.saturating_mul(self.ones[row] as i32).saturating_add((s as i32) << 10).max(i32::MIN + 1);
            keys[row] = k;
            lo = lo.min(k);
            hi = hi.max(k);
        };
        if w == 4 {
            // 256 numbers, the common case: fixed-size words, unrolled
            let p: [[u64; 4]; 4] = std::array::from_fn(|i| pl[i * 4..i * 4 + 4].try_into().unwrap());
            for (row, code) in self.bits.chunks_exact(4).enumerate() {
                let mut s = 0u32;
                for (i, plane) in p.iter().enumerate() {
                    let c = (code[0] & plane[0]).count_ones() + (code[1] & plane[1]).count_ones() + (code[2] & plane[2]).count_ones() + (code[3] & plane[3]).count_ones();
                    s += c << i;
                }
                put(row, s);
            }
        } else {
            for (row, code) in self.bits.chunks_exact(w).enumerate() {
                let mut s = 0u32;
                for p in 0..4 {
                    let plane = &pl[p * w..(p + 1) * w];
                    s += code.iter().zip(plane).map(|(a, b)| (a & b).count_ones()).sum::<u32>() << p;
                }
                put(row, s);
            }
        }
        if lo > hi {
            return vec![];
        }
        const B: usize = 4096;
        let span = (hi as i64 - lo as i64) as u64;
        let shift = (64 - span.leading_zeros()).saturating_sub(12);
        let bucket = |k: i32| ((k as i64 - lo as i64) as u64 >> shift) as usize;
        let mut hist = vec![0u32; B];
        for &k in &keys {
            if k != i32::MIN {
                hist[bucket(k)] += 1;
            }
        }
        let (mut cut, mut acc) = (B, 0usize);
        while cut > 0 && acc < r {
            cut -= 1;
            acc += hist[cut] as usize;
        }
        let mut out = Vec::with_capacity(acc);
        for (row, &k) in keys.iter().enumerate() {
            if k != i32::MIN && bucket(k) >= cut && ok(row) {
                out.push(row);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn speed() {
        let (n, d) = (106_000, 256);
        let mut x = 7u64;
        let mut rnd = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        let mut c = Codes::new(d, vec![0.0; d], n);
        for r in 0..n {
            let v: Vec<f32> = (0..d).map(|_| rnd()).collect();
            c.set(r, &v);
        }
        let u: Vec<f32> = (0..d).map(|_| rnd()).collect();
        let q = c.query(&u);
        for r in [0usize, 1000, 3312] {
            let t = std::time::Instant::now();
            for _ in 0..20 {
                std::hint::black_box(c.top(&q, r.max(1), None, &|_| true));
            }
            eprintln!("top {r}: {:?} a search", t.elapsed() / 20);
        }
    }
}
