//! `kurwa-server`: one replica serving the store over the network (ADR 0016 §4, §5).
//!
//! Three ports: clients (framed JSON requests, `api.rs`), peers (Raft messages, snapshots, joins, writes forwarded by
//! followers) and HTTP (`/live`, `/ready`, `/metrics`, `/status`, admin calls). A follower forwards writes and
//! linearizable reads to the leader over the peer port; `stale` reads are answered where they arrive.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::api::{self, ApiErr};
use crate::command::{Op, CMD_VERSION_MAX, CMD_VERSION_MIN};
use crate::consensus::{system_clock, ClusterError, Consensus, RaftNode, ReadMode, Tuning};
use crate::network::{handle_peer, handle_snapshot, PeerReq, PeerResp, PeerStatus};
use crate::tcp::TcpTransport;
use crate::tls::{Port, Stream, Tls, TlsConf};
use crate::types::{NodeId, SnapshotMeta, Vote};
use crate::wire;

#[derive(Clone, Debug)]
pub struct Config {
    pub id: NodeId,
    pub dir: PathBuf,
    /// The peer address other replicas reach this one at (`host:port`).
    pub advertise: String,
    pub listen_client: String,
    pub listen_peer: String,
    pub listen_http: String,
    /// Peer addresses of the other replicas (for formation and joins).
    pub peers: Vec<String>,
    /// How many voters the cluster should have: learners with an id below it are promoted when caught up.
    pub voters: u64,
    /// May this replica start a new cluster when no peer has one (ordinal 0)?
    pub bootstrap: bool,
    pub read_default: ReadMode,
    pub tuning: Tuning,
    pub model: Option<PathBuf>,
    /// When set, the admin calls (POST on the HTTP port) need `authorization: Bearer <token>`.
    pub admin_token: Option<String>,
    /// A new cluster from an embedded store directory or a backup bundle when `dir` holds no replica yet.
    pub init_from: Option<PathBuf>,
    /// Mutual TLS on the client and peer ports (the HTTP port stays plain: probes, metrics, admin with a token).
    pub tls: Option<TlsConf>,
    /// Client tokens (`name token` per line): a client connection must call `auth` with one first.
    pub client_tokens: Option<PathBuf>,
    /// The change feed's permissions (`principal prefix,prefix` per line); none: every connection sees all.
    pub feed_acl: Option<PathBuf>,
    /// Chain checkpoint keys (`keyId base64-key` per line, the same file on every replica).
    pub checkpoint_keys: Option<PathBuf>,
    /// The leader raises the active command version by itself once every voter applies the newest one (no
    /// `enable-version`; a downgrade below it is not possible afterwards).
    pub auto_enable_version: bool,
    /// Exit the process when the replica stops on a storage error (an fsync error, a damaged file): the container
    /// restarts and the replica opens again from what is on its disk (ADR 0016 §3.5). Off in in-process tests.
    pub exit_on_fatal: bool,
    /// Scheduled backups to object storage (taken by one follower).
    pub backup: Option<crate::backup::BackupConf>,
    /// The object storage of `init_from` when it is an `s3://` URL, with the age identity to decrypt it.
    pub restore_s3: crate::backup::S3Conf,
    pub age_identity: Option<PathBuf>,
}

/// Latency buckets of the metrics, ms.
const BUCKETS: [f64; 12] = [0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 1000.0, 5000.0];

#[derive(Default)]
pub struct Hist {
    counts: [AtomicU64; 13],
    sum_us: AtomicU64,
    n: AtomicU64,
}

impl Hist {
    fn add(&self, d: Duration) {
        let ms = d.as_secs_f64() * 1000.0;
        let i = BUCKETS.iter().position(|b| ms <= *b).unwrap_or(BUCKETS.len());
        self.counts[i].fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(d.as_micros() as u64, Ordering::Relaxed);
        self.n.fetch_add(1, Ordering::Relaxed);
    }
    fn render(&self, name: &str, labels: &str, out: &mut String) {
        let mut acc = 0;
        for (i, b) in BUCKETS.iter().enumerate() {
            acc += self.counts[i].load(Ordering::Relaxed);
            out.push_str(&format!("{name}_bucket{{{labels}le=\"{}\"}} {acc}\n", b / 1000.0));
        }
        acc += self.counts[BUCKETS.len()].load(Ordering::Relaxed);
        out.push_str(&format!("{name}_bucket{{{labels}le=\"+Inf\"}} {acc}\n"));
        out.push_str(&format!("{name}_sum{{{}}} {}\n", labels.trim_end_matches(','), self.sum_us.load(Ordering::Relaxed) as f64 / 1e6));
        out.push_str(&format!("{name}_count{{{}}} {}\n", labels.trim_end_matches(','), self.n.load(Ordering::Relaxed)));
    }
}

#[derive(Default)]
pub struct Metrics {
    pub writes: Hist,
    pub reads: Hist,
    pub forwarded: AtomicU64,
    pub errors: AtomicU64,
    pub stale_served: AtomicU64,
    /// Client connections refused for a missing or wrong token, change feed calls refused by its permissions.
    pub denied: AtomicU64,
    /// Events served by the change feed.
    pub feed_events: AtomicU64,
    pub backups_ok: AtomicU64,
    pub backups_failed: AtomicU64,
    pub backup_bytes: AtomicU64,
    /// ms since the epoch
    pub backup_last_ok: AtomicU64,
}

pub struct Srv {
    pub cfg: Config,
    pub node: Arc<RaftNode>,
    pub t: Arc<TcpTransport>,
    pub tls: Option<Arc<Tls>>,
    pub tokens: Option<Arc<crate::tokens::Tokens>>,
    pub acl: Option<Arc<crate::feed::Acl>>,
    pub m: Metrics,
    pub stopping: AtomicBool,
    started: Instant,
    seq: AtomicU64,
    /// The process's peak resident memory (VmHWM) and the time since start when this replica was first ready: what
    /// opening the store and catching up cost (the sizing rule of the chart, docs/BENCHMARKS-cluster.md).
    ready_peak: AtomicU64,
    ready_ms: AtomicU64,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    conns: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

fn cluster_err(e: ClusterError) -> ApiErr {
    match e {
        ClusterError::NotLeader { leader } => ApiErr { code: "KURWA_NOT_LEADER", msg: format!("not the leader (leader {leader:?})") },
        ClusterError::Unavailable(m) => ApiErr { code: "KURWA_UNAVAILABLE", msg: m },
        ClusterError::Unknown(m) => ApiErr { code: "KURWA_UNKNOWN", msg: m },
        ClusterError::Invalid(m) => ApiErr { code: "KURWA_INVALID", msg: m },
        ClusterError::Fatal(m) => ApiErr { code: "KURWA_STOPPED", msg: m },
    }
}

use crate::ops::new_cluster_id;

/// The peak resident memory of this process so far (VmHWM, Linux), bytes; 0 where unknown.
pub fn peak_rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|k| k.parse::<u64>().ok()))
        .map_or(0, |kb| kb * 1024)
}

