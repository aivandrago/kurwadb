//! kurwa cluster mode (ADR 0016): the store as the state machine of a Raft group.
//!
//! * `consensus`: the boundary to the consensus library (openraft, pinned) and one replica (`RaftNode`).
//! * `sm`: the replicated state machine (a store directory, applied command by command).
//! * `logstore`: the Raft log, vote and purge marker in `<dir>/raft/`.
//! * `command`: the commands (store writes with the leader's time and vectors) and their results.
//! * `bundle`: snapshot bundles (snapshots, backups, the base of `cluster init`).
//! * `network`: peer messages over a `Transport`; `sim`: the simulated network of the fault tests.

pub mod api;
pub mod backup;
pub mod bundle;
pub mod certs;
pub mod check;
pub mod ckeys;
pub mod client;
pub mod command;
pub mod consensus;
pub mod feed;
pub mod logstore;
pub mod network;
pub mod ops;
pub mod server;
pub mod sim;
pub mod sm;
pub mod tcp;
pub mod tls;
pub mod tokens;
pub mod types;
pub mod wire;

pub use command::{Cmd, Op, Resp};
pub use consensus::{ClusterError, Consensus, RaftNode, ReadMode, Status, Tuning};
