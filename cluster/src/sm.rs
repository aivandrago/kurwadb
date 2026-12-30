//! The replicated state machine: a store directory, applied command by command in log order (ADR 0016 §3.1).
//!
//! * The store is opened with `Durability::Replicated` (no fsync of its own): a command is durable in the Raft log
//!   before it is applied. So the store directory is never trusted after a restart: the replica unpacks its last
//!   snapshot bundle (`raft/snap-<index>.bundle`) over it and openraft applies the log after that again.
//! * Apply is deterministic: each command runs with the store's clock fixed at the command's time
//!   (`kurwa_core::with_clock`), vectors come in the command, chain hashes are computed from the previous row.
//! * Leases (step D) and the table of client retries live next to the store and travel in the snapshot bundle's
//!   meta entry.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Instant;

use futures_util::StreamExt;
use kurwa_core as k;
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::EntryPayload;
use serde::{Deserialize, Serialize};

use crate::bundle::{self, SnapFile};
use crate::command::{CheckpointW, Cmd, ErrKind, Op, Resp, RowW, TxnResultW, CMD_VERSION_MAX};
use crate::types::{Kc, LogId, Snapshot, SnapshotMeta, StoredMembership};

/// How long the result of a client's write is kept for its retries (command time).
pub const DEDUP_WINDOW_MS: i64 = 10 * 60 * 1000;
/// At most this many results are kept for retries.
pub const DEDUP_MAX: usize = 100_000;

/// When a snapshot build also compacts the store (`Compaction`): a leader waits for this many times the limits, so
/// that it is rarely the replica that stops to compact (its followers compact at their own snapshots).
pub const LEADER_COMPACT_FACTOR: u64 = 4;

/// When a snapshot build compacts the store first (the compaction holds the state machine's lock; the rest of a
/// build does not): once the store's own log or the bodies of `cold_bodies` collections held in memory pass these.
#[derive(Clone, Copy, Debug)]
pub struct Compaction {
    pub log_bytes: u64,
    pub cold_bytes: u64,
}

impl Default for Compaction {
    fn default() -> Self {
        Compaction { log_bytes: 16 << 20, cold_bytes: 4 << 20 }
    }
}

/// What snapshot builds cost (the server's /metrics): durations in microseconds.
#[derive(Default)]
pub struct SnapStats {
    /// The last build, start to end (the bundle written and synced).
    pub last_us: AtomicU64,
    pub total_us: AtomicU64,
    /// How long the last build held the state machine's lock (reads and applies wait for it), and the longest.
    pub lock_last_us: AtomicU64,
    pub lock_max_us: AtomicU64,
    /// Compactions run by builds, the last one's duration and the longest.
    pub compactions: AtomicU64,
    pub compact_last_us: AtomicU64,
    pub compact_max_us: AtomicU64,
    pub last_bytes: AtomicU64,
}

fn us(t: Instant) -> u64 {
    t.elapsed().as_micros() as u64
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub owner: String,
    pub fence: u64,
    pub exp: i64,
}

/// The replica's Raft state next to the store, as saved in a snapshot bundle.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Meta {
    pub last_applied: Option<LogId>,
    pub membership: StoredMembership,
    pub cluster_id: String,
    pub active_version: u32,
    /// The time of the last applied command: the next one is applied at no earlier time.
    pub last_at: i64,
    pub leases: BTreeMap<String, Lease>,
    /// (client, seq, at, result), oldest first.
    pub dedup: Vec<(u64, u64, i64, Resp)>,
    /// The last scheduled backup (command version 3).
    #[serde(default)]
    pub last_backup: Option<crate::command::BackupRec>,
}

struct State {
    store: Option<k::Store>,
    meta: Meta,
    dedup: BTreeMap<(u64, u64), Resp>,
    dedup_q: VecDeque<(i64, (u64, u64))>,
    current: Option<(SnapshotMeta, PathBuf)>,
    /// The checkpoint keys of this replica (`--checkpoint-keys`).
    ckpt_keys: Option<std::sync::Arc<crate::ckeys::CkptKeys>>,
}

