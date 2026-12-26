//! `kurwa-server` over real TCP on localhost: three replicas form a cluster by themselves (ordinal 0 bootstraps,
//! the others join and are promoted), clients write through any replica (followers forward), reads in every mode,
//! leases with fences, fail-closed counters, a leader stop with failover, a follower that comes back after the log
//! it missed was purged (a snapshot streamed over TCP), and the HTTP endpoints.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kurwa_cluster::client::Client;
use kurwa_cluster::server::{Config, Srv};
use kurwa_cluster::{Consensus, ReadMode, Tuning};
use serde_json::{json, Value};

fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Ports {
    client: String,
    peer: String,
    http: String,
}

struct Cl {
    _tmp: tempfile::TempDir,
    dirs: Vec<PathBuf>,
    ports: Vec<Ports>,
    srv: Vec<Option<Arc<Srv>>>,
    init_from: Option<PathBuf>,
    tls: Option<kurwa_cluster::tls::TlsConf>,
    client_tokens: Option<PathBuf>,
    /// The checkpoint key file of each replica.
    ckpt: Vec<Option<PathBuf>>,
    auto_enable: bool,
    acl: Option<PathBuf>,
    backup: Option<kurwa_cluster::backup::BackupConf>,
    restore_s3: kurwa_cluster::backup::S3Conf,
    age_identity: Option<PathBuf>,
}

fn tuning() -> Tuning {
    Tuning { heartbeat_ms: 50, election_min_ms: 300, election_max_ms: 600, snapshot_every: 50, keep_after_snapshot: 20, write_timeout: Duration::from_secs(3), ..Default::default() }
}

impl Cl {
    fn cfg(&self, i: usize) -> Config {
        Config {
            id: i as u64,
            dir: self.dirs[i].clone(),
            advertise: self.ports[i].peer.clone(),
            listen_client: self.ports[i].client.clone(),
            listen_peer: self.ports[i].peer.clone(),
            listen_http: self.ports[i].http.clone(),
            peers: self.ports.iter().map(|p| p.peer.clone()).collect(),
            voters: self.ports.len() as u64,
            bootstrap: i == 0,
            read_default: ReadMode::Linearizable,
            tuning: tuning(),
            model: None,
            admin_token: None,
            init_from: if i == 0 { self.init_from.clone() } else { None },
            tls: self.tls.clone(),
            client_tokens: self.client_tokens.clone(),
            checkpoint_keys: self.ckpt.get(i).cloned().flatten(),
            feed_acl: self.acl.clone(),
            auto_enable_version: self.auto_enable,
            exit_on_fatal: false,
            backup: self.backup.clone(),
            restore_s3: self.restore_s3.clone(),
            age_identity: self.age_identity.clone(),
        }
    }

    async fn start(&mut self, i: usize) {
        let s = Srv::start(self.cfg(i)).await.unwrap();
        s.serve().await.unwrap();
        self.srv[i] = Some(s);
    }

    async fn stop(&mut self, i: usize) {
        if let Some(s) = self.srv[i].take() {
            s.stop().await;
        }
    }

    async fn new(n: usize) -> Cl {
        Cl::with_base(n, None).await
    }

    async fn with_base(n: usize, init_from: Option<PathBuf>) -> Cl {
        Cl::with(n, init_from, None, None).await
    }

    async fn with(n: usize, init_from: Option<PathBuf>, tls: Option<kurwa_cluster::tls::TlsConf>, client_tokens: Option<PathBuf>) -> Cl {
        let tmp = tempfile::Builder::new().prefix("kurwa-srv").tempdir().unwrap();
        let dirs = (0..n).map(|i| tmp.path().join(format!("r{i}"))).collect();
        let ports = (0..n).map(|_| Ports { client: format!("127.0.0.1:{}", port()), peer: format!("127.0.0.1:{}", port()), http: format!("127.0.0.1:{}", port()) }).collect();
        let mut cl = Cl { _tmp: tmp, dirs, ports, srv: (0..n).map(|_| None).collect(), init_from, tls, client_tokens, ckpt: vec![None; n], auto_enable: false, acl: None, backup: None, restore_s3: Default::default(), age_identity: None };
        // the joiners first: ordinal 0 waits until every peer answers before it starts a cluster
        for i in (0..n).rev() {
            cl.start(i).await;
        }
        cl.wait_voters(n).await;
        cl
    }

