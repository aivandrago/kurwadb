//! The consensus boundary (ADR 0016 §2.1): the rest of the cluster code talks to `Consensus`, never to openraft
//! directly, so the library can be replaced (raft-rs is the fallback) behind this one file.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use openraft::async_runtime::watch::WatchReceiver as _;
use openraft::{ChangeMembers, Config, Instant as _, ReadPolicy, ServerState, SnapshotPolicy};
use serde::{Deserialize, Serialize};

use crate::command::{Cmd, Op, Resp};
use crate::logstore::LogStore;
use crate::network::{Factory, Transport};
use crate::sm::StateMachine;
use crate::types::{Node, NodeId, Raft};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClusterError {
    /// This node is not the leader; the leader as known (id, client address of its peer address).
    NotLeader { leader: Option<(NodeId, String)> },
    /// No quorum within the write timeout: the write is not in the log (never "ok").
    Unavailable(String),
    /// The write may or may not have been committed: retry it with the same client id and sequence.
    Unknown(String),
    /// Wrong input, refused before it was proposed.
    Invalid(String),
    /// The node stopped (a storage error, shut down).
    Fatal(String),
}

impl std::fmt::Display for ClusterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterError::NotLeader { leader } => write!(f, "not the leader (leader: {leader:?})"),
            ClusterError::Unavailable(s) => write!(f, "unavailable: {s}"),
            ClusterError::Unknown(s) => write!(f, "outcome unknown, retry with the same request id: {s}"),
            ClusterError::Invalid(s) => write!(f, "{s}"),
            ClusterError::Fatal(s) => write!(f, "node stopped: {s}"),
        }
    }
}
impl std::error::Error for ClusterError {}

/// How a read is made consistent (ADR 0016 §5.3).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ReadMode {
    /// Read index on the leader: a quorum confirms the leadership, the local state machine has applied up to it.
    Linearizable,
    /// The leader's lease: no round trip, relies on bounded clock drift (off by default in the server).
    Lease,
    /// Any replica that heard from the leader within `ms` and has applied what it knows to be committed.
    Stale(u64),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub id: NodeId,
    pub state: String,
    pub term: u64,
    pub leader: Option<NodeId>,
    pub voters: Vec<NodeId>,
    pub learners: Vec<NodeId>,
    pub nodes: BTreeMap<NodeId, String>,
    pub last_log_index: u64,
    pub committed: u64,
    pub applied: u64,
    pub snapshot: u64,
    pub purged: u64,
    /// ms since the last message of the leader (a follower), or since the last quorum ack (the leader).
    pub leader_contact_ms: Option<u64>,
    /// Followers' matched log index (on the leader).
    pub replication: BTreeMap<NodeId, u64>,
    pub active_version: u32,
    pub cluster_id: String,
    pub fatal: Option<String>,
}

/// What the server needs from consensus.
pub trait Consensus: Send + Sync + 'static {
    /// Append a command to the log; returns its log index and its result once it is committed and applied here.
    fn propose(&self, op: Op, client: Option<(u64, u64)>) -> impl Future<Output = Result<(u64, Resp), ClusterError>> + Send;
    /// Wait until a read in `mode` may be served from this node's state machine.
    fn read_barrier(&self, mode: ReadMode) -> impl Future<Output = Result<(), ClusterError>> + Send;
    fn status(&self) -> Status;
}

