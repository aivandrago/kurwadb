//! The page, its API and the MCP server on one port of this machine only.

use std::io::Read;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};
use url::form_urlencoded;

use crate::claim::{number, ClaimIn};
use crate::memory::{parent, By, Edit, Memory, Search};
use crate::model::Model;
use crate::publish::About;
use crate::{bad, lock, mcp, text_of, Bad, Shared};

const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";
const PAGE: [(&str, &str, &str); 6] = [
    ("/", HTML, include_str!("../web/index.html")),
    ("/index.html", HTML, include_str!("../web/index.html")),
    ("/app.js", JS, include_str!("../web/app.js")),
    ("/app.css", CSS, include_str!("../web/app.css")),
    ("/tokens.css", CSS, include_str!("../web/tokens.css")),
    ("/knowledge-tree.js", JS, include_str!("../web/knowledge-tree.js")),
];
const HEAD: [(&str, &str); 5] = [
    ("content-security-policy", "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("cross-origin-resource-policy", "same-origin"),
    ("cache-control", "no-store"),
];
const MAX_BODY: u64 = 8 * 1024 * 1024;
/// A connector comes as a text within JSON, where a quotation mark takes two bytes and more.
const MAX_PACK_BODY: u64 = 2 * crate::connector::MAX_PACK as u64 + 64 * 1024;

struct Answer {
    status: u16,
    kind: Option<&'static str>,
    data: Vec<u8>,
}

fn node_id(key: &str) -> String {
    if key.is_empty() {
        "root:memory".into()
    } else {
        format!("topic:{key}")
    }
}

/// The tree in the shape dop's knowledge-tree.js reads.
fn nodes(mem: &Memory) -> Result<Vec<Value>, Bad> {
    let ts = mem.tree()?;
    let node = |b: &crate::memory::Branch| {
        let key = &b.topic.key;
        let kids: Vec<String> = ts.iter().filter(|t| !t.topic.key.is_empty() && parent(&t.topic.key) == key).map(|t| node_id(&t.topic.key)).collect();
        let (kind, name) = if key.is_empty() { ("root", "memory") } else { ("topic", key.as_str()) };
        let mut n = json!({ "id": node_id(key), "key": key, "kind": kind, "name": name, "title": b.topic.title, "children": kids, "own": b.own, "total": b.own, "marks": {} });
        if !key.is_empty() {
            n["parent"] = node_id(parent(key)).into();
        }
        n
    };
    Ok(ts.iter().map(node).collect())
}

fn api(mem: &Shared, model: &Arc<Model>, method: &Method, path: &str, query: &str, b: &Value) -> Result<Value, Bad> {
    let mut p = Vec::new();
    for x in path.trim_start_matches("/api/").split('/') {
        p.push(percent_decode_str(x).decode_utf8().or_else(|_| bad(400, "an address that cannot be read"))?.into_owned());
    }
    let p: Vec<&str> = p.iter().map(String::as_str).collect();
    let q = |k: &str| form_urlencoded::parse(query.as_bytes()).find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    let s = |k: &str| b.get(k).map(text_of).unwrap_or_default();
    let fact = |v: &str| number(&v.into(), 'F').map_or_else(|| bad(404, format!("no fact F{v}")), Ok);
    let you = By::you();
    let conn = |v: &str| v.parse::<u64>().or_else(|_| bad(404, "no such connector"));
    // what a package is made of: the topic, what the person says about it, the facts left out
    let pack = || -> Result<(String, About, Vec<u64>), Bad> {
        let about: About = serde_json::from_value(b["about"].clone()).or_else(|_| bad(400, "what the package says about itself cannot be read"))?;
        Ok((s("topic"), about, b["leave"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect()))
    };
    // the model asks for the memory itself
    match (method, &p[..]) {
        (Method::Get, ["model"]) => return Ok(model.status()),
        (Method::Post, ["model", "get"]) => {
            model.get();
            return Ok(model.status());
        }
        _ => {}
    }
    let mut mem = lock(mem);
    let done = |()| json!({ "ok": true });
    let out = match (method, &p[..]) {
        (Method::Get, ["rev"]) => json!({ "rev": mem.rev, "review": mem.waiting()? }),
        (Method::Get, ["knowledge"]) => json!({ "nodes": nodes(&mem)?, "services": [], "proposed": mem.review()?, "scratch": [], "budget": 0 }),
        (Method::Get, ["knowledge", "gaps"]) => json!({ "nodes": [] }),
        (Method::Get, ["review"]) => json!(mem.review()?),
        (Method::Get, ["search"]) => {
            let o = Search { topic: q("topic").unwrap_or_default(), k: 30, budget: None, at: q("at").map(Value::from) };
            json!(mem.search(&q("q").unwrap_or_default(), &o)?)
        }
        (Method::Get, ["topic"]) => {
            let key = q("key").unwrap_or_default();
            let t = mem.need_topic(&key)?;
            let mut facts = mem.items("topic", if key.is_empty() { "/" } else { &key })?;
            facts.retain(|x| x.kind == "fact");
            facts.iter_mut().try_for_each(|x| mem.as_shown(x))?;
            facts.sort_by_key(|x| std::cmp::Reverse(x.updated));
            json!({ "id": node_id(&key), "key": key, "title": t.title, "facts": facts, "docs": mem.docs(&key)? })
        }
        (Method::Post, ["topics"]) => json!(mem.add_topic(&s("parent"), &s("title"), "person")?),
        (Method::Post, ["topics", "rename"]) => done(mem.rename_topic(&s("key"), &s("title"))?),
        (Method::Post, ["topics", "remove"]) => done(mem.remove_topic(&s("key"))?),
        (Method::Post, ["facts"]) => json!(mem.add(&s("topic"), &s("text"), b["always"] == true, &ClaimIn::of(b), &you)?),
        (Method::Post, ["facts", id]) => {
            let given = |k: &str| b.get(k).map(text_of);
            let e = Edit { text: given("text"), topic: given("topic"), always: b.get("always").map(|v| v == true), since: b.get("since").cloned(), claim: ClaimIn::of(b) };
            json!(mem.edit(fact(id)?, e, &you)?)
        }
        (Method::Post, ["facts", id, "retire"]) => json!(mem.retire(fact(id)?, &you, "", b.get("until"), b["wrong"] == true)?),
        (Method::Post, ["facts", id, "erase"]) => done(mem.erase(fact(id)?)?),
        (Method::Post, ["facts", id, action @ ("confirm" | "reject" | "restore" | "still")]) => json!(mem.decide(fact(id)?, action)?),
        (Method::Get, ["docs", id]) => {
            let (d, items) = mem.doc(number(&(*id).into(), 'D').map_or_else(|| bad(404, format!("no document D{id}")), Ok)?)?;
            let mut v = json!(d);
            v["items"] = json!(items);
            v
        }
        (Method::Get, ["folders"]) => json!(mem.folders()?),
        (Method::Post, ["folders"]) => {
            let (f, sum) = mem.add_folder(&s("dir"), &s("topic"))?;
            let mut v = json!(sum);
            v["folder"] = json!(f);
            v
        }
        (Method::Post, ["folders", "sync"]) => json!(mem.sync_all()?),
        (Method::Post, ["folders", id, "remove"]) => done(mem.remove_folder(id.parse().or_else(|_| bad(404, "no such folder"))?)?),
        (Method::Get, ["export"]) => mem.export_branch(&q("topic").unwrap_or_default())?,
        (Method::Post, ["import"]) => mem.import_branch(&s("topic"), &b["file"])?,
        (Method::Get, ["borrowed"]) => json!(mem.borrowed(&q("q").unwrap_or_default(), 8, None)?),
        (Method::Post, ["borrowed", id, "mine"]) => json!(mem.make_mine(number(&(*id).into(), 'B').map_or_else(|| bad(404, "no such item"), Ok)?, &s("topic"))?),
        (Method::Get, ["connectors"]) => json!({ "connectors": mem.connectors()?, "published": mem.published()? }),
        (Method::Post, ["connectors"]) => json!(mem.connect(s("file").as_bytes(), b["key"].as_str())?),
        (Method::Post, ["connectors", "check"]) => mem.look_at(s("file").as_bytes()),
        (Method::Get, ["connectors", id]) => mem.connector_items(conn(id)?)?,
        (Method::Post, ["connectors", id]) => {
            let off = b["off"].as_array().map(|xs| xs.iter().map(text_of).collect());
            json!(mem.set_connector(conn(id)?, b["paused"].as_bool(), off)?)
        }
        (Method::Post, ["connectors", id, "remove"]) => done(mem.disconnect(conn(id)?)?),
        (Method::Post, ["packages", "draft"]) => {
            let (topic, about, leave) = pack()?;
            json!(mem.draft(&topic, &about, &leave)?)
        }
        (Method::Post, ["packages"]) => {
            let (topic, about, leave) = pack()?;
            mem.publish(&topic, &about, &leave, &s("seen"))?
        }
        (Method::Get, ["packages", id]) => mem.published_file(conn(id)?)?,
        _ => return bad(404, "no such address"),
    };
    Ok(out)
}

fn head<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn body(req: &mut Request, most: u64) -> Result<Value, Bad> {
    if req.body_length().is_some_and(|n| n as u64 > most) {
        return bad(413, "too large");
    }
    let mut text = Vec::new();
    req.as_reader().take(most + 1).read_to_end(&mut text).or_else(|_| bad(400, "a request that ended early"))?;
    if text.len() as u64 > most {
        return bad(413, "too large");
    }
    if text.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&text).or_else(|_| bad(400, "not JSON"))
}

fn answer(req: &mut Request, mem: &Shared, model: &Arc<Model>, port: u16) -> Result<Answer, Bad> {
    // only this machine's own names (a web site whose name points at 127.0.0.1 is refused), and only this page's own
    // requests: another site's page has another Origin, and cannot send JSON without asking first
    let host = head(req, "host").unwrap_or("").to_string();
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return bad(403, "open it as http://127.0.0.1");
    }
    let other = || bad(403, "another site may not use this address");
    if head(req, "origin").is_some_and(|o| o != format!("http://{host}")) {
        return other();
    }
    let target = req.url().to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let page = PAGE.iter().find(|(p, ..)| *p == path);
    if head(req, "sec-fetch-site").is_some_and(|s| s != "same-origin" && s != "none") && !(page.is_some() && head(req, "sec-fetch-mode") == Some("navigate")) {
        return other();
    }
    let method = req.method().clone();
    let post = method == Method::Post;
    let kind = head(req, "content-type").unwrap_or("").split(';').next().unwrap_or("").trim();
    if post && !kind.eq_ignore_ascii_case("application/json") {
        return bad(415, "send JSON");
    }
    let json = |v: &Value| Answer { status: 200, kind: Some(JSON), data: v.to_string().into_bytes() };
    if path == "/mcp" {
        if !post {
            return bad(405, "this MCP server answers POST only");
        }
        let m = body(req, MAX_BODY)?;
        return Ok(match mcp::handle(&mut lock(mem), &m, "AI")? {
            Some(a) => json(&a),
            None => Answer { status: 202, kind: None, data: vec![] },
        });
    }
    if path.starts_with("/api/") {
        let most = if matches!(path, "/api/connectors/check" | "/api/connectors") { MAX_PACK_BODY } else { MAX_BODY };
        let b = if post { body(req, most)? } else { json!({}) };
        return Ok(json(&api(mem, model, &method, path, query, &b)?));
    }
    match page {
        Some((_, kind, text)) if method == Method::Get => Ok(Answer { status: 200, kind: Some(kind), data: text.as_bytes().to_vec() }),
        _ => bad(404, "no such page"),
    }
}