impl Srv {
    pub async fn start(cfg: Config) -> std::io::Result<Arc<Srv>> {
        let started = Instant::now();
        if let Some(from) = &cfg.init_from {
            if !cfg.bootstrap {
                // the others join the one that starts the cluster; a second copy would be another cluster
                eprintln!("kurwa-server {}: --init-from is for the replica that starts the cluster (--bootstrap); this one joins it", cfg.id);
            } else if crate::ops::replica_in_use(&cfg.dir)? {
                eprintln!("kurwa-server {}: {} holds a replica already: --init-from {} not used", cfg.id, cfg.dir.display(), from.display());
            } else {
                // under raft/ with a name a fresh replica directory may hold (`replica_in_use`)
                let fetched = cfg.dir.join("raft").join("incoming-restore.kbk");
                let from = match from.to_str().filter(|s| s.starts_with("s3://")) {
                    Some(url) => {
                        std::fs::create_dir_all(cfg.dir.join("raft"))?;
                        let id = cfg.age_identity.as_ref().ok_or_else(|| std::io::Error::other("--init-from s3://…: --age-identity FILE is needed"))?;
                        let got = crate::backup::fetch(url, &cfg.restore_s3, id, &fetched).await?;
                        eprintln!("kurwa-server {}: restoring {got}", cfg.id);
                        fetched.clone()
                    }
                    None => from.clone(),
                };
                let i = crate::ops::init(&from, &cfg.dir);
                let _ = std::fs::remove_file(&fetched);
                let i = i?;
                eprintln!("kurwa-server {}: new cluster {} from {} ({} records, {} chains, {} bytes)", cfg.id, i.cluster_id, from.display(), i.docs, i.chains, i.bytes);
            }
        }
        let tls = match &cfg.tls {
            Some(c) => Some(Tls::open(c.clone()).map_err(|e| std::io::Error::other(format!("TLS: {e}")))?),
            None => None,
        };
        let t = Arc::new(TcpTransport::with_tls(tls.clone()));
        let acl = match &cfg.feed_acl {
            Some(p) => Some(Arc::new(crate::feed::Acl::open(p)?)),
            None => None,
        };
        let tokens = match &cfg.client_tokens {
            Some(p) => Some(Arc::new(crate::tokens::Tokens::open(p)?)),
            None => None,
        };
        let mut tuning = cfg.tuning.clone();
        if let Some(p) = &cfg.checkpoint_keys {
            tuning.ckpt_keys = Some(Arc::new(crate::ckeys::CkptKeys::open(p)?));
        }
        let node = RaftNode::start(cfg.id, &cfg.dir, t.clone(), tuning, system_clock()).await?;
        if let Some(m) = &cfg.model {
            node.sm.set_model(Some(m.clone()))?;
        }
        Ok(Arc::new(Srv { cfg, node, t, tls, tokens, acl, m: Metrics::default(), stopping: AtomicBool::new(false), started, seq: AtomicU64::new(0), ready_peak: AtomicU64::new(0), ready_ms: AtomicU64::new(0), tasks: Default::default(), conns: Default::default() }))
    }

    fn leader_addr(&self) -> Option<String> {
        let st = self.node.status();
        let l = st.leader?;
        if l == self.node.id {
            return None;
        }
        st.nodes.get(&l).cloned()
    }

