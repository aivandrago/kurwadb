//! The page's server, `--stdio` and the fetch of the model, over real connections on this machine.

mod common;

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::world;
use kurwa_ui::model::{File, Model};
use kurwa_ui::server::serve;
use kurwa_ui::stdio::relay;
use kurwa_ui::Shared;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn start() -> (tempfile::TempDir, Shared, u16) {
    let w = world();
    let mem: Shared = Arc::new(Mutex::new(w.mem));
    let model = Model::new(mem.clone(), &w.dir.path().join("model"));
    let port = serve(mem.clone(), model, 0).unwrap();
    (w.dir, mem, port)
}

/// One request as it goes over the wire: status, headers, body.
fn ask(port: u16, what: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let host = format!("127.0.0.1:{port}");
    let mut t = format!("{what} HTTP/1.1\r\nconnection: close\r\ncontent-length: {}\r\n", body.len());
    if !headers.iter().any(|(k, _)| *k == "host") {
        t += &format!("host: {host}\r\n");
    }
    for (k, v) in headers {
        t += &format!("{k}: {v}\r\n");
    }
    c.write_all(format!("{t}\r\n{body}").as_bytes()).unwrap();
    let mut all = String::new();
    BufReader::new(c).read_to_string(&mut all).unwrap();
    let (head, body) = all.split_once("\r\n\r\n").unwrap();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), head.to_lowercase(), body.into())
}

const J: (&str, &str) = ("content-type", "application/json");

