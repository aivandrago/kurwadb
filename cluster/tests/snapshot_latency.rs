//! Snapshots without stopping the replica: a large snapshot builds while reads, applies and the runtime's other
//! tasks keep answering; compactions run when due (later on a leader); replicas snapshot at different indexes.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kurwa_cluster::bundle::SnapFile;
use kurwa_cluster::command::{CounterW, DocW, Op, V};
use kurwa_cluster::consensus::{snapshot_due, RaftNode, Tuning};
use kurwa_cluster::sim::SimNet;
use kurwa_cluster::sm::{Compaction, StateMachine};
use kurwa_cluster::types::{Entry, LogId};
use kurwa_cluster::{Cmd, Consensus};
use openraft::storage::{RaftSnapshotBuilder, RaftStateMachine};
use openraft::EntryPayload;
use tempfile::TempDir;

/// The answer time the test allows while a snapshot builds.
const BOUND: Duration = Duration::from_millis(200);

fn opts() -> kurwa_core::Options {
    kurwa_core::Options { durability: kurwa_core::Durability::Replicated, compact_bytes: 1 << 40 }
}

fn lid(index: u64) -> LogId {
    openraft::LogId { leader_id: openraft::impls::leader_id_adv::LeaderId { term: 1, node_id: 0 }, index }
}

/// Entry `index` puts `n` records of ~470 bytes (a JSON body, a field, a text).
fn put(index: u64, n: u64) -> Entry {
    let docs = (0..n)
        .map(|j| {
            let id = index * 1000 + j;
            let body = format!("{{\"id\":{id},\"title\":\"row {id}\",\"data\":\"{}\"}}", "x".repeat(400));
            (id, DocW { body: body.into_bytes(), fields: vec![("kind".into(), V::S(format!("k{}", id % 17)))], text: vec![(1.0, format!("row {id} about things number {}", id % 991))], vector: None, embed: false, index_only: false, expires_at: 0 })
        })
        .collect();
    Entry { log_id: lid(index), payload: EntryPayload::Normal(Cmd { at: 1_700_000_000_000 + index as i64, ver: 1, client: None, op: Op::Put { coll: "rows".into(), docs } }) }
}

async fn apply(sm: &mut StateMachine, es: Vec<Entry>) {
    sm.apply(futures_util::stream::iter(es.into_iter().map(|e| Ok((e, None))))).await.unwrap();
}

fn docs(sm: &StateMachine) -> usize {
    sm.with_store(|s| s.stats().docs).unwrap()
}

/// Latencies seen while `building` is set: the longest and how many.
#[derive(Default)]
struct Seen {
    max_us: AtomicU64,
    n: AtomicU64,
}