pub struct Shared {
    pub dir: PathBuf,
    st: Mutex<State>,
    /// The index and command time of the last applied entry (read without the lock).
    pub applied_index: AtomicU64,
    /// The applied index again, for waiters (the change feed's long polls).
    pub applied_tx: tokio::sync::watch::Sender<u64>,
    pub applied_at: AtomicI64,
    pub active_version: AtomicU32,
    /// Snapshots built here and snapshots installed from a leader (status, tests).
    pub built: AtomicU64,
    pub installed: AtomicU64,
    opts: k::Options,
    /// Snapshot bundles kept (the newest ones).
    keep_bundles: usize,
    /// The embedding model loaded into the store (again after a snapshot install reopens it).
    model: Mutex<Option<PathBuf>>,
    /// Fault injection (the simulation tests): the next snapshot install stops half way, after the replica's store
    /// files are removed and before the snapshot is unpacked, as a process killed there would.
    pub fail_install: std::sync::atomic::AtomicBool,
    /// This replica leads (set by the consensus layer): its builds compact only past `LEADER_COMPACT_FACTOR` times
    /// the limits.
    pub leader: AtomicBool,
    compaction: Mutex<Compaction>,
    pub snap: SnapStats,
    /// Point-in-time copies in progress get their own directories.
    stage_seq: AtomicU64,
}

#[derive(Clone)]
pub struct StateMachine {
    pub sh: Arc<Shared>,
}

fn ioe(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

fn bundle_name(index: u64) -> String {
    format!("snap-{index:020}.bundle")
}

/// Snapshot bundles in `raft_dir`, newest first.
pub fn bundles(raft_dir: &Path) -> std::io::Result<Vec<(u64, PathBuf)>> {
    let mut v = Vec::new();
    if !raft_dir.exists() {
        return Ok(v);
    }
    for e in std::fs::read_dir(raft_dir)? {
        let e = e?;
        let n = e.file_name().to_string_lossy().to_string();
        if let Some(i) = n.strip_prefix("snap-").and_then(|x| x.strip_suffix(".bundle")).and_then(|x| x.parse::<u64>().ok()) {
            v.push((i, e.path()));
        }
    }
    v.sort_by_key(|x| std::cmp::Reverse(x.0));
    Ok(v)
}

/// The chain names of a store directory (its `chain-<name>.log` files).
pub fn chain_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let n = e?.file_name().to_string_lossy().to_string();
        if let Some(c) = n.strip_prefix("chain-").and_then(|x| x.strip_suffix(".log")) {
            v.push(c.to_string());
        }
    }
    v.sort();
    Ok(v)
}

/// Every chain of `store` verified (the check of an installed snapshot, a restore and a migration).
pub fn verify_chains(dir: &Path, store: &k::Store) -> std::io::Result<Vec<(String, u64, [u8; 32])>> {
    let mut out = Vec::new();
    for c in chain_names(dir)? {
        let v = store.chain_verify(&c).map_err(ioe)?;
        if !v.ok {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("chain {c} does not verify at row {:?}: {}", v.broken_at, v.reason.unwrap_or_default())));
        }
        let (n, h) = store.chain_last(&c).map_err(ioe)?;
        out.push((c, n, h));
    }
    Ok(out)
}

impl State {
    fn store(&self) -> std::io::Result<&k::Store> {
        self.store.as_ref().ok_or_else(|| std::io::Error::other("the store is not open"))
    }

    fn saved_meta(&self) -> Meta {
        let mut m = self.meta.clone();
        m.dedup = self.dedup_q.iter().filter_map(|(at, key)| self.dedup.get(key).map(|r| (key.0, key.1, *at, r.clone()))).collect();
        m
    }

    fn load_meta(&mut self, m: Meta) {
        self.dedup.clear();
        self.dedup_q.clear();
        for (c, s, at, r) in &m.dedup {
            self.dedup.insert((*c, *s), r.clone());
            self.dedup_q.push_back((*at, (*c, *s)));
        }
        self.meta = m;
        self.meta.dedup.clear();
    }

