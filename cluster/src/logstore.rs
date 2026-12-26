//! The Raft log of a replica, in `<dir>/raft/` (ADR 0016 §3.2):
//!
//! * `log-<first index>.raft`: entries in the store's frame format (`[u32 len][u32 crc][payload]`, files grown ahead
//!   in zeroed 1 MiB steps; `kurwa_core::log::Log`), a new file past 8 MiB. An entry is acknowledged after its file
//!   is synced.
//! * `vote`: the current term and vote, written whole and synced on every change.
//! * `purged`: the last entry removed by a purge (after a snapshot).
//! * `committed`: the last committed entry known, written without a sync (a hint for a restart: entries up to it are
//!   applied before a leader is heard from).

use std::collections::VecDeque;
use std::fmt::Debug;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kurwa_core::log::Log;
use openraft::storage::{IOFlushed, LogState, RaftLogReader, RaftLogStorage};

use crate::types::{Entry, Kc, LogId, Vote};

const SEG_MAX: u64 = 8 << 20;

fn ioe(e: kurwa_core::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

struct Seg {
    first: u64,
    log: Log,
}

struct Inner {
    dir: PathBuf,
    segs: Vec<Seg>,
    /// (segment's first index, offset) of entries `first ..`, in order.
    offs: VecDeque<(u64, u64)>,
    /// The index of `offs[0]`.
    first: u64,
    last: Option<LogId>,
    purged: Option<LogId>,
    vote: Option<Vote>,
    committed: Option<LogId>,
}

#[derive(Clone)]
pub struct LogStore {
    sh: Arc<Mutex<Inner>>,
    /// Fault injection (tests): the next this many syncs of appended entries fail as an fsync error would.
    fail_syncs: Arc<std::sync::atomic::AtomicU32>,
}

fn seg_name(first: u64) -> String {
    format!("log-{first:020}.raft")
}

fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read(p) {
        Ok(b) if b.is_empty() => Ok(None),
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {e}", p.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_json<T: serde::Serialize>(p: &Path, v: &T, sync: bool) -> std::io::Result<()> {
    let b = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    if sync {
        kurwa_core::log::write_atomic(p, &b).map_err(ioe)
    } else {
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, &b)?;
        std::fs::rename(&tmp, p)
    }
}

