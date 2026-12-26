//! Deterministic simulation of a cluster under faults (ADR 0016 §9.1): 3 or 5 replicas in one process on tokio's
//! paused clock, a simulated network (partitions, one-way cuts, lost requests and replies, delays that reorder),
//! leader and follower crashes with restarts from disk, clock skew of ±10 s, fsync errors (the appended entries are
//! dropped and the replica stops, as kurwa-server exits), snapshot installs stopped half way and replicas killed again
//! right after a restart, snapshots and installs while clients
//! write. After every run:
//!
//! * RPO 0: every acknowledged counter add, chain row, record put and key-set mark is on every replica;
//! * one chain: the last hash of the chain is the same on every replica, and it verifies; row times never go back;
//! * the same store: every replica holds the same records, counters, cache, sets and write sequence;
//! * fail closed: a counter with a limit never goes above it;
//! * linearizable: the history of the counter (adds that return the value after them, reads through a read index)
//!   passes the checker below;
//! * leases: two owners never hold the same lease at the same command time, and fences only grow.
//!
//! `KURWA_SIM_SEEDS=N` runs N seeds per size (default 12); `KURWA_SIM_SEED=s` runs one seed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kurwa_cluster::command::{CounterW, DocW, Op, Resp};
use kurwa_cluster::consensus::{Clock, RaftNode, Tuning};
use kurwa_cluster::sim::{Rng, SimNet};
use kurwa_cluster::{ClusterError, Consensus, ReadMode};
use tokio::time::Instant;

const T0: i64 = 1_767_225_600_000;
const BUDGET: i64 = 400;

struct Cl {
    net: Arc<SimNet>,
    dirs: Vec<PathBuf>,
    _tmp: tempfile::TempDir,
    skew: Vec<Arc<AtomicI64>>,
    start: Instant,
    tuning: Tuning,
}

impl Cl {
    fn clock(&self, id: usize) -> Clock {
        let s = self.skew[id].clone();
        let start = self.start;
        Arc::new(move || T0 + start.elapsed().as_millis() as i64 + s.load(Ordering::Relaxed))
    }

    async fn start_node(&self, id: usize) -> Arc<RaftNode> {
        let n = RaftNode::start(id as u64, &self.dirs[id], self.net.clone(), self.tuning.clone(), self.clock(id)).await.unwrap();
        self.net.up(n.clone());
        n
    }

    async fn new(seed: u64, n: usize) -> Cl {
        let tmp = tempfile::Builder::new().prefix("kurwa-sim").tempdir().unwrap();
        let dirs: Vec<PathBuf> = (0..n).map(|i| tmp.path().join(format!("n{i}"))).collect();
        let tuning = Tuning { snapshot_every: 60, keep_after_snapshot: 30, write_timeout: Duration::from_secs(5), ..Default::default() };
        let cl = Cl { net: SimNet::new(seed), dirs, _tmp: tmp, skew: (0..n).map(|_| Arc::new(AtomicI64::new(0))).collect(), start: Instant::now(), tuning };
        let n0 = cl.start_node(0).await;
        n0.bootstrap("n0", &format!("sim-{seed}")).await.unwrap();
        for i in 1..n {
            cl.start_node(i).await;
        }
        wait_until(Duration::from_secs(20), || n0.is_leader()).await;
        for i in 1..n {
            n0.add_learner(i as u64, &format!("n{i}"), true).await.unwrap();
        }
        n0.promote((1..n as u64).collect()).await.unwrap();
        cl
    }

    fn leader(&self) -> Option<Arc<RaftNode>> {
        self.net.ids().into_iter().filter_map(|i| self.net.node(i)).find(|n| n.is_leader())
    }

    async fn crash(&self, id: u64) {
        if let Some(n) = self.net.down(id) {
            n.shutdown().await;
        }
    }
}

