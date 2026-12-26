//! Key sets (ADR 0017 step 2): the effect ledger of an agent — "seen this event?", "posted this once?", "is this
//! denied?" — as point reads in a compact hash map.
//!
//! A set keeps, for each key, the time it was put (`at`), when it stops counting (`exp`, ms since the epoch, 0:
//! never) and an optional short text (`val`, e.g. the reason of a deny). The key itself is not kept: its place is the
//! first 128 bits of its SHA-256 (a collision needs ~2^64 keys), so a key costs ~49 bytes of memory whatever its
//! length. A set cannot list its keys, only their hashes (`set_scan`, for a check against another copy).
//!
//! Expiry is the caller's: reads return an entry with its `exp`, and `set_mark` takes the caller's `now` (an agent may
//! run on a test clock). Nothing expires by itself: an entry stays, compactions too, until the caller deletes it (a copy
//! that follows another one, such as a table swept by its own clock, keeps the same entries as it).

use std::collections::HashMap;

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub at: i64,
    /// 0: never.
    pub exp: i64,
    pub val: Option<Box<str>>,
}

impl Entry {
    /// Counts at `now` (not expired).
    pub fn live(&self, now: i64) -> bool {
        self.exp == 0 || self.exp > now
    }
}

/// The place of a key in a set: the first 16 bytes of its SHA-256, big-endian (its hex is the digest's first 32 hex
/// digits).
pub fn key_hash(key: &[u8]) -> u128 {
    let d = Sha256::digest(key);
    u128::from_be_bytes(d[..16].try_into().unwrap())
}

#[derive(Default)]
pub(crate) struct KeySet {
    pub(crate) m: HashMap<u128, Entry>,
}