#[test]
fn the_server_answers_only_this_machine_and_its_own_page() {
    let (_d, _m, port) = start();
    let status = |what: &str, h: &[(&str, &str)], b: &str| ask(port, what, h, b).0;
    let (code, head, page) = ask(port, "GET /", &[], "");
    assert_eq!(code, 200);
    assert!(head.contains("content-security-policy: default-src 'none'") && head.contains("text/html") && page.contains("<html"));
    let evil = format!("evil.example:{port}");
    assert_eq!(status("GET /api/knowledge", &[("host", &evil)], ""), 403);
    assert_eq!(status("GET /api/knowledge", &[("host", "127.0.0.1:1")], ""), 403);
    assert_eq!(status("GET /api/knowledge", &[("origin", "https://evil.example")], ""), 403);
    assert_eq!(status("GET /api/knowledge", &[("origin", "null")], ""), 403);
    assert_eq!(status("GET /api/knowledge", &[("sec-fetch-site", "cross-site")], ""), 403);
    // a link from another site may open the page, not read the memory
    assert_eq!(status("GET /", &[("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "navigate")], ""), 200);
    assert_eq!(status("GET /api/review", &[("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "navigate")], ""), 403);
    assert_eq!(status("POST /api/facts", &[("content-type", "text/plain")], r#"{"text":"x y"}"#), 415);
    assert_eq!(status("POST /api/facts", &[("content-type", "application/jsonp")], r#"{"text":"x y"}"#), 415);
    assert_eq!(status("POST /mcp", &[J, ("origin", "https://evil.example")], "{}"), 403);
    assert_eq!(status("GET /../Cargo.toml", &[], ""), 404);
    assert_eq!(status("POST /api/facts", &[J], r#"{"text":"it works"}"#), 200);
    assert_eq!(status("POST /api/facts", &[J], "{"), 400);
    let (code, head, _) = ask(port, "GET /mcp", &[], "");
    assert!(code == 405 && head.contains("allow: post"));
    assert_eq!(status("POST /mcp", &[J], r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#), 202);
    assert!(ask(port, "POST /mcp", &[J], r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).2.contains("search_memory"));
    assert_eq!(status("POST /api/facts/1/nope", &[J], "{}"), 404);
    assert_eq!(status("GET /api/topic?key=%D0%BD%D0%B5%D1%82", &[], ""), 404);
    assert_eq!(status("GET /api/docs/%ff", &[], ""), 400);
    assert_eq!(status("POST /api/facts", &[J], &format!("{{\"text\":\"{}\"}}", "a".repeat(5000))), 400);
}

#[test]
fn a_request_that_is_too_large_is_refused_before_it_is_read() {
    let (_d, _m, port) = start();
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(c, "POST /mcp HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\ncontent-type: application/json\r\nexpect: 100-continue\r\ncontent-length: 90000000\r\n\r\n").unwrap();
    let mut b = [0; 32];
    let n = c.read(&mut b).unwrap();
    assert!(String::from_utf8_lossy(&b[..n]).starts_with("HTTP/1.1 413"));
}

#[test]
fn a_client_that_starts_a_command_reaches_the_server_that_runs() {
    let (_d, _m, port) = start();
    let run = |url: Option<String>, lines: &str| -> Vec<Value> {
        let mut out = Vec::new();
        relay(|| url.clone(), lines.as_bytes(), &mut out);
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let ping = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
    let out = run(Some(format!("http://127.0.0.1:{port}/mcp")), &format!("{ping}\n{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\nnonsense\n"));
    assert_eq!(out.len(), 2);
    assert_eq!(out.iter().find(|x| x["id"] == 1).unwrap()["result"], json!({}));
    for off in [None, Some("http://127.0.0.1:1/mcp".to_string())] {
        assert!(run(off, ping)[0]["error"]["message"].as_str().unwrap().contains("not running"));
    }
}

fn until(m: &Model, state: &str) -> Value {
    for _ in 0..2000 {
        let s = m.status();
        if s["state"] == state {
            return s;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("never {state}: {}", m.status());
}

#[test]
fn the_model_is_fetched_when_asked_and_a_wrong_file_is_not_kept() {
    let w = world();
    let mem: Shared = Arc::new(Mutex::new(w.mem));
    let data = common::tiny_files();
    let files: Vec<File> = data.iter().map(|(n, b)| File { name: n.clone(), size: b.len() as u64, sha256: Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect() }).collect();
    let site = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}/", site.server_addr().to_ip().unwrap().port());
    std::thread::spawn(move || {
        for r in site.incoming_requests() {
            let b = data.iter().find(|(n, _)| r.url() == format!("/{n}")).map(|(_, b)| b.clone()).unwrap_or_default();
            let _ = r.respond(tiny_http::Response::from_data(b));
        }
    });
    let dir = w.dir.path().join("m");
    // a start that was stopped in the middle left this
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("model.safetensors.2147483647.part"), "half").unwrap();
    let names = |d: &Path| std::fs::read_dir(d).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
    let mut wrong = files.clone();
    wrong[1].sha256 = "0".repeat(64);
    let bad = Model::from(mem.clone(), &dir, &base, wrong);
    assert_eq!(bad.status()["state"], "off");
    bad.get();
    let s = until(&bad, "off");
    assert!(s["error"].as_str().unwrap().contains("not the expected file"), "{s}");
    assert_eq!(names(&dir), ["tokenizer.json"]);
    let m = Model::from(mem.clone(), &dir, &base, files);
    m.get();
    assert_eq!(until(&m, "on")["error"], Value::Null);
    let list = kurwa_ui::mcp::handle(&mut mem.lock().unwrap(), &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), "AI").unwrap().unwrap();
    assert!(list["result"]["tools"][0]["description"].as_str().unwrap().contains("by meaning"));
}

#[test]
fn a_connector_goes_in_over_the_pages_api_also_a_large_one() {
    use kurwa_ui::connector::{new_key, signed, Pack};
    let (_d, _m, port) = start();
    let items: Vec<Value> = (0..4000).map(|i| json!({ "key": format!("k{i}"), "kind": "fact", "text": format!("\"word{i}\" {}", "\"a\" ".repeat(200)) })).collect();
    let pack = json!({ "schema": "kurwa.connector/v1", "id": "anna/x", "version": 1, "title": "X", "language": "en", "solves": ["a"], "not_for": ["b"], "made": "2027-01-15", "licence": "any", "items": items });
    let file = signed(&serde_json::from_value::<Pack>(pack).unwrap(), &new_key().unwrap()).unwrap();
    assert!(file.len() > 4_000_000 && file.len() < 5 * 1024 * 1024, "{}", file.len());
    let body = json!({ "file": file }).to_string();
    let post = |path: &str, b: &str| {
        let (code, _, text) = ask(port, &format!("POST {path}"), &[J], b);
        (code, serde_json::from_str::<Value>(&text).unwrap())
    };
    assert_eq!(post("/api/connectors/check", &body).1["items"], 4000);
    let (code, c) = post("/api/connectors", &body);
    assert_eq!((code, &c["version"]), (200, &json!(1)));
    assert_eq!(post("/api/connectors/check", &json!({ "file": "x" }).to_string()).1["ok"], false);
    assert_eq!(post("/api/connectors", &json!({ "file": "x" }).to_string()).0, 400);
    // no other address takes that much
    assert_eq!(post("/api/facts", &body).0, 413);
    let get = |path: &str| serde_json::from_str::<Value>(&ask(port, &format!("GET {path}"), &[], "").2).unwrap();
    assert_eq!(get("/api/borrowed?q=word3999")[0]["key"], "k3999");
    assert_eq!(post(&format!("/api/connectors/{}/remove", c["id"]), "{}").0, 200);
    assert_eq!(get("/api/connectors")["connectors"], json!([]));
}