impl LogStore {
    /// Open (or create) the log in `raft_dir`.
    pub fn open(raft_dir: &Path) -> std::io::Result<LogStore> {
        std::fs::create_dir_all(raft_dir)?;
        let purged: Option<LogId> = read_json(&raft_dir.join("purged"))?;
        let vote: Option<Vote> = read_json(&raft_dir.join("vote"))?;
        let committed: Option<LogId> = read_json(&raft_dir.join("committed")).unwrap_or(None);
        let mut names: Vec<(u64, PathBuf)> = Vec::new();
        for e in std::fs::read_dir(raft_dir)? {
            let e = e?;
            let n = e.file_name().to_string_lossy().to_string();
            if let Some(f) = n.strip_prefix("log-").and_then(|x| x.strip_suffix(".raft")).and_then(|x| x.parse::<u64>().ok()) {
                names.push((f, e.path()));
            }
        }
        names.sort();
        let min = purged.as_ref().map_or(0, |p| p.index + 1);
        let mut segs = Vec::new();
        let mut offs = VecDeque::new();
        let mut first = min;
        let mut last: Option<LogId> = None;
        for (sf, p) in names {
            let mut ents: Vec<(u64, u64, LogId)> = Vec::new();
            let (log, _cut) = Log::open(&p, |off, b| {
                let e: Entry = postcard::from_bytes(b).map_err(|e| kurwa_core::Error::Corrupt(format!("{}: entry at byte {off}: {e}", p.display())))?;
                ents.push((e.log_id.index, off, e.log_id));
                Ok(())
            })
            .map_err(ioe)?;
            let mut keep = false;
            for (idx, off, id) in ents {
                if idx < min {
                    continue;
                }
                let expect = if offs.is_empty() { None } else { Some(first + offs.len() as u64) };
                match expect {
                    None => first = idx,
                    Some(x) if x != idx => {
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: entry {idx} where {x} was expected", p.display())));
                    }
                    _ => {}
                }
                offs.push_back((sf, off));
                last = Some(id);
                keep = true;
            }
            if keep || log.len > 0 {
                segs.push(Seg { first: sf, log });
            } else {
                drop(log);
                let _ = std::fs::remove_file(&p);
            }
        }
        if offs.is_empty() {
            first = min;
        }
        Ok(LogStore { sh: Arc::new(Mutex::new(Inner { dir: raft_dir.to_path_buf(), segs, offs, first, last, purged, vote, committed })), fail_syncs: Arc::new(std::sync::atomic::AtomicU32::new(0)) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.sh.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Bytes the log holds for the entries after `index` (what a restart applies again when `index` is in the last
    /// snapshot): the server snapshots by this as well as by entry count (ADR 0016 §3.3, §13).
    /// The first index the log still holds (after the last purge).
    pub fn first_index(&self) -> u64 {
        let g = self.lock();
        if g.offs.is_empty() {
            g.purged.map_or(0, |p| p.index + 1).max(g.first)
        } else {
            g.first
        }
    }

    /// The entries `lo..hi` the log holds (the change feed reads committed ones).
    pub fn read(&self, lo: u64, hi: u64) -> std::io::Result<Vec<Entry>> {
        self.lock().entries(lo, hi)
    }

    pub fn bytes_after(&self, index: u64) -> u64 {
        let g = self.lock();
        let end = g.first + g.offs.len() as u64;
        let from = (index + 1).max(g.first);
        if from >= end {
            return 0;
        }
        let (sf, off) = g.offs[(from - g.first) as usize];
        g.segs.iter().filter(|s| s.first >= sf).map(|s| if s.first == sf { s.log.len.saturating_sub(off) } else { s.log.len }).sum()
    }

    /// Fault injection (the simulation tests): the next `n` syncs of appended entries fail, as an fsync error.
    pub fn fail_next_syncs(&self, n: u32) {
        self.fail_syncs.store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// (first index held, last log id, purged) for status output.
    pub fn status(&self) -> (u64, Option<LogId>, Option<LogId>, Option<Vote>) {
        let g = self.lock();
        (g.first, g.last, g.purged, g.vote)
    }
}

impl Inner {
    fn seg(&self, first: u64) -> std::io::Result<&Seg> {
        self.segs.iter().find(|s| s.first == first).ok_or_else(|| std::io::Error::other(format!("no log segment {first}")))
    }

    fn entries(&self, lo: u64, hi: u64) -> std::io::Result<Vec<Entry>> {
        let mut v = Vec::new();
        let end = self.first + self.offs.len() as u64;
        let (lo, hi) = (lo.max(self.first), hi.min(end));
        let mut i = lo;
        while i < hi {
            let (sf, off) = self.offs[(i - self.first) as usize];
            let b = self.seg(sf)?.log.read_at(off).map_err(ioe)?;
            let e: Entry = postcard::from_bytes(&b).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("raft log entry {i}: {e}")))?;
            v.push(e);
            i += 1;
        }
        Ok(v)
    }

    /// Append entries and sync them. On any error (a write, an fsync) the entries of this call are cut off the
    /// files again and forgotten: an fsync that failed may have dropped them from the disk while the page cache
    /// still shows them, and an entry this replica cannot vouch for must not count for a quorum after a restart.
    /// The caller (openraft) stops the replica; the process exits and starts again from what is on disk.
    fn append(&mut self, entries: Vec<Entry>, fail_sync: bool) -> std::io::Result<()> {
        let mark = (self.segs.iter().map(|s| (s.first, s.log.len)).collect::<Vec<_>>(), self.offs.len(), self.first, self.last);
        let r = self.append_inner(entries, fail_sync);
        if r.is_err() {
            let (lens, n, first, last) = mark;
            while self.segs.len() > lens.len() {
                let s = self.segs.pop().unwrap();
                let _ = std::fs::remove_file(&s.log.path);
            }
            for (s, (_, len)) in self.segs.iter_mut().zip(lens) {
                let _ = s.log.truncate(len);
            }
            self.offs.truncate(n);
            self.first = first;
            self.last = last;
        }
        r
    }

    fn append_inner(&mut self, entries: Vec<Entry>, fail_sync: bool) -> std::io::Result<()> {
        let mut touched: Vec<u64> = Vec::new();
        for e in entries {
            let idx = e.log_id.index;
            let next = self.first + self.offs.len() as u64;
            if self.offs.is_empty() {
                self.first = idx;
            } else if idx != next {
                return Err(std::io::Error::other(format!("raft log: append of entry {idx}, the next is {next}")));
            }
            let b = postcard::to_stdvec(&e).map_err(std::io::Error::other)?;
            let need_new = self.segs.last().is_none_or(|s| s.log.len >= SEG_MAX);
            if need_new {
                let p = self.dir.join(seg_name(idx));
                let _ = std::fs::remove_file(&p);
                let (log, _) = Log::open(&p, |_, _| Ok(())).map_err(ioe)?;
                crate::bundle::sync_dir(&self.dir)?;
                self.segs.push(Seg { first: idx, log });
            }
            let s = self.segs.last_mut().unwrap();
            let off = s.log.append(&b).map_err(ioe)?;
            if touched.last() != Some(&s.first) {
                touched.push(s.first);
            }
            self.offs.push_back((s.first, off));
            self.last = Some(e.log_id);
        }
        if fail_sync && !touched.is_empty() {
            return Err(std::io::Error::other("fsync failed (injected)"));
        }
        for sf in touched {
            if let Some(s) = self.segs.iter_mut().find(|s| s.first == sf) {
                s.log.sync().map_err(ioe)?;
            }
        }
        Ok(())
    }

    fn truncate_after(&mut self, last: Option<LogId>) -> std::io::Result<()> {
        let keep_to = last.as_ref().map_or(0, |l| l.index + 1); // first index to drop
        let end = self.first + self.offs.len() as u64;
        if keep_to < end {
            let from = keep_to.max(self.first);
            let pos = (from - self.first) as usize;
            if pos < self.offs.len() {
                let (sf, off) = self.offs[pos];
                // later segments go whole; this one is cut at the entry
                let mut i = 0;
                while i < self.segs.len() {
                    if self.segs[i].first > sf {
                        let p = self.segs[i].log.path.clone();
                        self.segs.remove(i);
                        std::fs::remove_file(&p)?;
                    } else {
                        i += 1;
                    }
                }
                if let Some(s) = self.segs.iter_mut().find(|s| s.first == sf) {
                    s.log.truncate(off).map_err(ioe)?;
                }
                self.offs.truncate(pos);
                crate::bundle::sync_dir(&self.dir)?;
            }
            self.last = if self.offs.is_empty() { self.purged } else { last };
            if self.offs.is_empty() {
                self.first = self.purged.as_ref().map_or(0, |p| p.index + 1);
            }
        }
        Ok(())
    }

    fn purge(&mut self, upto: LogId) -> std::io::Result<()> {
        write_json(&self.dir.join("purged"), &upto, true)?;
        self.purged = Some(upto);
        while !self.offs.is_empty() && self.first <= upto.index {
            self.offs.pop_front();
            self.first += 1;
        }
        if self.offs.is_empty() {
            self.first = upto.index + 1;
            if self.last.as_ref().is_none_or(|l| l.index <= upto.index) {
                self.last = Some(upto);
            }
        }
        // a segment goes when every entry it holds is purged: the next segment starts at or before the first kept
        let keep_from = self.offs.front().map(|(sf, _)| *sf);
        let mut i = 0;
        while i < self.segs.len() {
            let gone = match keep_from {
                Some(k) => self.segs[i].first < k,
                None => true,
            };
            if gone {
                let p = self.segs[i].log.path.clone();
                self.segs.remove(i);
                let _ = std::fs::remove_file(&p);
            } else {
                i += 1;
            }
        }
        Ok(())
    }
}

fn bounds<RB: RangeBounds<u64>>(r: &RB) -> (u64, u64) {
    let lo = match r.start_bound() {
        Bound::Included(x) => *x,
        Bound::Excluded(x) => x + 1,
        Bound::Unbounded => 0,
    };
    let hi = match r.end_bound() {
        Bound::Included(x) => x + 1,
        Bound::Excluded(x) => *x,
        Bound::Unbounded => u64::MAX,
    };
    (lo, hi)
}

impl RaftLogReader<Kc> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + Send>(&mut self, range: RB) -> Result<Vec<Entry>, std::io::Error> {
        let (lo, hi) = bounds(&range);
        self.lock().entries(lo, hi)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote>, std::io::Error> {
        Ok(self.lock().vote)
    }
}

impl RaftLogStorage<Kc> for LogStore {
    type LogReader = LogStore;

    async fn get_log_state(&mut self) -> Result<LogState<Kc>, std::io::Error> {
        let g = self.lock();
        let last = g.last.or_else(|| g.purged);
        Ok(LogState { last_purged_log_id: g.purged, last_log_id: last })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote) -> Result<(), std::io::Error> {
        let mut g = self.lock();
        write_json(&g.dir.join("vote"), vote, true)?;
        g.vote = Some(*vote);
        Ok(())
    }

    async fn save_committed(&mut self, committed: Option<LogId>) -> Result<(), std::io::Error> {
        let mut g = self.lock();
        if let Some(c) = &committed {
            write_json(&g.dir.join("committed"), c, false)?;
        }
        g.committed = committed;
        Ok(())
    }

    async fn read_committed(&mut self) -> Result<Option<LogId>, std::io::Error> {
        Ok(self.lock().committed)
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<Kc>) -> Result<(), std::io::Error>
    where
        I: IntoIterator<Item = Entry> + Send,
        I::IntoIter: Send,
    {
        let fail = self.fail_syncs.fetch_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |n| n.checked_sub(1)).is_ok();
        let r = self.lock().append(entries.into_iter().collect(), fail);
        match r {
            Ok(()) => {
                callback.io_completed(Ok(()));
                Ok(())
            }
            Err(e) => {
                callback.io_completed(Err(std::io::Error::new(e.kind(), e.to_string())));
                Err(e)
            }
        }
    }

    async fn truncate_after(&mut self, last_log_id: Option<LogId>) -> Result<(), std::io::Error> {
        self.lock().truncate_after(last_log_id)
    }

    async fn purge(&mut self, log_id: LogId) -> Result<(), std::io::Error> {
        self.lock().purge(log_id)
    }
}
