//! The commands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kurwa_core::chain::{hex, Row};
use kurwa_core::{Doc, Filter, Query, Store, Val};
use serde_json::{json, Map, Value};

use crate::mask::{Masker, Shown};
use crate::open::{open, Opened, Writer};
use crate::out::{bytes, clip, opt_time, parse_iso, time, Style, Table};
use crate::{Cli, Cmd};

pub struct Ctx {
    pub st: Style,
    pub m: Masker,
    pub json: bool,
}

pub fn run(cli: &Cli) -> Result<u8, String> {
    let cx = Ctx { st: Style::new(&cli.color), m: Masker { on: !cli.show_secrets }, json: cli.json };
    let history = matches!(cli.cmd, Cmd::Get { .. });
    let dir = match &cli.cmd {
        Cmd::Open { dir } => dir.clone(),
        _ => cli.dir.clone(),
    };
    let o = match open(&dir, cli.snapshot, history) {
        Ok(o) => o,
        // a store that cannot be opened is a failed verification, not a usage error
        Err(e) if matches!(cli.cmd, Cmd::Verify) => {
            if cx.json {
                print_json(&json!({"ok": false, "problems": [format!("open: {e}")], "warnings": [], "checks": []}));
            } else {
                println!("{}  open: {e}", cx.st.red("FAIL"));
            }
            return Ok(1);
        }
        Err(e) => return Err(e),
    };
    match &cli.cmd {
        Cmd::Open { .. } => summary(&cx, &o),
        Cmd::Stats => stats(&cx, &o),
        Cmd::Ls { collection, prefix, limit, cursor, field, preview, expired } => match collection {
            None => list_collections(&cx, &o),
            Some(c) => ls(&cx, &o, c, prefix.as_deref().unwrap_or(""), *limit, cursor.as_deref(), field, *preview, *expired),
        },
        Cmd::Get { collection, key, raw, full, history } => get(&cx, &o, collection, key, *raw, *full, *history),
        Cmd::Search { collection, text, k, mode, model, field } => search(&cx, &o, collection, text, *k, mode, model.as_deref(), field),
        Cmd::Verify => verify(&cx, &o),
        #[cfg(feature = "ui")]
        Cmd::Connector => return Err("connector comes first: kurwa connector check FILE".into()),
        #[cfg(feature = "ui")]
        Cmd::Ui => return Err("ui comes first: kurwa ui --dir DIR".into()),
        #[cfg(feature = "tui")]
        Cmd::Tui => crate::tui::run(&o, &cx.m).map(|_| 0),
    }
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

// ------------------------------------------------------------------------------------------------ targets

pub enum Target {
    Records(String),
    Cache,
    Counters,
    Chains,
    Chain(String),
}

fn tokens(name: &str) -> Vec<&str> {
    name.split([':', '.', '/']).filter(|t| !t.is_empty()).collect()
}

/// A name as given: a record collection by its exact name, `cache`, `counters`, `chains`, `chain:<name>` or a chain's
/// own name, else the one collection that has it as a part of its name (`facts` for `rec.facts` or `facts:hs`).
pub fn resolve(s: &Store, name: &str) -> Result<Target, String> {
    let colls = s.collections();
    if colls.iter().any(|c| c == name) {
        return Ok(Target::Records(name.to_string()));
    }
    match name {
        "cache" | "@cache" => return Ok(Target::Cache),
        "counters" | "@counters" => return Ok(Target::Counters),
        "chains" | "@chains" => return Ok(Target::Chains),
        _ => {}
    }
    let chains: Vec<String> = s.chains().into_iter().map(|c| c.name).collect();
    if let Some(c) = name.strip_prefix("chain:").or_else(|| name.strip_prefix("@chain:")) {
        return if chains.iter().any(|x| x == c) { Ok(Target::Chain(c.to_string())) } else { Err(format!("no chain \"{c}\" (chains: {})", list_or_none(&chains))) };
    }
    if chains.iter().any(|x| x == name) {
        return Ok(Target::Chain(name.to_string()));
    }
    let hits: Vec<&String> = colls.iter().filter(|c| tokens(c).contains(&name)).collect();
    match hits.len() {
        1 => Ok(Target::Records(hits[0].clone())),
        0 => Err(format!("no collection \"{name}\" (collections: {}; also cache, counters, chains)", list_or_none(&colls))),
        _ => Err(format!("\"{name}\" is a part of several collections: {}; give the whole name", hits.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

fn list_or_none(v: &[String]) -> String {
    if v.is_empty() {
        "none".into()
    } else {
        v.join(", ")
    }
}

// ------------------------------------------------------------------------------------------------ record helpers

const TIME_NAMES: &[&str] = &["updated_at", "updatedAt", "updated", "modified_at", "modified", "mtime", "at", "ts", "time", "timestamp", "created_at", "createdAt", "created"];

fn as_ms(n: f64) -> Option<i64> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    // seconds, ms or µs since the epoch
    Some(if n < 1e11 { (n * 1000.0) as i64 } else if n < 1e14 { n as i64 } else { (n / 1000.0) as i64 })
}

/// When the record was last changed, as far as it says: an indexed time field, else a time field of its JSON body.
pub fn record_time(d: &Doc) -> Option<i64> {
    for name in TIME_NAMES {
        if let Some((_, Val::Int(i))) = d.fields.iter().find(|(n, _)| &**n == *name) {
            if let Some(t) = as_ms(*i as f64) {
                return Some(t);
            }
        }
    }
    let v: Value = serde_json::from_slice(&d.body).ok()?;
    let o = v.as_object()?;
    for name in TIME_NAMES {
        match o.get(*name) {
            Some(Value::Number(n)) => {
                if let Some(t) = n.as_f64().and_then(as_ms) {
                    return Some(t);
                }
            }
            Some(Value::String(s)) => {
                if let Some(t) = parse_iso(s).or_else(|| s.parse::<f64>().ok().and_then(as_ms)) {
                    return Some(t);
                }
            }
            _ => {}
        }
    }
    None
}

fn val_str(v: &Val) -> String {
    match v {
        Val::Int(i) => i.to_string(),
        Val::Str(s) => s.to_string(),
    }
}

fn val_json(v: &Val) -> Value {
    match v {
        Val::Int(i) => json!(i),
        Val::Str(s) => json!(&**s),
    }
}

fn parse_field(s: &str) -> Result<(String, Val), String> {
    let (n, v) = s.split_once('=').ok_or_else(|| format!("--field {s}: name=value"))?;
    Ok((n.to_string(), v.parse::<i64>().map(Val::Int).unwrap_or_else(|_| Val::Str(v.into()))))
}

fn preview_of(m: &Masker, d: &Doc) -> String {
    if let Some((_, t)) = d.text.first() {
        return m.text(t);
    }
    match m.value(&d.body) {
        Shown::Json(Value::Object(o)) => {
            for k in ["text", "heading", "title", "name", "summary", "path", "kind"] {
                if let Some(Value::String(s)) = o.get(k) {
                    return s.clone();
                }
            }
            Value::Object(o).to_string()
        }
        s => s.compact(),
    }
}

/// A workspace a record collection, a record or a cache key belongs to (by the conventions of devops-operator: an
/// indexed field `ws`, a collection `<kind>:<ws>`, a cache key `<kind>:<ws>:<rest>`).
const WS_FIELDS: &[&str] = &["ws", "workspace", "profile"];

fn ws_of_name(name: &str) -> Option<String> {
    let (_, ws) = name.split_once(':')?;
    (!ws.is_empty() && !ws.contains(':')).then(|| ws.to_string())
}

fn ws_of_cache_key(k: &str) -> Option<String> {
    let t: Vec<&str> = k.splitn(3, ':').collect();
    (t.len() == 3 && !t[1].is_empty()).then(|| t[1].to_string())
}

// ------------------------------------------------------------------------------------------------ open / stats

fn writer_text(w: &Writer) -> String {
    match w {
        Writer::Active(Some(p)) => format!("a writer has it open (pid {p})"),
        Writer::Active(None) => "a writer has it open".into(),
        Writer::None => "no writer has it open".into(),
        Writer::Unknown => "writer unknown".into(),
    }
}

fn writer_json(w: &Writer) -> Value {
    match w {
        Writer::Active(p) => json!({"active": true, "pid": p}),
        Writer::None => json!({"active": false}),
        Writer::Unknown => json!({"active": null}),
    }
}

fn summary(cx: &Ctx, o: &Opened) -> Result<u8, String> {
    let s = o.store.stats();
    let chains = o.store.chains();
    let rows: u64 = chains.iter().map(|c| c.rows).sum();
    if cx.json {
        print_json(&json!({
            "dir": o.dir.display().to_string(), "read_only": true, "copy": o.copy.is_some(), "writer": writer_json(&o.writer),
            "generation": o.rep.generation, "collections": s.collections, "records": s.docs, "vectors": s.vectors,
            "cache_entries": s.cache_entries, "counters": s.counters, "chains": chains.len(), "chain_rows": rows,
            "attempts": o.rep.attempts,
        }));
        return Ok(0);
    }
    let st = cx.st;
    println!("{} {}  {}", st.bold("store"), o.dir.display(), st.dim(&format!("opened read-only{}; {}", if o.copy.is_some() { " from a private copy" } else { "" }, writer_text(&o.writer))));
    println!("generation {}: {} collections, {} records, {} vectors, {} cache entries, {} counters, {} chains ({} rows)", o.rep.generation, s.collections, s.docs, s.vectors, s.cache_entries, s.counters, chains.len(), rows);
    println!("{}", st.dim("a picture of the last consistent state (the snapshot and the whole frames of its log); `kurwa stats` for details"));
    Ok(0)
}

struct CollRow {
    info: kurwa_core::readonly::CollInfo,
    last: Option<i64>,
    ws: BTreeMap<String, usize>,
}

fn coll_rows(s: &Store) -> Vec<CollRow> {
    let mut out = Vec::new();
    for name in s.collections() {
        let Some(info) = s.collection_info(&name) else { continue };
        let mut last: Option<i64> = None;
        for id in s.ids(&name) {
            if let Some(d) = s.get(&name, id) {
                if let Some(t) = record_time(&d) {
                    last = Some(last.map_or(t, |l: i64| l.max(t)));
                }
            }
        }
        let mut ws = BTreeMap::new();
        if let Some(f) = WS_FIELDS.iter().find(|f| info.fields.iter().any(|(n, _)| n == *f)) {
            for (v, k) in s.field_values(&name, f) {
                *ws.entry(val_str(&v)).or_default() += k;
            }
        } else if let Some(w) = ws_of_name(&name) {
            ws.insert(w, info.records);
        }
        out.push(CollRow { info, last, ws });
    }
    out
}

fn stats(cx: &Ctx, o: &Opened) -> Result<u8, String> {
    let s = &o.store;
    let rep = &o.rep;
    let rows = coll_rows(s);
    let now = kurwa_core::now_ms();
    let cache_all = s.cache_entries("", None, usize::MAX, true);
    let cache_live = cache_all.iter().filter(|e| e.expires_at == 0 || e.expires_at > now).count();
    let cache_bytes: u64 = cache_all.iter().map(|e| (e.bytes + e.key.len()) as u64).sum();
    let mut cache_prefix: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for e in &cache_all {
        let p = e.key.split(':').next().unwrap_or("").to_string();
        let x = cache_prefix.entry(p).or_default();
        x.0 += 1;
        x.1 += e.bytes as u64;
    }
    let counters = s.counters();
    let counters_live = counters.iter().filter(|c| c.expires_at == 0 || c.expires_at > now).count();
    let mut counter_prefix: BTreeMap<String, usize> = BTreeMap::new();
    for c in &counters {
        *counter_prefix.entry(c.name.split(':').next().unwrap_or("").to_string()).or_default() += 1;
    }
    let chains = s.chains();
    let mut files: Vec<(String, u64, Option<i64>)> = Vec::new();
    let src = o.copy.as_ref().map_or(o.dir.as_path(), |t| t.0.as_path());
    if let Ok(rd) = std::fs::read_dir(src) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
                    files.push((e.file_name().to_string_lossy().to_string(), m.len(), mt));
                }
            }
        }
    }
    files.sort();
    let disk: u64 = files.iter().map(|f| f.1).sum();
    // workspaces
    let mut ws: BTreeMap<String, (usize, usize, BTreeSet<String>)> = BTreeMap::new();
    for r in &rows {
        for (w, k) in &r.ws {
            let e = ws.entry(w.clone()).or_default();
            e.0 += k;
            e.2.insert(r.info.name.clone());
        }
    }
    // a cache key's second part counts only when records name that workspace (keys such as meta:migrated:… do not)
    for e in &cache_all {
        if let Some(w) = ws_of_cache_key(&e.key) {
            if let Some(x) = ws.get_mut(&w) {
                x.1 += 1;
            }
        }
    }
    let audit = |c: &kurwa_core::readonly::ChainInfo| s.chain_verify(&c.name).map(|v| v.ok).ok();

    if cx.json {
        let colls: Vec<Value> = rows
            .iter()
            .map(|r| {
                let i = &r.info;
                let lg = rep.log.get(&i.name).cloned().unwrap_or_default();
                json!({
                    "name": i.name, "records": i.records, "vectors": i.vectors, "dim": i.dim, "text_docs": i.text_docs,
                    "index_entries": i.index_entries, "fields": i.fields.iter().map(|(n, k)| json!({"name": n, "values": k})).collect::<Vec<_>>(),
                    "body_bytes": i.body_bytes, "text_bytes": i.text_bytes,
                    "snapshot_bytes": {"records": i.snapshot_record_bytes, "text_index": i.snapshot_text_index_bytes, "vectors": i.snapshot_vector_bytes},
                    "log_since_snapshot": {"puts": lg.puts, "overwrites": lg.overwrites, "deletes": lg.deletes, "drops": lg.drops, "put_bytes": lg.put_bytes},
                    "live": i.records, "tombstones_in_log": lg.deletes,
                    "last_write": r.last, "workspaces": r.ws,
                })
            })
            .collect();
        print_json(&json!({
            "dir": o.dir.display().to_string(), "read_only": true, "copy": o.copy.is_some(), "writer": writer_json(&o.writer),
            "generation": rep.generation, "attempts": rep.attempts, "superseded": rep.superseded,
            "files": files.iter().map(|(n, b, t)| json!({"name": n, "bytes": b, "mtime": t})).collect::<Vec<_>>(),
            "disk_bytes": disk, "segments": files.iter().filter(|f| f.0 == "snapshot" || f.0.ends_with(".log")).count(),
            "snapshot": {"bytes": rep.snapshot_bytes, "mtime": rep.snapshot_mtime},
            "wal": {"bytes": rep.wal_bytes, "file_bytes": rep.wal_file_bytes, "frames": rep.wal_frames, "tail_bytes": rep.wal_tail_bytes, "mtime": rep.wal_mtime,
                    "cache_sets": rep.cache_sets, "cache_deletes": rep.cache_deletes, "counter_sets": rep.counter_sets},
            "memory": {"rss_added_bytes": o.rss_added},
            "collections": colls,
            "cache": {"entries": cache_all.len(), "live": cache_live, "expired": cache_all.len() - cache_live, "bytes": cache_bytes,
                      "by_prefix": cache_prefix.iter().map(|(p, (n, b))| (p.clone(), json!({"entries": n, "bytes": b}))).collect::<Map<_, _>>()},
            "counters": {"count": counters.len(), "live": counters_live, "by_prefix": counter_prefix},
            "chains": chains.iter().map(|c| json!({"name": c.name, "rows": c.rows, "bytes": c.bytes, "head": hex(&c.head), "last_at": c.last_at, "verified": audit(c)})).collect::<Vec<_>>(),
            "workspaces": ws.iter().map(|(w, (r, c, cs))| (w.clone(), json!({"records": r, "cache_entries": c, "collections": cs}))).collect::<Map<_, _>>(),
        }));
        return Ok(0);
    }
    let st = cx.st;
    println!("{} {}  {}", st.bold("store"), o.dir.display(), st.dim(&format!("read-only{}; {}", if o.copy.is_some() { ", private copy" } else { "" }, writer_text(&o.writer))));
    println!(
        "generation {}   snapshot {} ({})   log {} in {} frames ({}), file {}{}   (times UTC)",
        rep.generation,
        bytes(rep.snapshot_bytes),
        opt_time(rep.snapshot_mtime),
        bytes(rep.wal_bytes),
        rep.wal_frames,
        opt_time(rep.wal_mtime),
        bytes(rep.wal_file_bytes),
        if rep.wal_tail_bytes > 0 { format!(", {} of a write in flight", bytes(rep.wal_tail_bytes)) } else { String::new() }
    );
    if rep.superseded {
        println!("{}", st.yellow("the writer compacted during every read: this is an older (consistent) state; run again or use --snapshot"));
    }
    println!("disk {} in {} files ({} segments)   memory +{} RSS to hold it (this process)", bytes(disk), files.len(), files.iter().filter(|f| f.0 == "snapshot" || f.0.ends_with(".log")).count(), o.rss_added.map_or("?".into(), bytes));
    println!();
    let mut t = Table::new(&["COLLECTION", "RECORDS", "VECTORS", "DIM", "TEXT", "INDEX", "BODIES", "SNAPSHOT", "TEXT IDX", "VEC IDX", "LOG +/~/-", "LAST WRITE (UTC)"]);
    for r in &rows {
        let i = &r.info;
        let lg = rep.log.get(&i.name).cloned().unwrap_or_default();
        t.row(vec![
            i.name.clone(),
            i.records.to_string(),
            i.vectors.to_string(),
            if i.dim > 0 { i.dim.to_string() } else { "-".into() },
            i.text_docs.to_string(),
            i.index_entries.to_string(),
            bytes(i.body_bytes),
            bytes(i.snapshot_record_bytes),
            bytes(i.snapshot_text_index_bytes),
            bytes(i.snapshot_vector_bytes),
            format!("{}/{}/{}", lg.puts, lg.overwrites, lg.deletes),
            opt_time(r.last),
        ]);
    }
    if t.is_empty() {
        println!("{}", st.dim("no record collections"));
    } else {
        print!("{}", t.render(st));
        println!("{}", st.dim("LOG +/~/-: puts / overwrites / deletes in the log since the last snapshot (dead versions until the next compaction)"));
    }
    println!();
    println!("{} {} entries ({} live, {} expired), {}; writes since snapshot: {} sets, {} deletes", st.bold("cache"), cache_all.len(), cache_live, cache_all.len() - cache_live, bytes(cache_bytes), rep.cache_sets, rep.cache_deletes);
    if !cache_prefix.is_empty() {
        println!("  by prefix: {}", cache_prefix.iter().map(|(p, (n, b))| format!("{p} {n} ({})", bytes(*b))).collect::<Vec<_>>().join(", "));
    }
    println!("{} {} ({} live); writes since snapshot: {}", st.bold("counters"), counters.len(), counters_live, rep.counter_sets);
    if !counter_prefix.is_empty() {
        println!("  by prefix: {}", counter_prefix.iter().map(|(p, n)| format!("{p} {n}")).collect::<Vec<_>>().join(", "));
    }
    println!();
    if chains.is_empty() {
        println!("{} none", st.bold("chains"));
    } else {
        let mut t = Table::new(&["CHAIN", "ROWS", "BYTES", "HEAD", "LAST ROW (UTC)", "VERIFIED"]);
        for c in &chains {
            t.row(vec![
                c.name.clone(),
                c.rows.to_string(),
                bytes(c.bytes),
                hex(&c.head)[..16].to_string(),
                opt_time(c.last_at),
                match audit(c) {
                    Some(true) => st.green("ok"),
                    Some(false) => st.red("BROKEN"),
                    None => st.yellow("?"),
                },
            ]);
        }
        print!("{}", t.render(st));
    }
    if !ws.is_empty() {
        println!();
        let mut t = Table::new(&["WORKSPACE", "RECORDS", "CACHE", "COLLECTIONS"]);
        for (w, (r, c, cs)) in &ws {
            t.row(vec![w.clone(), r.to_string(), c.to_string(), cs.iter().cloned().collect::<Vec<_>>().join(", ")]);
        }
        print!("{}", t.render(st));
    }
    Ok(0)
}