async fn wait_until(d: Duration, f: impl Fn() -> bool) {
    let end = Instant::now() + d;
    while !f() {
        assert!(Instant::now() < end, "condition not reached in {d:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[derive(Clone, Debug)]
enum Out {
    Ok(u64, Resp),
    /// may or may not have happened
    Unknown,
    /// certainly not applied
    Failed,
}

/// Propose through whichever node is leader now, as a client would (retrying "not the leader" until `deadline`).
async fn propose(cl: &Cl, op: Op, client: Option<(u64, u64)>, deadline: Duration) -> Out {
    let end = Instant::now() + deadline;
    loop {
        if let Some(l) = cl.leader() {
            match l.propose(op.clone(), client).await {
                Ok((i, r)) => return Out::Ok(i, r),
                Err(ClusterError::NotLeader { .. }) => {}
                Err(ClusterError::Invalid(_)) => return Out::Failed,
                Err(_) => return Out::Unknown,
            }
        }
        if Instant::now() > end {
            return Out::Failed;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Default, Clone)]
struct Hist {
    /// acked adds of "total": (invoke, complete, delta, value after)
    adds: Vec<(u128, u128, i64, i64)>,
    unknown_add_sum: i64,
    unknown_adds: usize,
    /// linearizable reads of "total": (invoke, complete, value)
    reads: Vec<(u128, u128, i64)>,
    budget_acked: i64,
    rows: Vec<(u64, [u8; 32])>,
    puts: Vec<(String, u64, Vec<u8>)>,
    marks: Vec<Vec<u8>>,
    /// lease events: (owner, fence, end of the holding in command time, start or 0, ambiguous)
    grants: Vec<(String, u64, i64, i64)>,
    lease_ends: BTreeMap<(String, u64), i64>,
    lease_unknown: BTreeSet<String>,
    acked: usize,
}

fn now_us(start: Instant) -> u128 {
    start.elapsed().as_micros()
}

async fn client(cl: Arc<Cl>, c: u64, seed: u64, stop: Arc<AtomicBool>, h: Arc<Mutex<Hist>>) {
    let mut r = Rng::new(seed * 1000 + c);
    let mut seq = 0u64;
    let owner = format!("w{c}");
    let mut held: Option<u64> = None;
    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let pick = r.below(100);
        let inv = now_us(cl.start);
        if pick < 30 {
            let d = 1 + r.below(5) as i64;
            let op = Op::CounterAdd { items: vec![CounterW { name: "total".into(), delta: d, limit: None, expires_at: None }] };
            // an ambiguous add is retried with the same id: the first result comes back, it is never counted twice
            let mut out = Out::Unknown;
            for _ in 0..3 {
                out = propose(&cl, op.clone(), Some((c, seq)), Duration::from_secs(8)).await;
                if !matches!(out, Out::Unknown) {
                    break;
                }
            }
            let cmp = now_us(cl.start);
            let mut g = h.lock().unwrap();
            match out {
                Out::Ok(_, Resp::Counter { ok: true, values, .. }) => {
                    g.adds.push((inv, cmp, d, values[0]));
                    g.acked += 1;
                }
                Out::Ok(_, other) => panic!("counter add answered {other:?}"),
                Out::Unknown => {
                    g.unknown_add_sum += d;
                    g.unknown_adds += 1;
                }
                // a retry may have found the add committed earlier and still be refused now? never: Failed means
                // it was not proposed at all on that try, but an earlier try was ambiguous
                Out::Failed => {
                    g.unknown_add_sum += d;
                    g.unknown_adds += 1;
                }
            }
        } else if pick < 40 {
            let op = Op::CounterAdd { items: vec![CounterW { name: "budget".into(), delta: 7, limit: Some(BUDGET), expires_at: None }] };
            if let Out::Ok(_, Resp::Counter { ok, values, .. }) = propose(&cl, op, Some((c, seq)), Duration::from_secs(8)).await {
                assert!(values[0] <= BUDGET, "budget above its limit: {}", values[0]);
                if ok {
                    let mut g = h.lock().unwrap();
                    g.budget_acked += 7;
                    g.acked += 1;
                }
            }
        } else if pick < 60 {
            let op = Op::ChainAppend { stream: "audit".into(), at: 0, task: None, actor: owner.clone(), kind: "step".into(), data: format!("{{\"c\":{c},\"s\":{seq}}}") };
            if let Out::Ok(_, Resp::Row(row)) = propose(&cl, op, None, Duration::from_secs(8)).await {
                let mut g = h.lock().unwrap();
                g.rows.push((row.seq, row.hash));
                g.acked += 1;
            }
        } else if pick < 72 {
            let id = c * 1_000_000 + seq;
            let body = format!("{{\"c\":{c},\"s\":{seq},\"pad\":\"{}\"}}", "x".repeat(r.below(400) as usize)).into_bytes();
            let doc = DocW { body: body.clone(), fields: vec![("c".into(), kurwa_cluster::command::V::I(c as i64))], text: vec![(1.0, format!("note {c} {seq}"))], ..Default::default() };
            if let Out::Ok(_, Resp::Ok) = propose(&cl, Op::Put { coll: "notes".into(), docs: vec![(id, doc)] }, None, Duration::from_secs(8)).await {
                let mut g = h.lock().unwrap();
                g.puts.push(("notes".into(), id, body));
                g.acked += 1;
            }
        } else if pick < 80 {
            let key = format!("ev-{}", r.below(500)).into_bytes();
            if let Out::Ok(_, Resp::Bool(true)) = propose(&cl, Op::SetMark { set: "seen".into(), key: key.clone(), ttl_ms: 0 }, None, Duration::from_secs(8)).await {
                let mut g = h.lock().unwrap();
                g.marks.push(key);
                g.acked += 1;
            }
        } else if pick < 92 {
            // a linearizable read of the counter on the leader
            if let Some(l) = cl.leader() {
                if l.read_barrier(ReadMode::Linearizable).await.is_ok() {
                    if let Ok(v) = l.sm.with_store(|s| s.counter_get("total")) {
                        let cmp = now_us(cl.start);
                        h.lock().unwrap().reads.push((inv, cmp, v));
                    }
                }
            }
        } else {
            let op = match held {
                Some(f) if r.below(3) == 0 => Op::LeaseRelease { key: "job".into(), owner: owner.clone(), fence: f },
                Some(f) => Op::LeaseRenew { key: "job".into(), owner: owner.clone(), fence: f, ttl_ms: 1500 },
                None => Op::LeaseAcquire { key: "job".into(), owner: owner.clone(), ttl_ms: 1500 },
            };
            let release = matches!(op, Op::LeaseRelease { .. });
            let acquire = matches!(op, Op::LeaseAcquire { .. });
            match propose(&cl, op, None, Duration::from_secs(8)).await {
                Out::Ok(_, Resp::Lease { ok: true, fence, exp, .. }) => {
                    let mut g = h.lock().unwrap();
                    if acquire && !g.grants.iter().any(|x| x.0 == owner && x.1 == fence) {
                        g.grants.push((owner.clone(), fence, exp - 1500, exp));
                    }
                    let e = g.lease_ends.entry((owner.clone(), fence)).or_insert(exp);
                    *e = if release { exp } else { (*e).max(exp) };
                    held = if release { None } else { Some(fence) };
                }
                Out::Ok(_, Resp::Lease { ok: false, .. }) => held = None,
                Out::Ok(_, other) => panic!("lease answered {other:?}"),
                _ => {
                    // an ambiguous lease step: this owner's holdings are not checked
                    h.lock().unwrap().lease_unknown.insert(owner.clone());
                    held = None;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(r.range(5, 60))).await;
    }
}

async fn faults(cl: Arc<Cl>, n: usize, seed: u64, stop: Arc<AtomicBool>) -> Vec<String> {
    let mut r = Rng::new(seed ^ 0xfa17);
    let mut log = Vec::new();
    let mut down: BTreeSet<u64> = BTreeSet::new();
    // replicas whose next snapshot install is to stop half way once they are started again
    let mut trap: BTreeSet<u64> = BTreeSet::new();
    while !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(r.range(300, 2500))).await;
        // a replica that stopped on a storage error (an injected fsync error, an install stopped half way) is a
        // crashed process: it starts again from its disk later, as kurwa-server exits and its container restarts
        for id in cl.net.ids() {
            if cl.net.node(id).is_some_and(|x| x.status().fatal.is_some()) {
                down.insert(id);
                cl.crash(id).await;
                log.push(format!("{id} stopped on a storage error"));
            }
        }
        let all: Vec<u64> = (0..n as u64).collect();
        match r.below(14) {
            0 | 1 => {
                // the leader alone on one side
                if let Some(l) = cl.leader() {
                    let rest: Vec<u64> = all.iter().copied().filter(|x| *x != l.id).collect();
                    cl.net.partition(&[l.id], &rest);
                    log.push(format!("isolate leader {}", l.id));
                }
            }
            2 => {
                let k = 1 + r.below(n as u64 - 1) as usize;
                let mut s = all.clone();
                for i in 0..s.len() {
                    let j = r.below(s.len() as u64) as usize;
                    s.swap(i, j);
                }
                cl.net.partition(&s[..k], &s[k..]);
                log.push(format!("partition {:?} | {:?}", &s[..k], &s[k..]));
            }
            3 => {
                // one way: a node hears nothing, but is heard
                let a = r.below(n as u64);
                let mut f = cl.net.faults.lock().unwrap();
                for b in &all {
                    if *b != a {
                        f.cut.insert((*b, a));
                    }
                }
                log.push(format!("one-way cut into {a}"));
            }
            4 => {
                cl.net.heal();
                log.push("heal".into());
            }
            5 | 6 => {
                if let Some(l) = cl.leader() {
                    if down.len() < n - 1 {
                        down.insert(l.id);
                        cl.crash(l.id).await;
                        log.push(format!("kill leader {}", l.id));
                    }
                }
            }
            7 => {
                let a = r.below(n as u64);
                if !down.contains(&a) && down.len() < n - 1 {
                    down.insert(a);
                    cl.crash(a).await;
                    log.push(format!("kill {a}"));
                }
            }
            8 => {
                for id in std::mem::take(&mut down) {
                    let x = cl.start_node(id as usize).await;
                    if trap.remove(&id) {
                        x.sm.sh.fail_install.store(true, Ordering::Relaxed);
                        log.push(format!("restart {id} (its next snapshot install stops half way)"));
                    } else {
                        log.push(format!("restart {id}"));
                    }
                }
            }
            11 => {
                // fsync errors: the next appends of one replica fail as an fsync error would
                let a = r.below(n as u64);
                if let Some(x) = cl.net.node(a) {
                    let k = 1 + r.below(3) as u32;
                    x.log.fail_next_syncs(k);
                    log.push(format!("fsync errors on {a} (next {k})"));
                }
            }
            12 => {
                // a follower goes down; while it is down the others snapshot and purge, so it comes back through
                // a snapshot install, which stops half way
                let a = r.below(n as u64);
                if cl.net.node(a).is_some_and(|x| !x.is_leader()) && down.len() < n - 1 {
                    down.insert(a);
                    trap.insert(a);
                    cl.crash(a).await;
                    if let Some(l) = cl.leader() {
                        let _ = l.snapshot_now().await;
                    }
                    log.push(format!("kill {a} (to come back through a stopped install)"));
                }
            }
            13 => {
                // a replica started again and killed again soon after: often while it installs a snapshot
                if let Some(&id) = down.iter().next() {
                    down.remove(&id);
                    trap.remove(&id);
                    cl.start_node(id as usize).await;
                    let ms = r.range(0, 400);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    cl.crash(id).await;
                    down.insert(id);
                    log.push(format!("restart {id}, kill again after {ms} ms"));
                }
            }
            9 => {
                let mut f = cl.net.faults.lock().unwrap();
                f.loss = [0.0, 0.05, 0.2, 0.3][r.below(4) as usize];
                f.reply_loss = [0.0, 0.05, 0.2][r.below(3) as usize];
                f.delay = [(0, 2), (0, 30), (5, 200)][r.below(3) as usize];
                log.push(format!("loss {} reply {} delay {:?}", f.loss, f.reply_loss, f.delay));
            }
            _ => {
                let a = r.below(n as u64) as usize;
                let s = (r.below(20_001) as i64) - 10_000;
                cl.skew[a].store(s, Ordering::Relaxed);
                log.push(format!("clock of {a} {s:+} ms"));
                if let Some(x) = cl.net.node(r.below(n as u64)) {
                    let _ = x.snapshot_now().await;
                }
            }
        }
    }
    {
        let mut f = cl.net.faults.lock().unwrap();
        f.loss = 0.0;
        f.reply_loss = 0.0;
        f.delay = (0, 2);
    }
    cl.net.heal();
    for id in cl.net.ids() {
        if let Some(x) = cl.net.node(id) {
            x.log.fail_next_syncs(0);
            x.sm.sh.fail_install.store(false, Ordering::Relaxed);
            if x.status().fatal.is_some() {
                cl.crash(id).await;
                down.insert(id);
            }
        }
    }
    for id in down {
        cl.start_node(id as usize).await;
        log.push(format!("restart {id}"));
    }
    log
}

/// The counter history through the checker of the library (`kurwa_cluster::check`).
fn check_counter(h: &Hist) -> Result<(), String> {
    kurwa_cluster::check::check_counter(&kurwa_cluster::check::CounterHistory { adds: h.adds.clone(), unknown_adds: h.unknown_adds, reads: h.reads.clone() })
}

fn dump(n: &RaftNode) -> String {
    n.sm
        .with_store(|s| {
            let st = s.stats();
            let mut out = format!("docs {} vectors {} cache {} counters {} chains {} rows {} lsn {} sets {}\n", st.docs, st.vectors, st.cache_entries, st.counters, st.chains, st.chain_rows, st.lsn, st.set_keys);
            for id in s.ids("notes") {
                let d = s.get("notes", id).unwrap();
                out.push_str(&format!("{id} v{} {}\n", d.version, String::from_utf8_lossy(&d.body).len()));
            }
            out.push_str(&format!("total {} budget {}\n", s.counter_get("total"), s.counter_get("budget")));
            let (n, h) = s.chain_last("audit").unwrap_or((0, [0; 32]));
            out.push_str(&format!("audit {n} {}\n", kurwa_core::chain::hex(&h)));
            s.set_scan("seen", |h, e| out.push_str(&format!("{h:x} {}\n", e.at)));
            out
        })
        .unwrap()
}

async fn run(seed: u64, n: usize, secs: u64) {
    let cl = Arc::new(Cl::new(seed, n).await);
    let stop = Arc::new(AtomicBool::new(false));
    let h = Arc::new(Mutex::new(Hist::default()));
    let mut tasks = Vec::new();
    for c in 1..=4u64 {
        tasks.push(tokio::spawn(client(cl.clone(), c, seed, stop.clone(), h.clone())));
    }
    let f = tokio::spawn(faults(cl.clone(), n, seed, stop.clone()));
    tokio::time::sleep(Duration::from_secs(secs)).await;
    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    let flog = f.await.unwrap();
    // settle: a barrier through the leader, then every replica applies up to it
    let idx = loop {
        if let Out::Ok(i, _) = propose(&cl, Op::Noop, None, Duration::from_secs(60)).await {
            break i;
        }
    };
    let nodes: Vec<Arc<RaftNode>> = (0..n as u64).map(|i| cl.net.node(i).expect("every node is up")).collect();
    let ctx = format!("seed {seed}, {n} nodes, faults: {flog:?}");
    let end = Instant::now() + Duration::from_secs(120);
    while nodes.iter().any(|x| x.sm.applied_index() < idx) {
        assert!(Instant::now() < end, "replicas did not catch up ({:?} < {idx}); {ctx}", nodes.iter().map(|x| x.sm.applied_index()).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let h = h.lock().unwrap().clone();
    // one state
    let d0 = dump(&nodes[0]);
    for x in &nodes[1..] {
        assert_eq!(d0, dump(x), "replica {} differs from replica 0; {ctx}", x.id);
    }
    for x in &nodes {
        x.sm
            .with_store(|s| {
                // RPO 0
                let v = s.chain_verify("audit").unwrap();
                assert!(v.ok, "chain does not verify on {}: {v:?}; {ctx}", x.id);
                let rows = s.chain_read("audit", 1, usize::MAX).unwrap();
                for (seq, hash) in &h.rows {
                    assert_eq!(&rows[*seq as usize - 1].hash, hash, "acked row {seq} not on {}; {ctx}", x.id);
                }
                for w in rows.windows(2) {
                    assert!(w[1].at >= w[0].at, "chain time went back at row {}; {ctx}", w[1].seq);
                }
                for (coll, id, body) in &h.puts {
                    assert_eq!(&s.get(coll, *id).map(|d| d.body).unwrap_or_default(), body, "acked put {id} not on {}; {ctx}", x.id);
                }
                for k in &h.marks {
                    assert!(s.set_get("seen", k).is_some(), "acked mark not on {}; {ctx}", x.id);
                }
                let total = s.counter_get("total");
                let acked: i64 = h.adds.iter().map(|a| a.2).sum();
                assert!(total >= acked && total <= acked + h.unknown_add_sum, "total {total}, acked {acked}, unknown {}; {ctx}", h.unknown_add_sum);
                let budget = s.counter_get("budget");
                assert!(budget <= BUDGET && budget >= h.budget_acked, "budget {budget}, acked {}; {ctx}", h.budget_acked);
            })
            .unwrap();
    }
    if let Err(e) = check_counter(&h) {
        panic!("not linearizable: {e}; {ctx}");
    }
    // leases: fences grow with grants, and two owners never hold it at once (command time)
    let mut grants = h.grants.clone();
    grants.sort_by_key(|g| g.1);
    for w in grants.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert!(b.1 > a.1);
        if a.0 != b.0 && !h.lease_unknown.contains(&a.0) {
            let end_a = h.lease_ends.get(&(a.0.clone(), a.1)).copied().unwrap_or(a.3);
            assert!(b.2 >= end_a, "lease granted to {} at {} while {} held it until {end_a}; {ctx}", b.0, b.2, a.0);
        }
    }
    eprintln!("seed {seed} n {n}: {} acked writes, {} unknown adds, {} reads, {} rows, {} grants, log index {idx}, sent {} dropped {}, {} faults", h.acked, h.unknown_adds, h.reads.len(), h.rows.len(), grants.len(), cl.net.sent.load(Ordering::Relaxed), cl.net.dropped.load(Ordering::Relaxed), flog.len());
    let installed: u64 = nodes.iter().map(|x| x.sm.sh.installed.load(Ordering::Relaxed)).sum();
    let built: u64 = nodes.iter().map(|x| x.sm.sh.built.load(Ordering::Relaxed)).sum();
    eprintln!("seed {seed} n {n}: snapshots built {built} (by this run's processes), installed {installed}");
    let count = |p: &str| flog.iter().filter(|l| l.contains(p)).count();
    eprintln!(
        "seed {seed} n {n}: faults: fsync errors {}, stops on a storage error {}, installs set to stop {}, killed right after a restart {}",
        count("fsync errors on"),
        count("stopped on a storage error"),
        count("stops half way"),
        count("kill again after")
    );
    for x in nodes {
        x.shutdown().await;
    }
}

fn sim(seed: u64, n: usize, secs: u64) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    rt.block_on(run(seed, n, secs));
}

fn seeds() -> Vec<u64> {
    if let Ok(s) = std::env::var("KURWA_SIM_SEED") {
        return vec![s.parse().unwrap()];
    }
    let n: u64 = std::env::var("KURWA_SIM_SEEDS").ok().and_then(|x| x.parse().ok()).unwrap_or(12);
    (1..=n).collect()
}

#[test]
fn three_replicas_under_faults() {
    for s in seeds() {
        sim(s, 3, 40);
    }
}

#[test]
fn five_replicas_under_faults() {
    for s in seeds() {
        sim(1000 + s, 5, 40);
    }
}

#[test]
fn no_quorum_means_no_write() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    rt.block_on(async {
        let cl = Cl::new(7, 3).await;
        let l = cl.leader().unwrap();
        let others: Vec<u64> = (0..3).filter(|x| *x != l.id).collect();
        cl.net.partition(&[l.id], &others);
        let r = l.propose(Op::CounterAdd { items: vec![CounterW { name: "x".into(), delta: 1, limit: None, expires_at: None }] }, Some((1, 1))).await;
        assert!(matches!(r, Err(ClusterError::Unknown(_)) | Err(ClusterError::NotLeader { .. })), "a minority leader answered {r:?}");
        assert!(l.read_barrier(ReadMode::Linearizable).await.is_err(), "a minority leader served a linearizable read");
        cl.net.heal();
        for i in 0..3 {
            if let Some(n) = cl.net.node(i) {
                n.shutdown().await;
            }
        }
    });
}
