//! A simulated network for the fault tests (ADR 0016 §9.1): peers are in one process, messages go through postcard
//! encoding (as on the wire) and through a fault model: cuts between nodes (partitions, one-way too), lost requests,
//! lost replies, random delays (which reorder concurrent messages). The faults are drawn from a seeded generator, and
//! the tests run on tokio's paused clock, so time is simulated and a seed replays the same schedule of faults.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::consensus::RaftNode;
use crate::network::{handle_peer, handle_snapshot, NetErr, PeerReq, PeerResp, Transport};
use crate::types::{NodeId, SnapshotMeta, Vote};

#[derive(Clone, Debug, Default)]
pub struct Faults {
    /// Directed cuts: nothing from `.0` reaches `.1`.
    pub cut: BTreeSet<(NodeId, NodeId)>,
    /// Chance that a request is lost.
    pub loss: f64,
    /// Chance that the reply to a handled request is lost.
    pub reply_loss: f64,
    /// Delay of each message, ms, drawn from [lo, hi].
    pub delay: (u64, u64),
}

/// xorshift64*: small, seeded, good enough for a fault schedule.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    pub fn chance(&mut self, p: f64) -> bool {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64 <= p && p > 0.0
    }
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi.saturating_sub(lo) + 1)
    }
}

pub struct SimNet {
    nodes: Mutex<HashMap<NodeId, Arc<RaftNode>>>,
    pub faults: Mutex<Faults>,
    rng: Mutex<Rng>,
    seq: AtomicU64,
    pub sent: AtomicU64,
    pub dropped: AtomicU64,
}

impl SimNet {
    pub fn new(seed: u64) -> Arc<SimNet> {
        Arc::new(SimNet { nodes: Mutex::new(HashMap::new()), faults: Mutex::new(Faults { delay: (0, 2), ..Default::default() }), rng: Mutex::new(Rng::new(seed ^ 0x5151)), seq: AtomicU64::new(0), sent: AtomicU64::new(0), dropped: AtomicU64::new(0) })
    }

    pub fn up(&self, n: Arc<RaftNode>) {
        self.nodes.lock().unwrap().insert(n.id, n);
    }

    pub fn down(&self, id: NodeId) -> Option<Arc<RaftNode>> {
        self.nodes.lock().unwrap().remove(&id)
    }

    pub fn node(&self, id: NodeId) -> Option<Arc<RaftNode>> {
        self.nodes.lock().unwrap().get(&id).cloned()
    }

    pub fn ids(&self) -> Vec<NodeId> {
        let mut v: Vec<NodeId> = self.nodes.lock().unwrap().keys().copied().collect();
        v.sort();
        v
    }

    /// Cut every link between the groups (both ways).
    pub fn partition(&self, a: &[NodeId], b: &[NodeId]) {
        let mut f = self.faults.lock().unwrap();
        for x in a {
            for y in b {
                f.cut.insert((*x, *y));
                f.cut.insert((*y, *x));
            }
        }
    }

    pub fn heal(&self) {
        self.faults.lock().unwrap().cut.clear();
    }

    fn draw(&self, from: NodeId, target: NodeId) -> (bool, bool, bool, u64, u64) {
        let f = self.faults.lock().unwrap().clone();
        let mut r = self.rng.lock().unwrap();
        let cut = f.cut.contains(&(from, target));
        let back_cut = f.cut.contains(&(target, from));
        let lost = r.chance(f.loss);
        let reply_lost = r.chance(f.reply_loss) || back_cut;
        let d1 = r.range(f.delay.0, f.delay.1);
        let d2 = r.range(f.delay.0, f.delay.1);
        (cut, lost, reply_lost, d1, d2)
    }
}

impl Transport for SimNet {
    async fn call(&self, from: NodeId, target: NodeId, _addr: &str, req: PeerReq, timeout: Duration) -> Result<PeerResp, NetErr> {
        self.sent.fetch_add(1, Ordering::Relaxed);
        let (cut, lost, reply_lost, d1, d2) = self.draw(from, target);
        if cut {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Err(NetErr::Unreachable(format!("{from} -> {target} cut")));
        }
        // as on the wire
        let bytes = postcard::to_stdvec(&req).map_err(|e| NetErr::Lost(e.to_string()))?;
        tokio::time::sleep(Duration::from_millis(d1)).await;
        if lost {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(timeout).await;
            return Err(NetErr::Lost("request lost".into()));
        }
        let Some(node) = self.node(target) else {
            return Err(NetErr::Unreachable(format!("node {target} is down")));
        };
        let req: PeerReq = postcard::from_bytes(&bytes).map_err(|e| NetErr::Lost(e.to_string()))?;
        let resp = handle_peer(&node.raft, req).await;
        drop(node);
        let bytes = postcard::to_stdvec(&resp).map_err(|e| NetErr::Lost(e.to_string()))?;
        tokio::time::sleep(Duration::from_millis(d2)).await;
        if reply_lost {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Err(NetErr::Lost("reply lost".into()));
        }
        postcard::from_bytes(&bytes).map_err(|e| NetErr::Lost(e.to_string()))
    }

    async fn snapshot(&self, from: NodeId, target: NodeId, _addr: &str, vote: Vote, meta: SnapshotMeta, file: &Path) -> Result<PeerResp, NetErr> {
        let (cut, _, reply_lost, d1, _) = self.draw(from, target);
        if cut {
            return Err(NetErr::Unreachable(format!("{from} -> {target} cut")));
        }
        tokio::time::sleep(Duration::from_millis(d1)).await;
        let Some(node) = self.node(target) else {
            return Err(NetErr::Unreachable(format!("node {target} is down")));
        };
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let dest = node.sm.sh.dir.join("raft").join(format!("incoming-{n}.tmp"));
        std::fs::copy(file, &dest).map_err(|e| NetErr::Lost(e.to_string()))?;
        let resp = handle_snapshot(&node.raft, vote, meta, &dest).await;
        let _ = std::fs::remove_file(&dest);
        if reply_lost {
            return Err(NetErr::Lost("reply lost".into()));
        }
        Ok(resp)
    }
}