    async fn wait_voters(&self, n: usize) {
        for _ in 0..300 {
            let ok = self.srv.iter().flatten().all(|s| {
                let st = s.node.status();
                st.voters.len() == n && st.leader.is_some() && st.learners.is_empty()
            });
            if ok {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no cluster of {n} voters: {:?}", self.srv.iter().flatten().map(|s| s.node.status()).collect::<Vec<_>>());
    }

    fn leader(&self) -> usize {
        self.srv.iter().position(|s| s.as_ref().is_some_and(|s| s.node.is_leader())).expect("a leader")
    }

    fn client(&self, i: usize) -> Client {
        Client::new(vec![self.ports[i].client.clone()])
    }

    fn all_clients(&self) -> Client {
        Client::new(self.ports.iter().map(|p| p.client.clone()).collect())
    }

    async fn wait_applied(&self) {
        for _ in 0..200 {
            let st: Vec<_> = self.srv.iter().flatten().map(|s| s.node.status()).collect();
            let top = st.iter().map(|s| s.committed).max().unwrap_or(0);
            if st.iter().all(|s| s.applied >= top) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("replicas did not catch up");
    }

    fn dump(&self, i: usize) -> String {
        self.srv[i]
            .as_ref()
            .unwrap()
            .node
            .sm
            .with_store(|s| {
                let mut o = String::new();
                for c in ["notes", "bulk"] {
                    for id in s.ids(c) {
                        let d = s.get(c, id).unwrap();
                        o.push_str(&format!("{c} {id} v{} {}\n", d.version, String::from_utf8_lossy(&d.body)));
                    }
                }
                o.push_str(&format!("budget {} hits {}\n", s.counter_get("budget"), s.counter_get("hits")));
                let (n, h) = s.chain_last("audit").unwrap_or((0, [0; 32]));
                o.push_str(&format!("audit {n} {}\n", kurwa_core::chain::hex(&h)));
                o
            })
            .unwrap()
    }
}

async fn http(addr: &str, method: &str, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("{method} {path} HTTP/1.1\r\nhost: x\r\n\r\n").as_bytes()).await.unwrap();
    let mut b = String::new();
    s.read_to_string(&mut b).await.unwrap();
    let code = b.split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0);
    (code, b.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default())
}

fn rec(id: u64, body: &str) -> Value {
    json!({"id": id, "body": body, "fields": [{"name": "kind", "value": "note"}]})
}

macro_rules! step {
    ($($t:tt)*) => { eprintln!("[server test] {}", format!($($t)*)) };
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_servers_over_tcp() {
    tokio::time::timeout(Duration::from_secs(240), run()).await.expect("the test took over 240 s");
}

async fn run() {
    step!("forming");
    let mut cl = Cl::new(3).await;
    let l = cl.leader();
    let f = (l + 1) % 3;

    step!("writes via a follower");
    // writes through a follower are forwarded; reads see them on every replica
    let mut cf = cl.client(f);
    cf.call("put", json!(["notes", [rec(1, "one"), rec(2, "two")]]), None).await.unwrap();
    let g = cf.call("get", json!(["notes", 1]), None).await.unwrap();
    assert_eq!(g["body"], "one");
    assert_eq!(g["fields"][0]["value"], "note");
    assert_eq!(cf.call("count", json!(["notes"]), None).await.unwrap(), json!(2));
    assert!(cl.srv[f].as_ref().unwrap().m.forwarded.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    cl.wait_applied().await;
    let stale = cf.call("get", json!(["notes", 2]), Some("stale:2000")).await.unwrap();
    assert_eq!(stale["body"], "two");
    assert!(cl.srv[f].as_ref().unwrap().m.stale_served.load(std::sync::atomic::Ordering::Relaxed) >= 1);

    step!("counters");
    // a counter with a limit fails closed: the add that would pass it is refused as a whole
    let mut c = cl.all_clients();
    let r = c.call("counterAdd", json!([[{"name": "budget", "delta": 7, "limit": 10}]]), None).await.unwrap();
    assert_eq!(r, json!({"ok": true, "values": [7]}));
    let r = c.call("counterAdd", json!([[{"name": "budget", "delta": 7, "limit": 10}]]), None).await.unwrap();
    assert_eq!(r["ok"], false);
    assert_eq!(c.call("counterGet", json!(["budget"]), None).await.unwrap(), json!(7));

    step!("txn, chain, sets");
    // transactions with conditions, a chain, a key-set mark that answers "first time" once
    let t = c.call("txn", json!([[{"op": "put", "coll": "notes", "record": rec(3, "three")}, {"op": "counter", "counter": {"name": "hits", "delta": 1}}], [{"coll": "notes", "id": 3, "absent": true}]]), None).await.unwrap();
    assert_eq!(t["ok"], true);
    let t = c.call("txn", json!([[{"op": "put", "coll": "notes", "record": rec(3, "again")}], [{"coll": "notes", "id": 3, "absent": true}]]), None).await.unwrap();
    assert_eq!(t["ok"], false);
    assert_eq!(t["failed"]["kind"], "cond");
    let row = c.call("chainAppend", json!(["audit", {"actor": "a", "kind": "k", "data": "{\"n\":1}"}]), None).await.unwrap();
    assert_eq!(row["seq"], 1);
    assert_eq!(c.call("setMark", json!(["seen", "e1", {"ttlMs": 60000}]), None).await.unwrap(), json!(true));
    assert_eq!(c.call("setMark", json!(["seen", "e1", {"ttlMs": 60000}]), None).await.unwrap(), json!(false));

    step!("leases");
    // leases: one owner at a time, fences from the log; a write fenced by a stale fence is refused
    let a = c.call("leaseAcquire", json!(["job", "w1", 60000]), None).await.unwrap();
    assert_eq!(a["ok"], true);
    let fence = a["fence"].as_u64().unwrap();
    let b = c.call("leaseAcquire", json!(["job", "w2", 60000]), None).await.unwrap();
    assert_eq!(b["ok"], false);
    assert_eq!(b["owner"], "w1");
    assert_eq!(c.call("leaseRenew", json!(["job", "w1", fence, 60000]), None).await.unwrap()["ok"], true);
    c.call("fenced", json!([{"key": "job", "owner": "w1", "fence": fence}, "put", ["notes", [rec(4, "fenced")]]]), None).await.unwrap();
    let e = c.call("fenced", json!([{"key": "job", "owner": "w1", "fence": fence - 1}, "put", ["notes", [rec(5, "stale")]]]), None).await.unwrap_err();
    assert_eq!(e.code, "KURWA_FENCED");
    assert_eq!(c.call("lease", json!(["job"]), None).await.unwrap()["owner"], "w1");
    assert_eq!(c.call("leaseRelease", json!(["job", "w1", fence]), None).await.unwrap()["ok"], true);
    let a2 = c.call("leaseAcquire", json!(["job", "w2", 60000]), None).await.unwrap();
    assert!(a2["fence"].as_u64().unwrap() > fence);

    step!("errors");
    // errors come back with the codes of the embedded store
    let e = c.call("put", json!(["notes", [{"id": -1, "body": "x"}]]), None).await.unwrap_err();
    assert_eq!(e.code, "KURWA_INVALID");

    step!("http");
    // HTTP: live, ready, metrics, status
    let h = &cl.ports[f].http;
    assert_eq!(http(h, "GET", "/live").await.0, 200);
    assert_eq!(http(h, "GET", "/ready").await.0, 200);
    let (code, m) = http(h, "GET", "/metrics").await;
    assert_eq!(code, 200);
    assert!(m.contains("kurwa_raft_applied_index") && m.contains("kurwa_request_seconds_bucket"), "{m}");
    assert!(http(h, "GET", "/status").await.1.contains("\"voters\""));

    step!("follower down + snapshot install");
    // a follower stops; the log it misses is purged behind a snapshot; back, it installs the snapshot over TCP
    let down = (cl.leader() + 2) % 3;
    cl.stop(down).await;
    let mut c = cl.client(cl.leader());
    for i in 0..200u64 {
        c.call("put", json!(["bulk", [rec(i, &format!("b{i}"))]]), None).await.unwrap();
    }
    for _ in 0..100 {
        let st = cl.srv[cl.leader()].as_ref().unwrap().node.status();
        if st.purged > 50 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(cl.srv[cl.leader()].as_ref().unwrap().node.status().purged > 50, "the leader did not purge its log");
    cl.start(down).await;
    cl.wait_voters(3).await;
    cl.wait_applied().await;
    assert!(cl.srv[down].as_ref().unwrap().node.sm.sh.installed.load(std::sync::atomic::Ordering::Relaxed) >= 1, "no snapshot install");

    step!("leader stop + failover");
    // the leader stops (hands its leadership on): writes go on through the others, nothing acknowledged is lost
    let old = cl.leader();
    cl.stop(old).await;
    let mut c = cl.all_clients();
    for i in 200..230u64 {
        c.call("put", json!(["bulk", [rec(i, &format!("b{i}"))]]), None).await.unwrap();
    }
    c.call("chainAppend", json!(["audit", {"actor": "a", "kind": "k", "data": "{\"n\":2}"}]), None).await.unwrap();
    cl.start(old).await;
    cl.wait_voters(3).await;
    cl.wait_applied().await;
    let d0 = cl.dump(0);
    assert_eq!(d0, cl.dump(1));
    assert_eq!(d0, cl.dump(2));
    assert!(d0.contains("bulk 229 "), "{d0}");
    assert!(d0.contains("audit 2 "), "{d0}");
    for s in cl.srv.iter().flatten() {
        let v = s.node.sm.with_store(|s| s.chain_verify("audit").unwrap()).unwrap();
        assert!(v.ok);
    }

    step!("no quorum");
    // linearizable reads on a replica without a quorum fail rather than answer old data
    let l = cl.leader();
    let others: Vec<usize> = (0..3).filter(|i| *i != l).collect();
    for i in others {
        cl.stop(i).await;
    }
    let mut c = cl.client(l);
    c.retry_for = Duration::from_millis(500);
    let e = c.call("counterGet", json!(["budget"]), None).await.unwrap_err();
    assert!(matches!(e.code, "KURWA_UNAVAILABLE" | "KURWA_NOT_LEADER" | "KURWA_UNKNOWN"), "{e:?}");
    for i in 0..3 {
        cl.stop(i).await;
    }
}

/// An embedded store with records, a chain, counters, a sequence and a key set.
fn embedded(dir: &std::path::Path) -> (u64, [u8; 32]) {
    let mut s = kurwa_core::Store::open(dir, kurwa_core::Options::default()).unwrap();
    for i in 1..=50u64 {
        s.put("notes", i, kurwa_core::DocIn { body: format!("{{\"n\":{i}}}").into_bytes(), fields: vec![("kind".into(), kurwa_core::Val::Str("note".into()))], ..Default::default() }).unwrap();
    }
    let mut last = None;
    for i in 0..10 {
        last = Some(s.chain_append("audit", 1_700_000_000_000 + i, None, "op".into(), "k".into(), format!("{{\"i\":{i}}}")).unwrap());
    }
    s.counter_add(&[kurwa_core::CounterItem { name: "budget".into(), delta: 5, limit: Some(10), expires_at: None }]).unwrap();
    s.seq_next("ids", 7).unwrap();
    s.set_mark("seen", b"e1", 1, 0, 1).unwrap();
    s.close().unwrap();
    let r = last.unwrap();
    (r.seq, r.hash)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_init_backup_restore_force_new_membership_versions() {
    tokio::time::timeout(Duration::from_secs(300), ops()).await.expect("the test took over 300 s");
}

async fn ops() {
    let src = tempfile::Builder::new().prefix("kurwa-emb").tempdir().unwrap();
    let (seq, hash) = embedded(src.path());

    step!("init from an embedded store (--init-from on ordinal 0); the others join through the initial snapshot");
    let mut cl = Cl::with_base(3, Some(src.path().to_path_buf())).await;
    cl.wait_applied().await;
    let mut c = cl.all_clients();
    assert_eq!(c.call("count", json!(["notes"]), None).await.unwrap(), json!(50));
    assert_eq!(c.call("counterGet", json!(["budget"]), None).await.unwrap(), json!(5));
    assert_eq!(c.call("chainLast", json!(["audit"]), None).await.unwrap()["hash"], kurwa_core::chain::hex(&hash));
    assert_eq!(c.call("seqNext", json!(["ids"]), None).await.unwrap(), json!(8));
    assert_eq!(c.call("setMark", json!(["seen", "e1", {}]), None).await.unwrap(), json!(false));
    let row = c.call("chainAppend", json!(["audit", {"actor": "a", "kind": "k", "data": "{}"}]), None).await.unwrap();
    assert_eq!(row["seq"], json!(seq + 1));
    assert_eq!(row["prev"], kurwa_core::chain::hex(&hash));
    cl.wait_applied().await;
    for (i, srv) in cl.srv.iter().enumerate() {
        let st = srv.as_ref().unwrap().node.sm.with_store(|s| (s.count("notes"), s.chain_verify("audit").unwrap().ok, s.counter_get("budget"))).unwrap();
        assert_eq!(st, (50, true, 5), "replica {i}");
    }
    assert_eq!(cl.dump(0), cl.dump(1));
    assert_eq!(cl.dump(0), cl.dump(2));
    // the source was only read
    assert!(kurwa_core::Store::open(src.path(), kurwa_core::Options::default()).is_ok());
    // a replica directory is never replaced by init
    assert!(kurwa_cluster::ops::init(src.path(), &cl.dirs[1]).is_err());

    step!("membership: a fourth replica as a learner, promoted, removed");
    let h = cl.ports.iter().map(|p| p.http.clone()).collect::<Vec<_>>();
    let leader_http = h[cl.leader()].clone();
    let extra_dir = cl._tmp.path().join("r3");
    let extra = Ports { client: format!("127.0.0.1:{}", port()), peer: format!("127.0.0.1:{}", port()), http: format!("127.0.0.1:{}", port()) };
    let mut ecfg = cl.cfg(1);
    ecfg.id = 3;
    ecfg.dir = extra_dir;
    ecfg.advertise = extra.peer.clone();
    ecfg.listen_client = extra.client.clone();
    ecfg.listen_peer = extra.peer.clone();
    ecfg.listen_http = extra.http.clone();
    // not in --peers of anyone and not below --voters: it waits to be added
    ecfg.peers = vec![extra.peer.clone()];
    ecfg.bootstrap = false;
    let e = Srv::start(ecfg).await.unwrap();
    e.serve().await.unwrap();
    let (code, body) = http(&leader_http, "POST", &format!("/add-learner?id=3&addr={}", extra.peer)).await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http(&leader_http, "POST", "/promote?id=3").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(cl.srv[cl.leader()].as_ref().unwrap().node.status().voters.len(), 4);
    let (code, body) = http(&h[(cl.leader() + 1) % 3], "POST", "/remove?id=3").await;
    assert_eq!(code, 421, "a follower refuses admin changes: {body}");
    let (code, body) = http(&leader_http, "POST", "/remove?id=3").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(cl.srv[cl.leader()].as_ref().unwrap().node.status().voters.len(), 3);
    e.stop().await;

    step!("version gates");
    let (code, body) = http(&leader_http, "POST", "/enable-version?v=4").await;
    assert_eq!(code, 409, "{body}");
    let (code, body) = http(&leader_http, "POST", "/enable-version?v=2").await;
    assert_eq!(code, 200, "{body}");

    step!("backup from a follower, restore as a new cluster");
    let f = (cl.leader() + 1) % 3;
    let (code, body) = http(&h[f], "POST", "/backup?name=../evil").await;
    assert_eq!(code, 400, "{body}");
    let (code, body) = http(&h[f], "POST", "/backup?name=b1").await;
    assert_eq!(code, 200, "{body}");
    let bundle = cl.dirs[f].join("backups").join("b1");
    assert!(bundle.is_file());
    let mut r = Cl::with_base(1, Some(bundle.clone())).await;
    r.wait_applied().await;
    let restored = r.dump(0);
    assert!(restored.contains("audit 11 "), "{restored}");
    assert_eq!(restored.lines().filter(|l| l.starts_with("notes ")).count(), 50);
    let mut rc = r.client(0);
    assert_ne!(rc.call("clusterStatus", json!([]), None).await.unwrap()["cluster_id"], c.call("clusterStatus", json!([]), None).await.unwrap()["cluster_id"]);
    r.stop(0).await;

    step!("force-new: the quorum is gone; a new cluster from the last state of one replica");
    for i in 0..10u64 {
        c.call("put", json!(["notes", [rec(100 + i, "late")]]), None).await.unwrap();
    }
    cl.wait_applied().await;
    let before = cl.dump(1);
    for i in 0..3 {
        cl.stop(i).await;
    }
    let fresh = cl._tmp.path().join("fresh");
    let (m, i) = kurwa_cluster::ops::force_new(&cl.dirs[1], 1, &fresh).await.unwrap();
    assert!(m.last_applied.is_some());
    assert_eq!(i.docs, 60);
    let mut n = Cl::with_base(1, None).await;
    n.stop(0).await;
    std::fs::remove_dir_all(&n.dirs[0]).unwrap();
    std::fs::rename(&fresh, &n.dirs[0]).unwrap();
    n.start(0).await;
    n.wait_voters(1).await;
    n.wait_applied().await;
    assert_eq!(n.dump(0), before);
    n.stop(0).await;
}

/// ADR 0016 §13 (reopen): a replica snapshots by the size of its log as well as by entry count, so what a restart
/// applies again in one batch stays bounded; the store reopens from the snapshot (mapped and released as it is
/// read) with the same data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshots_by_log_size_and_reopen() {
    tokio::time::timeout(Duration::from_secs(240), async {
        let tmp = tempfile::Builder::new().prefix("kurwa-srv").tempdir().unwrap();
        let p = Ports { client: format!("127.0.0.1:{}", port()), peer: format!("127.0.0.1:{}", port()), http: format!("127.0.0.1:{}", port()) };
        let cfg = Config {
            id: 0,
            dir: tmp.path().join("r0"),
            advertise: p.peer.clone(),
            listen_client: p.client.clone(),
            listen_peer: p.peer.clone(),
            listen_http: p.http.clone(),
            peers: vec![p.peer.clone()],
            voters: 1,
            bootstrap: true,
            read_default: ReadMode::Linearizable,
            // by entries only after 1 000 000: every snapshot here comes from the size rule
            tuning: Tuning { snapshot_every: 1_000_000, snapshot_bytes: 256 << 10, ..tuning() },
            model: None,
            admin_token: None,
            init_from: None,
            tls: None,
            client_tokens: None,
            checkpoint_keys: None,
            feed_acl: None,
            auto_enable_version: false,
            exit_on_fatal: false,
            backup: None,
            restore_s3: Default::default(),
            age_identity: None,
        };
        let s = Srv::start(cfg.clone()).await.unwrap();
        s.serve().await.unwrap();
        let mut c = Client::new(vec![p.client.clone()]);
        let pad = "y".repeat(2000);
        for b in 0..40u64 {
            let recs: Vec<Value> = (0..20).map(|i| json!({"id": b * 20 + i, "body": format!("{{\"n\":{},\"p\":\"{pad}\"}}", b * 20 + i), "text": [{"weight": 1.0, "text": format!("note number {} about disks", b * 20 + i)}]})).collect();
            c.call("put", json!(["bulk", recs]), None).await.unwrap();
        }
        let mut snap = 0;
        for _ in 0..100 {
            snap = s.node.status().snapshot;
            if snap > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(snap > 0, "no snapshot by size: {:?}", s.node.status());
        assert!(s.node.log.bytes_after(snap) <= 2 * (256 << 10) + (1 << 20), "the log after the snapshot is still large");
        let before = s.node.sm.with_store(|st| (st.count("bulk"), st.get("bulk", 777).map(|d| d.body))).unwrap();
        s.stop().await;
        let s = Srv::start(cfg).await.unwrap();
        s.serve().await.unwrap();
        for _ in 0..100 {
            if s.node.status().applied >= snap && s.node.is_leader() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let after = s.node.sm.with_store(|st| (st.count("bulk"), st.get("bulk", 777).map(|d| d.body))).unwrap();
        assert_eq!(before, after);
        assert_eq!(after.0, 800);
        let hits = c.call("search", json!(["bulk", {"text": "number 777", "limit": 3}]), None).await.unwrap();
        assert!(hits.to_string().contains("777"), "{hits}");
        s.stop().await;
    })
    .await
    .unwrap();
}

// ------------------------------------------------------------------------------------------------ mutual TLS

fn tls_client(addrs: Vec<String>, dir: &std::path::Path, token: Option<&str>) -> Client {
    let t = kurwa_cluster::tls::Tls::open(kurwa_cluster::tls::TlsConf { dir: dir.to_path_buf(), allow_clients: vec![], allow_peers: vec![], reload: Duration::from_secs(1) }).unwrap();
    let mut c = Client::with_tls(addrs, Some(t));
    c.token = token.map(str::to_string);
    c.retry_for = Duration::from_secs(3);
    c
}

fn plan(clients: &[&str], renew_days: i64) -> kurwa_cluster::certs::Plan {
    kurwa_cluster::certs::Plan {
        release: "kc".into(),
        server_names: vec!["localhost".into(), "127.0.0.1".into()],
        clients: clients.iter().map(|c| c.to_string()).collect(),
        days: 90,
        renew_days,
        ca_days: 3650,
        ca_renew_days: 365,
        promote_after: 0,
        labels: json!({}),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mutual_tls_tokens_and_rotation() {
    let certs = tempfile::Builder::new().prefix("kurwa-certs").tempdir().unwrap();
    let sink = kurwa_cluster::certs::Sink::Dir(certs.path().to_path_buf());
    let log = kurwa_cluster::certs::run(&sink, &plan(&["app", "other"], 30)).await.unwrap();
    eprintln!("[tls test] {log:?}");
    assert_eq!(log.len(), 4, "a CA, the replicas' certificate and two client certificates");
    let again = kurwa_cluster::certs::run(&sink, &plan(&["app", "other"], 30)).await.unwrap();
    assert_eq!(again, vec!["all certificates current".to_string()], "a second run changes nothing");
    let tokens = certs.path().join("tokens");
    std::fs::write(&tokens, "# name token\napp 0123456789abcdef-app\n").unwrap();
    let conf = kurwa_cluster::tls::TlsConf { dir: certs.path().join("kc-tls"), allow_clients: vec!["app".into()], allow_peers: vec!["localhost".into()], reload: Duration::from_secs(1) };
    let cl = Cl::with(3, None, Some(conf), Some(tokens.clone())).await;
    eprintln!("[tls test] three replicas formed over mutual TLS");
    let addrs: Vec<String> = cl.ports.iter().map(|p| p.client.clone()).collect();
    let app = certs.path().join("kc-client-app");

    let mut c = tls_client(addrs.clone(), &app, Some("0123456789abcdef-app"));
    c.call("put", json!(["notes", [rec(1, "over tls")]]), None).await.unwrap();
    assert_eq!(c.call("get", json!(["notes", 1]), Some("linearizable")).await.unwrap()["body"], json!("over tls"));
    assert_eq!(c.call("auth", json!([{"token": "0123456789abcdef-app"}]), None).await.unwrap()["principal"], Value::Null, "auth again on an authenticated connection: answered"); // gitleaks:allow (test fixture)

    // refused: no TLS; a certificate of the CA whose name is not let in; no token; a wrong token; another CA
    let mut plain = Client::new(addrs.clone());
    plain.retry_for = Duration::from_secs(2);
    assert!(plain.call("stats", json!([]), Some("stale:60000")).await.is_err(), "a plain client");
    let mut other = tls_client(addrs.clone(), &certs.path().join("kc-client-other"), Some("0123456789abcdef-app"));
    assert!(other.call("stats", json!([]), Some("stale:60000")).await.is_err(), "a certificate not let in");
    let mut notoken = tls_client(addrs.clone(), &app, None);
    assert_eq!(notoken.call("stats", json!([]), Some("stale:60000")).await.unwrap_err().code, "KURWA_DENIED");
    let mut wrong = tls_client(addrs.clone(), &app, Some("0123456789abcdef-bad"));
    assert_eq!(wrong.call("stats", json!([]), Some("stale:60000")).await.unwrap_err().code, "KURWA_DENIED");
    let foreign = tempfile::Builder::new().prefix("kurwa-certs2").tempdir().unwrap();
    kurwa_cluster::certs::run(&kurwa_cluster::certs::Sink::Dir(foreign.path().to_path_buf()), &plan(&["app"], 30)).await.unwrap();
    let mut alien = tls_client(addrs.clone(), &foreign.path().join("kc-client-app"), Some("0123456789abcdef-app"));
    assert!(alien.call("stats", json!([]), Some("stale:60000")).await.is_err(), "a certificate of another CA");
    let refused: u64 = cl.srv.iter().flatten().map(|s| s.tls.as_ref().unwrap().refused.load(std::sync::atomic::Ordering::Relaxed)).sum();
    assert!(refused >= 3, "refused handshakes counted: {refused}");

    // rotation: everything issued again (renew window over the whole validity); the replicas reload, the open
    // connection keeps working, new connections use the new certificates; the cluster keeps writing meanwhile
    let serial = cl.srv[0].as_ref().unwrap().tls.as_ref().unwrap().serial();
    let log = kurwa_cluster::certs::run(&sink, &plan(&["app", "other"], 365)).await.unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    for _ in 0..100 {
        if cl.srv.iter().flatten().all(|s| s.tls.as_ref().unwrap().serial() != serial) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cl.srv.iter().flatten().all(|s| s.tls.as_ref().unwrap().serial() != serial), "every replica reloaded");
    for i in 2..40u64 {
        c.call("put", json!(["notes", [rec(i, &format!("after rotation {i}"))]]), None).await.unwrap();
    }
    let mut fresh = tls_client(addrs.clone(), &app, Some("0123456789abcdef-app"));
    assert_eq!(fresh.call("count", json!(["notes"]), Some("linearizable")).await.unwrap(), json!(39));
    // the old client certificate is still from the same CA: let in until it expires (no revocation list)
    // a token added to the file works without a restart
    std::fs::write(&tokens, "app 0123456789abcdef-app\nother 0123456789abcdef-two\n").unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let mut second = tls_client(addrs.clone(), &app, Some("0123456789abcdef-two"));
    assert_eq!(second.call("count", json!(["notes"]), Some("linearizable")).await.unwrap(), json!(39));
    cl.wait_applied().await;
    let d0 = cl.dump(0);
    assert_eq!(d0, cl.dump(1));
    assert_eq!(d0, cl.dump(2));
    let mut cl = cl;
    for i in 0..3 {
        cl.stop(i).await;
    }
}

// ------------------------------------------------------------------------------------- key sets, checkpoints

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sets_and_checkpoints_over_the_network() {
    let keys = tempfile::Builder::new().prefix("kurwa-ckeys").tempdir().unwrap();
    let good = keys.path().join("good");
    let other = keys.path().join("other");
    // base64 of 32 bytes; the same key id with another key in `other`
    std::fs::write(&good, "# keyId base64\nk1 AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\n").unwrap();
    std::fs::write(&other, "k1 /////////////////////////////////////////w==\n").unwrap();
    let mut cl = Cl::with(3, None, None, None).await;
    let mut c = cl.all_clients();

    // command version 1 is active: the new commands are refused before they are proposed
    let e = c.call("setDrop", json!(["seen"]), None).await.unwrap_err();
    assert_eq!(e.code, "KURWA_VERSION", "{}", e.msg);

    // restart every replica with the key file and automatic version enabling
    for i in 0..3 {
        cl.ckpt[i] = Some(good.clone());
    }
    cl.auto_enable = true;
    for i in 0..3 {
        cl.stop(i).await;
        cl.start(i).await;
        cl.wait_voters(3).await;
    }
    for _ in 0..100 {
        if cl.srv.iter().flatten().all(|s| s.node.status().active_version == kurwa_cluster::command::CMD_VERSION_MAX) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cl.srv.iter().flatten().all(|s| s.node.status().active_version == kurwa_cluster::command::CMD_VERSION_MAX), "the newest version enabled by the leader");

    // key sets
    c.call("setPut", json!(["seen", [{"key": "a", "at": 1, "exp": 0}, {"key": "b", "at": 2, "exp": 0, "val": "x"}]]), None).await.unwrap();
    let scan = c.call("setScan", json!(["seen"]), Some("linearizable")).await.unwrap();
    assert_eq!(scan.as_array().unwrap().len(), 2);
    assert!(scan.as_array().unwrap().iter().any(|e| e["val"] == "x" && e["hash"].as_str().unwrap().len() == 32));
    c.call("setDrop", json!(["seen"]), None).await.unwrap();
    assert_eq!(c.call("setCount", json!(["seen"]), Some("linearizable")).await.unwrap(), json!(0));

    // chain checkpoints, signed with the replicas' key
    for i in 0..10 {
        c.call("chainAppend", json!(["audit", {"actor": "t", "kind": "k", "data": format!("{{\"i\":{i}}}")}]), None).await.unwrap();
    }
    let e = c.call("chainCheckpoint", json!(["audit", 4, {"keyId": "k1", "key": "AAAA"}]), None).await.unwrap_err();
    assert_eq!(e.code, "KURWA_INVALID", "a key from the client is refused");
    let e = c.call("chainCheckpoint", json!(["audit", 4, {"keyId": "nope"}]), None).await.unwrap_err();
    assert_eq!(e.code, "KURWA_INVALID", "a key id the leader does not hold: {}", e.msg);
    let ck = c.call("chainCheckpoint", json!(["audit", 4, {"keyId": "k1", "archive": true}]), None).await.unwrap();
    assert_eq!(ck["seq"], json!(4));
    assert_eq!(ck["keyId"], json!("k1"));
    assert_ne!(ck["sig"], json!("0".repeat(64)), "signed");
    let list = c.call("chainCheckpoints", json!(["audit"]), Some("linearizable")).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0], ck);
    assert_eq!(c.call("chainFirst", json!(["audit"]), Some("linearizable")).await.unwrap(), json!(5));
    let v = c.call("chainVerify", json!(["audit"]), Some("linearizable")).await.unwrap();
    assert_eq!(v["ok"], json!(true), "{v}");
    assert_eq!(v["checkpoints"], json!(1));
    cl.wait_applied().await;
    let sig = |cl: &Cl, i: usize| cl.srv[i].as_ref().unwrap().node.sm.with_store(|s| s.chain_checkpoints("audit").unwrap()).unwrap();
    assert_eq!(sig(&cl, 0), sig(&cl, 1));
    assert_eq!(sig(&cl, 0), sig(&cl, 2), "every replica made the same signed checkpoint");

    // a follower with another key for k1 stops instead of signing another checkpoint: on restart it applies the
    // signed checkpoint of its log again and refuses (fail closed); the others go on
    let f = (cl.leader() + 1) % 3;
    cl.ckpt[f] = Some(other.clone());
    cl.stop(f).await;
    let e = match Srv::start(cl.cfg(f)).await {
        Ok(s) => {
            // the checkpoint was already in its snapshot: it stops at the next signed one instead
            s.serve().await.unwrap();
            cl.srv[f] = Some(s);
            c.call("chainCheckpoint", json!(["audit", 8, {"keyId": "k1"}]), None).await.unwrap();
            let mut fatal = None;
            for _ in 0..100 {
                fatal = cl.srv[f].as_ref().unwrap().node.status().fatal;
                if fatal.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            cl.stop(f).await;
            fatal.expect("the follower with another key stopped")
        }
        Err(e) => {
            c.call("chainCheckpoint", json!(["audit", 8, {"keyId": "k1"}]), None).await.unwrap();
            e.to_string()
        }
    };
    assert!(e.contains("differs from the leader"), "{e}");
    let others: Vec<usize> = (0..3).filter(|i| *i != f).collect();
    cl.wait_applied().await;
    assert_eq!(sig(&cl, others[0]), sig(&cl, others[1]));
    assert_eq!(sig(&cl, others[0]).len(), 2);
    // fixed key file, restart: the replica applies the checkpoint like the others
    cl.ckpt[f] = Some(good.clone());
    cl.start(f).await;
    cl.wait_voters(3).await;
    cl.wait_applied().await;
    assert_eq!(sig(&cl, f), sig(&cl, others[0]));
    for i in 0..3 {
        cl.stop(i).await;
    }
}

// ------------------------------------------------------------------------------------------------ change feed

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_feed_over_the_network() {
    let files = tempfile::Builder::new().prefix("kurwa-feed").tempdir().unwrap();
    let tokens = files.path().join("tokens");
    std::fs::write(&tokens, "app tok-app-0123456789abcd\naudit tok-aud-0123456789abcd\nnobody tok-nob-0123456789abcd\n").unwrap();
    let acl = files.path().join("acl");
    std::fs::write(&acl, "app *\naudit audit,rec.\n").unwrap();
    let tmp = Cl::new(3).await;
    // the same ports and directories, restarted with tokens and permissions
    let mut cl = tmp;
    cl.client_tokens = Some(tokens.clone());
    cl.acl = Some(acl.clone());
    for i in 0..3 {
        cl.stop(i).await;
        cl.start(i).await;
    }
    cl.wait_voters(3).await;
    let addrs: Vec<String> = cl.ports.iter().map(|p| p.client.clone()).collect();
    let tok = |addrs: Vec<String>, t: &str| {
        let mut c = Client::new(addrs);
        c.token = Some(t.to_string());
        c
    };
    let mut c = tok(addrs.clone(), "tok-app-0123456789abcd");
    let head0 = c.call("changes", json!([0, {"limit": 1}]), None).await.unwrap()["head"].as_u64().unwrap();

    c.call("put", json!(["notes", [rec(1, "secret body one"), rec(2, "two")]]), None).await.unwrap();
    c.call("counterAdd", json!([[{"name": "budget", "delta": 5}]]), None).await.unwrap();
    c.call("chainAppend", json!(["audit", {"actor": "a", "kind": "k", "data": "{\"secret\":1}"}]), None).await.unwrap();
    c.call("setMark", json!(["seen", "secret-key", {}]), None).await.unwrap();
    c.call("delete", json!(["notes", 2]), None).await.unwrap();
    c.call("put", json!(["rec.facts", [rec(7, "fact")]]), None).await.unwrap();

    let p = c.call("changes", json!([head0, {}]), None).await.unwrap();
    let evs = p["events"].as_array().unwrap().clone();
    let kinds: Vec<(String, String)> = evs.iter().map(|e| (e["kind"].as_str().unwrap().to_string(), e["name"].as_str().unwrap().to_string())).collect();
    let want: Vec<(String, String)> = [("put", "notes"), ("put", "notes"), ("counter", "budget"), ("chain", "audit"), ("set", "seen"), ("delete", "notes"), ("put", "rec.facts")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    assert_eq!(kinds, want, "{p}");
    let text = p.to_string();
    assert!(!text.contains("secret"), "no bodies, data or set keys in the feed: {text}");
    let pos: Vec<u64> = evs.iter().map(|e| e["pos"].as_u64().unwrap()).collect();
    assert!(pos.windows(2).all(|w| w[0] <= w[1]) && pos[0] > head0);
    let next = p["next"].as_u64().unwrap();
    assert_eq!(next, *pos.last().unwrap());

    // resumable on any replica, with the same positions; filters
    let f = (cl.leader() + 1) % 3;
    cl.wait_applied().await;
    let mut cf = tok(vec![cl.ports[f].client.clone()], "tok-app-0123456789abcd");
    let pf = cf.call("changes", json!([head0, {}]), None).await.unwrap();
    assert_eq!(pf["events"], p["events"], "a follower gives the same events");
    let only = c.call("changes", json!([head0, {"colls": ["notes"], "kinds": ["delete"]}]), None).await.unwrap();
    assert_eq!(only["events"].as_array().unwrap().len(), 1);
    assert_eq!(only["events"][0]["id"], json!(2));
    let resumed = c.call("changes", json!([next, {}]), None).await.unwrap();
    assert_eq!(resumed["events"], json!([]));

    // long poll: wakes on the next write
    let mut w = tok(addrs.clone(), "tok-app-0123456789abcd");
    let t0 = std::time::Instant::now();
    let h = tokio::spawn(async move { w.call("changes", json!([next, {"waitMs": 8000, "colls": ["notes"]}]), None).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.call("put", json!(["notes", [rec(9, "nine")]]), None).await.unwrap();
    let woke = h.await.unwrap();
    assert_eq!(woke["events"][0]["id"], json!(9), "{woke}");
    assert!(t0.elapsed() < Duration::from_secs(4), "woken by the write, not by the end of the wait");

    // permissions: `audit` sees only audit* and rec.*; naming another prefix is refused; `nobody` sees nothing
    let mut a = tok(addrs.clone(), "tok-aud-0123456789abcd");
    let pa = a.call("changes", json!([head0, {}]), None).await.unwrap();
    let names: Vec<&str> = pa["events"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["audit", "rec.facts"]);
    assert_eq!(a.call("changes", json!([head0, {"colls": ["notes"]}]), None).await.unwrap_err().code, "KURWA_DENIED");
    let mut n = tok(addrs.clone(), "tok-nob-0123456789abcd");
    assert_eq!(n.call("changes", json!([head0, {}]), None).await.unwrap_err().code, "KURWA_DENIED");

    // a position the log no longer holds: `truncated`, never a silent gap
    for b in 0..12u64 {
        let recs: Vec<Value> = (0..5).map(|i| rec(100 + b * 5 + i, "bulk")).collect();
        for r in recs {
            c.call("put", json!(["bulk", [r]]), None).await.unwrap();
        }
    }
    let mut tr = Value::Null;
    for _ in 0..50 {
        tr = c.call("changes", json!([head0, {}]), None).await.unwrap();
        if tr.get("truncated").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let oldest = tr["truncated"].as_u64().expect("truncated after the log was purged");
    assert!(oldest > head0);
    let after = c.call("changes", json!([oldest, {}]), None).await.unwrap();
    assert!(after.get("truncated").is_none() && !after["events"].as_array().unwrap().is_empty(), "{after}");
    for i in 0..3 {
        cl.stop(i).await;
    }
}

// ------------------------------------------------------------------------------------------------ backups

/// Against S3-compatible storage: `KURWA_TEST_S3_ENDPOINT` (e.g. a MinIO), `KURWA_TEST_S3_BUCKET` (it exists),
/// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`. Skipped without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backups_to_s3_and_restore() {
    let (Ok(endpoint), Ok(bucket)) = (std::env::var("KURWA_TEST_S3_ENDPOINT"), std::env::var("KURWA_TEST_S3_BUCKET")) else {
        eprintln!("skipped: KURWA_TEST_S3_ENDPOINT / KURWA_TEST_S3_BUCKET not set");
        return;
    };
    use age::secrecy::ExposeSecret;
    use kurwa_cluster::backup::{BackupConf, S3Conf, S3Url, S3};
    let files = tempfile::tempdir().unwrap();
    let id = age::x25519::Identity::generate();
    std::fs::write(files.path().join("identity"), format!("{}\n", id.to_string().expose_secret())).unwrap();
    std::fs::write(files.path().join("recipients"), format!("# backups\n{}\n", id.to_public())).unwrap();
    let prefix = format!("t{}", kurwa_cluster::backup::now_ms());
    let s3c = S3Conf { endpoint: endpoint.clone(), path_style: true, part_bytes: 5 << 20, ..Default::default() };
    let conf = BackupConf { to: S3Url::parse(&format!("s3://{bucket}/{prefix}")).unwrap(), s3: s3c.clone(), recipients: files.path().join("recipients"), every: Duration::from_secs(2), keep: 2, keep_daily: 0, keep_weekly: 0 };

    let mut cl = Cl::new(3).await;
    let mut c = cl.all_clients();
    for i in 0..300u64 {
        // ~8 MB of bodies: the upload goes in parts of 5 MiB
        let body: String = (0..28_000).map(|j| char::from(b'a' + ((i * 7 + j) % 26) as u8)).collect();
        c.call("put", json!(["notes", [rec(i, &body)]]), None).await.unwrap();
    }
    c.call("chainAppend", json!(["audit", {"actor": "a", "kind": "k", "data": "{}"}]), None).await.unwrap();
    cl.auto_enable = true;
    cl.backup = Some(conf.clone());
    for i in 0..3 {
        cl.stop(i).await;
        cl.start(i).await;
        cl.wait_voters(3).await;
    }
    // the schedule: one follower (the lowest id that is not the leader) every 2 s, recorded on every replica
    let mut seen = std::collections::BTreeSet::new();
    let mut last = None;
    for _ in 0..240 {
        let st: Vec<_> = cl.srv.iter().flatten().map(|s| s.node.status()).collect();
        if st.iter().all(|s| s.active_version == 3) {
            if let Some(b) = cl.srv.iter().flatten().next().unwrap().node.sm.last_backup() {
                assert!(b.ok, "{b:?}");
                seen.insert(b.target.clone());
                last = Some(b);
            }
        }
        if seen.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(seen.len() >= 3, "three scheduled backups: {seen:?}");
    let b = last.unwrap();
    let st = cl.srv[cl.leader()].as_ref().unwrap().node.status();
    assert_ne!(Some(b.by), st.leader, "taken by a follower");
    assert!(b.bytes > 5 << 20 && b.index > 0 && b.target.ends_with(".kbk.age") && b.target.starts_with(&format!("s3://{bucket}/{prefix}/{}/", st.cluster_id)), "{b:?}");
    cl.wait_applied().await;
    for s in cl.srv.iter().flatten() {
        assert!(s.node.sm.last_backup().unwrap().index >= b.index, "the record is replicated");
    }
    // retention: the newest two
    let s3 = S3::new(&s3c).unwrap();
    let objs = s3.list(&bucket, &format!("{prefix}/{}/", st.cluster_id)).await.unwrap();
    assert_eq!(objs.len(), 2, "{objs:?}");
    let raw = files.path().join("raw");
    s3.get(&bucket, &objs[1].0, &raw).await.unwrap();
    let head = std::fs::read(&raw).unwrap();
    assert!(head.starts_with(b"age-encryption.org/v1") && !head.windows(20).any(|w| w == &b"abcdefghijklmnopqrstuvwxyz"[..20]), "encrypted");

    // the newest under the prefix restores as a new cluster (on start, `--init-from s3://…`)
    let cs = c.call("clusterStatus", json!([]), None).await.unwrap();
    assert_eq!(cs["lastBackup"]["ok"], json!(true), "{cs}");
    assert!(cs["lastBackup"]["target"].as_str().unwrap().ends_with(".kbk.age") && cs["lastBackup"]["bytes"].as_u64().unwrap() > 0 && cs["lastBackup"]["at"].as_i64().unwrap() > 0);
    for i in 300..310u64 {
        c.call("put", json!(["notes", [rec(i, "late")]]), None).await.unwrap();
    }
    cl.wait_applied().await;
    let f = (cl.leader() + 1) % 3;
    let (code, body) = http(&cl.ports[f].http, "POST", "/backup-now").await;
    assert_eq!(code, 200, "{body}");
    let now: kurwa_cluster::command::BackupRec = serde_json::from_str(body.trim()).unwrap();
    assert!(now.ok && now.by == f as u64);
    for i in 0..3 {
        cl.stop(i).await;
    }
    let tmp = tempfile::tempdir().unwrap();
    let wrong = files.path().join("wrong");
    std::fs::write(&wrong, format!("{}\n", age::x25519::Identity::generate().to_string().expose_secret())).unwrap();
    let e = kurwa_cluster::backup::fetch(&format!("s3://{bucket}/{prefix}"), &s3c, &wrong, &tmp.path().join("x")).await;
    assert!(e.is_err(), "another key cannot read it");
    let mut r = Cl { _tmp: tmp, dirs: vec![], ports: vec![], srv: vec![None], init_from: Some(PathBuf::from(format!("s3://{bucket}/{prefix}"))), tls: None, client_tokens: None, ckpt: vec![None], auto_enable: false, acl: None, backup: None, restore_s3: s3c.clone(), age_identity: Some(files.path().join("identity")) };
    r.dirs = vec![r._tmp.path().join("r0")];
    r.ports = vec![Ports { client: format!("127.0.0.1:{}", port()), peer: format!("127.0.0.1:{}", port()), http: format!("127.0.0.1:{}", port()) }];
    r.start(0).await;
    r.wait_voters(1).await;
    r.wait_applied().await;
    let d = r.dump(0);
    assert_eq!(d.lines().filter(|l| l.starts_with("notes ")).count(), 310, "the newest backup, with the late records");
    assert!(d.contains("audit "));
    assert!(!r.dirs[0].join("raft").join("incoming-restore.kbk").exists(), "the downloaded bundle is removed");
    r.stop(0).await;
}

/// `backup-mark`: a backup taken outside the cluster's schedule is recorded as its last backup on every replica
/// (command version 3); refused before that version, refused with bad input, a failure keeps the last good time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backup_mark_records_an_external_backup() {
    let mut cl = Cl::new(3).await;
    let mut c = cl.all_clients();
    c.call("put", json!(["notes", [rec(1, "one")]]), None).await.unwrap();
    let f = (cl.leader() + 1) % 3;
    let (code, body) = http(&cl.ports[f].http, "POST", "/backup-mark?ok=1&target=host%3A%2Fvar%2Fb").await;
    assert_eq!(code, 409, "before command version 3: {body}");
    assert!(body.contains("enable-version 3"), "{body}");
    cl.auto_enable = true;
    for i in 0..3 {
        cl.stop(i).await;
        cl.start(i).await;
        cl.wait_voters(3).await;
    }
    for _ in 0..200 {
        if cl.srv.iter().flatten().all(|s| s.node.status().active_version >= 3) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let f = (cl.leader() + 1) % 3;
    for bad in ["/backup-mark?target=x", "/backup-mark?ok=1", "/backup-mark?ok=1&target=x&at=abc", "/backup-mark?ok=1&target=x&bytes=-1", "/backup-mark?ok=1&target=x&at=99999999999999"] {
        let (code, body) = http(&cl.ports[f].http, "POST", bad).await;
        assert_eq!(code, 400, "{bad}: {body}");
    }
    // from a follower (forwarded to the leader), the time in seconds
    let at_s = kurwa_cluster::backup::now_ms() / 1000 - 60;
    let (code, body) = http(&cl.ports[f].http, "POST", &format!("/backup-mark?ok=1&target=file%3A%2Fvar%2Fbackups%2Fkc%2F20261226T1807Z&at={at_s}&bytes=12345")).await;
    assert_eq!(code, 200, "{body}");
    let r: kurwa_cluster::command::BackupRec = serde_json::from_str(body.trim()).unwrap();
    assert!(r.ok && r.at == at_s * 1000 && r.bytes == 12345 && r.target == "file:/var/backups/kc/20261226T1807Z" && r.index > 0 && r.last_ok_at == r.at, "{r:?}");
    cl.wait_applied().await;
    for s in cl.srv.iter().flatten() {
        assert_eq!(s.node.sm.last_backup().as_ref(), Some(&r), "replicated to every replica");
    }
    let cs = c.call("clusterStatus", json!([]), None).await.unwrap();
    assert_eq!(cs["lastBackup"]["ok"], json!(true), "{cs}");
    assert_eq!(cs["lastBackup"]["at"], json!(at_s * 1000));
    // a failed one: the last good time stays
    let (code, body) = http(&cl.ports[cl.leader()].http, "POST", "/backup-mark?ok=0&target=file%3A%2Fvar%2Fb&error=disk%20full").await;
    assert_eq!(code, 200, "{body}");
    let r2: kurwa_cluster::command::BackupRec = serde_json::from_str(body.trim()).unwrap();
    assert!(!r2.ok && r2.error.as_deref() == Some("disk full") && r2.last_ok_at == at_s * 1000, "{r2:?}");
    // survives restarts (it is in the replicated state, snapshots included)
    let _ = http(&cl.ports[cl.leader()].http, "POST", "/snapshot").await;
    for i in 0..3 {
        cl.stop(i).await;
    }
    for i in 0..3 {
        cl.start(i).await;
    }
    cl.wait_voters(3).await;
    cl.wait_applied().await;
    for s in cl.srv.iter().flatten() {
        let b = s.node.sm.last_backup().unwrap();
        assert!(!b.ok && b.last_ok_at == at_s * 1000, "{b:?}");
    }
    for i in 0..3 {
        cl.stop(i).await;
    }
}
