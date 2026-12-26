//! Operations on replica directories (ADR 0016 §6): a new cluster from an embedded store or a backup, a backup of
//! a stopped replica, a new cluster from the last state of one replica when the quorum is gone for good.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kurwa_core as k;

use crate::bundle;
use crate::consensus::{system_clock, Consensus, RaftNode, Tuning};
use crate::network::{NetErr, PeerReq, PeerResp, Transport};
use crate::sm::{verify_chains, Meta};
use crate::types::{NodeId, SnapshotMeta, Vote};

fn ioe(m: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(m.to_string())
}

/// The base a new cluster starts from: its store files with the cluster id, in `raft/base.bundle`.
pub const BASE: &str = "base.bundle";

pub fn new_cluster_id() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Is `dir` a replica that holds anything (a log, a snapshot, a base, a cluster id or store files)?
pub fn replica_in_use(dir: &Path) -> std::io::Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    if !bundle::store_files(dir)?.is_empty() {
        return Ok(true);
    }
    let raft = dir.join("raft");
    if !raft.exists() {
        return Ok(false);
    }
    for e in std::fs::read_dir(&raft)? {
        let n = e?.file_name().to_string_lossy().into_owned();
        if !n.ends_with(".tmp") && !n.starts_with("incoming-") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn copy_files(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for p in bundle::store_files(from)? {
        std::fs::copy(&p, to.join(p.file_name().unwrap()))?;
    }
    Ok(())
}

pub struct Init {
    pub cluster_id: String,
    pub docs: usize,
    pub chains: usize,
    pub bytes: u64,
}

/// Make `dir` the first replica of a new cluster whose state starts as `from`: an embedded store directory (it
/// must not be open: its lock is taken while it is copied) or a bundle (a backup of a cluster replica). Leases and
/// the retry table of a backup are not carried: a new cluster's fences start again from its own log.
pub fn init(from: &Path, dir: &Path) -> std::io::Result<Init> {
    if replica_in_use(dir)? {
        return Err(ioe(format!("{} already holds a replica: refusing to replace it (use an empty directory)", dir.display())));
    }
    let raft = dir.join("raft");
    std::fs::create_dir_all(&raft)?;
    let stage = raft.join("init-stage.tmp");
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    let mut meta = Meta { active_version: 1, ..Default::default() };
    let r = (|| -> std::io::Result<Init> {
        if from.is_file() {
            std::fs::create_dir_all(&stage)?;
            let m = bundle::unpack(from, &stage)?;
            if let Ok(b) = serde_json::from_slice::<Meta>(&m) {
                meta.last_at = b.last_at;
                meta.active_version = b.active_version.max(1);
            }
        } else if from.join("raft").exists() {
            return Err(ioe(format!("{} is a cluster replica: back it up (POST /backup) or use `cluster force-new`", from.display())));
        } else {
            // the source's lock while it is copied: no process writes it meanwhile
            let src = k::Store::open(from, k::Options::default()).map_err(|e| ioe(format!("{}: {e}", from.display())))?;
            src.sync().map_err(ioe)?;
            copy_files(from, &stage)?;
            drop(src);
            let _ = std::fs::remove_file(stage.join("LOCK"));
        }
        // the copy as a replicated store: the v3 snapshot format keeps record versions through compaction
        let opts = k::Options { durability: k::Durability::Replicated, ..Default::default() };
        let s = k::Store::open(&stage, opts).map_err(ioe)?;
        let now = system_clock()();
        meta.last_at = meta.last_at.max(now);
        k::with_clock(meta.last_at, || s.compact()).map_err(ioe)?;
        let chains = verify_chains(&stage, &s)?;
        let st = s.stats();
        drop(s);
        let _ = std::fs::remove_file(stage.join("LOCK"));
        meta.cluster_id = new_cluster_id();
        let bytes = bundle::pack(&stage, &serde_json::to_vec(&meta).map_err(ioe)?, &raft.join(BASE))?;
        k::log::write_atomic(&raft.join("cluster"), meta.cluster_id.as_bytes()).map_err(ioe)?;
        Ok(Init { cluster_id: meta.cluster_id.clone(), docs: st.docs, chains: chains.len(), bytes })
    })();
    let _ = std::fs::remove_dir_all(&stage);
    if r.is_err() {
        let _ = std::fs::remove_file(raft.join(BASE));
        let _ = std::fs::remove_file(raft.join("cluster"));
    }
    r
}

/// A transport that reaches nobody: a replica opened alone (export, force-new).
pub struct NoNet;

impl Transport for NoNet {
    async fn call(&self, _: NodeId, _: NodeId, addr: &str, _: PeerReq, _: Duration) -> Result<PeerResp, NetErr> {
        Err(NetErr::Unreachable(format!("{addr}: offline")))
    }
    async fn snapshot(&self, _: NodeId, _: NodeId, addr: &str, _: Vote, _: SnapshotMeta, _: &Path) -> Result<PeerResp, NetErr> {
        Err(NetErr::Unreachable(format!("{addr}: offline")))
    }
}

/// A bundle of a stopped replica's state: its snapshot and the log entries it knows are committed, applied.
/// Entries committed by the cluster after the last one this replica heard of are not in it.
pub async fn export(dir: &Path, id: NodeId, out: &Path) -> std::io::Result<Meta> {
    if !dir.join("raft").exists() {
        return Err(ioe(format!("{}: not a replica (no raft/)", dir.display())));
    }
    // a long election timeout: alone it must not start elections while it applies its log
    let tuning = Tuning { election_min_ms: 600_000, election_max_ms: 600_001, heartbeat_ms: 100_000, ..Default::default() };
    let node = RaftNode::start(id, dir, std::sync::Arc::new(NoNet), tuning, system_clock()).await?;
    let mut last = (u64::MAX, std::time::Instant::now());
    let end = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let st = node.status();
        if st.applied >= st.committed && st.applied == last.0 && last.1.elapsed() > Duration::from_millis(500) {
            break;
        }
        if st.applied != last.0 {
            last = (st.applied, std::time::Instant::now());
        }
        if std::time::Instant::now() > end {
            node.shutdown().await;
            return Err(ioe("the replica did not finish applying its log in 120 s"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sm = node.sm.clone();
    let out2 = out.to_path_buf();
    let r = tokio::task::spawn_blocking(move || sm.backup(&out2)).await.map_err(ioe)?;
    node.shutdown().await;
    r
}

/// A new cluster from the last state of the replica in `from` (the quorum is gone for good): `dir` becomes its
/// first replica, with a new cluster id. What the cluster committed after the last entry `from` knew of is lost.
pub async fn force_new(from: &Path, id: NodeId, dir: &Path) -> std::io::Result<(Meta, Init)> {
    if replica_in_use(dir)? {
        return Err(ioe(format!("{} already holds a replica: use an empty directory", dir.display())));
    }
    std::fs::create_dir_all(dir.join("raft"))?;
    // under raft/ with .tmp: not "in use" for init, removed by the next open
    let b: PathBuf = dir.join("raft").join("force-new.bundle.tmp");
    let m = export(from, id, &b).await?;
    let r = init(&b, dir);
    let _ = std::fs::remove_file(&b);
    Ok((m, r?))
}
