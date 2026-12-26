//! Client tokens (ADR 0016 §5.2): with `--client-tokens FILE` a client connection must first call `auth` with a
//! token from the file, on top of mutual TLS or without it. The file has one `name token` pair per line (`#`
//! comments); `name` becomes the connection's principal. It is read again when it changes (a Secret volume is
//! updated in place). Only SHA-256 hashes of the tokens are kept in memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use sha2::{Digest, Sha256};

pub struct Tokens {
    pub path: PathBuf,
    cur: RwLock<([u8; 32], HashMap<[u8; 32], String>)>,
}

fn parse(text: &str) -> std::io::Result<HashMap<[u8; 32], String>> {
    let mut m = HashMap::new();
    for (i, l) in text.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (name, tok) = l.split_once(char::is_whitespace).ok_or_else(|| std::io::Error::other(format!("line {}: `name token`", i + 1)))?;
        let tok = tok.trim();
        if tok.len() < 16 {
            return Err(std::io::Error::other(format!("line {}: a token of at least 16 characters", i + 1)));
        }
        m.insert(Sha256::digest(tok.as_bytes()).into(), name.to_string());
    }
    if m.is_empty() {
        return Err(std::io::Error::other("no tokens"));
    }
    Ok(m)
}

impl Tokens {
    pub fn open(path: &Path) -> std::io::Result<Tokens> {
        let b = std::fs::read(path).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        let m = parse(&String::from_utf8_lossy(&b)).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        Ok(Tokens { path: path.to_path_buf(), cur: RwLock::new((Sha256::digest(&b).into(), m)) })
    }

    /// Read the file again if it changed. Ok(true): the new tokens are in use.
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

    /// The principal of a token.
    pub fn check(&self, token: &str) -> Option<String> {
        let h: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        // a lookup by hash: the time does not depend on how much of a token matches
        self.cur.read().unwrap_or_else(|p| p.into_inner()).1.get(&h).cloned()
    }
}