    async fn forward(&self, body: &[u8]) -> Result<String, ApiErr> {
        let addr = self.leader_addr().ok_or_else(|| ApiErr { code: "KURWA_UNAVAILABLE", msg: "no leader known".into() })?;
        self.m.forwarded.fetch_add(1, Ordering::Relaxed);
        match self.t.peer(&addr, &PeerReq::Client(body.to_vec()), self.cfg.tuning.write_timeout + Duration::from_secs(1)).await {
            Ok(PeerResp::Client(b)) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Ok(PeerResp::Err(e)) => Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: e }),
            Ok(_) => Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: "a wrong answer from the leader".into() }),
            Err(crate::network::NetErr::Unreachable(e)) => Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: e }),
            Err(crate::network::NetErr::Lost(e)) => Err(ApiErr { code: "KURWA_UNKNOWN", msg: format!("forwarded to the leader, no answer: {e}") }),
        }
    }

    fn extra(&self, m: &str, a: &[Value]) -> Option<Value> {
        match m {
            "lease" => {
                let key = a.first().and_then(Value::as_str).unwrap_or("");
                Some(match self.node.sm.lease(key) {
                    Some(l) if l.exp > self.node.sm.last_at() => json!({"owner": l.owner, "fence": l.fence, "exp": l.exp}),
                    _ => Value::Null,
                })
            }
            // a connection that needs no token: the call still answers, so a client given one works anyway
            "auth" => Some(json!({"principal": Value::Null})),
            // `lastBackup`: the replicated record of the last scheduled backup (not in `Status`: that one is also on
            // the peer wire, where a new field would break a rolling upgrade)
            "clusterStatus" => {
                let mut v = serde_json::to_value(self.node.status()).unwrap_or(Value::Null);
                if let Some(b) = self.node.sm.last_backup() {
                    v["lastBackup"] = serde_json::to_value(b).unwrap_or(Value::Null);
                }
                Some(v)
            }
            _ => None,
        }
    }

    /// Answer one client request (JSON in, JSON out). `forwarded`: it came from a follower, never forward again.
    pub async fn handle_client(&self, body: &[u8], forwarded: bool) -> String {
        let t0 = Instant::now();
        let req = match api::parse(body) {
            Ok(r) => r,
            Err(e) => return e.json(),
        };
        // the record of a backup comes from a replica over the peer port, never from a client
        if req.m == "backupDone" && !forwarded {
            return ApiErr::invalid("backupDone is not a client call").json();
        }
        let write = match api::write_op(&req.m, &req.a) {
            Ok(w) => w,
            Err(e) => return e.json(),
        };
        let is_write = write.is_some();
        let out = match write {
            Some(op) => self.write(&req, op, body, forwarded).await,
            None => self.read(&req, body, forwarded).await,
        };
        if is_write {
            self.m.writes.add(t0.elapsed());
        } else {
            self.m.reads.add(t0.elapsed());
        }
        match out {
            Ok(s) => s,
            Err(e) => {
                self.m.errors.fetch_add(1, Ordering::Relaxed);
                e.json()
            }
        }
    }

    async fn write(&self, req: &api::Req, op: Op, body: &[u8], forwarded: bool) -> Result<String, ApiErr> {
        if !self.node.is_leader() {
            if forwarded {
                return Err(ApiErr { code: "KURWA_NOT_LEADER", msg: "not the leader".into() });
            }
            return self.forward(body).await;
        }
        let mut op = op;
        let active = self.node.sm.active_version();
        if op.min_version() > active {
            return Err(ApiErr { code: "KURWA_VERSION", msg: format!("{} needs command version {} (active {active}): every replica must run a build with it, then `kurwa-server enable-version {}`", req.m, op.min_version(), op.min_version()) });
        }
        self.sign_with_own_key(&mut op)?;
        let (i, r) = self.node.propose(op, req.client).await.map_err(cluster_err)?;
        let v = api::write_answer(&req.m, r, i)?;
        Ok(format!("{{\"ok\":{v}}}"))
    }

    /// Before a feed page (unless the read is `stale`): this replica has applied every entry the leader had
    /// committed when the call came, so the page holds every write acknowledged before it (read-your-writes on any
    /// replica). On the leader a read barrier; on a follower the leader's commit index, then a wait for it here.
    async fn feed_barrier(&self, mode: ReadMode, rx: &mut tokio::sync::watch::Receiver<u64>) -> Result<(), ApiErr> {
        if matches!(mode, ReadMode::Stale(_)) {
            return Ok(());
        }
        if self.node.is_leader() {
            return self.node.read_barrier(mode).await.map_err(cluster_err);
        }
        let addr = self.leader_addr().ok_or_else(|| ApiErr { code: "KURWA_UNAVAILABLE", msg: "no leader known".into() })?;
        let target = match self.t.peer(&addr, &PeerReq::Status, self.cfg.tuning.write_timeout).await {
            Ok(PeerResp::Status(p)) => p.status.committed,
            Ok(_) => return Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: "a wrong answer from the leader".into() }),
            Err(e) => return Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: format!("the leader's commit index: {e}") }),
        };
        let end = tokio::time::Instant::now() + self.cfg.tuning.write_timeout;
        while *rx.borrow_and_update() < target {
            if tokio::time::timeout_at(end, rx.changed()).await.is_err() {
                return Err(ApiErr { code: "KURWA_UNAVAILABLE", msg: format!("this replica has not applied up to {target} yet") });
            }
        }
        Ok(())
    }

    /// Is it this replica's turn to take the scheduled backups? The voter with the lowest id that is not the leader
    /// (the leader only when it is the only voter).
    fn backup_turn(&self, st: &crate::consensus::Status) -> bool {
        let Some(leader) = st.leader else { return false };
        let mut vs: Vec<u64> = st.voters.clone();
        vs.sort();
        match vs.iter().find(|v| **v != leader) {
            Some(v) => *v == self.cfg.id && st.leader_contact_ms.is_some_and(|ms| ms < 10_000),
            None => leader == self.cfg.id,
        }
    }

    async fn backup_loop(self: Arc<Self>) {
        let Some(c) = self.cfg.backup.clone() else { return };
        // the schedule follows the replicated record (`clusterStatus.lastBackup`); before command version 3 is
        // enabled, this replica's own last attempt
        let mut local: Option<crate::command::BackupRec> = None;
        let retry = c.every.min(Duration::from_secs(300)).as_millis() as i64;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if self.stopping.load(Ordering::Relaxed) {
                return;
            }
            let st = self.node.status();
            if st.fatal.is_some() || !self.backup_turn(&st) {
                continue;
            }
            let last = self.node.sm.last_backup().into_iter().chain(local.clone()).max_by_key(|r| r.at);
            let due = match &last {
                None => 0,
                Some(r) if r.ok => r.at + c.every.as_millis() as i64,
                Some(r) => r.at + retry,
            };
            if crate::backup::now_ms() < due {
                continue;
            }
            let rec = self.backup_now(&c).await;
            local = Some(rec);
        }
    }

    /// Take a backup to object storage now and record it (replicated when the cluster has command version 3).
    async fn backup_now(&self, c: &crate::backup::BackupConf) -> crate::command::BackupRec {
        let t0 = Instant::now();
        let r = crate::backup::run(self.node.sm.clone(), &self.cfg.dir.join("backups").join(".s3"), c).await;
        let prev_ok = self.node.sm.last_backup().map_or(0, |b| if b.ok { b.at } else { b.last_ok_at });
        let rec = match r {
            Ok(d) => {
                self.m.backups_ok.fetch_add(1, Ordering::Relaxed);
                self.m.backup_bytes.store(d.bytes, Ordering::Relaxed);
                self.m.backup_last_ok.store(crate::backup::now_ms() as u64, Ordering::Relaxed);
                eprintln!("kurwa-server {}: backup {} ({} bytes, index {}, {} old removed) in {:.1} s", self.cfg.id, d.url, d.bytes, d.index, d.removed, t0.elapsed().as_secs_f64());
                crate::command::BackupRec { at: crate::backup::now_ms(), target: d.url, bytes: d.bytes, index: d.index, by: self.cfg.id, ok: true, error: None, last_ok_at: 0 }
            }
            Err(e) => {
                self.m.backups_failed.fetch_add(1, Ordering::Relaxed);
                eprintln!("kurwa-server {}: backup to {} failed: {e}", self.cfg.id, c.to);
                crate::command::BackupRec { at: crate::backup::now_ms(), target: c.to.to_string(), bytes: 0, index: 0, by: self.cfg.id, ok: false, error: Some(e.to_string()), last_ok_at: prev_ok }
            }
        };
        if self.node.sm.active_version() >= 3 {
            if let Err(e) = self.record_backup(&rec).await {
                eprintln!("kurwa-server {}: the backup record was not replicated: {e}", self.cfg.id);
            }
        }
        rec
    }

    /// Replicate the record of a backup (command version 3): proposed here on the leader, forwarded from a follower.
    async fn record_backup(&self, rec: &crate::command::BackupRec) -> Result<(), String> {
        if self.node.is_leader() {
            return self.node.propose(Op::BackupDone { rec: rec.clone() }, None).await.map(|_| ()).map_err(|e| e.to_string());
        }
        let body = json!({"m": "backupDone", "a": [rec]}).to_string();
        match self.forward(body.as_bytes()).await {
            Ok(s) if s.contains("\"ok\"") => Ok(()),
            Ok(s) => Err(s),
            Err(e) => Err(e.msg),
        }
    }

    /// `POST /backup-mark`: a backup taken outside the cluster's own schedule (a bundle a host copied away, encrypted,
    /// to its own backup storage) recorded as the cluster's last backup, replicated like a scheduled one, so that every
    /// replica reports it in `clusterStatus.lastBackup` and a client can require a recent one. `ok=1|0`, `target` (where
    /// it went, 1–512 characters), `at` (seconds or ms since the epoch; default now), `bytes`, `index` (default: the
    /// index this replica applied), `error` (a failed one). It counts for `--backup-to`'s schedule like any backup.
    async fn backup_mark(&self, q: &std::collections::HashMap<String, String>) -> (u16, String) {
        let ok = match q.get("ok").map(String::as_str) {
            Some("1") | Some("true") => true,
            Some("0") | Some("false") => false,
            _ => return (400, "ok=1 (it succeeded) or ok=0 (it failed)\n".into()),
        };
        let target = q.get("target").map(|t| t.trim().to_string()).unwrap_or_default();
        if target.is_empty() || target.len() > 512 || target.chars().any(char::is_control) {
            return (400, "target: where the backup went, 1 to 512 characters\n".into());
        }
        let now = crate::backup::now_ms();
        let at = match q.get("at").map(|x| x.parse::<i64>()) {
            None => now,
            // seconds or milliseconds since the epoch (below 1e11 it is seconds)
            Some(Ok(n)) if n > 0 => if n < 100_000_000_000 { n * 1000 } else { n },
            Some(_) => return (400, "at: seconds or milliseconds since the epoch\n".into()),
        };
        if at > now + 300_000 {
            return (400, "at is in the future\n".into());
        }
        let num = |k: &str| q.get(k).map(|x| x.parse::<u64>());
        let bytes = match num("bytes") { None => 0, Some(Ok(n)) => n, Some(Err(_)) => return (400, "bytes: a whole number\n".into()) };
        let index = match num("index") {
            None => self.node.sm.applied_index(),
            Some(Ok(n)) => n,
            Some(Err(_)) => return (400, "index: a whole number\n".into()),
        };
        let active = self.node.sm.active_version();
        if active < 3 {
            return (409, format!("a backup record needs command version 3 (active {active}): every replica must run a build with it, then `kurwa-server enable-version 3`\n"));
        }
        let error = if ok { None } else { Some(q.get("error").map(|e| e.chars().take(500).collect()).unwrap_or_else(|| "failed".to_string())) };
        let rec = crate::command::BackupRec { at, target, bytes, index, by: self.cfg.id, ok, error, last_ok_at: 0 };
        match self.record_backup(&rec).await {
            Ok(()) => {
                if ok {
                    self.m.backup_bytes.store(bytes, Ordering::Relaxed);
                }
                // answered as this replica applied it (from a follower, the leader committed it a moment earlier)
                let mine = |b: &crate::command::BackupRec| b.at == rec.at && b.target == rec.target && b.ok == rec.ok;
                let mut got = None;
                for _ in 0..100 {
                    if let Some(b) = self.node.sm.last_backup().filter(mine) {
                        got = Some(b);
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                match got {
                    Some(b) => (200, serde_json::to_string(&b).unwrap_or_default() + "\n"),
                    None => (503, "the backup record was committed but not yet applied on this replica; read clusterStatus\n".into()),
                }
            }
            Err(e) => (503, format!("the backup record was not replicated: {e}\n")),
        }
    }

    /// The change feed: `changes(since, { prefixes?, colls?, kinds?, limit?, waitMs? })` → `{ events, next, head }`
    /// or `{ events: [], next: since, truncated: oldest }` (see `feed`). Served from this replica's applied log;
    /// waits up to `waitMs` (at most 30 s) for the first event after `since`.
    async fn changes(&self, req: &api::Req, principal: &str) -> Result<String, ApiErr> {
        let a = &req.a;
        let since = a.first().and_then(Value::as_u64).unwrap_or(0);
        let o = a.get(1).cloned().unwrap_or(Value::Null);
        let f = crate::feed::Filter::from_json(&o);
        let limit = o.get("limit").and_then(Value::as_u64).unwrap_or(1000).clamp(1, 10_000) as usize;
        let wait = Duration::from_millis(o.get("waitMs").and_then(Value::as_u64).unwrap_or(0).min(30_000));
        let allowed: Vec<String> = match &self.acl {
            None => vec!["*".into()],
            Some(acl) => acl.prefixes(principal),
        };
        if allowed.is_empty() {
            self.m.denied.fetch_add(1, Ordering::Relaxed);
            return Err(ApiErr { code: "KURWA_DENIED", msg: format!("the change feed is not open to {}", if principal.is_empty() { "this connection" } else { principal }) });
        }
        if !crate::feed::filter_allowed(&allowed, &f) {
            self.m.denied.fetch_add(1, Ordering::Relaxed);
            return Err(ApiErr { code: "KURWA_DENIED", msg: "the filter names collections or keys outside what this connection may see".into() });
        }
        let mut rx = self.node.sm.sh.applied_tx.subscribe();
        self.feed_barrier(req.mode.unwrap_or(self.cfg.read_default), &mut rx).await?;
        let end = tokio::time::Instant::now() + wait;
        loop {
            let applied = *rx.borrow_and_update();
            let p = crate::feed::changes(&self.node.log, applied, since, &f, &|n| crate::feed::allowed(&allowed, n), limit).map_err(|e| ApiErr { code: "KURWA_STOPPED", msg: e.to_string() })?;
            if let Some(oldest) = p.truncated {
                return Ok(json!({"ok": {"events": [], "next": since, "head": applied, "truncated": oldest}}).to_string());
            }
            // nothing yet: wait for the next applied entry (or the end of the wait); entries without matching events
            // still move `next`, so a quiet filter does not rescan
            if p.events.is_empty() && tokio::time::Instant::now() < end && !self.stopping.load(Ordering::Relaxed) {
                if p.next > since {
                    return Ok(json!({"ok": {"events": [], "next": p.next, "head": applied}}).to_string());
                }
                if let Ok(Ok(())) = tokio::time::timeout_at(end, rx.changed()).await {
                    continue;
                }
                return Ok(json!({"ok": {"events": [], "next": since, "head": *rx.borrow()}}).to_string());
            }
            self.m.feed_events.fetch_add(p.events.len() as u64, Ordering::Relaxed);
            return Ok(json!({"ok": {"events": p.events, "next": p.next, "head": applied}}).to_string());
        }
    }

    /// A checkpoint with a key: the leader holds the key and puts its fingerprint into the command (it never
    /// proposes one with a key it does not have; a follower with another key stops at apply).
    fn sign_with_own_key(&self, op: &mut Op) -> Result<(), ApiErr> {
        match op {
            Op::Fenced { op, .. } => self.sign_with_own_key(op),
            Op::ChainCheckpoint { key: Some((id, fp)), .. } => {
                let k = self.node.tuning.ckpt_keys.as_ref().and_then(|ks| ks.get(id));
                match k {
                    Some(b) => {
                        *fp = crate::ckeys::fingerprint(&b);
                        Ok(())
                    }
                    None => Err(ApiErr::invalid(format!("checkpoint key {id:?} is not in the checkpoint key file of the leader (--checkpoint-keys)"))),
                }
            }
            _ => Ok(()),
        }
    }

    async fn read(&self, req: &api::Req, body: &[u8], forwarded: bool) -> Result<String, ApiErr> {
        let mode = req.mode.unwrap_or_else(|| api::default_mode(&req.m, self.cfg.read_default));
        let local = match mode {
            ReadMode::Stale(_) => self.node.read_barrier(mode).await.is_ok(),
            _ if self.node.is_leader() => {
                self.node.read_barrier(mode).await.map_err(cluster_err)?;
                true
            }
            _ => false,
        };
        if !local {
            if forwarded {
                return Err(ApiErr { code: "KURWA_NOT_LEADER", msg: "not the leader".into() });
            }
            return self.forward(body).await;
        }
        if matches!(mode, ReadMode::Stale(_)) {
            self.m.stale_served.fetch_add(1, Ordering::Relaxed);
        }
        if req.m == "digest" {
            let q = req.a.first().cloned().unwrap_or(Value::Null);
            let (d, applied) = self.node.sm.with_store(|s| (api::digest(s, &q), self.node.sm.sh.applied_index.load(Ordering::Relaxed))).map_err(|e| ApiErr { code: "KURWA_STOPPED", msg: e.to_string() })?;
            return Ok(format!("{{\"ok\":{}}}", json!({"digest": d?, "applied": applied})));
        }
        // reads of the state machine's own state first: they take its lock, which `with_store` holds
        if let Some(v) = self.extra(&req.m, &req.a) {
            return Ok(format!("{{\"ok\":{v}}}"));
        }
        let r = self.node.sm.with_store(|s| api::read(s, &req.m, &req.a, &|id| self.node.tuning.ckpt_keys.as_ref().and_then(|k| k.get(id)))).map_err(|e| ApiErr { code: "KURWA_STOPPED", msg: e.to_string() })??;
        match r {
            Some(v) => Ok(format!("{{\"ok\":{v}}}")),
            None => Err(ApiErr::invalid(format!("unknown method \"{}\"", req.m))),
        }
    }

    pub async fn peer_status(&self) -> PeerStatus {
        PeerStatus { status: self.node.status(), initialized: self.node.is_initialized().await, cmd_min: CMD_VERSION_MIN, cmd_max: CMD_VERSION_MAX }
    }

    async fn peer(&self, req: PeerReq) -> PeerResp {
        match req {
            PeerReq::Join { id, addr } => {
                if !self.node.is_leader() {
                    return PeerResp::NotLeader { leader: self.node.status().leader.and_then(|l| self.node.status().nodes.get(&l).map(|a| (l, a.clone()))) };
                }
                let st = self.node.status();
                if !self.base_sealed(&st) {
                    return PeerResp::Err("the cluster's initial state is not in a snapshot yet".into());
                }
                if st.voters.contains(&id) || st.learners.contains(&id) {
                    if st.nodes.get(&id) == Some(&addr) && st.learners.contains(&id) {
                        return PeerResp::Joined { cluster_id: self.node.sm.cluster_id() };
                    }
                    // a member asks to join with an empty log: its data is gone, and a reused id could vote twice
                    return PeerResp::Err(format!("node {id} is a member of this cluster but asks to join with no data: remove it first (kurwa-server remove {id})"));
                }
                match self.node.add_learner(id, &addr, false).await {
                    Ok(()) => PeerResp::Joined { cluster_id: self.node.sm.cluster_id() },
                    Err(e) => PeerResp::Err(e.to_string()),
                }
            }
            PeerReq::Status => PeerResp::Status(Box::new(self.peer_status().await)),
            PeerReq::Client(b) => PeerResp::Client(self.handle_client(&b, true).await.into_bytes()),
            other => handle_peer(&self.node.raft, other).await,
        }
    }

    // ---------------------------------------------------------------------------------------- listeners

    /// A new connection on the client or peer port: the TLS handshake and the certificate's names when TLS is on.
    /// Returns the stream and the principal (the first name of the client's certificate; empty without TLS).
    async fn accept(&self, s: TcpStream, port: Port) -> Option<(Stream, String)> {
        let _ = s.set_nodelay(true);
        let Some(t) = &self.tls else { return Some((Box::new(s), String::new())) };
        let from = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        match t.accept(s, port).await {
            Ok(x) => Some(x),
            Err(e) => {
                // the first refusals and then every 100th, not one line per scan
                let n = t.refused.load(Ordering::Relaxed);
                if n <= 5 || n % 100 == 0 {
                    eprintln!("kurwa-server {}: refused a {port:?} connection from {from}: {e} ({n} refused so far)", self.cfg.id);
                }
                None
            }
        }
    }

    async fn peer_conn(self: Arc<Self>, s: Stream) -> std::io::Result<()> {
        let (rd, mut wr) = tokio::io::split(s);
        let mut rd = BufReader::with_capacity(1 << 20, rd);
        while let Some((kind, id, body)) = wire::read(&mut rd).await? {
            match kind {
                wire::PEER_REQ => {
                    let resp = match postcard::from_bytes::<PeerReq>(&body) {
                        Ok(req) => self.peer(req).await,
                        Err(e) => PeerResp::Err(format!("a bad request: {e}")),
                    };
                    let b = postcard::to_stdvec(&resp).map_err(std::io::Error::other)?;
                    wire::write(&mut wr, wire::PEER_RESP, id, &b).await?;
                }
                wire::SNAP_BEGIN => {
                    let (vote, meta, size): (Vote, SnapshotMeta, u64) = postcard::from_bytes(&body).map_err(std::io::Error::other)?;
                    let n = self.seq.fetch_add(1, Ordering::Relaxed);
                    let path = self.cfg.dir.join("raft").join(format!("incoming-{n}.tmp"));
                    let mut f = tokio::fs::File::create(&path).await?;
                    let mut got = 0u64;
                    loop {
                        let Some((k, _, b)) = wire::read(&mut rd).await? else {
                            let _ = tokio::fs::remove_file(&path).await;
                            return Ok(());
                        };
                        match k {
                            wire::SNAP_CHUNK => {
                                f.write_all(&b).await?;
                                got += b.len() as u64;
                            }
                            wire::SNAP_END => break,
                            _ => return Err(std::io::Error::other("a snapshot stream with a foreign frame")),
                        }
                    }
                    f.sync_all().await?;
                    drop(f);
                    let resp = if got != size {
                        PeerResp::Err(format!("snapshot of {size} bytes cut at {got}"))
                    } else {
                        handle_snapshot(&self.node.raft, vote, meta, &path).await
                    };
                    let _ = tokio::fs::remove_file(&path).await;
                    let b = postcard::to_stdvec(&resp).map_err(std::io::Error::other)?;
                    wire::write(&mut wr, wire::PEER_RESP, id, &b).await?;
                }
                _ => return Err(std::io::Error::other(format!("frame kind {kind} on the peer port"))),
            }
        }
        Ok(())
    }

    async fn client_conn(self: Arc<Self>, s: Stream, principal: String) -> std::io::Result<()> {
        let (rd, mut wr) = tokio::io::split(s);
        let mut rd = BufReader::with_capacity(256 << 10, rd);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(u64, String)>(1024);
        let writer = tokio::spawn(async move {
            while let Some((id, out)) = rx.recv().await {
                if wire::write(&mut wr, wire::CLIENT_RESP, id, out.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let mut principal = principal;
        let mut authed = self.tokens.is_none();
        while let Some((kind, id, body)) = wire::read(&mut rd).await? {
            if kind != wire::CLIENT_REQ {
                break;
            }
            if !authed {
                // the first call must be `auth` with a token; anything else, or a wrong token, ends the connection
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let who = if v["m"] == "auth" { v["a"][0]["token"].as_str().and_then(|t| self.tokens.as_ref().and_then(|k| k.check(t))) } else { None };
                let out = match who {
                    Some(name) => {
                        authed = true;
                        principal = name;
                        json!({"ok": {"principal": principal}})
                    }
                    None => {
                        let n = self.m.denied.fetch_add(1, Ordering::Relaxed) + 1;
                        if n <= 5 || n % 100 == 0 {
                            let cert = if principal.is_empty() { String::new() } else { format!(" (certificate {principal})") };
                            eprintln!("kurwa-server {}: a client connection{cert} without a valid token ({n} so far)", self.cfg.id);
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let msg = if v["m"] == "auth" { "the token is not valid" } else { "this cluster needs a client token: call auth first" };
                        json!({"err": {"code": "KURWA_DENIED", "msg": msg}})
                    }
                };
                let _ = tx.send((id, out.to_string())).await;
                if !authed {
                    break;
                }
                continue;
            }
            let me = self.clone();
            let tx = tx.clone();
            let who = principal.clone();
            tokio::spawn(async move {
                // the change feed is served here (it needs the connection's principal), everything else by handle_client
                let feed = body.windows(9).any(|w| w == b"\"changes\"");
                let out = match feed.then(|| api::parse(&body)) {
                    Some(Ok(r)) if r.m == "changes" => me.changes(&r, &who).await.unwrap_or_else(|e| e.json()),
                    _ => me.handle_client(&body, false).await,
                };
                let _ = tx.send((id, out)).await;
            });
        }
        drop(tx);
        let _ = writer.await;
        Ok(())
    }

    fn ready(&self) -> (bool, String) {
        let st = self.node.status();
        if let Some(f) = st.fatal {
            return (false, format!("stopped: {f}"));
        }
        if st.leader.is_none() {
            return (false, "no leader".into());
        }
        if st.applied + 100 < st.committed {
            return (false, format!("applied {} of committed {}", st.applied, st.committed));
        }
        if !st.voters.contains(&self.node.id) && !st.learners.contains(&self.node.id) {
            return (false, "not a member yet".into());
        }
        if self.ready_ms.load(Ordering::Relaxed) == 0 {
            self.ready_peak.store(peak_rss(), Ordering::Relaxed);
            self.ready_ms.store(self.started.elapsed().as_millis().max(1) as u64, Ordering::Relaxed);
        }
        (true, "ready".into())
    }

    fn metrics_text(&self) -> String {
        let st = self.node.status();
        let mut o = String::new();
        let g = |o: &mut String, n: &str, v: f64| o.push_str(&format!("kurwa_{n} {v}\n"));
        g(&mut o, "raft_term", st.term as f64);
        g(&mut o, "raft_is_leader", (st.leader == Some(self.node.id)) as u8 as f64);
        g(&mut o, "raft_has_leader", st.leader.is_some() as u8 as f64);
        g(&mut o, "raft_last_log_index", st.last_log_index as f64);
        g(&mut o, "raft_committed_index", st.committed as f64);
        g(&mut o, "raft_applied_index", st.applied as f64);
        g(&mut o, "raft_snapshot_index", st.snapshot as f64);
        g(&mut o, "raft_purged_index", st.purged as f64);
        g(&mut o, "raft_voters", st.voters.len() as f64);
        g(&mut o, "raft_learners", st.learners.len() as f64);
        g(&mut o, "active_command_version", st.active_version as f64);
        for (id, m) in &st.replication {
            o.push_str(&format!("kurwa_raft_replication_lag{{peer=\"{id}\"}} {}\n", st.last_log_index.saturating_sub(*m)));
        }
        g(&mut o, "snapshots_built_total", self.node.sm.sh.built.load(Ordering::Relaxed) as f64);
        // what snapshot builds cost: the lock part stops reads and applies, the rest (packing, syncing) does not
        let sn = &self.node.sm.sh.snap;
        let sec = |a: &AtomicU64| a.load(Ordering::Relaxed) as f64 / 1e6;
        g(&mut o, "snapshot_build_last_seconds", sec(&sn.last_us));
        g(&mut o, "snapshot_build_seconds_total", sec(&sn.total_us));
        g(&mut o, "snapshot_lock_hold_last_seconds", sec(&sn.lock_last_us));
        g(&mut o, "snapshot_lock_hold_max_seconds", sec(&sn.lock_max_us));
        g(&mut o, "snapshot_compactions_total", sn.compactions.load(Ordering::Relaxed) as f64);
        g(&mut o, "snapshot_compaction_last_seconds", sec(&sn.compact_last_us));
        g(&mut o, "snapshot_compaction_max_seconds", sec(&sn.compact_max_us));
        g(&mut o, "snapshots_installed_total", self.node.sm.sh.installed.load(Ordering::Relaxed) as f64);
        g(&mut o, "forwarded_total", self.m.forwarded.load(Ordering::Relaxed) as f64);
        g(&mut o, "errors_total", self.m.errors.load(Ordering::Relaxed) as f64);
        g(&mut o, "stale_reads_total", self.m.stale_served.load(Ordering::Relaxed) as f64);
        g(&mut o, "uptime_seconds", self.started.elapsed().as_secs_f64());
        // resident memory of the process (Linux): /proc/self/statm, pages
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(rss) = statm.split_whitespace().nth(1).and_then(|x| x.parse::<f64>().ok()) {
                // SAFETY: sysconf has no preconditions
                let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as f64;
                g(&mut o, "process_resident_bytes", rss * page);
            }
        }
        g(&mut o, "process_peak_resident_bytes", peak_rss() as f64);
        // resident memory by kind: heap and other anonymous memory, and mapped files (the body segment, the model),
        // which the kernel can drop and read again
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for (key, name) in [("RssAnon:", "process_resident_anon_bytes"), ("RssFile:", "process_resident_file_bytes")] {
                if let Some(kb) = status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok()) {
                    g(&mut o, name, kb * 1024.0);
                }
            }
        }
        if let Some(k) = &self.node.tuning.ckpt_keys {
            g(&mut o, "checkpoint_keys", k.len() as f64);
        }
        g(&mut o, "backups_total", self.m.backups_ok.load(Ordering::Relaxed) as f64);
        g(&mut o, "backup_failures_total", self.m.backups_failed.load(Ordering::Relaxed) as f64);
        g(&mut o, "backup_last_bytes", self.m.backup_bytes.load(Ordering::Relaxed) as f64);
        g(&mut o, "backup_last_success_timestamp_seconds", self.m.backup_last_ok.load(Ordering::Relaxed) as f64 / 1000.0);
        if let Some(b) = self.node.sm.last_backup() {
            g(&mut o, "cluster_backup_last_ok", if b.ok { 1.0 } else { 0.0 });
            g(&mut o, "cluster_backup_last_success_timestamp_seconds", (if b.ok { b.at } else { b.last_ok_at }) as f64 / 1000.0);
        }
        g(&mut o, "feed_events_total", self.m.feed_events.load(Ordering::Relaxed) as f64);
        g(&mut o, "client_denied_total", self.m.denied.load(Ordering::Relaxed) as f64);
        if let Some(t) = &self.tls {
            g(&mut o, "tls_cert_expiry_seconds", t.expires_in() as f64);
            g(&mut o, "tls_reloads_total", t.reloads.load(Ordering::Relaxed) as f64);
            g(&mut o, "tls_refused_total", t.refused.load(Ordering::Relaxed) as f64);
        }
        // the size of the newest snapshot bundle: the data a reopen loads (the chart's sizing rule starts from it)
        if let Ok(Some((_, p))) = crate::sm::bundles(&self.cfg.dir.join("raft")).map(|v| v.into_iter().next()) {
            if let Ok(m) = std::fs::metadata(p) {
                g(&mut o, "snapshot_bytes", m.len() as f64);
            }
        }
        // the peak and the time until first ready: what the open and the catch-up needed
        g(&mut o, "ready_peak_resident_bytes", self.ready_peak.load(Ordering::Relaxed) as f64);
        g(&mut o, "ready_after_seconds", self.ready_ms.load(Ordering::Relaxed) as f64 / 1000.0);
        if let Ok(s) = self.node.sm.with_store(|s| s.stats()) {
            g(&mut o, "store_docs", s.docs as f64);
            g(&mut o, "store_chain_rows", s.chain_rows as f64);
            g(&mut o, "store_wal_bytes", s.wal_bytes as f64);
            g(&mut o, "store_cold_ram_bytes", s.cold_ram_bytes as f64);
            g(&mut o, "store_generation", s.generation as f64);
            g(&mut o, "store_lsn", s.lsn as f64);
        }
        self.m.writes.render("kurwa_request_seconds", "kind=\"write\",", &mut o);
        self.m.reads.render("kurwa_request_seconds", "kind=\"read\",", &mut o);
        o
    }

    async fn http(&self, method: &str, path: &str, q: &std::collections::HashMap<String, String>) -> (u16, String) {
        let num = |k: &str| q.get(k).and_then(|x| x.parse::<u64>().ok());
        match (method, path) {
            (_, "/live") => (200, "ok\n".into()),
            (_, "/ready") => {
                let (ok, why) = self.ready();
                (if ok { 200 } else { 503 }, why + "\n")
            }
            (_, "/metrics") => (200, self.metrics_text()),
            (_, "/status") => (200, serde_json::to_string_pretty(&self.peer_status().await).unwrap_or_default()),
            ("POST", "/snapshot") => match self.node.snapshot_now().await {
                Ok(()) => (200, "ok\n".into()),
                Err(e) => (500, e.to_string()),
            },
            ("POST", "/transfer-leader") => self.transfer_leader(num("to")).await,
            ("POST", "/prestop") => {
                // a pod about to stop hands its leadership on; it stays a member (a restart is not a scale-down)
                if self.node.is_leader() {
                    let r = self.transfer_leader(None).await;
                    let end = Instant::now() + Duration::from_secs(5);
                    while self.node.is_leader() && Instant::now() < end {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    return r;
                }
                (200, "not the leader\n".into())
            }
            ("POST", "/add-learner") => match (num("id"), q.get("addr")) {
                (Some(id), Some(a)) => self.admin(self.node.add_learner(id, a, false).await),
                _ => (400, "id and addr\n".into()),
            },
            ("POST", "/promote") => match num("id") {
                Some(id) => self.admin(self.node.promote(BTreeSet::from([id])).await),
                None => (400, "id\n".into()),
            },
            ("POST", "/remove") => match num("id") {
                Some(id) => self.admin(self.node.remove(BTreeSet::from([id]), false).await),
                None => (400, "id\n".into()),
            },
            ("POST", "/enable-version") => match num("v") {
                Some(v) => self.enable_version(v as u32).await,
                None => (400, "v\n".into()),
            },
            // a backup to the object storage now, on this replica (`--backup-to`), whatever the schedule
            ("POST", "/backup-now") => match self.cfg.backup.clone() {
                Some(c) => {
                    let r = self.backup_now(&c).await;
                    (if r.ok { 200 } else { 500 }, serde_json::to_string(&r).unwrap_or_default() + "\n")
                }
                None => (409, "no --backup-to\n".into()),
            },
            ("POST", "/backup-mark") => self.backup_mark(q).await,
            // a backup bundle into <dir>/backups/<name> (a name, not a path: the caller cannot pick where it writes)
            ("POST", "/backup") => match q.get("name").filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !n.starts_with('.')) {
                Some(name) => {
                    let sm = self.node.sm.clone();
                    let dir = self.cfg.dir.join("backups");
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        return (500, e.to_string());
                    }
                    let out = dir.join(name);
                    match tokio::task::spawn_blocking(move || sm.backup(&out)).await {
                        Ok(Ok(m)) => (200, serde_json::to_string(&json!({"applied": m.last_applied.map(|l| l.index), "cluster": m.cluster_id})).unwrap_or_default()),
                        Ok(Err(e)) => (500, e.to_string()),
                        Err(e) => (500, e.to_string()),
                    }
                }
                None => (400, "name: letters, digits, - _ .\n".into()),
            },
            _ => (404, "not found\n".into()),
        }
    }

    fn admin(&self, r: Result<(), ClusterError>) -> (u16, String) {
        match r {
            Ok(()) => (200, "ok\n".into()),
            Err(ClusterError::NotLeader { leader }) => (421, format!("not the leader; leader {leader:?}\n")),
            Err(e) => (500, format!("{e}\n")),
        }
    }

    async fn transfer_leader(&self, to: Option<u64>) -> (u16, String) {
        if !self.node.is_leader() {
            return (421, "not the leader\n".into());
        }
        let st = self.node.status();
        let to = to.or_else(|| {
            // the voter that has the most of the log
            st.replication.iter().filter(|(id, _)| **id != self.node.id && st.voters.contains(id)).max_by_key(|(_, m)| **m).map(|(id, _)| *id)
        });
        match to {
            Some(t) => match self.node.transfer_leader(t).await {
                Ok(()) => (200, format!("leadership to {t}\n")),
                Err(e) => (500, e.to_string()),
            },
            None => (409, "no other voter\n".into()),
        }
    }

    /// Raise the active command version once every voter applies it (ADR 0016 §4, version gates).
    async fn enable_version(&self, v: u32) -> (u16, String) {
        if !self.node.is_leader() {
            return (421, "not the leader\n".into());
        }
        if v > CMD_VERSION_MAX {
            return (409, format!("this leader applies up to version {CMD_VERSION_MAX}\n"));
        }
        let st = self.node.status();
        for id in &st.voters {
            if *id == self.node.id {
                continue;
            }
            let Some(addr) = st.nodes.get(id) else { return (409, format!("no address of voter {id}\n")) };
            match self.t.peer(addr, &PeerReq::Status, Duration::from_secs(2)).await {
                Ok(PeerResp::Status(p)) if p.cmd_max >= v => {}
                Ok(PeerResp::Status(p)) => return (409, format!("voter {id} applies up to version {}: upgrade it first\n", p.cmd_max)),
                _ => return (409, format!("voter {id} did not answer: every voter must report its versions\n")),
            }
        }
        match self.node.propose(Op::EnableVersion { v }, None).await {
            Ok(_) => (200, format!("command version {v} enabled\n")),
            Err(e) => (500, e.to_string()),
        }
    }

    async fn http_conn(self: Arc<Self>, s: TcpStream) -> std::io::Result<()> {
        let mut s = BufReader::new(s);
        let mut head = Vec::new();
        loop {
            let mut b = [0u8; 1024];
            let n = s.read(&mut b).await?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&b[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") || head.len() > 16 << 10 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&head);
        let line = text.lines().next().unwrap_or("");
        let mut it = line.split_whitespace();
        let method = it.next().unwrap_or("GET").to_string();
        let target = it.next().unwrap_or("/");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let q: std::collections::HashMap<String, String> = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), pct_decode(v))).collect();
        let authorized = match &self.cfg.admin_token {
            None => true,
            Some(t) => text.lines().any(|l| l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.trim() == format!("Bearer {t}"))),
        };
        let (code, body) = if method == "POST" && !authorized { (401, "an admin token is needed\n".to_string()) } else { self.http(&method, path, &q).await };
        let reason = match code {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            401 => "Unauthorized",
            409 => "Conflict",
            421 => "Misdirected Request",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let ctype = if path == "/metrics" { "text/plain; version=0.0.4" } else { "text/plain" };
        let resp = format!("HTTP/1.1 {code} {reason}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        s.get_mut().write_all(resp.as_bytes()).await?;
        Ok(())
    }

    // ---------------------------------------------------------------------------------------- formation

    /// A new replica: start the cluster (ordinal 0, no peer has one) or ask to join it as a learner.
    async fn form(self: Arc<Self>) {
        if self.node.is_initialized().await && !self.base_sealed(&self.node.status()) && self.node.wait_leader_ready(Duration::from_secs(30)).await.is_ok() {
            if let Err(e) = self.seal_base().await {
                eprintln!("kurwa-server {}: initial snapshot: {e}", self.cfg.id);
            }
        }
        loop {
            if self.stopping.load(Ordering::Relaxed) || self.node.is_initialized().await {
                return;
            }
            let mut contact = None;
            let mut answered = 0;
            let others: Vec<&String> = self.cfg.peers.iter().filter(|p| **p != self.cfg.advertise).collect();
            for p in &others {
                if let Ok(PeerResp::Status(s)) = self.t.peer(p, &PeerReq::Status, Duration::from_secs(1)).await {
                    answered += 1;
                    if s.initialized {
                        contact = Some(p.to_string());
                        break;
                    }
                }
            }
            match contact {
                // a new cluster only when every peer answered and none has one: a replica that lost its volume while
                // the others are unreachable must not start a second cluster
                None if self.cfg.bootstrap && answered == others.len() => {
                    let cid = if self.node.sm.cluster_id().is_empty() { new_cluster_id() } else { self.node.sm.cluster_id() };
                    match self.node.bootstrap(&self.cfg.advertise, &cid).await {
                        Ok(()) => {
                            eprintln!("kurwa-server {}: started cluster {cid}", self.cfg.id);
                            if let Err(e) = self.seal_base().await {
                                eprintln!("kurwa-server {}: initial snapshot: {e}", self.cfg.id);
                            }
                            return;
                        }
                        Err(e) => eprintln!("kurwa-server {}: bootstrap: {e}", self.cfg.id),
                    }
                }
                None => {}
                Some(mut addr) => {
                    for _ in 0..3 {
                        match self.t.peer(&addr, &PeerReq::Join { id: self.cfg.id, addr: self.cfg.advertise.clone() }, Duration::from_secs(5)).await {
                            Ok(PeerResp::Joined { cluster_id }) => {
                                let mine = self.node.sm.cluster_id();
                                if !mine.is_empty() && mine != cluster_id {
                                    eprintln!("kurwa-server {}: this replica belongs to cluster {mine}, the peers to {cluster_id}: refusing to join", self.cfg.id);
                                    std::process::exit(2);
                                }
                                let _ = self.node.sm.set_cluster_id(&cluster_id);
                                eprintln!("kurwa-server {}: joined cluster {cluster_id} as a learner", self.cfg.id);
                                break;
                            }
                            Ok(PeerResp::NotLeader { leader: Some((_, a)) }) => addr = a,
                            Ok(PeerResp::Err(e)) => {
                                eprintln!("kurwa-server {}: join refused, trying again: {e}", self.cfg.id);
                                break;
                            }
                            _ => break,
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// A cluster made by `init` starts from a base outside its log: replicas that join must get it in a snapshot,
    /// so the log before the first snapshot is purged before anyone joins.
    fn base_sealed(&self, st: &crate::consensus::Status) -> bool {
        let raft = self.cfg.dir.join("raft");
        !raft.join(crate::ops::BASE).exists() || raft.join("base.sealed").exists() || (st.snapshot > 0 && st.purged >= st.snapshot)
    }

    async fn seal_base(&self) -> Result<(), ClusterError> {
        if self.base_sealed(&self.node.status()) {
            return Ok(());
        }
        let at = self.node.status().applied;
        self.node.snapshot_now().await?;
        let end = Instant::now() + Duration::from_secs(300);
        while self.node.status().snapshot < at.max(1) {
            if Instant::now() > end {
                return Err(ClusterError::Unavailable("the initial snapshot took over 300 s".into()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = self.node.status().snapshot;
        self.node.purge_log(snap).await?;
        while self.node.status().purged < snap {
            if Instant::now() > end {
                return Err(ClusterError::Unavailable("the log before the initial snapshot was not purged".into()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = kurwa_core::log::write_atomic(&self.cfg.dir.join("raft").join("base.sealed"), snap.to_string().as_bytes());
        eprintln!("kurwa-server {}: initial state in snapshot {snap}; replicas may join", self.cfg.id);
        Ok(())
    }

    /// On the leader: learners with an id below `voters` become voters once they caught up.
    async fn controller(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if self.stopping.load(Ordering::Relaxed) {
                return;
            }
            if !self.node.is_leader() {
                continue;
            }
            let st = self.node.status();
            if self.cfg.auto_enable_version && st.active_version < CMD_VERSION_MAX && st.learners.is_empty() {
                let (code, msg) = self.enable_version(CMD_VERSION_MAX).await;
                if code == 200 {
                    eprintln!("kurwa-server {}: {}", self.cfg.id, msg.trim());
                }
            }
            let ready: BTreeSet<u64> = st.learners.iter().copied().filter(|id| *id < self.cfg.voters && st.replication.get(id).is_some_and(|m| m + 1000 >= st.committed)).collect();
            if !ready.is_empty() {
                match self.node.promote(ready.clone()).await {
                    Ok(()) => eprintln!("kurwa-server {}: promoted {ready:?} to voters", self.cfg.id),
                    Err(e) => eprintln!("kurwa-server {}: promote {ready:?}: {e}", self.cfg.id),
                }
            }
        }
    }

    /// Read the certificates again when their files change (a Secret volume is updated in place). New connections
    /// use the new ones; pooled peer connections are dropped so the next requests handshake with them too.
    async fn tls_watch(self: Arc<Self>) {
        let every = self.tls.as_ref().map_or(Duration::from_secs(10), |t| t.conf.reload);
        loop {
            tokio::time::sleep(every).await;
            if let Some(k) = &self.tokens {
                match k.reload() {
                    Ok(true) => eprintln!("kurwa-server {}: client tokens reloaded", self.cfg.id),
                    Ok(false) => {}
                    Err(e) => eprintln!("kurwa-server {}: client tokens not reloaded, the ones in use stay: {e}", self.cfg.id),
                }
            }
            if let Some(k) = &self.node.tuning.ckpt_keys {
                match k.reload() {
                    Ok(true) => eprintln!("kurwa-server {}: checkpoint keys reloaded ({} keys)", self.cfg.id, k.len()),
                    Ok(false) => {}
                    Err(e) => eprintln!("kurwa-server {}: checkpoint keys not reloaded, the ones in use stay: {e}", self.cfg.id),
                }
            }
            if let Some(k) = &self.acl {
                match k.reload() {
                    Ok(true) => eprintln!("kurwa-server {}: change feed permissions reloaded", self.cfg.id),
                    Ok(false) => {}
                    Err(e) => eprintln!("kurwa-server {}: change feed permissions not reloaded, the ones in use stay: {e}", self.cfg.id),
                }
            }
            let Some(t) = &self.tls else { continue };
            match t.reload() {
                Ok(true) => {
                    self.t.flush();
                    eprintln!("kurwa-server {}: TLS certificates reloaded (serial {}, {} days left)", self.cfg.id, t.serial(), t.expires_in() / 86400);
                }
                Ok(false) => {}
                Err(e) => eprintln!("kurwa-server {}: TLS certificates not reloaded, the ones in use stay: {e}", self.cfg.id),
            }
        }
    }

    /// A replica that stopped on a storage error serves nothing (it is unready): exit, so the container starts
    /// again and the replica opens from its disk, catching up from the leader.
    async fn fatal_watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Some(f) = self.node.status().fatal {
                eprintln!("kurwa-server {}: stopped on a storage error, exiting so the replica starts again from its disk: {f}", self.cfg.id);
                std::process::exit(70);
            }
        }
    }

    /// Bind the three ports and start serving (and forming the cluster) in the background.
    pub async fn serve(self: &Arc<Self>) -> std::io::Result<()> {
        let peer = TcpListener::bind(&self.cfg.listen_peer).await?;
        let client = TcpListener::bind(&self.cfg.listen_client).await?;
        let http = TcpListener::bind(&self.cfg.listen_http).await?;
        let me = self.clone();
        let mut tasks = self.tasks.lock().unwrap();
        tasks.push(tokio::spawn(async move {
            while let Ok((s, _)) = peer.accept().await {
                let c = me.clone();
                me.conn(tokio::spawn(async move {
                    if let Some((s, _)) = c.accept(s, Port::Peer).await {
                        let _ = c.peer_conn(s).await;
                    }
                }));
            }
        }));
        let me = self.clone();
        tasks.push(tokio::spawn(async move {
            while let Ok((s, _)) = client.accept().await {
                let c = me.clone();
                me.conn(tokio::spawn(async move {
                    if let Some((s, who)) = c.accept(s, Port::Client).await {
                        let _ = c.client_conn(s, who).await;
                    }
                }));
            }
        }));
        let me = self.clone();
        tasks.push(tokio::spawn(async move {
            while let Ok((s, _)) = http.accept().await {
                let c = me.clone();
                me.conn(tokio::spawn(async move { let _ = c.http_conn(s).await; }));
            }
        }));
        tasks.push(tokio::spawn(self.clone().form()));
        tasks.push(tokio::spawn(self.clone().controller()));
        if self.cfg.backup.is_some() {
            tasks.push(tokio::spawn(self.clone().backup_loop()));
        }
        if self.tls.is_some() || self.tokens.is_some() || self.node.tuning.ckpt_keys.is_some() || self.acl.is_some() {
            tasks.push(tokio::spawn(self.clone().tls_watch()));
        }
        if self.cfg.exit_on_fatal {
            tasks.push(tokio::spawn(self.clone().fatal_watch()));
        }
        Ok(())
    }

    fn conn(&self, h: tokio::task::JoinHandle<()>) {
        let mut c = self.conns.lock().unwrap();
        c.retain(|h| !h.is_finished());
        c.push(h);
    }

    /// Stop: a leader hands its leadership on first; listeners and connections close, the store closes.
    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        if self.node.is_leader() {
            let _ = self.transfer_leader(None).await;
            let end = Instant::now() + Duration::from_secs(3);
            while self.node.is_leader() && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        // abort the listeners and connections and wait until they are gone: the ports are free when stop returns
        let hs: Vec<_> = self.tasks.lock().unwrap().drain(..).chain(self.conns.lock().unwrap().drain(..)).collect();
        for h in &hs {
            h.abort();
        }
        for h in hs {
            let _ = h.await;
        }
        self.node.shutdown().await;
    }

    /// Serve until SIGTERM / SIGINT, then stop.
    pub async fn run(self: Arc<Self>) -> std::io::Result<()> {
        self.serve().await?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        self.stop().await;
        Ok(())
    }
}

/// A query value with its `%XX` escapes decoded (anything else as it is).
fn pct_decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(x) = u8::from_str_radix(&v[i + 1..i + 3], 16) {
                out.push(x);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
