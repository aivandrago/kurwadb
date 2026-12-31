//! The `kurwa` binary against fixture stores made with the core API, a writer holding some of them open.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use kurwa_core::*;
use serde_json::Value;

fn kurwa(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_kurwa")).arg("--dir").arg(dir).args(args).env_remove("KURWA_EMBED_MODEL").env_remove("DOP_EMBED_MODEL").output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string())
}

fn json(dir: &Path, args: &[&str]) -> Value {
    let mut a = args.to_vec();
    a.push("--json");
    let (code, out, err) = kurwa(dir, &a);
    assert_eq!(code, 0, "kurwa {args:?}: {err}");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("kurwa {args:?}: {e}: {out}"))
}

fn files(d: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(d).unwrap().flatten().map(|e| (e.file_name().to_string_lossy().to_string(), std::fs::read(e.path()).unwrap())).collect()
}

// Split so the source holds no token-shaped literal (secret scanners); the value is the same.
const TOKEN: &str = concat!("gh", "p_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");

/// A store shaped like devops-operator's: records with a ws field and JSON bodies, a vectors-only collection, drafts
/// and meta in the cache, spend counters, an audit chain.
fn fixture(d: &Path) -> Store {
    let s = Store::open(d, Options { durability: Durability::Never, compact_bytes: 16 << 20 }).unwrap();
    let rec = |id: u64, ws: &str, text: &str, updated: i64| DocIn {
        body: format!("{{\"id\":{id},\"ws\":\"{ws}\",\"text\":\"{text}\",\"updated\":{updated},\"api_key\":\"k-{id}-secret\"}}").into_bytes(),
        fields: vec![("ws".into(), Val::Str(ws.into())), ("updated".into(), Val::Int(updated))],
        text: vec![(1.0, text.to_string())],
        ..Default::default()
    };
    s.put("rec.facts", 1, rec(1, "hs", "deploy the api with helm", 1_797_984_000_000)).unwrap();
    s.put("rec.facts", 2, rec(2, "hs", "the web runs on nginx", 1_797_984_100_000)).unwrap();
    s.put("rec.facts", 3, rec(3, "ops", &format!("the deploy token is {TOKEN}"), 1_797_984_200_000)).unwrap();
    let v = |seed: f32| (0..16).map(|i| ((i as f32 + seed) * 0.37).sin()).collect::<Vec<f32>>();
    for id in 10..14u64 {
        s.put("chunks:hs", id, DocIn { body: format!("{{\"path\":\"docs/{id}.md\"}}").into_bytes(), vector: Some(v(id as f32)), ..Default::default() }).unwrap();
    }
    s.cache_set("meta:hs:mode", b"vectors-2", 0).unwrap();
    s.cache_set("drafts:hs:7", br#"{"draft":{"password":"hunter2","text":"ok"},"at":1}"#, 86_400_000).unwrap();
    s.counter_add(&[CounterItem { name: "spend:day:20811".into(), delta: 1500, limit: None, expires_at: None }]).unwrap();
    for i in 1..=3 {
        s.chain_append("audit", 1_797_984_000_000 + i, Some("t1".into()), "dop".into(), "fact.add".into(), format!("{{\"id\":{i}}}")).unwrap();
    }
    s.compact().unwrap();
    // after the snapshot: an overwrite and a delete in the log
    s.put("rec.facts", 2, rec(2, "hs", "the web runs on caddy", 1_797_984_300_000)).unwrap();
    assert!(s.delete("rec.facts", 1).unwrap());
    s.sync().unwrap();
    s
}

#[test]
fn stats_ls_get_while_the_writer_is_open() {
    let d = tempfile::tempdir().unwrap();
    let w = fixture(d.path());
    let before = files(d.path());

    let st = json(d.path(), &["stats"]);
    assert_eq!(st["read_only"], true);
    assert_eq!(st["generation"], 1);
    let colls = st["collections"].as_array().unwrap();
    let facts = colls.iter().find(|c| c["name"] == "rec.facts").unwrap();
    assert_eq!(facts["records"], 2);
    assert_eq!(facts["log_since_snapshot"]["overwrites"], 1);
    assert_eq!(facts["tombstones_in_log"], 1);
    assert_eq!(facts["last_write"], 1_797_984_300_000i64);
    let chunks = colls.iter().find(|c| c["name"] == "chunks:hs").unwrap();
    assert_eq!((chunks["vectors"].as_u64(), chunks["dim"].as_u64()), (Some(4), Some(16)));
    assert_eq!(st["chains"][0]["rows"], 3);
    assert_eq!(st["chains"][0]["verified"], true);
    assert_eq!(st["cache"]["entries"], 2);
    assert_eq!(st["counters"]["count"], 1);
    assert_eq!(st["workspaces"]["hs"]["records"], 5, "1 fact + 4 chunks");
    assert_eq!(st["workspaces"]["hs"]["cache_entries"], 2);
    assert_eq!(st["workspaces"]["ops"]["records"], 1);
    if cfg!(target_os = "linux") {
        assert_eq!(st["writer"]["active"], true, "the test process holds the lock");
    }
    // the human form too
    let (code, out, _) = kurwa(d.path(), &["stats"]);
    assert_eq!(code, 0);
    assert!(out.contains("rec.facts") && out.contains("chunks:hs") && out.contains("WORKSPACE"));
    assert!(!out.contains("\x1b["), "no colours when not a terminal");

    // ls: a part of the name is enough when it is unique
    let ls = json(d.path(), &["ls", "facts"]);
    let ids: Vec<u64> = ls["items"].as_array().unwrap().iter().map(|x| x["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, vec![2, 3]);
    let page = json(d.path(), &["ls", "chunks", "--limit", "2"]);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["next"], "11");
    let page2 = json(d.path(), &["ls", "chunks", "--limit", "2", "--cursor", "11"]);
    assert_eq!(page2["items"][0]["id"], 12);
    assert_eq!(json(d.path(), &["ls", "facts", "--field", "ws=ops"])["items"].as_array().unwrap().len(), 1);
    assert_eq!(json(d.path(), &["ls", "cache", "--prefix", "drafts:"])["items"][0]["key"], "drafts:hs:7");
    assert_eq!(json(d.path(), &["ls", "chain:audit"])["items"].as_array().unwrap().len(), 3);
    assert_eq!(json(d.path(), &["ls", "counters"])["items"][0]["value"], 1500);
    let all = json(d.path(), &["ls"]);
    assert!(all.as_array().unwrap().iter().any(|c| c["name"] == "chain:audit"));

    // get: masked by default
    let g = json(d.path(), &["get", "facts", "3"]);
    let body = g["body"].to_string();
    assert!(!body.contains(TOKEN) && !body.contains("k-3-secret"), "secrets are masked: {body}");
    assert!(body.contains("<masked"));
    let g2 = json(d.path(), &["get", "facts", "2"]);
    assert_eq!(g2["versions_in_log"].as_array().unwrap().len(), 2, "the snapshot's version and the log's");
    let (_, raw, _) = kurwa(d.path(), &["get", "facts", "3", "--raw", "--show-secrets"]);
    assert!(raw.contains(TOKEN));
    let v = json(d.path(), &["get", "chunks", "10"]);
    assert_eq!(v["vector"]["dim"], 16);
    assert_eq!(v["vector"]["values"].as_array().unwrap().len(), 8);
    assert!((v["vector"]["norm"].as_f64().unwrap() - 1.0).abs() < 0.05);
    assert_eq!(json(d.path(), &["get", "chunks", "10", "--full"])["vector"]["values"].as_array().unwrap().len(), 16);
    let c = json(d.path(), &["get", "cache", "drafts:hs:7"]);
    assert_eq!(c["value"]["draft"]["password"], "<masked 7 chars>");
    assert_eq!(c["value"]["draft"]["text"], "ok");
    assert_eq!(json(d.path(), &["get", "chain:audit", "2"])["data"]["id"], 2);
    let (code, _, err) = kurwa(d.path(), &["get", "facts", "1"]);
    assert_eq!(code, 1, "a deleted record is not found: {err}");
    let (code, _, err) = kurwa(d.path(), &["get", "nothing", "1"]);
    assert_eq!(code, 2);
    assert!(err.contains("no collection"));

    // search by text
    let s = json(d.path(), &["search", "facts", "caddy"]);
    assert_eq!(s["hits"][0]["id"], 2);
    assert!(s["hits"][0]["bm25"].as_f64().unwrap() > 0.0);
    let s = json(d.path(), &["search", "facts", "token"]);
    assert!(!s["hits"][0]["preview"].as_str().unwrap().contains(TOKEN));

    // verify
    let (code, out, _) = kurwa(d.path(), &["verify"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("chain audit"));

    // nothing in the directory changed, the writer still writes
    assert_eq!(files(d.path()), before, "the CLI writes nothing");
    w.put("rec.facts", 4, DocIn { body: b"{}".to_vec(), ..Default::default() }).unwrap();
    w.sync().unwrap();
    assert_eq!(json(d.path(), &["ls", "facts"])["items"].as_array().unwrap().len(), 3);
    // and through a private copy
    let st = json(d.path(), &["stats", "--snapshot"]);
    assert_eq!(st["copy"], true);
    assert_eq!(st["collections"].as_array().unwrap().iter().find(|c| c["name"] == "rec.facts").unwrap()["records"], 3);
    // the copy is removed afterwards
    let tmp = tempfile::tempdir().unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_kurwa")).arg("--dir").arg(d.path()).args(["stats", "--snapshot", "--json"]).env("TMPDIR", tmp.path()).output().unwrap();
    assert!(o.status.success());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "the private copy is removed");
    drop(w);
}

#[test]
fn verify_finds_damage() {
    let d = tempfile::tempdir().unwrap();
    drop(fixture(d.path()));
    // a chain row changed in place: its checksum holds (rewritten), its hash does not
    let p = d.path().join("chain-audit.log");
    let mut b = std::fs::read(&p).unwrap();
    let at = b.windows(6).position(|w| w == b"{\"id\":").unwrap() + 6;
    b[at] = b'9';
    // fix the frame checksum so only the hash chain can tell
    let mut off = 0usize;
    loop {
        let len = u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) as usize;
        if off + 8 + len > at {
            let crc = crc32(&b[off + 8..off + 8 + len]);
            b[off + 4..off + 8].copy_from_slice(&crc.to_le_bytes());
            break;
        }
        off += 8 + len;
    }
    std::fs::write(&p, &b).unwrap();
    let (code, out, _) = kurwa(d.path(), &["verify"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("FAIL") && out.contains("chain audit"));

    // a damaged snapshot cannot be opened: verify says so with a non-zero code
    let d2 = tempfile::tempdir().unwrap();
    drop(fixture(d2.path()));
    let sp = d2.path().join("snapshot");
    let mut b = std::fs::read(&sp).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0x55;
    std::fs::write(&sp, &b).unwrap();
    let v = {
        let (code, out, _) = kurwa(d2.path(), &["verify", "--json"]);
        assert_eq!(code, 1);
        serde_json::from_str::<Value>(&out).unwrap()
    };
    assert_eq!(v["ok"], false);
    let (code, _, err) = kurwa(d2.path(), &["stats"]);
    assert_eq!(code, 2);
    assert!(err.contains("damaged"), "{err}");
}

/// crc32 (IEEE), as the log frames use.
fn crc32(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

#[test]
fn search_with_the_model_when_there_is_one() {
    let Some(model) = std::env::var_os("KURWA_MODEL").filter(|m| Path::new(m).join("vocab.txt").exists()) else {
        eprintln!("skipped: KURWA_MODEL is not a model directory");
        return;
    };
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), Options { durability: Durability::Never, compact_bytes: 16 << 20 }).unwrap();
        s.load_embedder(&model).unwrap();
        for (id, t) in [(1u64, "restart the nginx ingress controller"), (2, "postgres backups run nightly with wal-g"), (3, "the helm chart of the api")] {
            s.put("chunks:hs", id, DocIn { body: format!("{{\"text\":\"{t}\"}}").into_bytes(), text: vec![(1.0, t.into())], embed: true, index_only: true, ..Default::default() }).unwrap();
        }
    }
    let o = Command::new(env!("CARGO_BIN_EXE_kurwa")).arg("--dir").arg(d.path()).args(["search", "chunks", "database backup", "--json", "--model"]).arg(&model).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v["mode"].as_str().unwrap().starts_with("hybrid"));
    assert_eq!(v["hits"][0]["id"], 2);
    assert!(v["hits"][0]["cos"].as_f64().unwrap() > 0.0);
}

