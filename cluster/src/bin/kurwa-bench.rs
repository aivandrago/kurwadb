//! `kurwa-bench`: latency, workload and checks against a running cluster (ADR 0016 §9; results in
//! docs/BENCHMARKS-cluster.md). Synthetic data only.
//!
//! ```text
//! kurwa-bench latency --to svc:7700 [--follower pod:7700] [--n 2000]          → JSON percentiles (µs)
//! kurwa-bench beat    --to svc:7700 --secs N [--every-ms 20]                  → "wall_ms ok|err" per write, stdout
//! kurwa-bench run     --to svc:7700 --secs N [--clients 4] [--pause-ms 0] [--out FILE|-] [--check a:7700,b:7700,...]
//!                     → a history (JSON) of a mixed workload, or its check right after it (as `check`)
//! kurwa-bench fill    --to svc:7700 [--n 10000] [--bytes 1000] [--text 0] [--vector 0] [--coll fill]
//!                     [--cold] [--no-field-index] [--index-only] [--batch 100] [--from 0]  → records to make a larger store
//! kurwa-bench check   --to svc:7700 --replicas a:7700,b:7700,c:7700 FILE...  → RPO, linearizability, leases,
//!                                                                                identical replicas (exit 1 on a violation)
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kurwa_cluster::check::{check_counter, check_leases, CounterHistory, Grant};
use kurwa_cluster::client::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const LIMIT: i64 = 1_000_000_000;
const LEASE_TTL: i64 = 1500;

fn addrs(to: &str) -> Vec<String> {
    to.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

fn wall_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
}

fn arg(k: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == &format!("--{k}")).and_then(|i| a.get(i + 1).cloned())
}

/// A client with `--tls-dir DIR` (mutual TLS) and `KURWA_TOKEN` (a client token) when given.
fn new_client(addrs: Vec<String>) -> Client {
    static TLS: std::sync::OnceLock<Option<std::sync::Arc<kurwa_cluster::tls::Tls>>> = std::sync::OnceLock::new();
    let tls = TLS.get_or_init(|| {
        arg("tls-dir").or_else(|| std::env::var("KURWA_TLS_DIR").ok()).filter(|d| !d.is_empty()).map(|d| {
            kurwa_cluster::tls::Tls::open(kurwa_cluster::tls::TlsConf { dir: d.into(), allow_clients: vec![], allow_peers: vec![], reload: std::time::Duration::from_secs(30) }).expect("--tls-dir: certificates")
        })
    });
    let mut c = Client::with_tls(addrs, tls.clone());
    c.token = std::env::var("KURWA_TOKEN").ok().filter(|t| !t.is_empty());
    c
}

fn num(k: &str, d: u64) -> u64 {
    arg(k).and_then(|x| x.parse().ok()).unwrap_or(d)
}

fn files() -> Vec<String> {
    let a: Vec<String> = std::env::args().skip(2).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < a.len() {
        if a[i].starts_with("--") {
            i += 2;
        } else {
            out.push(a[i].clone());
            i += 1;
        }
    }
    out
}