impl Seen {
    fn note(&self, building: &AtomicBool, d: Duration) {
        if building.load(Ordering::Relaxed) {
            self.max_us.fetch_max(d.as_micros() as u64, Ordering::Relaxed);
            self.n.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn max(&self) -> Duration {
        Duration::from_micros(self.max_us.load(Ordering::Relaxed))
    }
    fn count(&self) -> u64 {
        self.n.load(Ordering::Relaxed)
    }
}

#[test]
fn reads_and_writes_answer_while_a_large_snapshot_builds() {
    // the server's runtime: two worker threads
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async {
        let d = TempDir::new().unwrap();
        let mut sm = StateMachine::open(d.path(), opts()).unwrap();
        // ~55 MB of records (the size of the bundles that stopped the replicas), folded into the store's snapshot,
        // then a log after it; no compaction is due, so the build links the files and packs them
        let t = Instant::now();
        let mut next = 1u64;
        for _ in 0..10 {
            apply(&mut sm, (next..next + 100).map(|i| put(i, 100)).collect()).await;
            next += 100;
        }
        sm.with_store(|s| s.compact()).unwrap().unwrap();
        apply(&mut sm, (next..next + 100).map(|i| put(i, 20)).collect()).await;
        next += 100;
        sm.set_compaction(Compaction { log_bytes: 1 << 40, cold_bytes: 1 << 40 });
        eprintln!("loaded {} records in {:?}", docs(&sm), t.elapsed());

        let building = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (reads, writes, ticks) = (Arc::new(Seen::default()), Arc::new(Seen::default()), Arc::new(Seen::default()));
        let mut tasks = Vec::new();
        {
            let (sm, building, stop, seen) = (sm.clone(), building.clone(), stop.clone(), reads.clone());
            tasks.push(tokio::spawn(async move {
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    let id = (i % 1000 + 1) * 1000 + i % 100;
                    let got = sm.with_store(|s| s.get("rows", id).is_some()).unwrap();
                    assert!(got, "record {id}");
                    seen.note(&building, t.elapsed());
                    i += 1;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }));
        }
        let next_w = Arc::new(Mutex::new(next));
        {
            let (mut sm, building, stop, seen, next_w) = (sm.clone(), building.clone(), stop.clone(), writes.clone(), next_w.clone());
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let i = {
                        let mut n = next_w.lock().unwrap();
                        *n += 1;
                        *n - 1
                    };
                    let t = Instant::now();
                    apply(&mut sm, vec![put(i, 10)]).await;
                    seen.note(&building, t.elapsed());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }));
        }
        {
            // the runtime's other tasks (heartbeats, probes): a timer that must fire on time
            let (building, stop, seen) = (building.clone(), stop.clone(), ticks.clone());
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    seen.note(&building, t.elapsed().saturating_sub(Duration::from_millis(5)));
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        building.store(true, Ordering::Relaxed);
        let t = Instant::now();
        let mut b = sm.get_snapshot_builder().await;
        let snap = b.build_snapshot().await.unwrap();
        let took = t.elapsed();
        building.store(false, Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
        for h in tasks {
            h.await.unwrap();
        }
        let bytes = std::fs::metadata(&snap.snapshot.path).unwrap().len();
        let lock = Duration::from_micros(sm.sh.snap.lock_last_us.load(Ordering::Relaxed));
        eprintln!(
            "build {took:?}, {bytes} bytes, lock held {lock:?}; during it: {} reads (max {:?}), {} applies (max {:?}), {} ticks (max late {:?})",
            reads.count(),
            reads.max(),
            writes.count(),
            writes.max(),
            ticks.count(),
            ticks.max()
        );
        assert!(bytes > 50 << 20, "a large snapshot: {bytes} bytes");
        assert!(reads.count() > 0 && writes.count() > 0, "reads and applies ran during the build");
        assert!(reads.max() < BOUND, "a read waited {:?} during the build", reads.max());
        assert!(writes.max() < BOUND, "an apply waited {:?} during the build", writes.max());
        assert!(ticks.max() < BOUND, "the runtime stalled {:?} during the build", ticks.max());
        assert!(lock < Duration::from_millis(50), "the build held the lock {lock:?}");
        assert_eq!(sm.sh.snap.compactions.load(Ordering::Relaxed), 0);

        // the bundle is the state at its index, whatever was applied while it was packed
        let idx = snap.meta.last_log_id.unwrap().index;
        let expect = 1000 * 100 + 100 * 20 + (idx - (next - 1)) as usize * 10;
        let d2 = TempDir::new().unwrap();
        let mut sm2 = StateMachine::open(d2.path(), opts()).unwrap();
        let inc = d2.path().join("raft").join("incoming-test");
        std::fs::copy(&snap.snapshot.path, &inc).unwrap();
        sm2.install_snapshot(&snap.meta, SnapFile { path: inc }).await.unwrap();
        assert_eq!(docs(&sm2), expect);
        assert!(docs(&sm) > expect, "applies went on during the build");
        // no links left behind
        let left = std::fs::read_dir(d.path().join("raft")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("stage-")).count();
        assert_eq!(left, 0);
    });
}

