//! An append-only file of frames: `[u32 len][u32 crc32(payload)][payload]`, little-endian.
//!
//! Used for the write-ahead log and for every hash-chained stream. The file is grown ahead of the writes in zeroed
//! steps of 1 MiB (synced once), so a frame is written into space that is already part of the file and an fsync of it
//! flushes data only, not the file size. Recovery reads frames until the first that is not whole: if everything after
//! it is zeros (the space grown ahead, or a write the crash cut short), that is the end of the log. A bad frame with
//! non-zero bytes after it is damage, not a torn write: the file is refused (fail closed), never silently shortened.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::Error;

pub const HEADER: usize = 8;
/// One frame is at most this big (a record, a batch of records or a chain row).
pub const MAX_FRAME: usize = 64 << 20;
/// The file grows ahead of the writes by this much.
const GROW: u64 = 1 << 20;

pub struct Log {
    pub path: PathBuf,
    file: File,
    /// End of the last whole frame: where the next one is written.
    pub len: u64,
    /// Size of the file (zeros after `len`).
    alloc: u64,
    /// Bytes written since the last fsync.
    pub dirty: bool,
}

impl Log {
    /// Open (or create) a log and hand every valid frame to `visit` (offset, payload). Returns the log and the number
    /// of non-zero bytes cut off a torn tail.
    pub fn open(path: &Path, visit: impl FnMut(u64, &[u8]) -> Result<(), Error>) -> Result<(Log, u64), Error> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(|e| Error::io(path, e))?;
        let (pos, file_len, cut) = scan(&file, path, false, visit)?;
        if cut > 0 {
            // a torn frame: zero it, so the space after the log is zeros again
            zero_range(&file, pos, (pos + cut).min(file_len)).map_err(|e| Error::io(path, e))?;
            file.sync_all().map_err(|e| Error::io(path, e))?;
        }
        let alloc = file_len.max(pos);
        Ok((Log { path: path.to_path_buf(), file, len: pos, alloc, dirty: false }, cut))
    }

    /// Open an existing log without writing to it (an inspection while its writer may append): every whole frame is
    /// handed to `visit`; a torn tail (a write in flight) is left as it is and ends the log. Appending to the returned
    /// log fails. Returns the log and the number of non-zero bytes after its last whole frame.
    pub fn open_read_only(path: &Path, visit: impl FnMut(u64, &[u8]) -> Result<(), Error>) -> Result<(Log, u64), Error> {
        let file = OpenOptions::new().read(true).open(path).map_err(|e| Error::io(path, e))?;
        let (pos, file_len, cut) = scan(&file, path, true, visit)?;
        Ok((Log { path: path.to_path_buf(), file, len: pos, alloc: file_len.max(pos), dirty: false }, cut))
    }

    /// Move the end of a log opened read-only on over the whole frames its writer has appended since.
    pub(crate) fn extend(&mut self) -> Result<(), Error> {
        let file_len = self.file.metadata().map_err(|e| Error::io(&self.path, e))?.len();
        let mut buf = Vec::new();
        while let Some(end) = frame_at(&self.file, self.len, file_len, &mut buf).map_err(|e| Error::io(&self.path, e))? {
            self.len = end;
        }
        self.alloc = file_len.max(self.len);
        Ok(())
    }

    /// Copy the whole frames (the first `len` bytes) to a new file, synced. Reads the file that was opened, also when
    /// another one has its name since.
    pub(crate) fn copy_to(&self, to: &Path) -> Result<(), Error> {
        copy_file(&self.file, &self.path, self.len, to)
    }

    /// Append one frame (not yet synced). Returns its offset.
    pub fn append(&mut self, payload: &[u8]) -> Result<u64, Error> {
        if payload.is_empty() || payload.len() > MAX_FRAME {
            return Err(Error::Invalid(format!("a frame of {} bytes", payload.len())));
        }
        let mut f = Vec::with_capacity(HEADER + payload.len());
        f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        f.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
        f.extend_from_slice(payload);
        let at = self.len;
        let need = at + f.len() as u64;
        if need > self.alloc {
            let to = (need + GROW).div_ceil(GROW) * GROW;
            zero_range(&self.file, self.alloc, to).map_err(|e| Error::io(&self.path, e))?;
            self.file.sync_all().map_err(|e| Error::io(&self.path, e))?;
            self.alloc = to;
        }
        if let Err(e) = self.file.write_all_at(&f, at) {
            // a partial write is zeroed again, so the next frame starts on a clean boundary
            let _ = zero_range(&self.file, at, need);
            return Err(Error::io(&self.path, e));
        }
        self.len = need;
        self.dirty = true;
        Ok(at)
    }

    /// Cut the log back to `at` (the start of a frame, or `len`): the bytes after it are zeroed, so a later open ends
    /// the log there, and synced (a replicated log drops entries a new leader overwrote).
    pub fn truncate(&mut self, at: u64) -> Result<(), Error> {
        if at >= self.len {
            return Ok(());
        }
        zero_range(&self.file, at, self.len).map_err(|e| Error::io(&self.path, e))?;
        self.file.sync_data().map_err(|e| Error::io(&self.path, e))?;
        self.len = at;
        self.dirty = false;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), Error> {
        if self.dirty {
            self.file.sync_data().map_err(|e| Error::io(&self.path, e))?;
            self.dirty = false;
        }
        Ok(())
    }

    /// Read the payload of the frame at `off` (for rows that stay on disk).
    pub fn read_at(&self, off: u64) -> Result<Vec<u8>, Error> {
        let mut hdr = [0u8; HEADER];
        self.file.read_exact_at(&mut hdr, off).map_err(|e| Error::io(&self.path, e))?;
        let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        if len == 0 || len > MAX_FRAME || off + (HEADER + len) as u64 > self.len {
            return Err(Error::Corrupt(format!("{}: no frame at byte {off}", self.path.display())));
        }
        let mut buf = vec![0u8; len];
        self.file.read_exact_at(&mut buf, off + HEADER as u64).map_err(|e| Error::io(&self.path, e))?;
        if crc32fast::hash(&buf) != crc {
            return Err(Error::Corrupt(format!("{}: checksum of the frame at byte {off} does not match", self.path.display())));
        }
        Ok(buf)
    }
}