#[derive(Clone, Debug)]
pub struct Tuning {
    pub heartbeat_ms: u64,
    pub election_min_ms: u64,
    pub election_max_ms: u64,
    /// A snapshot after this many entries since the last one. The replicas take theirs at different log indexes
    /// (`snapshot_due`): replica k of n at `k * snapshot_every / n` past every multiple of it.
    pub snapshot_every: u64,
    /// ... or once the log after the last snapshot holds this many bytes: a restart applies that part of the log
    /// again in one batch, so this bounds the memory of a reopen (0: by entries only). Replica k of n waits for
    /// `(1 + k / 2n)` times this, so that they spread.
    pub snapshot_bytes: u64,
    /// When a snapshot build compacts the store first (the one part of a build that holds the state machine's lock).
    pub compaction: crate::sm::Compaction,
    /// Entries kept in the log after a snapshot (a lagging follower catches up from the log).
    pub keep_after_snapshot: u64,
    pub write_timeout: Duration,
    pub lease_reads: bool,
    pub compact_bytes: u64,
    /// The HMAC keys of chain checkpoints (`--checkpoint-keys`): set before the node applies anything.
    pub ckpt_keys: Option<Arc<crate::ckeys::CkptKeys>>,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            heartbeat_ms: 250,
            election_min_ms: 1000,
            election_max_ms: 2000,
            snapshot_every: 10_000,
            snapshot_bytes: 32 << 20,
            keep_after_snapshot: 10_000,
            write_timeout: Duration::from_secs(5),
            lease_reads: false,
            // the store's own log of a replica is folded at every Raft snapshot (by entries or by bytes, above);
            // this only bounds it if no snapshot comes
            compact_bytes: 128 << 20,
            compaction: crate::sm::Compaction::default(),
            ckpt_keys: None,
        }
    }
}

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// One replica: its Raft node, state machine and log.
pub struct RaftNode {
    pub id: NodeId,
    pub raft: Raft,
    pub sm: StateMachine,
    pub log: LogStore,
    pub clock: Clock,
    pub tuning: Tuning,
    last_stamp: AtomicI64,
    stopped: AtomicBool,
}

/// The next log index at which replica `rank` of `members` takes a snapshot, after its last one at `last`: past
/// every multiple of `every` by `rank * every / members`, so no two replicas snapshot at the same index (and a
/// replica that installed a leader's snapshot falls back into its own place).
pub fn snapshot_due(last: u64, every: u64, rank: u64, members: u64) -> u64 {
    let every = every.max(1);
    let off = every * rank.min(members.saturating_sub(1)) / members.max(1);
    if last < off {
        off.max(1)
    } else {
        off + ((last - off) / every + 1) * every
    }
}

pub fn system_clock() -> Clock {
    Arc::new(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0))
}

impl RaftNode {
    /// Open the replica in `dir` (a store directory with `raft/`) and start its Raft node.
    pub async fn start<T: Transport>(id: NodeId, dir: &Path, transport: Arc<T>, tuning: Tuning, clock: Clock) -> std::io::Result<Arc<RaftNode>> {
        let opts = kurwa_core::Options { durability: kurwa_core::Durability::Replicated, compact_bytes: tuning.compact_bytes };
        let sm = StateMachine::open(dir, opts)?;
        sm.set_ckpt_keys(tuning.ckpt_keys.clone());
        let log = LogStore::open(&dir.join("raft"))?;
        let cfg = Config {
            cluster_name: "kurwa".into(),
            heartbeat_interval: tuning.heartbeat_ms,
            election_timeout_min: tuning.election_min_ms,
            election_timeout_max: tuning.election_max_ms,
            // by entries and by bytes in `snapshots` below, at an index of this replica's own
            snapshot_policy: SnapshotPolicy::Never,
            max_in_snapshot_log_to_keep: tuning.keep_after_snapshot,
            install_snapshot_timeout: 30_000,
            enable_local_lease_read: Some(tuning.lease_reads),
            enable_pre_vote: Some(true),
            ..Default::default()
        };
        let cfg = Arc::new(cfg.validate().map_err(|e| std::io::Error::other(e.to_string()))?);
        let raft = Raft::new(id, cfg, Factory { t: transport, from: id }, log.clone(), sm.clone()).await.map_err(|e| std::io::Error::other(e.to_string()))?;
        sm.set_compaction(tuning.compaction);
        let node = Arc::new(RaftNode { id, raft, sm, log, clock, tuning, last_stamp: AtomicI64::new(0), stopped: AtomicBool::new(false) });
        tokio::spawn(Self::snapshots(Arc::downgrade(&node)));
        Ok(node)
    }

