//! Sealed values (ADR 0017 §3): bytes the caller encrypted, kept by the store as they are.
//!
//! The store never sees a key and never encrypts or decrypts. A sealed record body is a text envelope,
//! `kurwa:sealed:v1:<key id>:<nonce>:<ciphertext>` (nonce and ciphertext in unpadded base64url), which tells
//! readers and tools what it is without showing it. A collection whose schema says `sealed` takes only such bodies:
//! a put of anything else is refused, so a secret is never stored unsealed there by mistake. Sealed records carry no
//! text to index and no vector (either would keep the plain text next to the ciphertext); indexed fields stay plain
//! and are the caller's choice. The secret guard (ADR 0015) leaves sealed bodies alone by design.

use crate::Error;

pub const PREFIX: &str = "kurwa:sealed:v1:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    /// Which of the caller's keys sealed it (letters, digits, `.`, `_`, `-`; 1 to 64).
    pub key_id: String,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            s.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    s
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    let d = |c: u8| B64.iter().position(|x| *x == c).map(|p| p as u32);
    let b = s.as_bytes();
    if b.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() * 3 / 4);
    for c in b.chunks(4) {
        let mut n = 0u32;
        for (i, x) in c.iter().enumerate() {
            n |= d(*x)? << (18 - 6 * i);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..c.len() - 1]);
        // the unused low bits of the last digit must be zero: one text for one value
        if c.len() < 4 && n & ((1 << (8 * (3 - (c.len() - 1)))) - 1) != 0 {
            return None;
        }
    }
    Some(out)
}

fn valid_key_id(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// The envelope text of a sealed value.
pub fn seal(e: &Envelope) -> Result<String, Error> {
    check(e)?;
    Ok(format!("{PREFIX}{}:{}:{}", e.key_id, b64(&e.nonce), b64(&e.ciphertext)))
}

fn check(e: &Envelope) -> Result<(), Error> {
    if !valid_key_id(&e.key_id) {
        return Err(Error::Invalid("a sealed value's key id: 1 to 64 letters, digits, . _ -".into()));
    }
    if e.nonce.len() < 8 || e.nonce.len() > 64 {
        return Err(Error::Invalid("a sealed value's nonce is 8 to 64 bytes".into()));
    }
    if e.ciphertext.is_empty() {
        return Err(Error::Invalid("a sealed value has a ciphertext".into()));
    }
    Ok(())
}

/// Read an envelope; anything that is not exactly one is an error.
pub fn open(b: &[u8]) -> Result<Envelope, Error> {
    let bad = || Error::Invalid("not a sealed value (kurwa:sealed:v1:<key id>:<nonce>:<ciphertext>)".into());
    let s = std::str::from_utf8(b).map_err(|_| bad())?;
    let rest = s.strip_prefix(PREFIX).ok_or_else(bad)?;
    let mut p = rest.split(':');
    let (Some(k), Some(n), Some(c), None) = (p.next(), p.next(), p.next(), p.next()) else { return Err(bad()) };
    let e = Envelope { key_id: k.to_string(), nonce: unb64(n).ok_or_else(bad)?, ciphertext: unb64(c).ok_or_else(bad)? };
    check(&e)?;
    Ok(e)
}

pub fn is_sealed(b: &[u8]) -> bool {
    open(b).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_refusals() {
        for len in 1..40usize {
            let e = Envelope { key_id: "k-2026.1".into(), nonce: (0..12u8).collect(), ciphertext: (0..len as u8).map(|x| x.wrapping_mul(37)).collect() };
            let t = seal(&e).unwrap();
            assert!(!t.contains('='));
            assert_eq!(open(t.as_bytes()).unwrap(), e);
        }
        let good = seal(&Envelope { key_id: "k".into(), nonce: vec![1; 12], ciphertext: vec![2; 5] }).unwrap();
        for bad in ["", "{\"password\":\"x\"}", "kurwa:sealed:v1:k:AAAA", "kurwa:sealed:v2:k:AQEBAQEBAQEBAQEB:AgICAgI", "kurwa:sealed:v1::AQEBAQEBAQEBAQEB:AgICAgI", "kurwa:sealed:v1:k:AQ:AgICAgI", &format!("{good}:x"), &good.replace("AgICAgI", "AgICAgJ")] {
            assert!(open(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(seal(&Envelope { key_id: "a b".into(), nonce: vec![0; 12], ciphertext: vec![1] }).is_err());
    }
}