impl Log {
    /// The frames in [from, to) with one read: (offset, payload) each, every checksum checked.
    pub fn read_span(&self, from: u64, to: u64) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let mut out = Vec::new();
        self.read_span_each(from, to, |o, body| {
            out.push((o, body.to_vec()));
            Ok(())
        })?;
        Ok(out)
    }

    /// The frames of one span, each payload borrowed from one buffer (no copy a frame).
    pub fn read_span_each(&self, from: u64, to: u64, mut visit: impl FnMut(u64, &[u8]) -> Result<(), Error>) -> Result<(), Error> {
        if to < from || to > self.len {
            return Err(Error::Corrupt(format!("{}: no frames at bytes {from}..{to}", self.path.display())));
        }
        let mut buf = vec![0u8; (to - from) as usize];
        self.file.read_exact_at(&mut buf, from).map_err(|e| Error::io(&self.path, e))?;
        let mut p = 0usize;
        while p < buf.len() {
            let bad = || Error::Corrupt(format!("{}: no frame at byte {}", self.path.display(), from + p as u64));
            let hdr = buf.get(p..p + HEADER).ok_or_else(bad)?;
            let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            let body = buf.get(p + HEADER..p + HEADER + len).filter(|_| len > 0).ok_or_else(bad)?;
            if crc32fast::hash(body) != crc {
                return Err(Error::Corrupt(format!("{}: checksum of the frame at byte {} does not match", self.path.display(), from + p as u64)));
            }
            visit(from + p as u64, body)?;
            p += HEADER + len;
        }
        Ok(())
    }
}

/// The first `len` bytes of an open file, written to a new file and synced.
pub(crate) fn copy_file(from: &File, name: &Path, len: u64, to: &Path) -> Result<(), Error> {
    let out = OpenOptions::new().write(true).create_new(true).open(to).map_err(|e| Error::io(to, e))?;
    let mut buf = vec![0u8; (1u64 << 20).min(len) as usize];
    let mut pos = 0u64;
    while pos < len {
        let n = ((len - pos) as usize).min(buf.len());
        from.read_exact_at(&mut buf[..n], pos).map_err(|e| Error::io(name, e))?;
        out.write_all_at(&buf[..n], pos).map_err(|e| Error::io(to, e))?;
        pos += n as u64;
    }
    out.sync_all().map_err(|e| Error::io(to, e))
}