/// The CLI next to a writer that keeps writing and compacting: every run succeeds and verifies, the writer never
/// sees its lock taken or its files changed, and the store opens cleanly after.
#[test]
fn runs_next_to_a_busy_writer() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (dir, stop) = (dir.clone(), stop.clone());
        std::thread::spawn(move || {
            let w = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 64 << 10 }).unwrap();
            let mut id = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                w.put("rec.facts", id, DocIn { body: format!("{{\"id\":{id},\"updated\":{}}}", 1_797_984_000_000u64 + id).into_bytes(), text: vec![(1.0, format!("fact number {id}"))], ..Default::default() }).unwrap();
                if id.is_multiple_of(10) {
                    w.chain_append("audit", id as i64, None, "w".into(), "k".into(), "null".into()).unwrap();
                }
                id += 1;
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            id
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(100));
    let mut last = 0u64;
    for _ in 0..6 {
        let st = json(&dir, &["stats"]);
        let n = st["collections"][0]["records"].as_u64().unwrap();
        assert!(n >= last);
        last = n;
        let (code, out, err) = kurwa(&dir, &["verify"]);
        assert_eq!(code, 0, "{out}{err}");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let written = writer.join().unwrap();
    assert!(last > 0 && last <= written);
    let s = Store::open(&dir, Options::default()).unwrap();
    assert_eq!(s.count("rec.facts") as u64, written);
    assert!(s.chain_verify("audit").unwrap().ok);
}

