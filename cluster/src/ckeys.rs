//! Checkpoint keys (ADR 0016 §3.1, chain checkpoints over the network): the HMAC keys that sign chain checkpoints
//! live only in a file on the replicas (`--checkpoint-keys`, mounted from one Secret for every replica), never in
//! the Raft log. A replicated checkpoint carries the key id and the key's fingerprint; a replica whose key for that
//! id is missing or different stops applying (fail closed) instead of signing a checkpoint that differs from the
//! others'. The leader refuses to propose a checkpoint with a key it does not hold.
//!
//! File: one `keyId key` pair per line (`#` comments); the key is base64 (standard) of at least 16 bytes. Read
//! again when it changes. Rotation: add the new key id to the Secret, wait until every replica reloaded it
//! (`kurwa_checkpoint_keys` in /metrics), then use it; keep old ids in the file (a restart may apply a checkpoint
//! with an old id again from the log, and verification of old checkpoints needs them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use base64::Engine;
use sha2::{Digest, Sha256};

pub type Fp = [u8; 16];

/// The fingerprint of a key: the first 16 bytes of SHA-256("kurwa-ckpt-fp" || key).
pub fn fingerprint(key: &[u8]) -> Fp {
    let mut h = Sha256::new();
    h.update(b"kurwa-ckpt-fp");
    h.update(key);
    let d = h.finalize();
    let mut f = [0u8; 16];
    f.copy_from_slice(&d[..16]);
    f
}

pub struct CkptKeys {
    pub path: PathBuf,
    cur: RwLock<([u8; 32], BTreeMap<String, Vec<u8>>)>,
}

impl std::fmt::Debug for CkptKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CkptKeys({}, {} keys)", self.path.display(), self.len())
    }
}

fn parse(text: &str) -> std::io::Result<BTreeMap<String, Vec<u8>>> {
    let mut m = BTreeMap::new();
    for (i, l) in text.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (id, k) = l.split_once(char::is_whitespace).ok_or_else(|| std::io::Error::other(format!("line {}: `keyId base64-key`", i + 1)))?;
        let k = base64::engine::general_purpose::STANDARD.decode(k.trim()).map_err(|e| std::io::Error::other(format!("line {}: the key is not base64: {e}", i + 1)))?;
        if k.len() < 16 {
            return Err(std::io::Error::other(format!("line {}: a key of at least 16 bytes", i + 1)));
        }
        m.insert(id.to_string(), k);
    }
    Ok(m)
}

impl CkptKeys {
    pub fn open(path: &Path) -> std::io::Result<CkptKeys> {
        let b = std::fs::read(path).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        let m = parse(&String::from_utf8_lossy(&b)).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        Ok(CkptKeys { path: path.to_path_buf(), cur: RwLock::new((Sha256::digest(&b).into(), m)) })
    }

    /// Read the file again if it changed. Ok(true): the new keys are in use.
    pub fn reload(&self) -> std::io::Result<bool> {
        let b = std::fs::read(&self.path)?;
        let fp: [u8; 32] = Sha256::digest(&b).into();
        if fp == self.cur.read().unwrap_or_else(|p| p.into_inner()).0 {
            return Ok(false);
        }
        let m = parse(&String::from_utf8_lossy(&b))?;
        *self.cur.write().unwrap_or_else(|p| p.into_inner()) = (fp, m);
        Ok(true)
    }

    pub fn get(&self, id: &str) -> Option<Vec<u8>> {
        self.cur.read().unwrap_or_else(|p| p.into_inner()).1.get(id).cloned()
    }

    pub fn len(&self) -> usize {
        self.cur.read().unwrap_or_else(|p| p.into_inner()).1.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