fn respond(mut req: Request, mem: &Shared, model: &Arc<Model>, port: u16) {
    let a = answer(&mut req, mem, model, port).unwrap_or_else(|e| {
        let msg = if e.status == 500 {
            eprintln!("{} {}: {}", req.method(), req.url().split('?').next().unwrap_or(""), e.msg);
            "something went wrong here: see the terminal".to_string()
        } else {
            e.msg
        };
        Answer { status: e.status, kind: Some(JSON), data: json!({ "error": msg }).to_string().into_bytes() }
    });
    let mut r = Response::from_data(a.data).with_status_code(a.status);
    let extra = [a.kind.map(|k| ("content-type", k)), (a.status == 405).then_some(("allow", "POST"))];
    for (k, v) in HEAD.into_iter().chain(extra.into_iter().flatten()) {
        if let Ok(h) = Header::from_bytes(k, v) {
            r.add_header(h);
        }
    }
    let _ = req.respond(r);
}

/// Listens on 127.0.0.1 only, in the background. Returns the port.
pub fn serve(mem: Shared, model: Arc<Model>, port: u16) -> std::io::Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let port = l.local_addr()?.port();
    let server = Arc::new(Server::from_listener(l, None).map_err(|e| std::io::Error::other(e.to_string()))?);
    for _ in 0..4 {
        let (server, mem, model) = (server.clone(), mem.clone(), model.clone());
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                respond(req, &mem, &model, port);
            }
        });
    }
    Ok(port)
}