    fn apply_cmd(&mut self, index: u64, cmd: Cmd) -> std::io::Result<Resp> {
        let at = cmd.at.max(self.meta.last_at);
        self.meta.last_at = at;
        if cmd.ver > CMD_VERSION_MAX {
            // a newer leader proposed what this build cannot apply: stop rather than diverge
            return Err(std::io::Error::other(format!("command version {} at log index {index}: this build applies up to {CMD_VERSION_MAX}", cmd.ver)));
        }
        if let Some(key) = cmd.client {
            if let Some(r) = self.dedup.get(&key) {
                return Ok(r.clone());
            }
        }
        let r = k::with_clock(at, || self.apply_op(index, at, &cmd.op))?;
        if let Some(key) = cmd.client {
            self.dedup.insert(key, r.clone());
            self.dedup_q.push_back((at, key));
        }
        while let Some((t, key)) = self.dedup_q.front().copied() {
            if t >= at - DEDUP_WINDOW_MS && self.dedup_q.len() <= DEDUP_MAX {
                break;
            }
            self.dedup_q.pop_front();
            self.dedup.remove(&key);
        }
        Ok(r)
    }

    fn lease_live(&self, key: &str, owner: &str, fence: u64, at: i64) -> bool {
        self.meta.leases.get(key).is_some_and(|l| l.exp > at && l.owner == owner && l.fence == fence)
    }

