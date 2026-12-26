//! The change feed of a cluster (ADR 0013 over the network, ADR 0016 §7): the positions are Raft log indexes, the
//! events are derived from the committed commands of the log. An event names what a command wrote — kind,
//! collection or key, record id — never bodies, texts, values or set keys (secrets stay out by construction). A
//! command that was refused (a failed condition, a fenced write) still gives its events: the feed is a superset,
//! the consumer reads the current state. Membership changes and no-ops advance the position without events.
//!
//! A consumer pulls `changes(since, filter)`: the events after `since` up to this replica's applied index, waiting
//! (long poll) when there are none yet; it saves `next` and resumes from it, on any replica. A position the log no
//! longer holds (purged after a snapshot) is answered with `truncated: oldest`: the consumer must read the state
//! again — never a silent gap. Backpressure is the pull itself: nothing is sent that was not asked for.
//!
//! Permissions: with `--feed-acl FILE` (`principal prefix,prefix` per line; principal `*` for any connection,
//! prefix `*` for everything) a connection sees only events whose collection or key starts with one of its
//! prefixes, and naming another prefix in the filter is refused. The principal is the connection's client token
//! name, else its certificate name.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::command::{Op, TxnOpW};
use crate::logstore::LogStore;
use crate::types::Entry;

/// One event: (kind, collection or key, record id).
fn ev(out: &mut Vec<(&'static str, String, Option<u64>)>, op: &Op) {
    match op {
        Op::Noop | Op::EnableVersion { .. } => {}
        Op::BackupDone { .. } => out.push(("backup", String::new(), None)),
        Op::Put { coll, docs } => out.extend(docs.iter().map(|(id, _)| ("put", coll.clone(), Some(*id)))),
        Op::Delete { coll, id } => out.push(("delete", coll.clone(), Some(*id))),
        Op::Txn { ops, .. } => {
            for o in ops {
                match o {
                    TxnOpW::Put { coll, id, seq, .. } => out.push(("put", coll.clone(), if seq.is_some() { None } else { Some(*id) })),
                    TxnOpW::Delete { coll, id } => out.push(("delete", coll.clone(), Some(*id))),
                    TxnOpW::Counter(c) => out.push(("counter", c.name.clone(), None)),
                    TxnOpW::Chain { stream, .. } => out.push(("chain", stream.clone(), None)),
                    TxnOpW::Schema { coll, .. } => out.push(("schema", coll.clone(), None)),
                    TxnOpW::Seq { name, .. } => out.push(("seq", name.clone(), None)),
                    TxnOpW::Migrated { name, .. } => out.push(("migrated", name.clone(), None)),
                }
            }
        }
        Op::SchemaSet { coll, .. } => out.push(("schema", coll.clone(), None)),
        Op::DropCollection { coll } => out.push(("drop", coll.clone(), None)),
        Op::SeqNext { name, .. } => out.push(("seq", name.clone(), None)),
        Op::CacheSet { key, .. } => out.push(("cacheSet", key.clone(), None)),
        Op::CacheDel { key } => out.push(("cacheDel", key.clone(), None)),
        Op::CounterAdd { items } => out.extend(items.iter().map(|c| ("counter", c.name.clone(), None))),
        Op::ChainAppend { stream, .. } => out.push(("chain", stream.clone(), None)),
        Op::SetMark { set, .. } | Op::SetPut { set, .. } | Op::SetDel { set, .. } => out.push(("set", set.clone(), None)),
        Op::SetDrop { set } => out.push(("setDrop", set.clone(), None)),
        Op::LeaseAcquire { key, .. } | Op::LeaseRenew { key, .. } | Op::LeaseRelease { key, .. } => out.push(("lease", key.clone(), None)),
        Op::Fenced { op, .. } => ev(out, op),
        Op::ChainCheckpoint { stream, .. } => out.push(("checkpoint", stream.clone(), None)),
    }
}

/// The events of one log entry, as JSON.
pub fn events(e: &Entry) -> Vec<Value> {
    let openraft::EntryPayload::Normal(cmd) = &e.payload else { return Vec::new() };
    let mut v = Vec::new();
    ev(&mut v, &cmd.op);
    v.into_iter()
        .map(|(kind, name, id)| {
            let mut o = json!({"pos": e.log_id.index, "at": cmd.at, "kind": kind, "name": name});
            if let Some(id) = id {
                o["id"] = json!(id);
            }
            o
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Collection or key prefixes (empty: all the connection may see).
    pub prefixes: Vec<String>,
    /// Event kinds (empty: all).
    pub kinds: Vec<String>,
}

impl Filter {
    pub fn from_json(v: &Value) -> Filter {
        let list = |k: &str| v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let mut prefixes: Vec<String> = list("prefixes");
        // `colls`: whole names, `prefixes`: starts
        prefixes.extend(list("colls").into_iter().map(|c| format!("{c}\u{0}")));
        Filter { prefixes, kinds: list("kinds") }
    }
}

fn matches(prefix: &str, name: &str) -> bool {
    match prefix.strip_suffix('\u{0}') {
        Some(whole) => whole == name,
        None => prefix == "*" || name.starts_with(prefix),
    }
}

pub struct Page {
    pub events: Vec<Value>,
    /// The position to resume from (the last entry looked at, also when none of its events matched).
    pub next: u64,
    /// The oldest position still in the log: set when `since` was before it.
    pub truncated: Option<u64>,
}

/// The events after `since` up to `applied` that `f` and `allow` let through, at most `limit` events (a command's
/// events are never split) and 1 000 entries.
pub fn changes(log: &LogStore, applied: u64, since: u64, f: &Filter, allow: &dyn Fn(&str) -> bool, limit: usize) -> std::io::Result<Page> {
    let first = log.first_index();
    if since + 1 < first {
        return Ok(Page { events: Vec::new(), next: since, truncated: Some(first.saturating_sub(1)) });
    }
    let hi = applied.min(since + 1000);
    let mut out = Vec::new();
    let mut next = since;
    if since >= hi {
        return Ok(Page { events: out, next, truncated: None });
    }
    for e in log.read(since + 1, hi + 1)? {
        let evs: Vec<Value> = events(&e)
            .into_iter()
            .filter(|x| {
                let name = x["name"].as_str().unwrap_or("");
                let kind = x["kind"].as_str().unwrap_or("");
                allow(name) && (f.prefixes.is_empty() || f.prefixes.iter().any(|p| matches(p, name))) && (f.kinds.is_empty() || f.kinds.iter().any(|k| k == kind))
            })
            .collect();
        if !out.is_empty() && out.len() + evs.len() > limit {
            break;
        }
        out.extend(evs);
        next = e.log_id.index;
    }
    // the log was purged meanwhile below `since + 1`
    if next == since && log.first_index() > since + 1 {
        return Ok(Page { events: Vec::new(), next: since, truncated: Some(log.first_index().saturating_sub(1)) });
    }
    Ok(Page { events: out, next, truncated: None })
}

// ---------------------------------------------------------------------------------------------- permissions

pub struct Acl {
    pub path: PathBuf,
    cur: RwLock<([u8; 32], Vec<(String, Vec<String>)>)>,
}

fn parse(text: &str) -> std::io::Result<Vec<(String, Vec<String>)>> {
    let mut v = Vec::new();
    for (i, l) in text.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (who, p) = l.split_once(char::is_whitespace).ok_or_else(|| std::io::Error::other(format!("line {}: `principal prefix,prefix`", i + 1)))?;
        v.push((who.to_string(), p.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()));
    }
    Ok(v)
}

impl Acl {
    pub fn open(path: &Path) -> std::io::Result<Acl> {
        let b = std::fs::read(path).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        let v = parse(&String::from_utf8_lossy(&b)).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))?;
        Ok(Acl { path: path.to_path_buf(), cur: RwLock::new((Sha256::digest(&b).into(), v)) })
    }

    pub fn reload(&self) -> std::io::Result<bool> {
        let b = std::fs::read(&self.path)?;
        let fp: [u8; 32] = Sha256::digest(&b).into();
        if fp == self.cur.read().unwrap_or_else(|p| p.into_inner()).0 {
            return Ok(false);
        }
        let v = parse(&String::from_utf8_lossy(&b))?;
        *self.cur.write().unwrap_or_else(|p| p.into_inner()) = (fp, v);
        Ok(true)
    }

    /// The prefixes `principal` may see: its own lines and the `*` lines.
    pub fn prefixes(&self, principal: &str) -> Vec<String> {
        let g = self.cur.read().unwrap_or_else(|p| p.into_inner());
        g.1.iter().filter(|(w, _)| w == "*" || (!principal.is_empty() && w == principal)).flat_map(|(_, p)| p.clone()).collect()
    }
}

/// May a connection with `allowed` prefixes see `name`?
pub fn allowed(allowed: &[String], name: &str) -> bool {
    allowed.iter().any(|p| p == "*" || name.starts_with(p.as_str()))
}

/// Is every prefix a filter names inside what the connection may see?
pub fn filter_allowed(allowed: &[String], f: &Filter) -> bool {
    f.prefixes.iter().all(|p| {
        let p = p.strip_suffix('\u{0}').unwrap_or(p);
        allowed.iter().any(|a| a == "*" || p.starts_with(a.as_str()))
    })
}