    /// Ask for a snapshot when one is due: by entries at this replica's own indexes (`snapshot_due`), or by the bytes
    /// of the log after the last one. Also tells the state machine whether this replica leads.
    async fn snapshots(me: Weak<RaftNode>) {
        let mut asked: Option<(u64, tokio::time::Instant)> = None;
        let Some(mut rx) = me.upgrade().map(|n| n.raft.metrics()) else { return };
        loop {
            // at every change of the metrics (an apply), or every 100 ms
            if let Ok(Err(_)) = tokio::time::timeout(Duration::from_millis(100), rx.changed()).await {
                return;
            }
            let Some(n) = me.upgrade() else { return };
            if n.stopped.load(Ordering::Relaxed) {
                return;
            }
            let m = n.raft.metrics().borrow_watched().clone();
            if m.running_state.is_err() {
                return;
            }
            n.sm.sh.leader.store(m.state == ServerState::Leader, Ordering::Relaxed);
            let snap = m.snapshot.as_ref().map_or(0, |l| l.index);
            let applied = m.last_applied.as_ref().map_or(0, |l| l.index);
            // one request at a time: wait for the snapshot asked for (or 60 s) before asking again
            if let Some((at, when)) = asked {
                if snap <= at && when.elapsed() < Duration::from_secs(60) {
                    continue;
                }
                asked = None;
            }
            if applied <= snap {
                continue;
            }
            let mut ids: Vec<NodeId> = m.membership_config.membership().nodes().map(|(i, _)| *i).collect();
            ids.sort();
            let members = ids.len().max(1) as u64;
            let rank = ids.iter().position(|i| *i == n.id).unwrap_or(0) as u64;
            let by_entries = n.tuning.snapshot_every > 0 && applied >= snapshot_due(snap, n.tuning.snapshot_every, rank, members);
            let limit = n.tuning.snapshot_bytes;
            let by_bytes = limit > 0 && n.log.bytes_after(snap.min(applied)) > limit + limit * rank / (2 * members);
            if by_entries || by_bytes {
                asked = Some((snap, tokio::time::Instant::now()));
                if let Err(e) = n.snapshot_now().await {
                    eprintln!("kurwa-server {}: snapshot: {e}", n.id);
                }
            }
        }
    }

    /// Make this node a one-voter cluster (ordinal 0 of a new cluster, or `cluster init`).
    pub async fn bootstrap(&self, addr: &str, cluster_id: &str) -> Result<(), ClusterError> {
        if self.sm.cluster_id().is_empty() {
            self.sm.set_cluster_id(cluster_id).map_err(|e| ClusterError::Fatal(e.to_string()))?;
        }
        let mut m = BTreeMap::new();
        m.insert(self.id, Node { addr: addr.to_string() });
        match self.raft.initialize(m).await {
            Ok(()) => {}
            Err(_) if self.raft.is_initialized().await.unwrap_or(false) => {}
            Err(e) => return Err(ClusterError::Fatal(e.to_string())),
        }
        self.wait_leader_ready(Duration::from_secs(30)).await
    }