/// Read the frames of a log file from the start. Returns the end of the last whole frame, the size of the file and the
/// number of non-zero bytes of a torn frame after it. `live`: a writer may be appending while this reads, so a frame
/// that the buffered read saw unfinished is read again before it counts as torn or damaged.
fn scan(file: &File, path: &Path, live: bool, mut visit: impl FnMut(u64, &[u8]) -> Result<(), Error>) -> Result<(u64, u64, u64), Error> {
    let file_len = file.metadata().map_err(|e| Error::io(path, e))?.len();
    let mut r = BufReader::with_capacity(1 << 20, file);
    r.seek(SeekFrom::Start(0)).map_err(|e| Error::io(path, e))?;
    let mut pos: u64 = 0;
    let mut buf = Vec::new();
    let mut hdr = [0u8; HEADER];
    // Some(n): the log ends at `pos`, with n non-zero bytes after it (a torn write)
    let mut torn: Option<u64> = None;
    while pos < file_len {
        if file_len - pos < HEADER as u64 {
            torn = Some(if zeros(file, pos, file_len).map_err(|e| Error::io(path, e))? { 0 } else { file_len - pos });
            break;
        }
        r.read_exact(&mut hdr).map_err(|e| Error::io(path, e))?;
        let mut len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
        let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let mut end = pos + HEADER as u64 + len;
        let whole = len > 0 && len as usize <= MAX_FRAME && end <= file_len && {
            buf.resize(len as usize, 0);
            r.read_exact(&mut buf).map_err(|e| Error::io(path, e))?;
            crc32fast::hash(&buf) == crc
        };
        if !whole && live {
            // the buffer may hold bytes from before the writer finished this frame: read it as it is now, and while
            // it is unfinished with bytes after it (a write in flight, not yet a torn tail), a few times more
            let mut tries = 0u64;
            let fresh = loop {
                if let Some(e) = frame_at(file, pos, file_len, &mut buf).map_err(|e| Error::io(path, e))? {
                    break Ok(e);
                }
                file.read_exact_at(&mut hdr, pos).map_err(|e| Error::io(path, e))?;
                len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
                end = pos + HEADER as u64 + len;
                let sane = len > 0 && len as usize <= MAX_FRAME;
                let after = if sane { end.min(file_len) } else { pos + HEADER as u64 };
                // only zeros after it (or it runs past the end): the end of the log as it is now
                if (sane && end > file_len) || zeros(file, after, file_len).map_err(|e| Error::io(path, e))? {
                    break Err(Some(if zeros(file, pos, after).map_err(|e| Error::io(path, e))? { 0 } else { after - pos }));
                }
                if tries >= 20 {
                    break Err(None);
                }
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1 + tries));
            };
            match fresh {
                Ok(e) => {
                    visit(pos, &buf)?;
                    pos = e;
                    r.seek(SeekFrom::Start(pos)).map_err(|e| Error::io(path, e))?;
                    continue;
                }
                Err(Some(cut)) => {
                    torn = Some(cut);
                    break;
                }
                // still damaged with data after it: the check below says so
                Err(None) => {}
            }
        }
        if !whole {
            let sane = len > 0 && len as usize <= MAX_FRAME;
            // where the frame (or, when its length is no length, its header) ends
            let after = if sane { end.min(file_len) } else { pos + HEADER as u64 };
            // a frame that runs past the end of the file was cut short by a crash; otherwise only zeros may follow
            if !(sane && end > file_len) && !zeros(file, after, file_len).map_err(|e| Error::io(path, e))? {
                return Err(Error::Corrupt(format!("{}: the frame at byte {pos} is damaged and the log goes on after it", path.display())));
            }
            torn = Some(if zeros(file, pos, after).map_err(|e| Error::io(path, e))? { 0 } else { after - pos });
            break;
        }
        visit(pos, &buf)?;
        pos = end;
    }
    Ok((pos, file_len, torn.unwrap_or(0)))
}

/// The whole frame at `pos` read straight from the file (not through a buffer): its end, its payload in `buf`.
fn frame_at(f: &File, pos: u64, file_len: u64, buf: &mut Vec<u8>) -> std::io::Result<Option<u64>> {
    let mut hdr = [0u8; HEADER];
    if pos + HEADER as u64 > file_len {
        return Ok(None);
    }
    f.read_exact_at(&mut hdr, pos)?;
    let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
    let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
    let end = pos + HEADER as u64 + len;
    if len == 0 || len as usize > MAX_FRAME || end > file_len {
        return Ok(None);
    }
    buf.resize(len as usize, 0);
    f.read_exact_at(buf, pos + HEADER as u64)?;
    Ok((crc32fast::hash(buf) == crc).then_some(end))
}

/// Are the bytes in [from, to) all zero?
fn zeros(f: &File, mut from: u64, to: u64) -> std::io::Result<bool> {
    let mut b = vec![0u8; 64 << 10];
    while from < to {
        let k = ((to - from) as usize).min(b.len());
        f.read_exact_at(&mut b[..k], from)?;
        if b[..k].iter().any(|&x| x != 0) {
            return Ok(false);
        }
        from += k as u64;
    }
    Ok(true)
}

fn zero_range(f: &File, mut from: u64, to: u64) -> std::io::Result<()> {
    let z = vec![0u8; 64 << 10];
    while from < to {
        let k = ((to - from) as usize).min(z.len());
        f.write_all_at(&z[..k], from)?;
        from += k as u64;
    }
    Ok(())
}

/// Write a whole file next to `path`, fsync it, rename it over `path` and fsync the directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp).map_err(|e| Error::io(&tmp, e))?;
        f.write_all(bytes).map_err(|e| Error::io(&tmp, e))?;
        f.sync_all().map_err(|e| Error::io(&tmp, e))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| Error::io(path, e))?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

pub fn sync_dir(dir: &Path) -> Result<(), Error> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(|e| Error::io(dir, e))
}
