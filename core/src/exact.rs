//! The finer half of the vectors (ADR 0023): 8 more bits a number, what the 8-bit rows of `vector::Flat` lost. A search
//! ranks by the rows in memory as before and scores its best few again with these, so its order is that of the vectors
//! as they were given.
//!
//! They live in a file of their own next to the snapshot, `exact-<gen>.seg`, mapped and read a row at a time; only the
//! rows written since the last compaction are held in memory. The snapshot does not name the file: a build that does
//! not know it opens the same store, and a store without it (written by such a build) searches by the 8-bit rows.
//!
//! Layout: `KXV1`, u64 generation, u32 CRC of the snapshot it belongs to, u32 length of the directory, the directory
//! (per collection: name, dimension, rows, offset), u32 CRC of everything so far; then the rows, each `[u32 CRC of the
//! record id and the numbers][dim × i8]`, in the order the snapshot keeps the vectors. A row is checked when it is
//! read, so an open does not read the file; a row that does not pass is scored by its 8 bits.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::enc::{R, W};
use crate::Error;

const MAGIC: &[u8; 4] = b"KXV1";
const HEAD: usize = 20;

pub fn name(gen: u64) -> String {
    format!("exact-{gen:08}.seg")
}

/// The rows of one collection in the file.
#[derive(Clone)]
pub struct Base {
    map: Arc<memmap2::Mmap>,
    off: usize,
    pub dim: usize,
    pub rows: usize,
}

fn row_crc(id: u64, q: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&id.to_le_bytes());
    h.update(q);
    h.finalize()
}

impl Base {
    /// Row `i` of record `id`, if its checksum holds.
    pub fn row(&self, i: usize, id: u64) -> Option<&[i8]> {
        if i >= self.rows {
            return None;
        }
        let at = self.off + i * (4 + self.dim);
        let b = self.map.get(at..at + 4 + self.dim)?;
        let (crc, q) = b.split_at(4);
        if row_crc(id, q) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return None;
        }
        // Safety: i8 and u8 have the same size and alignment, and every bit pattern is an i8.
        Some(unsafe { std::slice::from_raw_parts(q.as_ptr() as *const i8, q.len()) })
    }
}

/// Bytes of the file `m` maps.
pub fn mapped(b: &Base) -> u64 {
    (b.rows * (4 + b.dim)) as u64
}

/// One collection to write: its name, dimension, row count, and a function that gives its rows in order.
pub struct Part<'a> {
    pub name: &'a str,
    pub dim: usize,
    pub rows: usize,
    pub each: Box<dyn Fn(&mut dyn FnMut(u64, Option<&[i8]>) -> Result<(), Error>) -> Result<(), Error> + 'a>,
}

/// Write the file of generation `gen`, which belongs to the snapshot with this checksum.
pub fn write(path: &Path, gen: u64, snap_crc: u32, parts: &[Part], sync: bool) -> Result<(), Error> {
    let io = |e| Error::io(path, e);
    // the directory's length does not depend on the offsets (they are fixed-size)
    let dir_of = |at: usize| {
        let (mut d, mut off) = (W::default(), at);
        d.uv(parts.len() as u64);
        for p in parts {
            d.str(p.name).uv(p.dim as u64).uv(p.rows as u64).u64(off as u64);
            off += p.rows * (4 + p.dim);
        }
        d
    };
    let len = dir_of(0).0.len();
    let mut w = W::default();
    w.raw(MAGIC).u64(gen).u32(snap_crc).u32(len as u32);
    w.raw(&dir_of(HEAD + len + 4).0);
    let crc = crc32fast::hash(&w.0);
    w.u32(crc);
    let f = std::fs::File::create(path).map_err(io)?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, f);
    out.write_all(&w.0).map_err(io)?;
    let mut buf: Vec<u8> = Vec::new();
    for p in parts {
        (p.each)(&mut |id, q| {
            buf.clear();
            match q {
                Some(q) => buf.extend(q.iter().map(|&x| x as u8)),
                None => buf.resize(p.dim, 0),
            }
            out.write_all(&row_crc(id, &buf).to_le_bytes()).and_then(|_| out.write_all(&buf)).map_err(io)
        })?;
    }
    let f = out.into_inner().map_err(|e| Error::io(path, e.into_error()))?;
    if sync {
        f.sync_all().map_err(io)?;
    }
    Ok(())
}

/// The rows of every collection in the file, or None when there is no file, or not one of this snapshot.
pub fn open(path: &Path, gen: u64, snap_crc: u32) -> Option<HashMap<String, Base>> {
    let f = std::fs::File::open(path).ok()?;
    // Safety: the file is written under another name and renamed into place, never written in place or truncated.
    let map = Arc::new(unsafe { memmap2::Mmap::map(&f) }.ok()?);
    let _ = map.advise(memmap2::Advice::Random);
    let h = map.get(..HEAD)?;
    let u32_at = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    if &h[..4] != MAGIC || u64::from_le_bytes(h[4..12].try_into().unwrap()) != gen || u32_at(&h[12..16]) != snap_crc {
        return None;
    }
    let end = HEAD.checked_add(u32_at(&h[16..20]) as usize)?;
    if crc32fast::hash(map.get(..end)?) != u32_at(map.get(end..end + 4)?) {
        return None;
    }
    let mut r = R::new(&map[HEAD..end]);
    let mut read = || -> Result<HashMap<String, Base>, Error> {
        let mut out = HashMap::new();
        for _ in 0..r.uv()? {
            let name = r.str()?;
            let (dim, rows, off) = (r.uv()? as usize, r.uv()? as usize, r.u64()? as usize);
            out.insert(name, Base { map: map.clone(), off, dim, rows });
        }
        Ok(out)
    };
    read().ok()
}
