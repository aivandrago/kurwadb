//! Snapshot bundles: the files of a store directory (snapshot, log, segments, chain files) in one file, with a
//! SHA-256 over all of it (ADR 0016 §3.3). A Raft snapshot of a replica, a backup and the base of `cluster init` are
//! bundles.
//!
//! Layout: `KWB1`, then per file `[u16 name len][name][u64 len][bytes]`, then a file named `""` that ends the list,
//! then the 32-byte SHA-256 of everything before it. A bundle is written next to its place, synced and renamed.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"KWB1";

/// A bundle on disk: what a snapshot of the state machine hands to openraft.
#[derive(Clone, Debug)]
pub struct SnapFile {
    pub path: PathBuf,
}

/// The entry of a bundle that holds the replica's Raft state (not a store file).
pub const META: &str = "raft-meta.json";

fn io(p: &Path, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{}: {e}", p.display()))
}

/// The store files of `dir`: every regular file but the lock (the `raft/` directory is not a file).
pub fn store_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| io(dir, e))? {
        let e = e?;
        if !e.file_type()?.is_file() {
            continue;
        }
        let n = e.file_name().to_string_lossy().to_string();
        if n == "LOCK" || n.starts_with('.') {
            continue;
        }
        v.push(e.path());
    }
    v.sort();
    Ok(v)
}

struct HashW<W: Write> {
    w: W,
    h: Sha256,
    n: u64,
}

impl<W: Write> Write for HashW<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let k = self.w.write(b)?;
        self.h.update(&b[..k]);
        self.n += k as u64;
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

/// Write the store files of `dir` and `meta` (the replica's Raft state as JSON) as a bundle at `out`. Returns its
/// size.
pub fn pack(dir: &Path, meta: &[u8], out: &Path) -> std::io::Result<u64> {
    let mut files = Vec::new();
    for p in store_files(dir)? {
        let len = std::fs::metadata(&p).map_err(|e| io(&p, e))?.len();
        files.push((p.file_name().unwrap().to_string_lossy().to_string(), len));
    }
    pack_files(dir, &files, meta, out)
}

/// Write `files` of `dir` (name, the length to take of it: a point-in-time copy, `kurwa_core::Store::link_files`)
/// and `meta` as a bundle at `out`, synced. Returns its size.
pub fn pack_files(dir: &Path, files: &[(String, u64)], meta: &[u8], out: &Path) -> std::io::Result<u64> {
    let tmp = out.with_extension("tmp");
    let r = (|| {
        let f = File::create(&tmp).map_err(|e| io(&tmp, e))?;
        let mut w = HashW { w: BufWriter::with_capacity(1 << 20, f), h: Sha256::new(), n: 0 };
        w.write_all(MAGIC)?;
        let entry = |w: &mut HashW<_>, name: &str, len: u64| -> std::io::Result<()> {
            w.write_all(&(name.len() as u16).to_le_bytes())?;
            w.write_all(name.as_bytes())?;
            w.write_all(&len.to_le_bytes())
        };
        entry(&mut w, META, meta.len() as u64)?;
        w.write_all(meta)?;
        for (name, len) in files {
            let p = dir.join(name);
            let mut f = File::open(&p).map_err(|e| io(&p, e))?;
            entry(&mut w, name, *len)?;
            let copied = std::io::copy(&mut (&mut f).take(*len), &mut w)?;
            if copied != *len {
                return Err(std::io::Error::other(format!("{}: shorter than {len} bytes while it was packed", p.display())));
            }
        }
        entry(&mut w, "", 0)?;
        let h = w.h.clone().finalize();
        let HashW { w: mut bw, n, .. } = w;
        bw.write_all(&h)?;
        bw.flush()?;
        bw.get_ref().sync_all()?;
        Ok(n + 32)
    })();
    let n = match r {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    std::fs::rename(&tmp, out).map_err(|e| io(out, e))?;
    sync_dir(out.parent().unwrap_or(Path::new(".")))?;
    Ok(n)
}

pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(|e| io(dir, e))
}

/// Check a bundle's checksum without unpacking it. Returns its meta entry.
pub fn verify(path: &Path) -> std::io::Result<Vec<u8>> {
    read(path, None)
}

/// Unpack a bundle into `dir` (its checksum is checked first, then the files are written). Returns its meta entry.
pub fn unpack(path: &Path, dir: &Path) -> std::io::Result<Vec<u8>> {
    read(path, None)?;
    read(path, Some(dir))
}

fn read(path: &Path, into: Option<&Path>) -> std::io::Result<Vec<u8>> {
    let f = File::open(path).map_err(|e| io(path, e))?;
    let total = f.metadata()?.len();
    if total < 4 + 32 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: not a bundle", path.display())));
    }
    let body = total - 32;
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut h = Sha256::new();
    let mut pos = 0u64;
    let take = |r: &mut BufReader<File>, b: &mut [u8], h: &mut Sha256, pos: &mut u64| -> std::io::Result<()> {
        if *pos + b.len() as u64 > body {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "a bundle cut short"));
        }
        r.read_exact(b)?;
        h.update(&*b);
        *pos += b.len() as u64;
        Ok(())
    };
    let mut m = [0u8; 4];
    take(&mut r, &mut m, &mut h, &mut pos)?;
    if &m != MAGIC {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: not a bundle", path.display())));
    }
    let mut meta = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let mut l2 = [0u8; 2];
        take(&mut r, &mut l2, &mut h, &mut pos)?;
        let mut name = vec![0u8; u16::from_le_bytes(l2) as usize];
        take(&mut r, &mut name, &mut h, &mut pos)?;
        let mut l8 = [0u8; 8];
        take(&mut r, &mut l8, &mut h, &mut pos)?;
        let len = u64::from_le_bytes(l8);
        let name = String::from_utf8(name).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "a bundle entry name"))?;
        if name.is_empty() {
            break;
        }
        if name.contains('/') || name.contains('\0') || name == ".." || name == "." {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("a bundle entry named {name:?}")));
        }
        let mut out: Option<BufWriter<File>> = match into {
            Some(d) if name != META => {
                let p = d.join(&name);
                Some(BufWriter::with_capacity(1 << 20, File::create(&p).map_err(|e| io(&p, e))?))
            }
            _ => None,
        };
        let mut left = len;
        while left > 0 {
            let k = left.min(buf.len() as u64) as usize;
            take(&mut r, &mut buf[..k], &mut h, &mut pos)?;
            if name == META {
                meta.extend_from_slice(&buf[..k]);
            } else if let Some(o) = out.as_mut() {
                o.write_all(&buf[..k])?;
            }
            left -= k as u64;
        }
        if let Some(mut o) = out {
            o.flush()?;
        }
    }
    if pos != body {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: bytes after the last entry", path.display())));
    }
    let mut want = [0u8; 32];
    r.read_exact(&mut want)?;
    if h.finalize().as_slice() != want {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: checksum does not match", path.display())));
    }
    Ok(meta)
}

/// Remove the store files of `dir` (before a bundle is unpacked into it).
pub fn wipe_store(dir: &Path) -> std::io::Result<()> {
    for p in store_files(dir)? {
        std::fs::remove_file(&p).map_err(|e| io(&p, e))?;
    }
    Ok(())
}