    fn apply_op(&mut self, index: u64, at: i64, op: &Op) -> std::io::Result<Resp> {
        let res: Result<Resp, k::Error> = match op {
            Op::Noop => Ok(Resp::Ok),
            Op::Put { coll, docs } => {
                if docs.iter().any(|(_, d)| d.embed) {
                    Ok(Resp::Err(ErrKind::Invalid, "a record asks for embedding: the leader resolves it before proposing".into()))
                } else {
                    self.store()?.put_many(coll, docs.iter().map(|(id, d)| (*id, d.to_core())).collect()).map(|_| Resp::Ok)
                }
            }
            Op::Delete { coll, id } => self.store()?.delete(coll, *id).map(Resp::Bool),
            Op::Txn { ops, conds } => {
                let ops = ops.iter().map(|o| o.to_core(at)).collect();
                let conds: Vec<k::Cond> = conds.iter().map(|c| c.to_core()).collect();
                self.store()?.txn(ops, &conds).map(|r| Resp::Txn(TxnResultW::from_core(&r)))
            }
            Op::SchemaSet { coll, schema } => self.store()?.schema_set(coll, schema.as_ref().map(|s| s.to_core())).map(|_| Resp::Ok),
            Op::DropCollection { coll } => self.store()?.drop_collection(coll).map(|_| Resp::Ok),
            Op::SeqNext { name, n } => self.store()?.seq_next(name, *n).map(Resp::Count),
            Op::CacheSet { key, val, ttl_ms } => self.store()?.cache_set(key, val, *ttl_ms).map(|_| Resp::Ok),
            Op::CacheDel { key } => self.store()?.cache_del(key).map(Resp::Bool),
            Op::CounterAdd { items } => {
                let items: Vec<k::CounterItem> = items.iter().map(|c| c.to_core()).collect();
                self.store()?.counter_add(&items).map(|r| Resp::Counter { ok: r.ok, values: r.values, refused: r.refused.map(|x| x as u32) })
            }
            Op::ChainAppend { stream, at: a, task, actor, kind, data } => {
                let t = if *a == 0 { at } else { *a };
                self.store()?.chain_append(stream, t, task.clone(), actor.clone(), kind.clone(), data.clone()).map(|r| Resp::Row(RowW::from_core(&r)))
            }
            Op::SetMark { set, key, ttl_ms } => {
                let exp = if *ttl_ms > 0 { at.saturating_add(*ttl_ms) } else { 0 };
                self.store()?.set_mark(set, key, at, exp, at).map(Resp::Bool)
            }
            Op::SetPut { set, items } => {
                let it: Vec<(&[u8], i64, i64, Option<&str>)> = items.iter().map(|(k, a, e, v)| (k.as_slice(), *a, *e, v.as_deref())).collect();
                self.store()?.set_put(set, &it).map(|_| Resp::Ok)
            }
            Op::SetDel { set, keys } => {
                let ks: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                self.store()?.set_del(set, &ks).map(|n| Resp::Count(n as u64))
            }
            Op::LeaseAcquire { key, owner, ttl_ms } => {
                if *ttl_ms <= 0 || key.is_empty() || owner.is_empty() {
                    return Ok(Resp::Err(ErrKind::Invalid, "a lease needs a key, an owner and a ttl above 0".into()));
                }
                let exp = at.saturating_add(*ttl_ms);
                let r = match self.meta.leases.get_mut(key) {
                    Some(l) if l.exp > at && l.owner != *owner => Resp::Lease { ok: false, fence: l.fence, owner: l.owner.clone(), exp: l.exp },
                    Some(l) if l.exp > at => {
                        // the holder asks again: the same lease, longer
                        l.exp = l.exp.max(exp);
                        Resp::Lease { ok: true, fence: l.fence, owner: l.owner.clone(), exp: l.exp }
                    }
                    _ => {
                        self.meta.leases.insert(key.clone(), Lease { owner: owner.clone(), fence: index, exp });
                        Resp::Lease { ok: true, fence: index, owner: owner.clone(), exp }
                    }
                };
                if self.meta.leases.len() > 10_000 {
                    self.meta.leases.retain(|_, l| l.exp > at);
                }
                Ok(r)
            }
            Op::LeaseRenew { key, owner, fence, ttl_ms } => {
                if self.lease_live(key, owner, *fence, at) && *ttl_ms > 0 {
                    let l = self.meta.leases.get_mut(key).unwrap();
                    l.exp = at.saturating_add(*ttl_ms);
                    Ok(Resp::Lease { ok: true, fence: l.fence, owner: l.owner.clone(), exp: l.exp })
                } else {
                    Ok(self.lease_refused(key, at))
                }
            }
            Op::LeaseRelease { key, owner, fence } => {
                if self.lease_live(key, owner, *fence, at) {
                    let l = self.meta.leases.remove(key).unwrap();
                    Ok(Resp::Lease { ok: true, fence: l.fence, owner: l.owner, exp: at })
                } else {
                    Ok(self.lease_refused(key, at))
                }
            }
            Op::Fenced { key, owner, fence, op } => {
                if self.lease_live(key, owner, *fence, at) {
                    return self.apply_op(index, at, op);
                }
                Ok(Resp::Err(ErrKind::Fenced, format!("lease {key}: not held by {owner} with fence {fence}")))
            }
            Op::SetDrop { set } => self.store()?.set_drop(set).map(|_| Resp::Ok),
            Op::ChainCheckpoint { stream, upto, key, archive } => {
                let key = match key {
                    None => None,
                    Some((id, fp)) => {
                        // fail closed: never sign with another key than the leader did (the replicas would differ)
                        let k = self.ckpt_keys.as_ref().and_then(|ks| ks.get(id));
                        match k {
                            Some(b) if crate::ckeys::fingerprint(&b) == *fp => Some((id.clone(), b)),
                            Some(_) => return Err(ioe(format!("apply of log index {index}: checkpoint key {id:?} of this replica differs from the leader's (another fingerprint): fix the checkpoint key file so that every replica has the same key, then restart this replica"))),
                            None => return Err(ioe(format!("apply of log index {index}: checkpoint key {id:?} is not in this replica's checkpoint key file: add it (the same key as on the other replicas), then restart this replica"))),
                        }
                    }
                };
                self.store()?.chain_checkpoint(stream, *upto, key.as_ref().map(|(i, b)| (i.as_str(), b.as_slice())), *archive).map(|c| Resp::Checkpoint(CheckpointW::from_core(&c)))
            }
            Op::BackupDone { rec } => {
                let mut r = rec.clone();
                let prev_ok = self.meta.last_backup.as_ref().map_or(0, |b| if b.ok { b.at } else { b.last_ok_at });
                r.last_ok_at = if r.ok { r.at } else { prev_ok };
                self.meta.last_backup = Some(r);
                Ok(Resp::Ok)
            }
            Op::EnableVersion { v } => {
                if *v > CMD_VERSION_MAX {
                    return Err(std::io::Error::other(format!("enable command version {v}: this build applies up to {CMD_VERSION_MAX}")));
                }
                self.meta.active_version = self.meta.active_version.max(*v);
                Ok(Resp::Ok)
            }
        };
        match res {
            Ok(r) => Ok(r),
            Err(k::Error::Invalid(m)) => Ok(Resp::Err(ErrKind::Invalid, m)),
            Err(k::Error::Conflict(m)) => Ok(Resp::Err(ErrKind::Conflict, m)),
            // I/O, damage, a poisoned store: not the same on every replica, so this replica stops
            Err(e) => Err(ioe(format!("apply of log index {index}: {e}"))),
        }
    }