/// `kurwa ui` is all in this one file: it starts without any other program, answers, and stops when it is told to.
#[cfg(feature = "ui")]
#[test]
fn ui_runs_alone() {
    use std::io::{BufRead, BufReader, Read, Write};
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("memory");
    let ui = |more: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kurwa"));
        c.args(["ui", "--no-open", "--dir"]).arg(&dir).args(more).env_clear().env("HOME", d.path()).env("PATH", "/nowhere");
        c
    };
    let mut p = ui(&["--port", "0"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(p.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let host = line.trim().rsplit("http://").next().unwrap().trim_end_matches('/').to_string();
    let mut c = std::net::TcpStream::connect(&host).unwrap();
    let body = r#"{"text":"It runs alone"}"#;
    write!(c, "POST /api/facts HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut a = String::new();
    c.read_to_string(&mut a).unwrap();
    assert!(a.starts_with("HTTP/1.1 200") && a.contains("It runs alone"), "{a}");
    // a second start finds the first; --stdio reaches it
    let again = ui(&[]).output().unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).contains(&format!("It runs already: http://{host}/")));
    let mut s = ui(&["--stdio"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    s.stdin.take().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}\n").unwrap();
    assert!(String::from_utf8_lossy(&s.wait_with_output().unwrap().stdout).contains("\"id\":5"));
    // Ctrl+C: the note goes, the fact stays
    assert!(dir.join("ui.json").exists());
    unsafe { libc::kill(p.id() as i32, libc::SIGINT) };
    assert!(p.wait().unwrap().success());
    assert!(!dir.join("ui.json").exists());
    let o = Command::new(env!("CARGO_BIN_EXE_kurwa")).args(["-d"]).arg(&dir).args(["ls", "mem.items", "--preview"]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("It runs alone"));
    let bad = ui(&["--port", "70000"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
}
