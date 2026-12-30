//! A verified copy of a store directory, taken while its writer (another process, or this one) goes on.
//!
//! **What `Store::backup` guarantees**
//! * Like `Store::open_read_only` it takes no lock and changes nothing in the store's directory.
//! * The copy is a state the writer really had, at one moment: the snapshot, the bodies it names, the chains and the log
//!   that go together. The end of the log is read after the ends of the chains, and the log holds every chain row a
//!   transaction wrote, so a row that reached the log but not yet its chain file is put in place when the copy is
//!   opened (as after a crash): records and chains agree, where a file by file copy can hold one without the other.
//!   When a compaction or a checkpoint replaces files meanwhile, the files are taken again.
//! * The copy was opened as a store and every chain in it verified before this returns: a backup that does not open is
//!   an error now, not on the day it is needed.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{log, Durability, Error, Options, Store};

/// How many times the files are taken again when they change meanwhile.
const TRIES: u64 = 40;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackupReport {
    pub generation: u64,
    /// The files of the copy with their sizes, by name.
    pub files: Vec<(String, u64)>,
    pub collections: usize,
    pub records: usize,
    pub chains: usize,
    pub chain_rows: u64,
    /// How many times the files were taken (more than 1: the writer replaced some meanwhile).
    pub attempts: u64,
}

/// The files of a store by name with the inode each name stands for (not the lock, nor files being made).
fn list(dir: &Path) -> Result<BTreeMap<String, u64>, Error> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let e = e.map_err(|e| Error::io(dir, e))?;
        let n = e.file_name().to_string_lossy().to_string();
        if n == "LOCK" || n.starts_with('.') || n.ends_with(".tmp") {
            continue;
        }
        match std::fs::symlink_metadata(e.path()) {
            Ok(m) if m.is_file() => {
                out.insert(n, m.ino());
            }
            Ok(_) => {}
            Err(x) if x.kind() == std::io::ErrorKind::NotFound => {}
            Err(x) => return Err(Error::io(&e.path(), x)),
        }
    }
    Ok(out)
}

fn is_store(files: &BTreeMap<String, u64>) -> bool {
    files.keys().any(|n| n == "snapshot" || (n.starts_with("wal-") && n.ends_with(".log")))
}

enum Taken {
    Log(log::Log),
    Whole(File, u64),
}