    /// Wait until this node leads and has committed its term's first entry (membership changes need it).
    pub async fn wait_leader_ready(&self, timeout: Duration) -> Result<(), ClusterError> {
        let end = tokio::time::Instant::now() + timeout;
        loop {
            let m = self.raft.metrics().borrow_watched().clone();
            if m.state == ServerState::Leader && m.current_leader == Some(self.id) {
                if let Ok(()) = self.read_barrier(ReadMode::Linearizable).await {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() > end {
                return Err(ClusterError::Unavailable("not the leader".into()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn is_initialized(&self) -> bool {
        self.raft.is_initialized().await.unwrap_or(false)
    }

    /// Add a node as a learner (non-voting); it catches up from a snapshot and the log.
    pub async fn add_learner(&self, id: NodeId, addr: &str, wait: bool) -> Result<(), ClusterError> {
        self.raft.add_learner(id, Node { addr: addr.to_string() }, wait).await.map(|_| ()).map_err(|e| write_err(e, self))
    }

    /// Make learners voters.
    pub async fn promote(&self, ids: BTreeSet<NodeId>) -> Result<(), ClusterError> {
        self.raft.change_membership(ChangeMembers::AddVoterIds(ids), true).await.map(|_| ()).map_err(|e| write_err(e, self))
    }

    /// Remove voters (they stay learners if `keep` is true, else they leave the cluster).
    pub async fn remove(&self, ids: BTreeSet<NodeId>, keep: bool) -> Result<(), ClusterError> {
        self.raft.change_membership(ChangeMembers::RemoveVoters(ids.clone()), true).await.map_err(|e| write_err(e, self))?;
        if !keep {
            self.raft.change_membership(ChangeMembers::RemoveNodes(ids), false).await.map_err(|e| write_err(e, self))?;
        }
        Ok(())
    }

    pub async fn transfer_leader(&self, to: NodeId) -> Result<(), ClusterError> {
        self.raft.trigger().transfer_leader(to).await.map_err(|e| ClusterError::Fatal(e.to_string()))
    }

    /// Drop the log up to `upto` (it must be in a snapshot): replicas behind it get the snapshot.
    pub async fn purge_log(&self, upto: u64) -> Result<(), ClusterError> {
        self.raft.trigger().purge_log(upto).await.map_err(|e| ClusterError::Fatal(e.to_string()))
    }

    pub async fn snapshot_now(&self) -> Result<(), ClusterError> {
        self.raft.trigger().snapshot().await.map_err(|e| ClusterError::Fatal(e.to_string()))
    }

    /// Stop the Raft node and close the store.
    pub async fn shutdown(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.raft.shutdown().await;
        self.sm.close();
    }

    pub fn is_leader(&self) -> bool {
        self.raft.metrics().borrow_watched().current_leader == Some(self.id) && self.raft.metrics().borrow_watched().state == ServerState::Leader
    }

    fn leader_hint(&self) -> Option<(NodeId, String)> {
        let m = self.raft.metrics().borrow_watched().clone();
        let l = m.current_leader?;
        let addr = m.membership_config.nodes().find(|(id, _)| **id == l).map(|(_, n)| n.addr.clone()).unwrap_or_default();
        Some((l, addr))
    }

    /// The command time for a new command: never earlier than any committed one (a new leader with a slow clock
    /// keeps the chain's times monotonic; apply also clamps).
    fn stamp(&self) -> i64 {
        let now = (self.clock)();
        let floor = self.sm.last_at();
        let mut cur = self.last_stamp.load(Ordering::Acquire);
        loop {
            let at = now.max(floor).max(cur);
            match self.last_stamp.compare_exchange(cur, at, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return at,
                Err(c) => cur = c,
            }
        }
    }
}

fn write_err(e: openraft::error::RaftError<crate::types::Kc, openraft::error::ClientWriteError<crate::types::Kc>>, n: &RaftNode) -> ClusterError {
    use openraft::error::{ClientWriteError, RaftError};
    match e {
        RaftError::APIError(ClientWriteError::ForwardToLeader(f)) => ClusterError::NotLeader { leader: f.leader_id.map(|l| (l, f.leader_node.map(|x| x.addr).unwrap_or_default())).or_else(|| n.leader_hint()) },
        RaftError::APIError(ClientWriteError::LogEntryDiscarded(f)) => ClusterError::Unknown(format!("leader changed (now {:?})", f.leader_id)),
        RaftError::APIError(e) => ClusterError::Invalid(e.to_string()),
        RaftError::Fatal(f) => ClusterError::Fatal(f.to_string()),
    }
}

impl Consensus for RaftNode {
    async fn propose(&self, mut op: Op, client: Option<(u64, u64)>) -> Result<(u64, Resp), ClusterError> {
        if !self.is_leader() {
            return Err(ClusterError::NotLeader { leader: self.leader_hint() });
        }
        if op.needs_embedding() {
            self.sm
                .with_store(|s| op.resolve_embeddings(&|t| s.embed_parts(t)))
                .map_err(|e| ClusterError::Fatal(e.to_string()))?
                .map_err(|e| ClusterError::Invalid(e.to_string()))?;
        }
        let cmd = Cmd { at: self.stamp(), ver: self.sm.active_version(), client, op };
        match tokio::time::timeout(self.tuning.write_timeout, self.raft.client_write(cmd)).await {
            Ok(Ok(r)) => Ok((r.log_id.index, r.data)),
            Ok(Err(e)) => Err(write_err(e, self)),
            Err(_) => Err(if client.is_some() { ClusterError::Unknown("no quorum within the write timeout".into()) } else { ClusterError::Unavailable("no quorum within the write timeout; the write may still commit".into()) }),
        }
    }

    async fn read_barrier(&self, mode: ReadMode) -> Result<(), ClusterError> {
        let lin = |p: ReadPolicy| async move {
            match tokio::time::timeout(self.tuning.write_timeout, self.raft.ensure_linearizable(p)).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => match e.into_forward_to_leader() {
                    Some(f) => Err(ClusterError::NotLeader { leader: f.leader_id.map(|l| (l, f.leader_node.map(|x| x.addr).unwrap_or_default())) }),
                    None => Err(ClusterError::Unavailable("not the leader any more".into())),
                },
                Err(_) => Err(ClusterError::Unavailable("no quorum for a linearizable read".into())),
            }
        };
        match mode {
            ReadMode::Linearizable => lin(ReadPolicy::ReadIndex).await,
            ReadMode::Lease => lin(ReadPolicy::LeaseRead).await,
            ReadMode::Stale(ms) => {
                let m = self.raft.metrics().borrow_watched().clone();
                if m.state == ServerState::Leader {
                    return Ok(());
                }
                let fresh = match m.last_leader_contact {
                    Some(t) => (t.elapsed().as_millis() as u64) <= ms,
                    None => false,
                };
                let committed = m.local_committed.as_ref().map_or(0, |c| c.index);
                let applied = m.last_applied.as_ref().map_or(0, |c| c.index);
                if fresh && applied >= committed {
                    Ok(())
                } else {
                    Err(ClusterError::Unavailable(format!("this replica is staler than {ms} ms (applied {applied}, committed {committed})")))
                }
            }
        }
    }

    fn status(&self) -> Status {
        let m = self.raft.metrics().borrow_watched().clone();
        let mem = m.membership_config.membership();
        Status {
            id: self.id,
            state: format!("{:?}", m.state),
            term: m.current_term,
            leader: m.current_leader,
            voters: mem.voter_ids().collect(),
            learners: mem.non_write_voter_ids().collect(),
            nodes: mem.nodes().map(|(i, n)| (*i, n.addr.clone())).collect(),
            last_log_index: m.last_log_index.unwrap_or(0),
            committed: m.local_committed.as_ref().map_or(0, |c| c.index),
            applied: m.last_applied.as_ref().map_or(0, |c| c.index),
            snapshot: m.snapshot.as_ref().map_or(0, |c| c.index),
            purged: m.purged.as_ref().map_or(0, |c| c.index),
            leader_contact_ms: if m.state == ServerState::Leader { m.last_quorum_acked.as_ref().map(|t| t.elapsed().as_millis() as u64) } else { m.last_leader_contact.map(|t| t.elapsed().as_millis() as u64) },
            replication: m.replication.as_ref().map(|r| r.iter().map(|(id, l)| (*id, l.as_ref().map_or(0, |x| x.index))).collect()).unwrap_or_default(),
            active_version: self.sm.active_version(),
            cluster_id: self.sm.cluster_id(),
            fatal: m.running_state.as_ref().err().map(|e| e.to_string()),
        }
    }
}