fn pct(v: &mut [u64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_unstable();
    let p = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
    json!({"n": v.len(), "p50": p(0.50), "p90": p(0.90), "p99": p(0.99), "max": v[v.len() - 1]})
}

async fn timed(c: &mut Client, m: &str, a: Value, mode: Option<&str>) -> (u64, Result<Value, String>) {
    let t = Instant::now();
    let r = c.call(m, a, mode).await.map_err(|e| format!("{}: {}", e.code, e.msg));
    (t.elapsed().as_micros() as u64, r)
}

async fn latency() {
    let to = arg("to").expect("--to");
    let n = num("n", 2000);
    let mut c = new_client(addrs(&to));
    let tag = wall_ms();
    let mut res = BTreeMap::new();
    let mut warm = 0;
    while warm < 50 {
        let _ = c.call("counterAdd", json!([[{"name": "lat-warm", "delta": 1}]]), None).await;
        warm += 1;
    }
    let mut run = |name: &str, v: Vec<u64>| {
        let mut v = v;
        res.insert(name.to_string(), pct(&mut v));
    };
    let mut v = Vec::new();
    for _ in 0..n {
        let (t, r) = timed(&mut c, "counterAdd", json!([[{"name": format!("lat-{tag}"), "delta": 1, "limit": LIMIT}]]), None).await;
        r.expect("counterAdd");
        v.push(t);
    }
    run("counter_add", v);
    let mut v = Vec::new();
    for i in 0..n {
        let (t, r) = timed(&mut c, "put", json!([format!("lat-{tag}"), [{"id": i, "body": "{\"x\":1}", "fields": [{"name": "k", "value": "v"}]}]]), None).await;
        r.expect("put");
        v.push(t);
    }
    run("put", v);
    let mut v = Vec::new();
    for _ in 0..n {
        let (t, r) = timed(&mut c, "chainAppend", json!([format!("lat-{tag}"), {"actor": "bench", "kind": "k", "data": "{}"}]), None).await;
        r.expect("chainAppend");
        v.push(t);
    }
    run("chain_append", v);
    let mut v = Vec::new();
    for _ in 0..n {
        let (t, r) = timed(&mut c, "counterGet", json!([format!("lat-{tag}")]), Some("linearizable")).await;
        r.expect("counterGet");
        v.push(t);
    }
    run("read_linearizable", v);
    let mut v = Vec::new();
    for i in 0..n {
        let (t, r) = timed(&mut c, "get", json!([format!("lat-{tag}"), i % 100]), Some("linearizable")).await;
        r.expect("get");
        v.push(t);
    }
    run("get_linearizable", v);
    if let Some(f) = arg("follower") {
        let mut cf = new_client(vec![f]);
        let mut v = Vec::new();
        for i in 0..n {
            let (t, r) = timed(&mut cf, "get", json!([format!("lat-{tag}"), i % 100]), Some("stale:500")).await;
            r.expect("stale get");
            v.push(t);
        }
        run("get_stale_follower", v);
        let mut v = Vec::new();
        for _ in 0..n {
            let (t, r) = timed(&mut cf, "counterAdd", json!([[{"name": format!("lat-{tag}"), "delta": 1}]]), None).await;
            r.expect("forwarded add");
            v.push(t);
        }
        run("counter_add_via_follower", v);
    }
    println!("{}", serde_json::to_string_pretty(&json!({"unit": "µs", "to": to, "results": res})).unwrap());
}

/// A write every `every` ms on one connection: the gaps between acknowledged writes show unavailability.
async fn beat() {
    let mut c = new_client(addrs(&arg("to").expect("--to")));
    c.retry_for = Duration::from_secs(60);
    c.timeout = Duration::from_secs(3);
    let end = Instant::now() + Duration::from_secs(num("secs", 60));
    let every = Duration::from_millis(num("every-ms", 20));
    while Instant::now() < end {
        let t = Instant::now();
        let r = c.call("counterAdd", json!([[{"name": "beat", "delta": 1}]]), None).await;
        println!("{} {}", wall_ms(), if r.is_ok() { "ok" } else { "err" });
        if let Some(rest) = every.checked_sub(t.elapsed()) {
            tokio::time::sleep(rest).await;
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    /// the counter of this run (a new name a run: histories start at 0)
    counter: String,
    total: CounterHistory,
    budget_acked: i64,
    budget_refused: u64,
    puts: Vec<(u64, String)>,
    rows: Vec<(u64, String)>,
    marks: Vec<String>,
    grants: Vec<Grant>,
    unknown: u64,
    failed: u64,
    acked: u64,
    /// (wall ms of completion, ok) of every write
    timeline: Vec<(u128, bool)>,
}

async fn client(to: String, i: u64, end: Instant, base: Instant, h: Arc<Mutex<History>>, counter: String, pause: Duration) {
    let mut c = new_client(addrs(&to));
    c.retry_for = Duration::from_secs(10);
    c.timeout = Duration::from_secs(5);
    let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (i << 17) ^ wall_ms() as u64;
    let mut n = 0u64;
    let now = || base.elapsed().as_micros();
    while Instant::now() < end {
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        n += 1;
        let op = rng % 100;
        let t0 = now();
        let (write, r) = match op {
            0..=34 => (true, c.call("counterAdd", json!([[{"name": counter, "delta": 1}]]), None).await.map(|v| ("add", v))),
            35..=49 => (false, c.call("counterGet", json!([counter]), Some("linearizable")).await.map(|v| ("read", v))),
            50..=64 => {
                let id = i * 1_000_000_000 + n;
                (true, c.call("put", json!(["notes", [{"id": id, "body": format!("{{\"c\":{i},\"n\":{n}}}")}]]), None).await.map(|v| ("put", json!([id, v]))))
            }
            65..=74 => (true, c.call("chainAppend", json!(["audit", {"actor": format!("c{i}"), "kind": "k", "data": format!("{{\"n\":{n}}}")}]), None).await.map(|v| ("row", v))),
            75..=84 => (true, c.call("counterAdd", json!([[{"name": "budget", "delta": 1, "limit": LIMIT}]]), None).await.map(|v| ("budget", v))),
            85..=92 => {
                let key = format!("e-{i}-{n}");
                (true, c.call("setMark", json!(["seen", key.clone(), {"ttlMs": 0}]), None).await.map(|v| ("mark", json!([key, v]))))
            }
            _ => (true, c.call("leaseAcquire", json!(["job", format!("c{i}"), LEASE_TTL]), None).await.map(|v| ("lease", v))),
        };
        let t1 = now();
        let mut g = h.lock().unwrap();
        match r {
            Ok((kind, v)) => {
                if write {
                    g.acked += 1;
                    g.timeline.push((wall_ms(), true));
                }
                match kind {
                    "add" => {
                        let after = v["values"][0].as_i64().unwrap();
                        g.total.adds.push((t0, t1, 1, after));
                    }
                    "read" => g.total.reads.push((t0, t1, v.as_i64().unwrap())),
                    "put" => g.puts.push((v[0].as_u64().unwrap(), format!("{{\"c\":{i},\"n\":{n}}}"))),
                    "row" => g.rows.push((v["seq"].as_u64().unwrap(), v["hash"].as_str().unwrap().to_string())),
                    "budget" => {
                        if v["ok"] == json!(true) {
                            g.budget_acked += 1;
                        } else {
                            g.budget_refused += 1;
                        }
                    }
                    "mark" if v[1] == json!(true) => g.marks.push(v[0].as_str().unwrap().to_string()),
                    "lease" if v["ok"] == json!(true) => {
                        let exp = v["exp"].as_i64().unwrap();
                        g.grants.push((format!("c{i}"), v["fence"].as_u64().unwrap(), exp - LEASE_TTL, exp));
                    }
                    _ => {}
                }
            }
            Err(e) => {
                if write {
                    g.timeline.push((wall_ms(), false));
                }
                // an add whose outcome is unknown may have happened; other refusals did not
                if matches!(e.code, "KURWA_UNKNOWN" | "KURWA_CONN" | "KURWA_UNAVAILABLE" | "KURWA_NOT_LEADER" | "KURWA_STOPPED") {
                    g.unknown += 1;
                    if op <= 34 {
                        g.total.unknown_adds += 1;
                    }
                } else {
                    g.failed += 1;
                    eprintln!("client {i}: {} {}", e.code, e.msg);
                }
            }
        }
    }
}

async fn run() {
    let to = arg("to").expect("--to");
    let secs = num("secs", 60);
    let clients = num("clients", 4);
    let out = arg("out").unwrap_or_else(|| "-".into());
    let base = Instant::now();
    let end = base + Duration::from_secs(secs);
    let counter = format!("total-{}", wall_ms());
    let h = Arc::new(Mutex::new(History { counter: counter.clone(), ..Default::default() }));
    let mut tasks = Vec::new();
    for i in 1..=clients {
        tasks.push(tokio::spawn(client(to.clone(), i, end, base, h.clone(), counter.clone(), Duration::from_millis(num("pause-ms", 0)))));
    }
    for t in tasks {
        let _ = t.await;
    }
    let h = Arc::try_unwrap(h).ok().unwrap().into_inner().unwrap();
    let summary = json!({"acked": h.acked, "unknown": h.unknown, "failed": h.failed, "adds": h.total.adds.len(), "reads": h.total.reads.len(), "puts": h.puts.len(), "rows": h.rows.len(), "grants": h.grants.len(), "marks": h.marks.len()});
    // --check REPLICAS: check this history right away (no file to move out of a pod)
    if let Some(replicas) = arg("check") {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let ok = check_history(&arg("to").unwrap(), &replicas.split(',').map(str::to_string).collect::<Vec<_>>(), vec![("run".into(), h), ], Some(summary)).await;
        std::process::exit(if ok { 0 } else { 1 });
    }
    if out == "-" {
        println!("{}", serde_json::to_string(&h).unwrap());
    } else {
        std::fs::write(&out, serde_json::to_vec(&h).unwrap()).unwrap();
    }
    eprintln!("{}", json!({"acked": h.acked, "unknown": h.unknown, "failed": h.failed, "adds": h.total.adds.len(), "reads": h.total.reads.len(), "puts": h.puts.len(), "rows": h.rows.len(), "grants": h.grants.len(), "marks": h.marks.len()}));
}

async fn check() {
    let to = arg("to").expect("--to");
    let replicas: Vec<String> = arg("replicas").expect("--replicas").split(',').map(str::to_string).collect();
    let hs = files().into_iter().map(|f| { let h = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap(); (f, h) }).collect();
    if !check_history(&to, &replicas, hs, None).await {
        std::process::exit(1);
    }
}

async fn check_history(to: &str, replicas: &[String], hs: Vec<(String, History)>, summary: Option<Value>) -> bool {
    let to = to.to_string();
    let mut problems: Vec<String> = Vec::new();
    let mut c = new_client(addrs(&to));
    // every history on its own (one process = one clock, one counter); acked items checked together
    let mut all = History::default();
    let mut counters = vec!["budget".to_string(), "beat".to_string()];
    let (mut acked_adds, mut total_sum) = (0i64, 0i64);
    for (f, h) in hs {
        if let Err(e) = check_counter(&h.total) {
            problems.push(format!("{f}: counter not linearizable: {e}"));
        }
        // RPO 0: every acknowledged add is in the counter, and nothing more than the adds that may have happened
        let total = c.call("counterGet", json!([h.counter]), Some("linearizable")).await.unwrap().as_i64().unwrap();
        let acked = h.total.adds.len() as i64;
        let max_after = h.total.adds.iter().map(|a| a.3).max().unwrap_or(0);
        if total < max_after || total < acked || total > acked + h.total.unknown_adds as i64 {
            problems.push(format!("{f}: counter {} = {total}: {acked} acked adds (largest value {max_after}), {} unknown", h.counter, h.total.unknown_adds));
        }
        acked_adds += acked;
        total_sum += total;
        counters.push(h.counter.clone());
        all.total.unknown_adds += h.total.unknown_adds;
        all.budget_acked += h.budget_acked;
        all.puts.extend(h.puts);
        all.rows.extend(h.rows);
        all.marks.extend(h.marks);
        all.grants.extend(h.grants);
        all.acked += h.acked;
        all.unknown += h.unknown;
        all.failed += h.failed;
    }
    if let Err(e) = check_leases(&all.grants) {
        problems.push(format!("leases: {e}"));
    }
    let total = total_sum;
    let budget = c.call("counterGet", json!(["budget"]), Some("linearizable")).await.unwrap().as_i64().unwrap();
    if budget < all.budget_acked || budget > LIMIT {
        problems.push(format!("budget {budget}: {} acked, limit {LIMIT}", all.budget_acked));
    }
    let ids: std::collections::BTreeSet<u64> = c.call("ids", json!(["notes"]), Some("linearizable")).await.unwrap().as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    let missing = all.puts.iter().filter(|(id, _)| !ids.contains(id)).count();
    if missing > 0 {
        problems.push(format!("{missing} of {} acknowledged puts are missing", all.puts.len()));
    }
    let mut chain = BTreeMap::new();
    let mut from = 1u64;
    loop {
        let rows = c.call("chainRead", json!(["audit", from, 1000]), Some("linearizable")).await.unwrap();
        let rows = rows.as_array().unwrap();
        if rows.is_empty() {
            break;
        }
        for r in rows {
            chain.insert(r["seq"].as_u64().unwrap(), r["hash"].as_str().unwrap().to_string());
        }
        from += rows.len() as u64;
    }
    let bad_rows = all.rows.iter().filter(|(s, h)| chain.get(s) != Some(h)).count();
    if bad_rows > 0 {
        problems.push(format!("{bad_rows} of {} acknowledged chain rows are missing or differ", all.rows.len()));
    }
    for m in &all.marks {
        let v = c.call("setGet", json!(["seen", m]), Some("linearizable")).await.unwrap();
        if v.is_null() {
            problems.push(format!("acknowledged mark {m} is missing"));
            break;
        }
    }
    // the same store on every replica: digests at the same applied index, chains verified on each
    let q = json!([{"colls": ["notes"], "counters": counters, "chains": ["audit"], "sets": ["seen"]}]);
    let mut same = None;
    for _ in 0..120 {
        let mut ds = Vec::new();
        for r in replicas {
            let mut rc = new_client(vec![r.clone()]);
            rc.retry_for = Duration::from_secs(2);
            ds.push(rc.call("digest", q.clone(), Some("stale:3600000")).await.map(|v| (v["applied"].as_u64().unwrap_or(0), v["digest"].as_str().unwrap_or("").to_string())).ok());
        }
        if ds.iter().all(|d| d.is_some()) && ds.windows(2).all(|w| w[0] == w[1]) {
            same = ds[0].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if same.is_none() {
        problems.push("the replicas did not reach the same digest in 60 s".into());
    }
    for r in replicas {
        let mut rc = new_client(vec![r.clone()]);
        let v = rc.call("chainVerify", json!(["audit"]), Some("stale:3600000")).await.unwrap();
        if v["ok"] != json!(true) {
            problems.push(format!("{r}: chain does not verify: {v}"));
        }
    }
    let report = json!({
        "acked_writes": all.acked, "unknown": all.unknown, "failed": all.failed, "adds": acked_adds, "counter": total, "puts": all.puts.len(),
        "chain_rows_acked": all.rows.len(), "chain_len": chain.len(), "marks": all.marks.len(), "grants": all.grants.len(),
        "digest": same.map(|(a, d)| json!({"applied": a, "digest": d})), "problems": problems, "workload": summary,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    problems.is_empty()
}

/// Records of about `--bytes` each (default 1000) in batches of `--batch` (100) into collection `--coll` (`fill`),
/// ids from `--from`. `--text N`: N characters of words for the full-text index; `--vector D`: a D-dimensional
/// vector; `--cold`: the collection's schema keeps bodies on disk; `--no-field-index`: no per-field index;
/// `--index-only`: the text is indexed, not kept.
async fn fill() {
    let mut c = new_client(addrs(&arg("to").expect("--to")));
    let n = num("n", 10_000);
    let from = num("from", 0);
    let coll = arg("coll").unwrap_or_else(|| "fill".into());
    let batch_n = num("batch", 100).max(1);
    let pad = "x".repeat(num("bytes", 1000) as usize);
    let text_len = num("text", 0) as usize;
    let dim = num("vector", 0) as usize;
    let index_only = std::env::args().any(|a| a == "--index-only");
    if std::env::args().any(|a| a == "--cold" || a == "--no-field-index") {
        let cold = std::env::args().any(|a| a == "--cold");
        let fidx = !std::env::args().any(|a| a == "--no-field-index");
        c.call("schemaSet", json!([coll, {"coldBodies": cold, "fieldIndex": fidx}]), None).await.expect("schemaSet");
    }
    const WORDS: [&str; 24] = ["deploy", "service", "pod", "restart", "budget", "token", "cluster", "node", "alert", "disk", "memory", "latency", "queue", "retry", "lease", "fence", "snapshot", "replica", "leader", "follower", "chain", "audit", "fact", "incident"];
    let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ from;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let t = Instant::now();
    let mut i = from;
    while i < from + n {
        let mut batch = Vec::with_capacity(batch_n as usize);
        for id in i..(i + batch_n).min(from + n) {
            let mut r = json!({"id": id, "body": format!("{{\"id\":{id},\"pad\":\"{pad}\"}}"), "fields": [{"name": "g", "value": (id % 10) as i64}, {"name": "node", "value": format!("svc-{}", id % 50)}]});
            if text_len > 0 {
                let mut tx = String::with_capacity(text_len + 16);
                while tx.len() < text_len {
                    tx.push_str(WORDS[(next() % WORDS.len() as u64) as usize]);
                    tx.push(' ');
                    tx.push_str(&format!("w{}", next() % 5000));
                    tx.push(' ');
                }
                r["text"] = json!([{"weight": 1.0, "text": tx}]);
                if index_only {
                    r["indexOnly"] = json!(true);
                }
            }
            if dim > 0 {
                let v: Vec<f32> = (0..dim).map(|_| (next() % 2001) as f32 / 1000.0 - 1.0).collect();
                r["vector"] = json!(v);
            }
            batch.push(r);
        }
        c.call("put", json!([coll, batch]), None).await.expect("put");
        i += batch_n;
    }
    println!("{}", json!({"records": n, "secs": t.elapsed().as_secs_f64()}));
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().unwrap();
    match std::env::args().nth(1).as_deref() {
        Some("latency") => rt.block_on(latency()),
        Some("beat") => rt.block_on(beat()),
        Some("run") => rt.block_on(run()),
        Some("check") => rt.block_on(check()),
        Some("fill") => rt.block_on(fill()),
        _ => {
            eprintln!("kurwa-bench latency | beat | run | check (see the header of cluster/src/bin/kurwa-bench.rs)");
            std::process::exit(2);
        }
    }
}
