//! Peer messages and the openraft network on top of a `Transport` (TCP between pods, or the simulated network of
//! the tests).

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use openraft::error::{NetworkError, RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{AppendEntriesRequest, AppendResult, SnapshotResponse, StreamAppendResult, TransferLeaderRequest, TransferLeaderResponse, VoteRequest, VoteResponse};
use serde::{Deserialize, Serialize};

use crate::bundle::SnapFile;
use crate::types::{Kc, Node, NodeId, Raft, Snapshot, SnapshotMeta, Vote};

#[derive(Serialize, Deserialize)]
pub enum PeerReq {
    Append(AppendEntriesRequest<Kc>),
    Vote(VoteRequest<Kc>),
    PreVote(VoteRequest<Kc>),
    Transfer(TransferLeaderRequest<Kc>),
    /// A new pod asks to be added as a learner (any peer forwards it to the leader).
    Join { id: NodeId, addr: String },
    /// Status of the peer (formation, version gates).
    Status,
    /// A client request (JSON) forwarded to the leader by a follower.
    Client(Vec<u8>),
}

/// What a peer reports about itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerStatus {
    pub status: crate::consensus::Status,
    pub initialized: bool,
    pub cmd_min: u32,
    pub cmd_max: u32,
}

#[derive(Serialize, Deserialize)]
pub enum PeerResp {
    Append(StreamAppendResult<Kc>),
    Vote(VoteResponse<Kc>),
    Transfer(TransferLeaderResponse<Kc>),
    Snapshot(SnapshotResponse<Kc>),
    /// The peer could not handle it (shutting down, a fatal error).
    Err(String),
    Joined { cluster_id: String },
    NotLeader { leader: Option<(NodeId, String)> },
    Status(Box<PeerStatus>),
    Client(Vec<u8>),
}

#[derive(Debug)]
pub enum NetErr {
    /// Not sent: the peer is not reachable (refused, partitioned).
    Unreachable(String),
    /// Sent, but no answer (lost, timed out): the peer may or may not have handled it.
    Lost(String),
}

impl std::fmt::Display for NetErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetErr::Unreachable(s) => write!(f, "unreachable: {s}"),
            NetErr::Lost(s) => write!(f, "no answer: {s}"),
        }
    }
}
impl std::error::Error for NetErr {}

/// How peers reach each other.
pub trait Transport: Send + Sync + 'static {
    /// Send `req` from node `from` to `target` (at `addr`) and wait for its answer.
    fn call(&self, from: NodeId, target: NodeId, addr: &str, req: PeerReq, timeout: Duration) -> impl Future<Output = Result<PeerResp, NetErr>> + Send;
    /// Send a snapshot bundle; the receiver installs it.
    fn snapshot(&self, from: NodeId, target: NodeId, addr: &str, vote: Vote, meta: SnapshotMeta, file: &Path) -> impl Future<Output = Result<PeerResp, NetErr>> + Send;
}

/// The receiving side of a peer message (shared by every transport).
pub async fn handle_peer(raft: &Raft, req: PeerReq) -> PeerResp {
    match req {
        PeerReq::Append(r) => match raft.append_entries(r).await {
            Ok(res) => PeerResp::Append(res.map_err(Into::into)),
            Err(e) => PeerResp::Err(e.to_string()),
        },
        PeerReq::Vote(r) => match raft.vote(r).await {
            Ok(v) => PeerResp::Vote(v),
            Err(e) => PeerResp::Err(e.to_string()),
        },
        PeerReq::PreVote(r) => match raft.pre_vote(r).await {
            Ok(v) => PeerResp::Vote(v),
            Err(e) => PeerResp::Err(e.to_string()),
        },
        PeerReq::Transfer(r) => match raft.handle_transfer_leader(r).await {
            Ok(v) => PeerResp::Transfer(v),
            Err(e) => PeerResp::Err(e.to_string()),
        },
        PeerReq::Join { .. } | PeerReq::Status | PeerReq::Client(_) => PeerResp::Err("not handled by this transport".into()),
    }
}

/// Install a snapshot bundle that arrived at `file` (in the receiver's `raft/` directory).
pub async fn handle_snapshot(raft: &Raft, vote: Vote, meta: SnapshotMeta, file: &Path) -> PeerResp {
    let snap = Snapshot { meta, snapshot: SnapFile { path: file.to_path_buf() } };
    match raft.install_full_snapshot(vote, snap).await {
        Ok(r) => PeerResp::Snapshot(r),
        Err(e) => PeerResp::Err(e.to_string()),
    }
}