    fn lease_refused(&self, key: &str, at: i64) -> Resp {
        match self.meta.leases.get(key) {
            Some(l) if l.exp > at => Resp::Lease { ok: false, fence: l.fence, owner: l.owner.clone(), exp: l.exp },
            _ => Resp::Lease { ok: false, fence: 0, owner: String::new(), exp: 0 },
        }
    }
}

impl StateMachine {
    /// Open the state machine of a replica directory: the store files are replaced with the last snapshot bundle
    /// (or the base of `cluster init`, or nothing), then the store is opened.
    pub fn open(dir: &Path, opts: k::Options) -> std::io::Result<StateMachine> {
        let raft = dir.join("raft");
        std::fs::create_dir_all(&raft)?;
        for e in std::fs::read_dir(&raft)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "tmp") || p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("incoming-")) {
                let _ = std::fs::remove_file(&p);
            } else if p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("stage-")) {
                // the links of a build that did not finish
                let _ = std::fs::remove_dir_all(&p);
            }
        }
        let mut chosen: Option<(u64, PathBuf, Meta)> = None;
        for (i, p) in bundles(&raft)? {
            match bundle::verify(&p).and_then(|m| serde_json::from_slice::<Meta>(&m).map_err(ioe)) {
                Ok(m) => {
                    chosen = Some((i, p, m));
                    break;
                }
                // a damaged newest bundle: an older one and a longer replay
                Err(_) => continue,
            }
        }
        bundle::wipe_store(dir)?;
        let mut meta = Meta { active_version: 1, ..Default::default() };
        let mut current = None;
        if let Some((_, p, m)) = &chosen {
            bundle::unpack(p, dir)?;
            meta = m.clone();
            let sm = SnapshotMeta { last_log_id: m.last_applied, last_membership: m.membership.clone() };
            current = Some((sm, p.clone()));
        } else if raft.join("base.bundle").exists() {
            let m = bundle::unpack(&raft.join("base.bundle"), dir)?;
            if let Ok(b) = serde_json::from_slice::<Meta>(&m) {
                meta.cluster_id = b.cluster_id;
                meta.last_at = b.last_at;
                meta.active_version = b.active_version.max(1);
            }
        }
        if let Ok(id) = std::fs::read_to_string(raft.join("cluster")) {
            let id = id.trim().to_string();
            if !meta.cluster_id.is_empty() && meta.cluster_id != id {
                return Err(std::io::Error::other(format!("{}: snapshot of cluster {} in a replica of cluster {id}", dir.display(), meta.cluster_id)));
            }
            meta.cluster_id = id;
        }
        if meta.active_version == 0 {
            meta.active_version = 1;
        }
        let opts = k::Options { durability: k::Durability::Replicated, ..opts };
        let store = open_store(dir, &opts)?;
        let sh = Arc::new(Shared {
            dir: dir.to_path_buf(),
            st: Mutex::new(State { store: Some(store), meta: Meta::default(), dedup: BTreeMap::new(), dedup_q: VecDeque::new(), current, ckpt_keys: None }),
            applied_index: AtomicU64::new(meta.last_applied.as_ref().map_or(0, |l| l.index)),
            applied_tx: tokio::sync::watch::Sender::new(meta.last_applied.as_ref().map_or(0, |l| l.index)),
            applied_at: AtomicI64::new(meta.last_at),
            active_version: AtomicU32::new(meta.active_version),
            built: AtomicU64::new(0),
            installed: AtomicU64::new(0),
            opts,
            keep_bundles: 2,
            model: Mutex::new(None),
            fail_install: std::sync::atomic::AtomicBool::new(false),
            leader: AtomicBool::new(false),
            compaction: Mutex::new(Compaction::default()),
            snap: SnapStats::default(),
            stage_seq: AtomicU64::new(0),
        });
        sh.lock().load_meta(meta);
        Ok(StateMachine { sh })
    }

    /// Run `f` on the store (a read; it waits for an apply in progress).
    pub fn with_store<R>(&self, f: impl FnOnce(&k::Store) -> R) -> std::io::Result<R> {
        let g = self.sh.lock();
        Ok(f(g.store()?))
    }

    /// Load an embedding model (a leader resolves `embed: true` with it); kept across snapshot installs.
    /// The checkpoint keys signed checkpoints are applied with (before the node starts applying).
    pub fn set_ckpt_keys(&self, keys: Option<std::sync::Arc<crate::ckeys::CkptKeys>>) {
        self.sh.st.lock().unwrap_or_else(|p| p.into_inner()).ckpt_keys = keys;
    }

    pub fn set_model(&self, dir: Option<PathBuf>) -> std::io::Result<()> {
        if let Some(d) = &dir {
            self.with_store(|s| s.load_embedder(d))?.map_err(ioe)?;
        }
        *self.sh.model.lock().unwrap() = dir;
        Ok(())
    }

    /// Close the store (a crash in the tests, a shutdown): the directory is free for the next open.
    pub fn close(&self) {
        if let Some(mut s) = self.sh.lock().store.take() {
            let _ = s.close();
        }
    }

    pub fn cluster_id(&self) -> String {
        self.sh.lock().meta.cluster_id.clone()
    }

    pub fn set_cluster_id(&self, id: &str) -> std::io::Result<()> {
        let raft = self.sh.dir.join("raft");
        kurwa_core::log::write_atomic(&raft.join("cluster"), id.as_bytes()).map_err(ioe)?;
        self.sh.lock().meta.cluster_id = id.to_string();
        Ok(())
    }

    pub fn lease(&self, key: &str) -> Option<Lease> {
        self.sh.lock().meta.leases.get(key).cloned()
    }

    pub fn last_at(&self) -> i64 {
        self.sh.applied_at.load(Ordering::Acquire)
    }

    pub fn applied_index(&self) -> u64 {
        self.sh.applied_index.load(Ordering::Acquire)
    }

    pub fn active_version(&self) -> u32 {
        self.sh.active_version.load(Ordering::Acquire)
    }

    pub fn last_backup(&self) -> Option<crate::command::BackupRec> {
        self.sh.lock().meta.last_backup.clone()
    }

    /// A copy of the replica's meta (status, tests).
    pub fn meta(&self) -> Meta {
        self.sh.lock().saved_meta()
    }

    /// When snapshot builds compact the store first.
    pub fn set_compaction(&self, c: Compaction) {
        *self.sh.compaction.lock().unwrap_or_else(|p| p.into_inner()) = c;
    }

    /// Write a snapshot bundle of the replica as it is now to `out` (a backup: taken on a follower, ADR 0016 §6).
    pub fn backup(&self, out: &Path) -> std::io::Result<Meta> {
        let (m, _) = self.bundle_to(|_| out.to_path_buf())?;
        Ok(m)
    }

    /// A bundle of the replica as it is now. Under the state machine's lock only what a consistent point needs: a
    /// compaction if one is due (`Compaction`), the replica's meta and hard links of the store's files with their
    /// lengths (`Store::link_files`). The bundle is written from the links after the lock is released, so reads and
    /// applies go on while it is packed and synced.
    fn bundle_to(&self, out: impl FnOnce(u64) -> PathBuf) -> std::io::Result<(Meta, PathBuf)> {
        let t0 = Instant::now();
        let raft = self.sh.dir.join("raft");
        let stage = raft.join(format!("stage-{}-{}", std::process::id(), self.sh.stage_seq.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&stage);
        std::fs::create_dir_all(&stage)?;
        let res = (|| {
            let (m, files) = {
                let g = self.sh.lock();
                let tl = Instant::now();
                let r = (|| {
                    let store = g.store()?;
                    let c = *self.sh.compaction.lock().unwrap_or_else(|p| p.into_inner());
                    let f = if self.sh.leader.load(Ordering::Relaxed) { LEADER_COMPACT_FACTOR } else { 1 };
                    let st = store.stats();
                    if st.wal_bytes > c.log_bytes.saturating_mul(f) || st.cold_ram_bytes > c.cold_bytes.saturating_mul(f) {
                        let tc = Instant::now();
                        k::with_clock(g.meta.last_at.max(1), || store.compact()).map_err(ioe)?;
                        let d = us(tc);
                        self.sh.snap.compactions.fetch_add(1, Ordering::Relaxed);
                        self.sh.snap.compact_last_us.store(d, Ordering::Relaxed);
                        self.sh.snap.compact_max_us.fetch_max(d, Ordering::Relaxed);
                    }
                    let files = store.link_files(&stage).map_err(ioe)?;
                    Ok::<_, std::io::Error>((g.saved_meta(), files))
                })();
                drop(g);
                let d = us(tl);
                self.sh.snap.lock_last_us.store(d, Ordering::Relaxed);
                self.sh.snap.lock_max_us.fetch_max(d, Ordering::Relaxed);
                r?
            };
            let idx = m.last_applied.as_ref().map_or(0, |l| l.index);
            let path = out(idx);
            let n = bundle::pack_files(&stage, &files, &serde_json::to_vec(&m).map_err(ioe)?, &path)?;
            self.sh.snap.last_bytes.store(n, Ordering::Relaxed);
            Ok((m, path))
        })();
        let _ = std::fs::remove_dir_all(&stage);
        let d = us(t0);
        self.sh.snap.last_us.store(d, Ordering::Relaxed);
        self.sh.snap.total_us.fetch_add(d, Ordering::Relaxed);
        res
    }

    fn build(&self) -> std::io::Result<Snapshot> {
        let raft = self.sh.dir.join("raft");
        let (m, path) = self.bundle_to(|idx| raft.join(bundle_name(idx)))?;
        let meta = SnapshotMeta { last_log_id: m.last_applied, last_membership: m.membership.clone() };
        {
            let mut g = self.sh.lock();
            // a snapshot installed from the leader while this one was packed is newer: it stays the current one
            let newer = g.current.as_ref().is_some_and(|(c, _)| c.last_log_id.as_ref().map_or(0, |l| l.index) > meta.last_log_id.as_ref().map_or(0, |l| l.index));
            if !newer {
                g.current = Some((meta.clone(), path.clone()));
            }
        }
        self.sh.built.fetch_add(1, Ordering::Relaxed);
        for (_, p) in bundles(&raft)?.into_iter().skip(self.sh.keep_bundles) {
            let _ = std::fs::remove_file(p);
        }
        // the build's buffers and the compaction's garbage back to the system (glibc keeps freed heap otherwise)
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // Safety: malloc_trim only returns free heap pages to the system.
        unsafe {
            libc::malloc_trim(0);
        }
        Ok(Snapshot { meta, snapshot: SnapFile { path } })
    }
}