fn list_collections(cx: &Ctx, o: &Opened) -> Result<u8, String> {
    let s = &o.store;
    let now = kurwa_core::now_ms();
    let mut items: Vec<(String, &str, usize)> = Vec::new();
    for c in s.collections() {
        items.push((c.clone(), "records", s.count(&c)));
    }
    items.push(("cache".into(), "cache", s.cache_entries("", None, usize::MAX, false).len()));
    items.push(("counters".into(), "counters", s.counters().iter().filter(|c| c.expires_at == 0 || c.expires_at > now).count()));
    for c in s.chains() {
        items.push((format!("chain:{}", c.name), "chain", c.rows as usize));
    }
    if cx.json {
        print_json(&Value::Array(items.iter().map(|(n, k, c)| json!({"name": n, "kind": k, "count": c})).collect()));
        return Ok(0);
    }
    let mut t = Table::new(&["NAME", "KIND", "COUNT"]);
    for (n, k, c) in items {
        t.row(vec![n, k.to_string(), c.to_string()]);
    }
    print!("{}", t.render(cx.st));
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ ls

#[allow(clippy::too_many_arguments)]
fn ls(cx: &Ctx, o: &Opened, coll: &str, prefix: &str, limit: usize, cursor: Option<&str>, field: &[String], preview: bool, expired: bool) -> Result<u8, String> {
    let s = &o.store;
    let now = kurwa_core::now_ms();
    let st = cx.st;
    let mut next: Option<String> = None;
    let mut out: Vec<Value> = Vec::new();
    let mut t: Table;
    match resolve(s, coll)? {
        Target::Records(c) => {
            let filters: Vec<(String, Val)> = field.iter().map(|f| parse_field(f)).collect::<Result<_, _>>()?;
            let after = match cursor {
                Some(x) => Some(x.parse::<u64>().map_err(|_| format!("--cursor {x}: a record id"))?),
                None => None,
            };
            let mut heads = vec!["ID", "BYTES", "UPDATED", "FIELDS"];
            if preview {
                heads.push("PREVIEW");
            }
            t = Table::new(&heads);
            let mut n = 0;
            let mut last_shown: Option<u64> = None;
            for id in s.ids_after(&c, after, usize::MAX) {
                if !id.to_string().starts_with(prefix) {
                    continue;
                }
                let Some(d) = s.get(&c, id) else { continue };
                if !filters.iter().all(|(fname, fv)| d.fields.iter().any(|(n, v)| **n == **fname && v == fv)) {
                    continue;
                }
                if n == limit {
                    next = last_shown.map(|x| x.to_string());
                    break;
                }
                n += 1;
                last_shown = Some(id);
                let fields: Vec<String> = d.fields.iter().map(|(n, v)| format!("{n}={}", cx.m.text(&val_str(v)))).collect();
                let pv = preview.then(|| preview_of(&cx.m, &d));
                if cx.json {
                    let mut e = json!({"id": id, "bytes": d.body.len(), "updated": record_time(&d), "fields": d.fields.iter().map(|(n, v)| json!([&**n, val_json(v)])).collect::<Vec<_>>()});
                    if let Some(p) = &pv {
                        e["preview"] = json!(clip(p, 200));
                    }
                    out.push(e);
                } else {
                    let mut r = vec![id.to_string(), d.body.len().to_string(), opt_time(record_time(&d)), clip(&fields.join(" "), 60)];
                    if let Some(p) = pv {
                        r.push(clip(&p, 70));
                    }
                    t.row(r);
                }
            }
        }
        Target::Cache => {
            let mut heads = vec!["KEY", "BYTES", "EXPIRES"];
            if preview {
                heads.push("PREVIEW");
            }
            t = Table::new(&heads);
            let mut es = s.cache_entries(prefix, cursor, limit + 1, expired);
            if es.len() > limit {
                es.truncate(limit);
                next = es.last().map(|e| e.key.clone());
            }
            for e in es {
                let pv = if preview { s.cache_raw(&e.key).map(|(v, _)| cx.m.value(&v).compact()) } else { None };
                let exp = if e.expires_at == 0 { "never".to_string() } else if e.expires_at <= now { format!("{} (expired)", time(e.expires_at)) } else { time(e.expires_at) };
                if cx.json {
                    let mut j = json!({"key": e.key, "bytes": e.bytes, "expires_at": if e.expires_at == 0 { Value::Null } else { json!(e.expires_at) }});
                    if let Some(p) = &pv {
                        j["preview"] = json!(clip(p, 200));
                    }
                    out.push(j);
                } else {
                    let mut r = vec![e.key.clone(), e.bytes.to_string(), exp];
                    if let Some(p) = pv {
                        r.push(clip(&p, 70));
                    }
                    t.row(r);
                }
            }
        }
        Target::Counters => {
            t = Table::new(&["NAME", "VALUE", "EXPIRES"]);
            let all: Vec<_> = s.counters().into_iter().filter(|c| c.name.starts_with(prefix) && cursor.is_none_or(|x| c.name.as_str() > x) && (expired || c.expires_at == 0 || c.expires_at > now)).collect();
            for (i, c) in all.iter().enumerate() {
                if i == limit {
                    next = Some(all[i - 1].name.clone());
                    break;
                }
                if cx.json {
                    out.push(json!({"name": c.name, "value": c.value, "expires_at": if c.expires_at == 0 { Value::Null } else { json!(c.expires_at) }}));
                } else {
                    t.row(vec![c.name.clone(), c.value.to_string(), if c.expires_at == 0 { "never".into() } else { time(c.expires_at) }]);
                }
            }
        }
        Target::Chains => {
            t = Table::new(&["CHAIN", "ROWS", "BYTES", "HEAD", "LAST ROW"]);
            for c in s.chains().into_iter().filter(|c| c.name.starts_with(prefix)) {
                if cx.json {
                    out.push(json!({"name": c.name, "rows": c.rows, "bytes": c.bytes, "head": hex(&c.head), "last_at": c.last_at}));
                } else {
                    t.row(vec![c.name.clone(), c.rows.to_string(), bytes(c.bytes), hex(&c.head)[..16].to_string(), opt_time(c.last_at)]);
                }
            }
        }
        Target::Chain(c) => {
            t = Table::new(&["SEQ", "AT", "ACTOR", "KIND", "TASK", "HASH"]);
            let from = match cursor {
                Some(x) => x.parse::<u64>().map_err(|_| format!("--cursor {x}: a row number"))? + 1,
                None => 1,
            };
            let rows = s.chain_read(&c, from, limit + 1).map_err(|e| e.to_string())?;
            let more = rows.len() > limit;
            for r in rows.iter().take(limit) {
                if cx.json {
                    out.push(json!({"seq": r.seq, "at": r.at, "actor": cx.m.text(&r.actor), "kind": r.kind, "task": r.task, "hash": hex(&r.hash)}));
                } else {
                    t.row(vec![r.seq.to_string(), time(r.at), clip(&cx.m.text(&r.actor), 24), r.kind.clone(), r.task.clone().unwrap_or_default(), hex(&r.hash)[..16].to_string()]);
                }
            }
            if more {
                next = rows.get(limit - 1).map(|r| r.seq.to_string());
            }
        }
    }
    if cx.json {
        print_json(&json!({"items": out, "next": next}));
    } else {
        if t.is_empty() {
            println!("{}", st.dim("nothing"));
        } else {
            print!("{}", t.render(st));
        }
        if let Some(n) = next {
            println!("{}", st.dim(&format!("more: --cursor {n}")));
        }
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ get

fn vector_json(v: &[f32], full: bool) -> Value {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    let shown: Vec<f32> = if full { v.to_vec() } else { v.iter().take(8).copied().collect() };
    json!({"dim": v.len(), "norm": norm, "values": shown, "quantized": "int8 of a unit vector"})
}

fn get(cx: &Ctx, o: &Opened, coll: &str, key: &str, raw: bool, full: bool, history: bool) -> Result<u8, String> {
    let s = &o.store;
    let st = cx.st;
    match resolve(s, coll)? {
        Target::Records(c) => {
            let id: u64 = key.parse().map_err(|_| format!("{key}: a record id is a whole number"))?;
            let versions = o.rep.history.get(&(c.clone(), id)).cloned().unwrap_or_default();
            let Some(d) = s.get(&c, id) else {
                if !versions.is_empty() && !cx.json {
                    println!("{}", st.yellow(&format!("{c}/{id} was deleted; {} versions in the log", versions.len())));
                }
                eprintln!("kurwa: no record {id} in {c}");
                return Ok(1);
            };
            if raw {
                if cx.m.on {
                    println!("{}", cx.m.value(&d.body).compact());
                } else {
                    use std::io::Write;
                    let mut o = std::io::stdout();
                    let _ = o.write_all(&d.body).and_then(|_| o.write_all(b"\n"));
                }
                return Ok(0);
            }
            let vec = s.vector_of(&c, id);
            let hist: Vec<Value> = versions
                .iter()
                .map(|v| {
                    let mut j = json!({"frame": v.frame, "deleted": v.doc.is_none()});
                    if let Some(dd) = &v.doc {
                        j["bytes"] = json!(dd.body.len());
                        j["updated"] = json!(record_time(dd));
                        if history {
                            j["body"] = cx.m.value(&dd.body).to_json();
                        }
                    }
                    j
                })
                .collect();
            if cx.json {
                print_json(&json!({
                    "collection": c, "id": id, "bytes": d.body.len(), "updated": record_time(&d),
                    "fields": d.fields.iter().map(|(n, v)| json!([&**n, val_json(v)])).collect::<Vec<_>>(),
                    "text": d.text.iter().map(|(w, t)| json!({"weight": w, "text": cx.m.text(t)})).collect::<Vec<_>>(),
                    "vector": vec.as_ref().map(|v| vector_json(v, full)),
                    "body": cx.m.value(&d.body).to_json(),
                    "versions_in_log": hist,
                }));
                return Ok(0);
            }
            println!("{} {c}/{id}   {}   updated {}", st.bold("record"), bytes(d.body.len() as u64), opt_time(record_time(&d)));
            if !d.fields.is_empty() {
                println!("{} {}", st.bold("fields"), d.fields.iter().map(|(n, v)| format!("{n}={}", cx.m.text(&val_str(v)))).collect::<Vec<_>>().join("  "));
            }
            for (w, t) in &d.text {
                println!("{} (weight {w}) {}", st.bold("text"), cx.m.text(t));
            }
            if let Some(v) = &vec {
                let j = vector_json(v, full);
                let vals: Vec<String> = j["values"].as_array().unwrap().iter().map(|x| format!("{:.4}", x.as_f64().unwrap_or(0.0))).collect();
                println!("{} dim {}  norm {:.4}  [{}{}]  {}", st.bold("vector"), v.len(), j["norm"].as_f64().unwrap_or(0.0), vals.join(", "), if full || v.len() <= 8 { "" } else { ", …" }, st.dim("(int8 of a unit vector)"));
            }
            println!("{}", st.bold("body"));
            println!("{}", cx.m.value(&d.body).pretty());
            if !versions.is_empty() {
                println!();
                println!("{} {} in the log since the last snapshot", st.bold("versions"), versions.len());
                for (v, j) in versions.iter().zip(&hist) {
                    let at = match v.frame {
                        None => "snapshot".to_string(),
                        Some(f) => format!("frame {f}"),
                    };
                    match &v.doc {
                        None => println!("  {at}: deleted"),
                        Some(dd) => {
                            println!("  {at}: {} updated {}", bytes(dd.body.len() as u64), opt_time(record_time(dd)));
                            if history {
                                println!("    {}", j["body"]);
                            }
                        }
                    }
                }
            }
            Ok(0)
        }
        Target::Cache => {
            let Some((v, exp)) = s.cache_raw(key) else {
                eprintln!("kurwa: no cache entry {key}");
                return Ok(1);
            };
            let shown = cx.m.value(&v);
            if cx.json {
                print_json(&json!({"key": key, "bytes": v.len(), "expires_at": if exp == 0 { Value::Null } else { json!(exp) }, "expired": exp != 0 && exp <= kurwa_core::now_ms(), "value": shown.to_json()}));
            } else if raw {
                println!("{}", if cx.m.on { shown.compact() } else { String::from_utf8_lossy(&v).to_string() });
            } else {
                println!("{} {key}   {}   expires {}", st.bold("cache"), bytes(v.len() as u64), if exp == 0 { "never".into() } else { time(exp) });
                println!("{}", shown.pretty());
            }
            Ok(0)
        }
        Target::Counters => {
            let Some(c) = s.counters().into_iter().find(|c| c.name == key) else {
                eprintln!("kurwa: no counter {key}");
                return Ok(1);
            };
            if cx.json {
                print_json(&json!({"name": c.name, "value": c.value, "expires_at": if c.expires_at == 0 { Value::Null } else { json!(c.expires_at) }}));
            } else {
                println!("{} {} = {}   expires {}", st.bold("counter"), c.name, c.value, if c.expires_at == 0 { "never".into() } else { time(c.expires_at) });
            }
            Ok(0)
        }
        Target::Chains => Err("give a chain: chain:<name> <seq>".into()),
        Target::Chain(c) => {
            let seq: u64 = key.parse().map_err(|_| format!("{key}: a row number"))?;
            let rows = s.chain_read(&c, seq, 1).map_err(|e| e.to_string())?;
            let Some(r) = rows.into_iter().next().filter(|r| r.seq == seq) else {
                eprintln!("kurwa: no row {seq} in chain {c}");
                return Ok(1);
            };
            print_row(cx, &c, &r);
            Ok(0)
        }
    }
}

fn print_row(cx: &Ctx, chain: &str, r: &Row) {
    let data = cx.m.value(r.data.as_bytes());
    if cx.json {
        print_json(&json!({"chain": chain, "seq": r.seq, "at": r.at, "task": r.task, "actor": cx.m.text(&r.actor), "kind": r.kind, "data": data.to_json(), "prev": hex(&r.prev), "hash": hex(&r.hash)}));
        return;
    }
    let st = cx.st;
    println!("{} {chain}#{}   {}   {} {}", st.bold("row"), r.seq, time(r.at), cx.m.text(&r.actor), st.cyan(&r.kind));
    if let Some(t) = &r.task {
        println!("task {t}");
    }
    println!("prev {}\nhash {}", hex(&r.prev), hex(&r.hash));
    println!("{}", data.pretty());
}

// ------------------------------------------------------------------------------------------------ search

pub fn find_model(given: Option<&Path>) -> Option<std::path::PathBuf> {
    if let Some(p) = given {
        return Some(p.to_path_buf());
    }
    std::env::var_os("DOP_EMBED_MODEL").map(Into::into).filter(|p: &std::path::PathBuf| p.join("vocab.txt").exists())
}

#[allow(clippy::too_many_arguments)]
fn search(cx: &Ctx, o: &Opened, coll: &str, text: &str, k: usize, mode: &str, model: Option<&Path>, field: &[String]) -> Result<u8, String> {
    let s = &o.store;
    let Target::Records(c) = resolve(s, coll)? else { return Err("search works on a record collection".into()) };
    let info = s.collection_info(&c).ok_or("no such collection")?;
    let mut note = None;
    let model_dir = find_model(model);
    let mut loaded = false;
    let want_vec = match mode {
        "text" => false,
        "vector" | "hybrid" => true,
        _ => info.vectors > 0 && model_dir.is_some(),
    };
    if want_vec {
        let Some(dir) = &model_dir else { return Err("vectors need the embedding model: --model DIR (or KURWA_EMBED_MODEL)".into()) };
        let dim = s.load_embedder(dir).map_err(|e| e.to_string())?;
        loaded = true;
        if info.vectors > 0 && dim != info.dim {
            return Err(format!("the model makes vectors of {dim} numbers, the collection holds {}: not the same model", info.dim));
        }
    } else if info.vectors > 0 && mode == "auto" {
        note = Some("text only: no embedding model found (--model DIR or KURWA_EMBED_MODEL) for this collection's vectors");
    }
    let filters: Vec<Filter> = field.iter().map(|f| parse_field(f).map(|(n, v)| Filter::In(n, vec![v]))).collect::<Result<_, _>>()?;
    let q = match mode {
        "vector" => Query { vector: Some(s.embed(text).map_err(|e| e.to_string())?), filters, k, ..Default::default() },
        _ => Query { text: Some(text.to_string()), embed: loaded, filters, k, ..Default::default() },
    };
    let hits = s.search(&c, &q).map_err(|e| e.to_string())?;
    let used = if mode == "vector" { "vector" } else if loaded { "hybrid (rank fusion of BM25 and cosine)" } else { "text (BM25)" };
    if cx.json {
        print_json(&json!({
            "collection": c, "mode": used, "note": note,
            "hits": hits.iter().map(|h| {
                let d = s.get(&c, h.id);
                json!({"id": h.id, "score": h.score, "bm25": h.bm25, "cos": h.cos, "preview": d.map(|d| clip(&preview_of(&cx.m, &d), 200))})
            }).collect::<Vec<_>>(),
        }));
        return Ok(0);
    }
    let st = cx.st;
    println!("{} {c}: {used}{}", st.bold("search"), note.map_or(String::new(), |n| format!("\n{}", st.yellow(n))));
    let mut t = Table::new(&["#", "ID", "SCORE", "BM25", "COS", "PREVIEW"]);
    for (i, h) in hits.iter().enumerate() {
        let pv = s.get(&c, h.id).map(|d| clip(&preview_of(&cx.m, &d), 80)).unwrap_or_default();
        t.row(vec![(i + 1).to_string(), h.id.to_string(), format!("{:.4}", h.score), h.bm25.map_or("-".into(), |x| format!("{x:.3}")), h.cos.map_or("-".into(), |x| format!("{x:.3}")), pv]);
    }
    if t.is_empty() {
        println!("{}", st.dim("no hits"));
    } else {
        print!("{}", t.render(st));
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ verify

fn verify(cx: &Ctx, o: &Opened) -> Result<u8, String> {
    let s = &o.store;
    let rep = &o.rep;
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    // the open itself checked the snapshot's checksum and every frame's (damage fails the open)
    checks.push(("snapshot checksum".into(), true, if rep.snapshot_bytes > 0 { bytes(rep.snapshot_bytes) } else { "no snapshot yet".into() }));
    checks.push(("log frames".into(), true, format!("{} frames, {}", rep.wal_frames, bytes(rep.wal_bytes))));
    if rep.wal_tail_bytes > 0 {
        warnings.push(format!("the log ends in {} that are not a whole frame: a write in flight, or a torn write the writer cuts on its next open", bytes(rep.wal_tail_bytes)));
    }
    if rep.chain_tail_bytes > 0 {
        warnings.push(format!("a chain file ends in {} that are not a whole row (a write in flight or a torn write)", bytes(rep.chain_tail_bytes)));
    }
    for c in s.chains() {
        match s.chain_verify(&c.name) {
            Ok(v) if v.ok => checks.push((format!("chain {}", c.name), true, format!("{} rows, head {}", v.rows, &hex(&c.head)[..16]))),
            Ok(v) => {
                let why = format!("broken at row {}: {}", v.broken_at.unwrap_or(0), v.reason.unwrap_or_default());
                problems.push(format!("chain {} {why}", c.name));
                checks.push((format!("chain {}", c.name), false, why));
            }
            Err(e) => {
                problems.push(format!("chain {}: {e}", c.name));
                checks.push((format!("chain {}", c.name), false, e.to_string()));
            }
        }
    }
    for name in s.collections() {
        let Some(info) = s.collection_info(&name) else { continue };
        let ids = s.ids(&name);
        let mut with_vec = 0usize;
        let mut idx = 0usize;
        let mut dims = BTreeSet::new();
        for id in &ids {
            if let Some(v) = s.vector_of(&name, *id) {
                with_vec += 1;
                dims.insert(v.len());
            }
            if let Some(d) = s.get(&name, *id) {
                idx += d.fields.iter().collect::<BTreeSet<_>>().len();
            }
        }
        let mut bad = Vec::new();
        if info.vectors > with_vec {
            bad.push(format!("{} vectors have no record", info.vectors - with_vec));
        }
        if info.vectors > 0 && with_vec < ids.len() {
            bad.push(format!("{} of {} records have no vector", ids.len() - with_vec, ids.len()));
        }
        if dims.len() > 1 {
            bad.push(format!("vectors of several sizes: {dims:?}"));
        }
        if idx != info.index_entries {
            bad.push(format!("the field index has {} entries, the records {idx}", info.index_entries));
        }
        if info.text_docs > ids.len() {
            bad.push(format!("the text index has {} records, the collection {}", info.text_docs, ids.len()));
        }
        let detail = format!("{} records, {} vectors, {} text, {} index entries", ids.len(), info.vectors, info.text_docs, info.index_entries);
        if bad.is_empty() {
            checks.push((format!("collection {name}"), true, detail));
        } else {
            problems.extend(bad.iter().map(|b| format!("collection {name}: {b}")));
            checks.push((format!("collection {name}"), false, bad.join("; ")));
        }
    }
    // leftovers
    let src = o.copy.as_ref().map_or(o.dir.as_path(), |t| t.0.as_path());
    let cur = format!("wal-{:08}.log", rep.generation);
    if let Ok(rd) = std::fs::read_dir(src) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("wal-") && n.ends_with(".log") && n != cur {
                warnings.push(format!("{n}: a log of another generation (left by a compaction; the writer removes it on its next open)"));
            }
            if n.ends_with(".tmp") {
                warnings.push(format!("{n}: a snapshot that was being written"));
            }
        }
    }
    let ok = problems.is_empty();
    if cx.json {
        print_json(&json!({
            "ok": ok, "problems": problems, "warnings": warnings,
            "checks": checks.iter().map(|(n, k, d)| json!({"check": n, "ok": k, "detail": d})).collect::<Vec<_>>(),
        }));
    } else {
        let st = cx.st;
        for (n, k, d) in &checks {
            println!("{}  {n}: {d}", if *k { st.green("ok  ") } else { st.red("FAIL") });
        }
        for w in &warnings {
            println!("{}  {w}", st.yellow("warn"));
        }
        println!("{}", if ok { st.green("verified: no problem found") } else { st.red(&format!("{} problems found", problems.len())) });
    }
    Ok(if ok { 0 } else { 1 })
}