pub struct Factory<T: Transport> {
    pub t: Arc<T>,
    pub from: NodeId,
}

pub struct Net<T: Transport> {
    t: Arc<T>,
    from: NodeId,
    target: NodeId,
    addr: String,
}

impl<T: Transport> RaftNetworkFactory<Kc> for Factory<T> {
    type Network = Net<T>;

    async fn new_client(&mut self, target: NodeId, node: &Node) -> Self::Network {
        Net { t: self.t.clone(), from: self.from, target, addr: node.addr.clone() }
    }
}

fn rpc_err(e: NetErr) -> RPCError<Kc> {
    match e {
        NetErr::Unreachable(_) => RPCError::Unreachable(Unreachable::new(&e)),
        NetErr::Lost(_) => RPCError::Network(NetworkError::new(&e)),
    }
}

fn other(s: String) -> RPCError<Kc> {
    RPCError::Network(NetworkError::new(&NetErr::Lost(s)))
}

impl<T: Transport> RaftNetworkV2<Kc> for Net<T> {
    type SnapshotData = SnapFile;

    async fn append_entries(&mut self, rpc: AppendEntriesRequest<Kc>, option: RPCOption) -> Result<AppendResult<Kc>, RPCError<Kc>> {
        match self.t.call(self.from, self.target, &self.addr, PeerReq::Append(rpc), option.soft_ttl()).await {
            Ok(PeerResp::Append(r)) => Ok(r.map_err(Into::into)),
            Ok(PeerResp::Err(s)) => Err(other(s)),
            Ok(_) => Err(other("a wrong answer to append".into())),
            Err(e) => Err(rpc_err(e)),
        }
    }

    async fn vote(&mut self, rpc: VoteRequest<Kc>, option: RPCOption) -> Result<VoteResponse<Kc>, RPCError<Kc>> {
        match self.t.call(self.from, self.target, &self.addr, PeerReq::Vote(rpc), option.soft_ttl()).await {
            Ok(PeerResp::Vote(r)) => Ok(r),
            Ok(PeerResp::Err(s)) => Err(other(s)),
            Ok(_) => Err(other("a wrong answer to vote".into())),
            Err(e) => Err(rpc_err(e)),
        }
    }

    async fn pre_vote(&mut self, rpc: VoteRequest<Kc>, option: RPCOption) -> Result<VoteResponse<Kc>, RPCError<Kc>> {
        match self.t.call(self.from, self.target, &self.addr, PeerReq::PreVote(rpc), option.soft_ttl()).await {
            Ok(PeerResp::Vote(r)) => Ok(r),
            Ok(PeerResp::Err(s)) => Err(other(s)),
            Ok(_) => Err(other("a wrong answer to pre-vote".into())),
            Err(e) => Err(rpc_err(e)),
        }
    }

    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: Snapshot,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<Kc>, StreamingError<Kc>> {
        let send = self.t.snapshot(self.from, self.target, &self.addr, vote, snapshot.meta.clone(), &snapshot.snapshot.path);
        tokio::select! {
            r = send => match r {
                Ok(PeerResp::Snapshot(r)) => Ok(r),
                Ok(PeerResp::Err(s)) => Err(StreamingError::Network(NetworkError::new(&NetErr::Lost(s)))),
                Ok(_) => Err(StreamingError::Network(NetworkError::new(&NetErr::Lost("a wrong answer to a snapshot".into())))),
                Err(e @ NetErr::Unreachable(_)) => Err(StreamingError::Unreachable(Unreachable::new(&e))),
                Err(e) => Err(StreamingError::Network(NetworkError::new(&e))),
            },
            c = cancel => Err(StreamingError::Closed(c)),
        }
    }

    async fn transfer_leader(&mut self, req: TransferLeaderRequest<Kc>, option: RPCOption) -> Result<TransferLeaderResponse<Kc>, RPCError<Kc>> {
        match self.t.call(self.from, self.target, &self.addr, PeerReq::Transfer(req), option.soft_ttl()).await {
            Ok(PeerResp::Transfer(r)) => Ok(r),
            Ok(PeerResp::Err(s)) => Err(other(s)),
            Ok(_) => Err(other("a wrong answer to transfer-leader".into())),
            Err(e) => Err(rpc_err(e)),
        }
    }
}