#[test]
fn a_build_compacts_when_due_and_a_leader_waits_longer() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async {
        let d = TempDir::new().unwrap();
        let mut sm = StateMachine::open(d.path(), opts()).unwrap();
        sm.set_compaction(Compaction { log_bytes: 20_000, cold_bytes: 1 << 40 });
        let gen = |sm: &StateMachine| sm.with_store(|s| s.stats().generation).unwrap();
        let comps = |sm: &StateMachine| sm.sh.snap.compactions.load(Ordering::Relaxed);
        let mut b = sm.get_snapshot_builder().await;
        // ~47 KB of log: due on a follower
        apply(&mut sm, (1..=10).map(|i| put(i, 10)).collect()).await;
        let g0 = gen(&sm);
        b.build_snapshot().await.unwrap();
        assert_eq!((comps(&sm), gen(&sm)), (1, g0 + 1));
        // a leader: not at ~47 KB (below 4 x 20 KB), at ~94 KB
        sm.sh.leader.store(true, Ordering::Relaxed);
        apply(&mut sm, (11..=20).map(|i| put(i, 10)).collect()).await;
        b.build_snapshot().await.unwrap();
        assert_eq!(comps(&sm), 1);
        apply(&mut sm, (21..=30).map(|i| put(i, 10)).collect()).await;
        b.build_snapshot().await.unwrap();
        assert_eq!(comps(&sm), 2);
        assert!(sm.sh.snap.compact_last_us.load(Ordering::Relaxed) > 0);
        // the newest bundle holds every record: a reopen starts from it
        sm.close();
        let sm = StateMachine::open(d.path(), opts()).unwrap();
        assert_eq!(docs(&sm), 300);
    });
}

#[test]
fn snapshot_indexes_differ_between_replicas() {
    // replica k of 3 at k * 10000 / 3 past every multiple of 10000
    let seq = |rank: u64| {
        let mut v = Vec::new();
        let mut last = 0;
        for _ in 0..5 {
            last = snapshot_due(last, 10_000, rank, 3);
            v.push(last);
        }
        v
    };
    assert_eq!(seq(0), vec![10_000, 20_000, 30_000, 40_000, 50_000]);
    assert_eq!(seq(1), vec![3_333, 13_333, 23_333, 33_333, 43_333]);
    assert_eq!(seq(2), vec![6_666, 16_666, 26_666, 36_666, 46_666]);
    // a replica that installed the leader's snapshot goes back to its own place
    assert_eq!(snapshot_due(10_000, 10_000, 1, 3), 13_333);
    assert_eq!(snapshot_due(13_500, 10_000, 1, 3), 23_333);
    // one replica: every multiple
    assert_eq!(snapshot_due(0, 50, 0, 1), 50);
}

#[test]
fn three_replicas_snapshot_at_different_indexes() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    rt.block_on(async {
        let tmp = TempDir::new().unwrap();
        let net = SimNet::new(7);
        let tuning = Tuning { snapshot_every: 60, keep_after_snapshot: 30, snapshot_bytes: 0, ..Default::default() };
        let clock = kurwa_cluster::consensus::system_clock();
        let mut nodes: Vec<Arc<RaftNode>> = Vec::new();
        for i in 0..3u64 {
            let n = RaftNode::start(i, &tmp.path().join(format!("n{i}")), net.clone(), tuning.clone(), clock.clone()).await.unwrap();
            net.up(n.clone());
            nodes.push(n);
        }
        nodes[0].bootstrap("n0", "stagger").await.unwrap();
        for i in 1..3u64 {
            nodes[0].add_learner(i, &format!("n{i}"), true).await.unwrap();
        }
        nodes[0].promote([1, 2].into_iter().collect()).await.unwrap();
        let mut taken: Vec<BTreeSet<u64>> = vec![BTreeSet::new(); 3];
        for k in 0..400 {
            let op = Op::CounterAdd { items: vec![CounterW { name: "c".into(), delta: 1, limit: None, expires_at: None }] };
            nodes[0].propose(op, Some((1, k + 1))).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
            for (i, n) in nodes.iter().enumerate() {
                let s = n.status().snapshot;
                if s > 0 {
                    taken[i].insert(s);
                }
            }
        }
        eprintln!("snapshot indexes: {taken:?}");
        for i in 0..3 {
            assert!(taken[i].len() >= 4, "replica {i} took {:?}", taken[i]);
            for j in i + 1..3 {
                assert!(taken[i].is_disjoint(&taken[j]), "replicas {i} and {j} snapshot at the same index: {:?} {:?}", taken[i], taken[j]);
            }
        }
        for n in &nodes {
            n.shutdown().await;
        }
    });
}