/// Open the store of a replica: it compacts on the replica's schedule (snapshot builds), not at a write.
fn open_store(dir: &Path, opts: &k::Options) -> std::io::Result<k::Store> {
    let s = k::Store::open(dir, opts.clone()).map_err(ioe)?;
    s.set_auto_compact(false);
    Ok(s)
}

impl Shared {
    /// The state's lock. Taken on the async runtime's threads too (reads, applies): when it is held (an apply, a
    /// compaction) the wait is moved off the worker thread, so the runtime's other tasks (heartbeats, probes) go on.
    fn lock(&self) -> MutexGuard<'_, State> {
        match self.st.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let multi = tokio::runtime::Handle::try_current().is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
                if multi {
                    tokio::task::block_in_place(|| self.st.lock().unwrap_or_else(|p| p.into_inner()))
                } else {
                    self.st.lock().unwrap_or_else(|p| p.into_inner())
                }
            }
        }
    }
}

impl RaftSnapshotBuilder<Kc> for StateMachine {
    type SnapshotData = SnapFile;

    async fn build_snapshot(&mut self) -> Result<Snapshot, std::io::Error> {
        let me = self.clone();
        // packing copies files and syncs: off the runtime's threads
        tokio::task::spawn_blocking(move || me.build()).await.map_err(ioe)?
    }
}