/// Every file held open with the length that belongs to one moment; None: they changed meanwhile.
fn take(dir: &Path) -> Result<Option<Vec<(String, Taken)>>, Error> {
    let before = list(dir)?;
    let gone = |p: &Path| !p.exists();
    let mut held: Vec<(String, Taken)> = Vec::new();
    // checkpoints before chains (a checkpoint closes rows its chain file must hold), the log last
    let rank = |n: &str| match n {
        n if n.starts_with("wal-") => 3,
        n if n.starts_with("chain-") && n.ends_with(".log") => 2,
        n if n.starts_with("chain-") && n.ends_with(".ckpt") => 1,
        _ => 0,
    };
    let mut names: Vec<&String> = before.keys().collect();
    names.sort_by_key(|n| rank(n));
    for n in names {
        let p = dir.join(n);
        let r = if rank(n) > 0 {
            log::Log::open_read_only(&p, |_, _| Ok(())).map(|(l, _)| Taken::Log(l))
        } else {
            File::open(&p).and_then(|f| f.metadata().map(|m| Taken::Whole(f, m.len()))).map_err(|e| Error::io(&p, e))
        };
        match r {
            Ok(t) => held.push((n.clone(), t)),
            Err(Error::Io(_)) if gone(&p) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    // the reads above take time on long chains; once more over what was appended since, in the same order
    for (_, t) in held.iter_mut() {
        if let Taken::Log(l) = t {
            l.extend()?;
        }
    }
    Ok((list(dir)? == before).then_some(held))
}

fn clear(dir: &Path) -> Result<(), Error> {
    for e in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let p = e.map_err(|e| Error::io(dir, e))?.path();
        std::fs::remove_file(&p).map_err(|e| Error::io(&p, e))?;
    }
    Ok(())
}

/// Open the copy as its next user would, check every chain, close it.
fn check(into: &Path) -> Result<BackupReport, Error> {
    let mut s = Store::open(into, Options { durability: Durability::Always, compact_bytes: u64::MAX })?;
    let mut rep = BackupReport::default();
    for c in s.chains() {
        let v = s.chain_verify(&c.name)?;
        if !v.ok {
            return Err(Error::Corrupt(format!("chain {}: {}", c.name, v.reason.unwrap_or_else(|| "does not verify".into()))));
        }
    }
    let st = s.stats();
    (rep.generation, rep.collections, rep.records, rep.chains, rep.chain_rows) = (st.generation, st.collections, st.docs, st.chains, st.chain_rows);
    s.close()?;
    drop(s);
    let lock = into.join("LOCK");
    std::fs::remove_file(&lock).map_err(|e| Error::io(&lock, e))?;
    for n in list(into)?.into_keys() {
        let p = into.join(&n);
        rep.files.push((n, std::fs::metadata(&p).map_err(|e| Error::io(&p, e))?.len()));
    }
    log::sync_dir(into)?;
    Ok(rep)
}

impl Store {
    /// Copy the store in `dir` into `into` (made when it is not there, else an empty directory) and check the copy: see
    /// the module documentation. Safe while a process writes the store. On an error `into` is left empty.
    pub fn backup(dir: impl AsRef<Path>, into: impl AsRef<Path>) -> Result<BackupReport, Error> {
        let (dir, into) = (dir.as_ref(), into.as_ref());
        if !is_store(&list(dir)?) {
            return Err(Error::Invalid(format!("{}: no store in this directory", dir.display())));
        }
        let real = |p: &Path| -> Result<PathBuf, Error> { p.canonicalize().map_err(|e| Error::io(p, e)) };
        // before anything is made: the nearest folder of `into` that is there
        let near = std::path::absolute(into).map_err(|e| Error::io(into, e))?;
        let near = near.ancestors().find(|p| p.exists()).unwrap_or(Path::new("/"));
        if real(near)?.starts_with(real(dir)?) {
            return Err(Error::Invalid("the copy cannot be inside the store's directory".into()));
        }
        if into.exists() {
            if std::fs::read_dir(into).map_err(|e| Error::io(into, e))?.next().is_some() {
                return Err(Error::Invalid(format!("{}: not empty", into.display())));
            }
        } else {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(into).map_err(|e| Error::io(into, e))?;
        }
        let mut last = Error::Invalid(format!("{}: the files changed at every attempt", dir.display()));
        for attempt in 1..=TRIES {
            let r = take(dir).and_then(|held| {
                let Some(held) = held else { return Ok(None) };
                for (n, t) in &held {
                    match t {
                        Taken::Log(l) => l.copy_to(&into.join(n))?,
                        Taken::Whole(f, len) => log::copy_file(f, &dir.join(n), *len, &into.join(n))?,
                    }
                }
                check(into).map(Some)
            });
            match r {
                Ok(Some(mut rep)) => {
                    rep.attempts = attempt;
                    return Ok(rep);
                }
                Ok(None) => {}
                // damage in the store stays the same at every attempt; a file caught while it changed does not
                Err(e @ Error::Corrupt(_)) => {
                    last = e;
                    clear(into)?;
                    if attempt >= 5 {
                        return Err(last);
                    }
                }
                Err(e) => {
                    let _ = clear(into);
                    return Err(e);
                }
            }
            std::thread::sleep(Duration::from_millis(5 * attempt.min(20)));
        }
        Err(last)
    }

    /// Whether a process has the store in `dir` open for writing now. Nothing is made or changed.
    pub fn is_locked(dir: impl AsRef<Path>) -> Result<bool, Error> {
        use std::os::fd::AsRawFd;
        let p = dir.as_ref().join("LOCK");
        let f = match File::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(Error::io(&p, e)),
        };
        // Safety: flock on a file descriptor we own; a lock taken here goes with the descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            return Ok(false);
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(true)
        } else {
            Err(Error::io(&p, e))
        }
    }
}
