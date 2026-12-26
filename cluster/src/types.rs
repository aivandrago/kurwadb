//! The openraft type configuration of a kurwa cluster.

use crate::command::{Cmd, Resp};

openraft::declare_raft_types!(
    /// The Raft types of a kurwa cluster: commands are store writes, node ids are StatefulSet ordinals, a node's
    /// address is its peer address (`host:port`).
    pub Kc:
        D = Cmd,
        R = Resp,
        NodeId = u64,
        Node = openraft::BasicNode,
);

pub type NodeId = u64;
pub type Node = openraft::BasicNode;
pub type LogId = openraft::alias::LogIdOf<Kc>;
pub type Vote = openraft::alias::VoteOf<Kc>;
pub type Entry = openraft::alias::EntryOf<Kc>;
pub type StoredMembership = openraft::alias::StoredMembershipOf<Kc>;
pub type SnapshotMeta = openraft::alias::SnapshotMetaOf<Kc>;
pub type Snapshot = openraft::alias::SnapshotOf<Kc, crate::bundle::SnapFile>;
pub type Membership = openraft::alias::MembershipOf<Kc>;
pub type Raft = openraft::Raft<Kc, crate::sm::StateMachine>;