impl RaftStateMachine<Kc> for StateMachine {
    type SnapshotData = SnapFile;
    type SnapshotBuilder = StateMachine;

    async fn applied_state(&mut self) -> Result<(Option<LogId>, StoredMembership), std::io::Error> {
        let g = self.sh.lock();
        Ok((g.meta.last_applied, g.meta.membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), std::io::Error>
    where
        Strm: futures_util::Stream<Item = Result<EntryResponder<Kc>, std::io::Error>> + Unpin + Send,
    {
        while let Some(item) = entries.next().await {
            let (entry, responder) = item?;
            let log_id = entry.log_id;
            let resp = {
                let mut g = self.sh.lock();
                let r = match entry.payload {
                    EntryPayload::Blank => Resp::Ok,
                    EntryPayload::Normal(cmd) => g.apply_cmd(log_id.index, cmd)?,
                    EntryPayload::Membership(m) => {
                        g.meta.membership = StoredMembership::new(Some(log_id), m);
                        if let Ok(b) = serde_json::to_vec_pretty(&g.meta.membership) {
                            let _ = std::fs::write(self.sh.dir.join("raft").join("membership"), b);
                        }
                        Resp::Ok
                    }
                };
                g.meta.last_applied = Some(log_id);
                self.sh.applied_at.store(g.meta.last_at, Ordering::Release);
                self.sh.active_version.store(g.meta.active_version, Ordering::Release);
                self.sh.applied_index.store(log_id.index, Ordering::Release);
                self.sh.applied_tx.send_replace(log_id.index);
                r
            };
            if let Some(r) = responder {
                r.send(resp);
            }
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(&mut self, meta: &SnapshotMeta, snapshot: SnapFile) -> Result<(), std::io::Error> {
        let me = self.clone();
        let meta = meta.clone();
        tokio::task::spawn_blocking(move || me.install(&meta, &snapshot.path)).await.map_err(ioe)?
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot>, std::io::Error> {
        let g = self.sh.lock();
        Ok(g.current.as_ref().map(|(m, p)| Snapshot { meta: m.clone(), snapshot: SnapFile { path: p.clone() } }))
    }
}

impl StateMachine {
    /// Replace the replica's state with a snapshot bundle: its checksum, then every chain in it, are verified before
    /// the replica switches to it (ADR 0016 §3.3).
    fn install(&self, meta: &SnapshotMeta, path: &Path) -> std::io::Result<()> {
        let m: Meta = serde_json::from_slice(&bundle::verify(path)?).map_err(ioe)?;
        let dir = self.sh.dir.clone();
        let raft = dir.join("raft");
        let mut g = self.sh.lock();
        if !g.meta.cluster_id.is_empty() && !m.cluster_id.is_empty() && g.meta.cluster_id != m.cluster_id {
            return Err(std::io::Error::other(format!("a snapshot of cluster {} offered to a replica of cluster {}", m.cluster_id, g.meta.cluster_id)));
        }
        let idx = meta.last_log_id.as_ref().map_or(0, |l| l.index);
        let dest = raft.join(bundle_name(idx));
        if path != dest {
            std::fs::rename(path, &dest)?;
            bundle::sync_dir(&raft)?;
        }
        if let Some(mut s) = g.store.take() {
            let _ = s.close();
        }
        bundle::wipe_store(&dir)?;
        if self.sh.fail_install.swap(false, Ordering::Relaxed) {
            return Err(std::io::Error::other("snapshot install stopped half way (injected)"));
        }
        bundle::unpack(&dest, &dir)?;
        let store = open_store(&dir, &self.sh.opts)?;
        if let Err(e) = verify_chains(&dir, &store) {
            drop(store);
            let _ = std::fs::remove_file(&dest);
            return Err(e);
        }
        if let Some(m) = self.sh.model.lock().unwrap().as_ref() {
            store.load_embedder(m).map_err(ioe)?;
        }
        g.store = Some(store);
        let mut m = m;
        if m.cluster_id.is_empty() {
            m.cluster_id = g.meta.cluster_id.clone();
        } else if g.meta.cluster_id.is_empty() {
            let _ = kurwa_core::log::write_atomic(&raft.join("cluster"), m.cluster_id.as_bytes());
        }
        m.last_applied = meta.last_log_id;
        m.membership = meta.last_membership.clone();
        self.sh.applied_index.store(idx, Ordering::Release);
        self.sh.applied_tx.send_replace(idx);
        self.sh.applied_at.store(m.last_at, Ordering::Release);
        self.sh.active_version.store(m.active_version.max(1), Ordering::Release);
        g.load_meta(m);
        g.current = Some((meta.clone(), dest));
        drop(g);
        self.sh.installed.fetch_add(1, Ordering::Relaxed);
        for (_, p) in bundles(&raft)?.into_iter().skip(self.sh.keep_bundles) {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}
