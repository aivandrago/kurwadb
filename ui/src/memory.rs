//! The memory: a tree of topics, facts on it, and Markdown folders read into it. All of it lives in one KurwaDB store.
//!
//!   mem.topics      { id, key: "work/backups", title }      "" is the root
//!   mem.items       a fact { kind: "fact", topic, text, status, … } or a part of a file { kind: "part", doc, heading, text }
//!                   a fact is a claim: it also has said, from, to, basis (claim.rs)
//!   mem.docs        a file read from a folder; mem.folders: the folders
//!   mem.connectors, mem.borrowed, mem.published: other people's knowledge, kept apart (shelf.rs), and what this person
//!                   publishes (publish.rs)
//!   chain "memory"  who did what to which item (never its text)
//!
//! A person's fact counts at once. What an AI writes is proposed: it is found by the search, marked so, and a person
//! confirms or rejects it. An AI cannot change or remove a confirmed fact; it can only ask to.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use kurwa_core::text::{terms_ru_en, TERMS};
use kurwa_core::{now_ms, DocIn, Durability, Filter, Options, Query, Schema, Store, TxnId, TxnOp, Unique, Val};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::claim::{self, a_day, day, not_over, squeeze, true_on, Claim, ClaimIn, Ground, MAX_BASIS};
use crate::markdown::parse;
use crate::secrets::{is_secret, mask};
use crate::{bad, text_of, Bad};

const T: &str = "mem.topics";
pub(crate) const I: &str = "mem.items";
const D: &str = "mem.docs";
const F: &str = "mem.folders";
/// What connectors brought (shelf.rs).
pub(crate) const B: &str = "mem.borrowed";
const LOG: &str = "memory";
const SKIP: [&str; 4] = ["node_modules", "target", "dist", "build"];
const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_FACT: usize = 4000;
const MAX_FILES: usize = 20_000;
const LIVE: [&str; 2] = ["confirmed", "proposed"];
const DAY_MS: i64 = 86_400_000;
const STALE_DAYS: i64 = 365;
/// Below this likeness (cosine) a note is not about the question.
const MIN_COS: f32 = 0.25;
/// Facts that share less than this of their words with a new one are not shown as close to it (0..1, ADR 0022).
const CLOSE: f32 = 0.25;

// ------------------------------------------------------------------------------------------------ records

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct By {
    pub kind: String,
    pub name: String,
}

impl By {
    pub fn you() -> By {
        By { kind: "person".into(), name: "you".into() }
    }
    pub fn ai(name: &str) -> By {
        By { kind: "ai".into(), name: name.into() }
    }
    fn person(&self) -> bool {
        self.kind == "person"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Doubt {
    pub at: i64,
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub by: By,
    pub why: String,
    pub at: i64,
    #[serde(flatten)]
    pub end: End,
}

/// How a fact ended: the day it stopped being true (none: today), or it never was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct End {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub wrong: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Past {
    pub at: i64,
    pub by: String,
    pub action: String,
    pub text: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub id: u64,
    pub kind: String,
    pub topic: String,
    pub text: String,
    pub status: String,
    #[serde(skip_serializing_if = "is_false")]
    pub always: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<By>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<i64>,
    /// When a person last stood by it, or a ground was last found to hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sure: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub basis: Vec<Ground>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doubt: Option<Doubt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// It never was true.
    #[serde(skip_serializing_if = "is_false")]
    pub wrong: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Past>,
    // a part of a file
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<usize>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub heading: String,
}

impl Item {
    fn live(&self) -> bool {
        LIVE.contains(&self.status.as_str())
    }
    pub(crate) fn is_fact(&self) -> bool {
        self.kind == "fact"
    }
    fn past(&self, at: i64, action: &str, by: &str) -> Vec<Past> {
        let mut h = self.history.clone();
        h.push(Past { at, by: by.into(), action: action.into(), text: self.text.clone() });
        h.split_off(h.len().saturating_sub(20))
    }
    fn set_claim(&mut self, c: Claim) {
        self.said = c.said;
        self.from = c.from;
        self.to = c.to;
        self.basis = c.basis.unwrap_or_default();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Topic {
    pub id: u64,
    pub key: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Doc {
    pub id: u64,
    pub folder: u64,
    pub path: String,
    pub title: String,
    pub description: String,
    pub topic: String,
    pub parts: usize,
    pub masked: usize,
    pub read: i64,
    pub hash: String,
    pub mtime: f64,
    pub size: u64,
}

impl Doc {
    fn heading(&self) -> String {
        joined(&[&self.title, &self.description])
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Folder {
    pub id: u64,
    pub dir: String,
    pub topic: String,
    pub added: i64,
}

/// What a read of the folders did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Sum {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub masked: usize,
    pub skipped: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Near {
    pub id: u64,
    pub text: String,
    pub topic: String,
    pub status: String,
    pub score: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Added {
    #[serde(flatten)]
    pub item: Item,
    #[serde(skip_serializing_if = "is_false")]
    pub duplicate: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub close: Vec<Near>,
}

/// A fact that waits for a person, with what helps to decide.
#[derive(Clone, Debug, Serialize)]
pub struct Waiting {
    #[serde(flatten)]
    pub item: Item,
    /// The text it would replace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub stale: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub close: Vec<Near>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Found {
    #[serde(flatten)]
    pub item: Item,
    pub score: f64,
    pub tokens: usize,
    #[serde(rename = "topicTitle")]
    pub topic_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Own {
    pub confirmed: usize,
    pub proposed: usize,
    pub chunks: usize,
}

pub struct Branch {
    pub topic: Topic,
    pub own: Own,
}

#[derive(Clone, Debug, Default)]
pub struct Search {
    pub topic: String,
    pub k: usize,
    /// At most this many tokens together.
    pub budget: Option<usize>,
    /// A day: the facts that were true then (notes have no past here).
    pub at: Option<Value>,
}

/// What a person or an AI changes in a fact; `None` stays as it is.
#[derive(Clone, Debug, Default)]
pub struct Edit {
    pub text: Option<String>,
    pub topic: Option<String>,
    pub always: Option<bool>,
    /// The fact itself changed on this day (it is not a correction).
    pub since: Option<Value>,
    pub claim: ClaimIn,
}

// ------------------------------------------------------------------------------------------------ small helpers

pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub(crate) fn joined(parts: &[&str]) -> String {
    parts.iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" ")
}

fn slug(t: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let t = t.nfc().collect::<String>().to_lowercase();
    let t = R.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap()).replace_all(&t, "-");
    cut(t.trim_matches('-'), 60)
}

/// Every topic a key lies under, itself included: "a/b" → ["/", "a", "a/b"].
fn under(key: &str) -> Vec<String> {
    let mut out = vec!["/".to_string()];
    if !key.is_empty() {
        out.extend(key.match_indices('/').map(|(i, _)| key[..i].to_string()));
        out.push(key.to_string());
    }
    out
}

/// "" cannot be an index value, so "/" stands for the root.
fn ix(key: &str) -> &str {
    if key.is_empty() {
        "/"
    } else {
        key
    }
}

pub fn parent(key: &str) -> &str {
    key.rfind('/').map_or("", |i| &key[..i])
}

/// A cautious count of model tokens: Cyrillic takes more of them a letter than Latin.
pub(crate) fn tokens(t: &str) -> usize {
    let (mut cyr, mut n) = (0, 0);
    for c in t.chars() {
        n += 1;
        cyr += ('\u{400}'..='\u{4ff}').contains(&c) as usize;
    }
    (cyr as f64 / 2.5 + (n - cyr) as f64 / 4.0).ceil() as usize
}

/// The same text: only case, spaces and the punctuation of a sentence may differ. Not "nearly the same words": "kept
/// for 14 days" and "kept for 30 days", or "is allowed" and "is not allowed", are two facts.
pub(crate) fn plain(t: &str) -> String {
    let t: String = t.nfc().collect::<String>().to_lowercase().chars().filter(|c| !"\"'“”«»‘’".contains(*c)).collect();
    t.split_whitespace().map(|w| w.trim_end_matches(['.', ',', ';', ':', '!', '?'])).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn alike(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let n = a.intersection(b).count();
    n as f64 / (a.len() + b.len() - n) as f64
}

/// The order of names in a list: without regard to case and accents (é beside e, ё beside е), й after и.
pub fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    let k = |s: &str| s.nfc().collect::<String>().to_lowercase().replace('й', "и\u{4ff}").nfd().filter(|c| !is_combining_mark(*c)).collect::<String>();
    k(a).cmp(&k(b)).then_with(|| a.cmp(b))
}

pub(crate) fn text_val(s: &str) -> Val {
    Val::Str(s.into())
}

pub(crate) fn is(field: &str, values: &[&str]) -> Filter {
    Filter::In(field.into(), values.iter().map(|v| text_val(v)).collect())
}

pub(crate) fn given(terms: &[String]) -> String {
    format!("{TERMS}{}", terms.join(" "))
}

pub(crate) fn put(coll: &str, id: u64, body: &impl Serialize, fields: Vec<(&str, Val)>) -> TxnOp {
    let doc = DocIn { body: serde_json::to_vec(body).unwrap_or_default(), fields: fields.into_iter().map(|(n, v)| (n.into(), v)).collect(), ..Default::default() };
    TxnOp::Put { coll: coll.into(), id: TxnId::Id(id), doc }
}

pub(crate) fn del(coll: &str, id: u64) -> TxnOp {
    TxnOp::Delete { coll: coll.into(), id }
}

fn topic_op(t: &Topic) -> TxnOp {
    put(T, t.id, t, vec![("key", text_val(ix(&t.key)))])
}

fn doc_op(d: &Doc) -> TxnOp {
    put(D, d.id, d, vec![("folder", Val::Int(d.folder as i64)), ("path", text_val(&d.path)), ("topic", text_val(ix(&d.topic)))])
}

/// "2026-12-31T10:00:00.000Z"
fn iso(ms: i64) -> String {
    let (days, rest) = (ms.div_euclid(DAY_MS), ms.rem_euclid(DAY_MS));
    // days since 0000-03-01, in the 400-year cycle of the calendar
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000)
}

fn why_not(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "it is not there".into(),
        std::io::ErrorKind::PermissionDenied => "no permission to read it".into(),
        _ => e.to_string(),
    }
}

/// The Markdown and text files of a folder. Links are not followed: a folder gives only what is in it.
fn walk(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let fail = |e: std::io::Error| {
            if dir == root && e.kind() == std::io::ErrorKind::NotFound {
                "the folder is not there now".to_string()
            } else {
                format!("{}: {}", dir.display(), why_not(&e))
            }
        };
        for e in std::fs::read_dir(&dir).map_err(fail)? {
            let e = e.map_err(fail)?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || SKIP.contains(&name.as_str()) {
                continue;
            }
            let kind = e.file_type().map_err(fail)?;
            if kind.is_dir() {
                dirs.push(e.path());
            } else if kind.is_file() && [".md", ".markdown", ".txt"].iter().any(|x| name.to_lowercase().ends_with(x)) {
                out.push(e.path());
            }
            if out.len() > MAX_FILES {
                return Err(format!("more than {MAX_FILES} files: connect a smaller folder"));
            }
        }
    }
    out.sort();
    Ok(out)
}

// ------------------------------------------------------------------------------------------------ the memory

pub struct Memory {
    pub s: Store,
    /// The store's directory, as the disk has it.
    pub dir: PathBuf,
    /// Moves on with every change (the page asks for it).
    pub rev: u64,
    /// The model the vectors are made with (`use_model`).
    pub model: Option<String>,
    /// Items that still have no vector of it.
    todo: VecDeque<(&'static str, u64)>,
    problems: HashMap<u64, String>,
    /// Added to the clock (tests).
    pub ahead: i64,
}

impl Memory {
    pub fn open(dir: &Path) -> Result<Memory, kurwa_core::Error> {
        let s = Store::open(dir, Options { durability: Durability::Always, ..Default::default() })?;
        let unique = |name: &str, fields: &[&str]| {
            Some(Schema { version: 1, unique: vec![Unique { name: name.into(), fields: fields.iter().map(|f| f.to_string()).collect(), unless: None }], ..Default::default() })
        };
        s.schema_set(T, unique("key", &["key"]))?;
        s.schema_set(D, unique("path", &["folder", "path"]))?;
        crate::shelf::schemas(&s)?;
        crate::publish::schemas(&s)?;
        let dir = dir.canonicalize().map_err(|e| kurwa_core::Error::io(dir, e))?;
        let mut m = Memory { s, dir, rev: 1, model: None, todo: VecDeque::new(), problems: HashMap::new(), ahead: 0 };
        let invalid = |e: Bad| kurwa_core::Error::Invalid(e.msg);
        if m.topic("").map_err(invalid)?.is_none() {
            let root = Topic { id: m.s.seq_next(T, 1)?, key: String::new(), title: "My memory".into() };
            m.write(vec![topic_op(&root)], "person", "topic.add", "/").map_err(invalid)?;
        }
        Ok(m)
    }

    pub(crate) fn now(&self) -> i64 {
        now_ms() + self.ahead
    }
    pub(crate) fn today(&self) -> String {
        day(self.now())
    }

    // -------------------------------------------------------------- the model
    /// From now on every item gets a vector too; those there already get theirs by `vectors`, a few at a time.
    pub fn use_model(&mut self, dir: &Path, name: &str) -> Result<(), Bad> {
        self.s.load_embedder(dir)?;
        self.model = Some(name.into());
        self.todo.clear();
        for coll in [I, B] {
            let done: HashSet<u64> = self.s.list(coll, "vec", Some(text_val(name)), Some(text_val(name)), usize::MAX, false).into_iter().collect();
            self.todo.extend(self.s.ids(coll).into_iter().filter(|id| !done.contains(id)).map(|id| (coll, id)));
        }
        Ok(())
    }
    pub fn left(&self) -> usize {
        self.todo.len()
    }
    /// The next vectors. Returns whether there are more to make.
    pub fn vectors(&mut self) -> Result<bool, Bad> {
        if self.todo.is_empty() {
            return Ok(false);
        }
        let n = self.todo.len().min(50);
        let next: Vec<(&str, u64)> = self.todo.drain(..n).collect();
        let of = |coll: &str| next.iter().filter(|(c, _)| *c == coll).map(|(_, id)| *id).collect::<Vec<u64>>();
        let ids = of(I);
        let mut titles: HashMap<u64, String> = HashMap::new();
        let mut ops = Vec::new();
        for x in self.many::<Item>(I, &ids)? {
            let title = match x.doc {
                None => String::new(),
                Some(d) => match titles.get(&d) {
                    Some(t) => t.clone(),
                    None => {
                        let t = self.one::<Doc>(D, d)?.map(|d| d.heading()).unwrap_or_default();
                        titles.insert(d, t.clone());
                        t
                    }
                },
            };
            ops.push(self.item_op(&x, &title)?);
        }
        ops.extend(self.borrowed_again(&of(B))?);
        if !ops.is_empty() {
            self.s.txn(ops, &[])?;
        }
        if self.todo.is_empty() {
            self.s.trim();
        }
        Ok(!self.todo.is_empty())
    }

    // -------------------------------------------------------------- reads and writes of the store
    pub(crate) fn one<R: DeserializeOwned>(&self, coll: &str, id: u64) -> Result<Option<R>, Bad> {
        self.s.get(coll, id).map(|d| Ok(serde_json::from_slice(&d.body)?)).transpose()
    }
    pub(crate) fn many<R: DeserializeOwned>(&self, coll: &str, ids: &[u64]) -> Result<Vec<R>, Bad> {
        let mut out = Vec::with_capacity(ids.len());
        let mut err = None;
        self.s.bodies_each(coll, ids, |_, b| match serde_json::from_slice(b) {
            Ok(x) => out.push(x),
            Err(e) => err = Some(e),
        });
        err.map_or(Ok(out), |e| Err(e.into()))
    }
    pub(crate) fn all<R: DeserializeOwned>(&self, coll: &str) -> Result<Vec<R>, Bad> {
        self.many(coll, &self.s.ids(coll))
    }
    fn list(&self, field: &str, v: Val) -> Vec<u64> {
        self.s.list(I, field, Some(v.clone()), Some(v), usize::MAX, false)
    }
    pub fn items(&self, field: &str, v: &str) -> Result<Vec<Item>, Bad> {
        self.many(I, &self.list(field, text_val(v)))
    }
    fn parts_of(&self, doc: u64) -> Vec<u64> {
        self.list("doc", Val::Int(doc as i64))
    }
    fn docs_where(&self, field: &str, v: Val) -> Vec<u64> {
        self.s.list(D, field, Some(v.clone()), Some(v), usize::MAX, false)
    }

    /// One transaction, with its row in the chain.
    pub(crate) fn write(&mut self, mut ops: Vec<TxnOp>, actor: &str, kind: &str, what: impl ToString) -> Result<(), Bad> {
        ops.push(TxnOp::ChainAppend { stream: LOG.into(), at: self.now(), task: None, actor: actor.into(), kind: kind.into(), data: what.to_string() });
        let r = self.s.txn(ops, &[])?;
        if let Some(f) = r.failed {
            return bad(409, f.message);
        }
        self.rev += 1;
        Ok(())
    }

    fn item_op(&self, x: &Item, title: &str) -> Result<TxnOp, Bad> {
        // a heading counts twice, as a weight of 2 would
        let head = terms_ru_en(&joined(&[title, &x.heading]));
        let mut terms = [head.clone(), head, terms_ru_en(&x.text)].concat();
        let mut f = vec![("kind", text_val(&x.kind)), ("status", text_val(&x.status)), ("topic", text_val(ix(&x.topic)))];
        f.extend(under(&x.topic).iter().map(|k| ("under", text_val(k))));
        f.extend(x.doc.map(|d| ("doc", Val::Int(d as i64))));
        for (name, on) in [("always", x.always), ("ask", x.ask.is_some()), ("doubt", x.doubt.is_some())] {
            if on {
                f.push((name, Val::Int(1)));
            }
        }
        if let Some(s) = &x.said {
            if s != "you" {
                terms.extend(terms_ru_en(s));
            }
            f.push(("said", text_val(&s.to_lowercase())));
        }
        f.extend(x.basis.iter().filter_map(Ground::key).map(|k| ("on", text_val(&k))));
        let mut op = put(I, x.id, x, f);
        if let TxnOp::Put { doc, .. } = &mut op {
            doc.text = vec![(1.0, given(&terms))];
            doc.index_only = true;
            if let Some(m) = &self.model {
                doc.vector = Some(self.s.embed(&joined(&[title, &x.heading, &x.text]))?);
                doc.fields.push(("vec".into(), text_val(m)));
            }
        }
        Ok(op)
    }
    fn fact_op(&self, x: &Item) -> Result<TxnOp, Bad> {
        self.item_op(x, "")
    }

    // -------------------------------------------------------------- topics
    pub fn topics(&self) -> Result<Vec<Topic>, Bad> {
        self.all(T)
    }
    pub fn topic(&self, key: &str) -> Result<Option<Topic>, Bad> {
        self.s.get_unique(T, "key", &[text_val(ix(key))])?.map(|d| Ok(serde_json::from_slice(&d.body)?)).transpose()
    }
    pub fn need_topic(&self, key: &str) -> Result<Topic, Bad> {
        self.topic(key)?.map_or_else(|| bad(404, format!("no topic \"{key}\"")), Ok)
    }
    /// A topic by its path of titles ("Work / Backups"); the missing ones are made. Returns its key.
    pub fn topic_path(&mut self, path: &str, actor: &str) -> Result<String, Bad> {
        let names: Vec<&str> = path.split('/').map(str::trim).filter(|x| !x.is_empty()).collect();
        if names.len() > 8 {
            return bad(400, "a topic can be at most 8 levels deep");
        }
        let mut key = String::new();
        for name in names {
            key = self.reuse_topic(&key, name, actor)?.key;
        }
        Ok(key)
    }
    pub fn add_topic(&mut self, parent: &str, title: &str, actor: &str) -> Result<Topic, Bad> {
        let (t, there) = self.make_topic(parent, title, actor)?;
        if there {
            return bad(409, format!("the topic \"{}\" is there already", t.title));
        }
        Ok(t)
    }
    fn reuse_topic(&mut self, parent: &str, title: &str, actor: &str) -> Result<Topic, Bad> {
        Ok(self.make_topic(parent, title, actor)?.0)
    }
    fn make_topic(&mut self, parent: &str, title: &str, actor: &str) -> Result<(Topic, bool), Bad> {
        self.need_topic(parent)?;
        let title = cut(title.trim(), 120);
        let leaf = slug(&title);
        if leaf.is_empty() {
            return bad(400, "a topic needs a name with a letter or a number");
        }
        let key = if parent.is_empty() { leaf } else { format!("{parent}/{leaf}") };
        if let Some(t) = self.topic(&key)? {
            return Ok((t, true));
        }
        if is_secret(&title) {
            return bad(400, "that looks like a secret: secrets do not belong in the memory");
        }
        let row = Topic { id: self.s.seq_next(T, 1)?, key, title };
        self.write(vec![topic_op(&row)], actor, "topic.add", &row.key)?;
        Ok((row, false))
    }
    pub fn rename_topic(&mut self, key: &str, title: &str) -> Result<(), Bad> {
        let mut t = self.need_topic(key)?;
        t.title = cut(title.trim(), 120);
        if t.title.is_empty() {
            return bad(400, "a topic needs a name");
        }
        self.write(vec![topic_op(&t)], "person", "topic.rename", ix(key))
    }
    pub fn remove_topic(&mut self, key: &str) -> Result<(), Bad> {
        if key.is_empty() {
            return bad(400, "the root topic stays");
        }
        let t = self.need_topic(key)?;
        if self.topics()?.iter().any(|x| x.key.strip_prefix(key).is_some_and(|r| r.starts_with('/'))) {
            return bad(409, "the topic has topics under it: remove those first");
        }
        let items = self.items("topic", key)?;
        if items.iter().any(|x| x.status != "retired") {
            return bad(409, "the topic has facts or files: move or retire them first");
        }
        if self.folder_rows()?.iter().any(|f| f.topic == key) {
            return bad(409, "a folder is read into this topic: disconnect it first");
        }
        // retired facts go to the parent, so their history stays
        let mut ops = Vec::new();
        for mut x in items {
            x.topic = parent(key).into();
            ops.push(self.fact_op(&x)?);
        }
        ops.push(del(T, t.id));
        self.write(ops, "person", "topic.remove", key)
    }

    // -------------------------------------------------------------- facts
    pub fn fact(&self, id: u64) -> Result<Item, Bad> {
        match self.one::<Item>(I, id)? {
            Some(x) if x.is_fact() => Ok(x),
            _ => bad(404, format!("no fact F{id}")),
        }
    }
    pub fn text(&self, v: &str) -> Result<String, Bad> {
        let t = v.trim();
        if t.is_empty() {
            return bad(400, "a fact needs a text");
        }
        if t.chars().count() > MAX_FACT {
            return bad(400, format!("a fact is at most {MAX_FACT} characters: split it, or put the file in a folder"));
        }
        if is_secret(t) {
            return bad(400, "that looks like it holds a secret (a password, key or token): secrets do not belong in the memory");
        }
        Ok(t.into())
    }
    /// The live fact of a topic with the same text.
    fn twin(&self, topic: &str, text: &str) -> Result<Option<Item>, Bad> {
        let (p, today) = (plain(text), self.today());
        Ok(self.items("topic", ix(topic))?.into_iter().find(|x| x.is_fact() && x.live() && not_over(x, &today) && plain(&x.text) == p))
    }
    /// Up to three facts of any topic that may say the same as `text`, best first. For a person or an AI to judge:
    /// nothing is decided by it.
    pub fn near(&self, text: &str, not: &[u64]) -> Result<Vec<Near>, Bad> {
        let (terms, today) = (terms_ru_en(text), self.today());
        let mut out = Vec::new();
        if terms.is_empty() {
            return Ok(out);
        }
        for (id, score) in self.s.alike(I, &given(&terms), &[is("kind", &["fact"]), is("status", &LIVE)], 10 + not.len(), CLOSE) {
            let Some(x) = self.one::<Item>(I, id)? else { continue };
            if !not.contains(&id) && not_over(&x, &today) {
                out.push(Near { id, text: x.text, topic: x.topic, status: x.status, score });
            }
        }
        out.truncate(3);
        Ok(out)
    }
    pub fn add(&mut self, topic: &str, text: &str, always: bool, claim: &ClaimIn, by: &By) -> Result<Added, Bad> {
        self.need_topic(topic)?;
        let text = self.text(text)?;
        let c = self.claim(claim, self.first_claim(by))?;
        if let Some(same) = self.twin(topic, &text)? {
            return self.again(same, &text, c, by);
        }
        let (at, close) = (self.now(), self.near(&text, &[])?);
        let person = by.person();
        let mut x = Item {
            id: self.s.seq_next(I, 1)?,
            kind: "fact".into(),
            topic: topic.into(),
            text,
            status: if person { "confirmed" } else { "proposed" }.into(),
            always: person && always,
            by: Some(by.clone()),
            created: Some(at),
            updated: Some(at),
            sure: Some(at),
            ..Default::default()
        };
        x.set_claim(c);
        self.write(vec![self.fact_op(&x)?], &by.name, if person { "fact.add" } else { "fact.propose" }, x.id)?;
        Ok(Added { item: x, duplicate: false, close })
    }
    /// What a person adds, that person said, unless they say who did.
    fn first_claim(&self, by: &By) -> Claim {
        Claim { said: by.person().then(|| "you".into()), ..Default::default() }
    }
    /// The same said once more: a person confirms by it what was proposed, and new grounds are added to the old ones.
    fn again(&mut self, mut x: Item, text: &str, c: Claim, by: &By) -> Result<Added, Bad> {
        let fresh: Vec<Ground> = c.basis.unwrap_or_default().into_iter().filter(|g| !x.basis.iter().any(|o| o.same(g))).collect();
        if !fresh.is_empty() && (by.person() || x.status == "proposed") {
            x.basis.extend(fresh);
            x.basis.truncate(MAX_BASIS);
            x.updated = Some(self.now());
            x = self.checked(x)?;
            self.write(vec![self.fact_op(&x)?], &by.name, "fact.ground", x.id)?;
        }
        if by.person() && x.status == "proposed" && x.text == text && x.replaces.is_none() {
            return Ok(Added { item: self.decide(x.id, "confirm")?, duplicate: false, close: vec![] });
        }
        Ok(Added { item: x, duplicate: true, close: vec![] })
    }
    /// Who said it, its grounds and its days, from what was given: what is not given stays as in `old`, "" clears it.
    pub fn claim(&self, v: &ClaimIn, old: Claim) -> Result<Claim, Bad> {
        let mut c = old;
        if let Some(s) = &v.said {
            c.said = claim::a_name(s)?;
        }
        if v.from.is_some() {
            c.from = a_day(v.from.as_ref())?;
        }
        if v.to.is_some() {
            c.to = a_day(v.to.as_ref())?;
        }
        if c.from.is_some() && c.to.is_some() && c.to <= c.from {
            return bad(400, "it ends before it begins");
        }
        if let Some(b) = &v.basis {
            let Some(b) = b.as_array().filter(|b| b.len() <= MAX_BASIS) else { return bad(400, format!("a list of at most {MAX_BASIS} grounds")) };
            let mut basis = Vec::new();
            for g in b {
                let n = self.look(claim::a_ground(g)?)?;
                match (n.note, n.fact) {
                    (Some(d), _) if n.title.is_none() => return bad(404, format!("no document D{d}")),
                    (Some(d), _) if n.ok == Some(false) => return bad(400, format!("D{d} does not say that: quote it word for word")),
                    _ if n.borrowed.is_some() && n.ok != Some(true) && !c.basis.iter().flatten().any(|o| o.same(&n)) => return bad(400, "no connector says that now"),
                    (_, Some(f)) if n.ok == Some(false) => return bad(400, format!("F{f} is not a confirmed fact that holds now")),
                    _ => basis.push(n),
                }
            }
            c.basis = Some(basis);
        }
        Ok(c)
    }
    /// A person changes a fact in place; with `since` the fact itself changed that day: a new one takes over and the old
    /// one stays as the past. An AI's change of a confirmed fact is a proposal that replaces it once confirmed.
    pub fn edit(&mut self, id: u64, mut e: Edit, by: &By) -> Result<Item, Bad> {
        let x = self.fact(id)?;
        if !x.live() {
            return bad(409, format!("F{id} is retired"));
        }
        let text = match &e.text {
            None => x.text.clone(),
            Some(t) => self.text(t)?,
        };
        if let Some(t) = &e.topic {
            self.need_topic(t)?;
        }
        let since = a_day(e.since.as_ref())?;
        let person = by.person();
        if since.is_some() && e.claim.from.is_none() {
            e.claim.from = e.since.clone();
        }
        let always = if person { e.always.unwrap_or(x.always) } else { x.always };
        let at = self.now();
        if x.status == "confirmed" && (since.is_some() || !person) {
            if text == x.text {
                return if person { bad(400, "it changed: write the new text") } else { Ok(x) };
            }
            let mut n = Item {
                kind: "fact".into(),
                topic: e.topic.filter(|_| person).unwrap_or(x.topic),
                text,
                status: "proposed".into(),
                always,
                by: Some(by.clone()),
                created: Some(at),
                updated: Some(at),
                sure: Some(at),
                replaces: Some(x.id),
                ..Default::default()
            };
            n.set_claim(self.claim(&e.claim, self.first_claim(by))?);
            n.id = self.s.seq_next(I, 1)?;
            self.write(vec![self.fact_op(&n)?], &by.name, "fact.propose", n.id)?;
            return if person { self.decide(n.id, "confirm") } else { Ok(n) };
        }
        if since.is_some() {
            e.claim.from = e.since.clone();
        }
        let mut n = x.clone();
        n.set_claim(self.claim(&e.claim, Claim { said: x.said.clone(), from: x.from.clone(), to: x.to.clone(), basis: Some(x.basis.clone()) })?);
        if text != x.text {
            n.history = x.past(at, "edited", &by.name);
        }
        n.text = text;
        n.topic = e.topic.unwrap_or(x.topic);
        n.always = always;
        n.updated = Some(at);
        let n = self.checked(n)?;
        self.write(vec![self.fact_op(&n)?], &by.name, "fact.edit", n.id)?;
        Ok(n)
    }
    fn retired(&self, x: &Item, action: &str, by: &str, end: &End) -> Item {
        let mut n = x.clone();
        n.ask = None;
        n.doubt = None;
        n.always = false;
        n.status = "retired".into();
        n.updated = Some(self.now());
        n.history = x.past(self.now(), action, by);
        if end.wrong {
            n.wrong = true;
        } else {
            let until = end.until.clone().unwrap_or_else(|| self.today());
            n.to = Some(x.to.clone().map_or(until.clone(), |t| t.min(until)));
        }
        n
    }
    pub fn retire(&mut self, id: u64, by: &By, why: &str, until: Option<&Value>, wrong: bool) -> Result<Item, Bad> {
        let x = self.fact(id)?;
        if x.status == "retired" {
            return Ok(x);
        }
        let end = if wrong { End { wrong, until: None } } else { End { until: a_day(until)?, wrong } };
        if !by.person() && x.status == "confirmed" {
            let n = Item { ask: Some(Ask { by: by.clone(), why: cut(&mask(why).0, 500), at: self.now(), end }), ..x };
            self.write(vec![self.fact_op(&n)?], &by.name, "fact.ask-retire", id)?;
            return Ok(n);
        }
        let action = if wrong { "retired as never true" } else { "retired" };
        let end = if x.status == "proposed" { End { wrong: true, until: None } } else { end };
        let n = self.retired(&x, action, &by.name, &end);
        self.write(vec![self.fact_op(&n)?], &by.name, "fact.retire", id)?;
        self.recheck(&[format!("F{id}")])?;
        Ok(n)
    }
    /// What a person decides about a proposal, a wish to retire, a doubt, or a retired fact.
    pub fn decide(&mut self, id: u64, action: &str) -> Result<Item, Bad> {
        let x = self.fact(id)?;
        let at = self.now();
        let mut ops = Vec::new();
        let mut gone = Vec::new();
        let mut n = x.clone();
        match action {
            "confirm" if x.ask.is_some() => {
                n = self.retired(&x, "retired", "you", &x.ask.as_ref().map(|a| a.end.clone()).unwrap_or_default());
                gone.push(format!("F{id}"));
            }
            "confirm" if x.status == "proposed" => {
                let old = match x.replaces {
                    Some(r) => self.one::<Item>(I, r)?,
                    None => None,
                };
                if let Some(o) = old {
                    n.from = Some(x.from.clone().unwrap_or_else(|| day(at)));
                    if o.status != "retired" {
                        let past = self.retired(&o, &format!("replaced by F{id}"), "you", &End { until: n.from.clone(), wrong: false });
                        ops.push(self.fact_op(&past)?);
                        gone.push(format!("F{}", o.id));
                    }
                    n.always = o.always;
                }
                n.status = "confirmed".into();
                (n.updated, n.confirmed, n.sure) = (Some(at), Some(at), Some(at));
            }
            "reject" if x.ask.is_some() => n.ask = None,
            "reject" if x.status == "proposed" => n = self.retired(&x, "rejected", "you", &End { wrong: true, until: None }),
            "still" if x.status == "confirmed" => {
                // the person's own word now carries it: grounds that are gone are taken off, so they raise no new doubt
                let although = x.doubt.as_ref().map(|d| format!(", although {}", d.why)).unwrap_or_default();
                n.history = x.past(at, &format!("still true{although}"), "you");
                n.doubt = None;
                n.basis.retain(|g| g.ok != Some(false));
                n.said = Some(x.said.clone().unwrap_or_else(|| "you".into()));
                (n.updated, n.sure) = (Some(at), Some(at));
            }
            "restore" if x.status == "retired" => {
                n.history = x.past(at, "restored", "you");
                n.to = None;
                n.wrong = false;
                n.status = "confirmed".into();
                (n.updated, n.sure) = (Some(at), Some(at));
                n = self.checked(n)?;
            }
            "confirm" | "reject" | "still" | "restore" => return Ok(x),
            _ => return bad(400, format!("no action \"{action}\"")),
        }
        ops.insert(0, self.fact_op(&n)?);
        self.write(ops, "you", &format!("fact.{action}"), id)?;
        self.recheck(&gone)?;
        Ok(n)
    }
    /// Gone for good, its earlier texts too; the store is compacted so that its files do not hold the text either.
    pub fn erase(&mut self, id: u64) -> Result<(), Bad> {
        self.fact(id)?;
        self.write(vec![del(I, id)], "you", "fact.erase", id)?;
        self.recheck(&[format!("F{id}")])?;
        Ok(self.s.compact()?)
    }

    fn stale(&self, x: &Item) -> bool {
        x.status == "confirmed" && x.sure.or(x.confirmed).or(x.updated).unwrap_or(0) < self.now() - STALE_DAYS * DAY_MS && not_over(x, &self.today())
    }
    fn waits(&self) -> Result<Vec<Item>, Bad> {
        let mut xs = self.items("kind", "fact")?;
        xs.retain(|x| x.status == "proposed" || x.ask.is_some() || x.doubt.is_some() || self.stale(x));
        xs.sort_by_key(|x| x.updated);
        Ok(xs)
    }
    pub fn waiting(&self) -> Result<usize, Bad> {
        Ok(self.waits()?.len())
    }
    /// What waits for a person: proposals, wishes to retire, doubts, and what nobody confirmed for a year.
    pub fn review(&self) -> Result<Vec<Waiting>, Bad> {
        let mut out = Vec::new();
        for mut x in self.waits()? {
            self.as_shown(&mut x)?;
            let proposed = x.status == "proposed";
            let old = match x.replaces.filter(|_| proposed) {
                Some(r) => self.one::<Item>(I, r)?.map(|o| o.text),
                None => None,
            };
            let not: Vec<u64> = [Some(x.id), x.replaces].into_iter().flatten().collect();
            let close = if proposed { self.near(&x.text, &not)? } else { vec![] };
            out.push(Waiting { old, stale: self.stale(&x), close, item: x });
        }
        Ok(out)
    }

    // -------------------------------------------------------------- the check of what a claim rests on
    /// A ground looked at now: is the quote in the note, does the fact hold. A link is not fetched.
    fn look(&self, mut g: Ground) -> Result<Ground, Bad> {
        if g.link.is_some() {
            return Ok(g);
        }
        let at = self.now();
        g.at = Some(at);
        if let Some(f) = g.fact {
            g.ok = Some(self.one::<Item>(I, f)?.is_some_and(|x| x.is_fact() && x.status == "confirmed" && not_over(&x, &day(at))));
            return Ok(g);
        }
        if g.borrowed.is_some() {
            return self.look_borrowed(g);
        }
        // a renamed file is another document with the same content
        let d = match self.one::<Doc>(D, g.note.unwrap_or(0))? {
            Some(d) => Some(d),
            None if g.hash.is_some() => self.all::<Doc>(D)?.into_iter().find(|d| Some(&d.hash) == g.hash.as_ref()),
            None => None,
        };
        let Some(d) = d else {
            g.ok = Some(false);
            return Ok(g);
        };
        let whole: String = self.doc_items(d.id)?.into_iter().map(|p| p.text).collect();
        g.ok = Some(squeeze(&whole).contains(&squeeze(g.quote.as_deref().unwrap_or(""))));
        (g.note, g.title, g.hash) = (Some(d.id), Some(d.title), Some(d.hash));
        Ok(g)
    }
    fn checked(&self, mut x: Item) -> Result<Item, Bad> {
        let doubt = x.doubt.take();
        x.basis = std::mem::take(&mut x.basis).into_iter().map(|g| self.look(g)).collect::<Result<_, _>>()?;
        // a link is not fetched, and a connector that is not here cannot be asked: they say nothing for or against
        let can: Vec<&Ground> = x.basis.iter().filter(|g| g.ok.is_some()).collect();
        if can.iter().any(|g| g.ok == Some(true)) {
            x.sure = Some(self.now());
        } else if let Some(g) = can.first() {
            let why = match (g.fact, &g.borrowed) {
                (Some(f), _) => format!("F{f}, which it rests on, no longer holds"),
                (_, Some(b)) => self.why_borrowed(b)?,
                _ => format!("the note \"{}\" no longer says it", g.title.as_deref().unwrap_or("")),
            };
            x.doubt = Some(doubt.unwrap_or(Doubt { at: self.now(), why }));
        } else if x.basis.iter().any(|g| g.borrowed.is_some()) {
            x.doubt = doubt;
        }
        Ok(x)
    }
    /// Notes or facts changed (their keys): the claims that rest on them, and those in doubt, are looked at again.
    pub fn recheck(&mut self, changed: &[String]) -> Result<(), Bad> {
        if changed.is_empty() {
            return Ok(());
        }
        let mut ids: BTreeSet<u64> = self.list("doubt", Val::Int(1)).into_iter().collect();
        for k in changed {
            ids.extend(self.list("on", text_val(k)));
        }
        for x in self.many::<Item>(I, &ids.into_iter().collect::<Vec<_>>())? {
            let doubted = x.doubt.is_some();
            if !x.live() {
                continue;
            }
            let n = self.checked(x)?;
            if n.doubt.is_some() && doubted {
                continue;
            }
            self.write(vec![self.fact_op(&n)?], "check", if n.doubt.is_some() { "fact.doubt" } else { "fact.hold" }, n.id)?;
        }
        Ok(())
    }

    // -------------------------------------------------------------- folders of Markdown
    fn folder_rows(&self) -> Result<Vec<Folder>, Bad> {
        self.all(F)
    }
    pub fn folders(&self) -> Result<Vec<Value>, Bad> {
        let row = |f: Folder| {
            let files = self.docs_where("folder", Val::Int(f.id as i64)).len();
            json!({ "id": f.id, "dir": f.dir, "topic": f.topic, "added": f.added, "files": files, "problem": self.problems.get(&f.id) })
        };
        Ok(self.folder_rows()?.into_iter().map(row).collect())
    }
    pub fn add_folder(&mut self, dir: &str, topic: &str) -> Result<(Folder, Sum), Bad> {
        self.need_topic(topic)?;
        if dir.is_empty() {
            return bad(400, "which folder?");
        }
        let real = Path::new(dir).canonicalize().or_else(|e| bad(400, format!("cannot open {dir}: {}", why_not(&e))))?;
        if !real.is_dir() {
            return bad(400, format!("{} is not a folder", real.display()));
        }
        if real.starts_with(&self.dir) || self.dir.starts_with(&real) {
            return bad(400, "that folder holds the memory itself");
        }
        if let Some(f) = self.folder_rows()?.iter().find(|f| real.starts_with(&f.dir) || Path::new(&f.dir).starts_with(&real)) {
            return bad(409, format!("{} is connected already", f.dir));
        }
        let Some(real) = real.to_str() else { return bad(400, "the folder's name is not readable text") };
        let f = Folder { id: self.s.seq_next(F, 1)?, dir: real.into(), topic: topic.into(), added: self.now() };
        self.write(vec![put(F, f.id, &f, vec![])], "you", "folder.add", f.id)?;
        let sum = self.sync(&f)?;
        Ok((f, sum))
    }
    pub fn remove_folder(&mut self, id: u64) -> Result<(), Bad> {
        if self.one::<Folder>(F, id)?.is_none() {
            return bad(404, "no such folder");
        }
        let docs = self.docs_where("folder", Val::Int(id as i64));
        for d in &docs {
            self.drop_doc(*d)?;
        }
        self.write(vec![del(F, id)], "you", "folder.remove", id)?;
        self.recheck(&docs.iter().map(|d| format!("D{d}")).collect::<Vec<_>>())?;
        self.problems.remove(&id);
        Ok(())
    }
    fn drop_doc(&mut self, id: u64) -> Result<(), Bad> {
        let mut ops: Vec<TxnOp> = self.parts_of(id).into_iter().map(|x| del(I, x)).collect();
        ops.push(del(D, id));
        self.write(ops, "sync", "file.remove", id)
    }
    pub fn sync_all(&mut self) -> Result<Sum, Bad> {
        let mut sum = Sum::default();
        for f in self.folder_rows()? {
            let r = self.sync(&f)?;
            sum.added += r.added;
            sum.changed += r.changed;
            sum.removed += r.removed;
            sum.masked += r.masked;
            sum.skipped += r.skipped;
        }
        Ok(sum)
    }
    /// The files that are new, changed or gone since the last read. The files themselves are never written.
    pub fn sync(&mut self, f: &Folder) -> Result<Sum, Bad> {
        let mut sum = Sum::default();
        let mut touched = Vec::new();
        let files = match walk(Path::new(&f.dir)) {
            Ok(x) => x,
            // a folder that cannot be read now (a disk not mounted, no right) keeps what was read from it
            Err(e) => {
                self.problems.insert(f.id, e);
                return Ok(sum);
            }
        };
        self.problems.remove(&f.id);
        let mut known: BTreeMap<String, Doc> =
            self.many::<Doc>(D, &self.docs_where("folder", Val::Int(f.id as i64)))?.into_iter().map(|d| (d.path.clone(), d)).collect();
        for file in files {
            let path = file.strip_prefix(&f.dir).unwrap_or(&file).to_string_lossy().into_owned();
            let old = known.remove(&path);
            match self.read_file(f, &file, &path, old.as_ref()) {
                Ok(None) => {}
                Ok(Some(masked)) => {
                    sum.masked += masked;
                    if let Some(o) = &old {
                        sum.changed += 1;
                        touched.push(format!("D{}", o.id));
                    } else {
                        sum.added += 1;
                        touched.push("new".into());
                    }
                }
                Err(_) => sum.skipped += 1,
            }
        }
        for d in known.into_values() {
            self.drop_doc(d.id)?;
            touched.push(format!("D{}", d.id));
            sum.removed += 1;
        }
        self.recheck(&touched)?;
        Ok(sum)
    }
    /// How many parts were masked, or none when the file is as it was.
    fn read_file(&mut self, f: &Folder, file: &Path, path: &str, old: Option<&Doc>) -> Result<Option<usize>, Bad> {
        let io = |e: std::io::Error| Bad { status: 400, msg: e.to_string() };
        let st = std::fs::symlink_metadata(file).map_err(io)?;
        let mtime = st.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs() as f64 * 1000.0 + d.subsec_nanos() as f64 / 1e6);
        if old.is_some_and(|o| o.mtime == mtime && o.size == st.len()) {
            return Ok(None);
        }
        if st.len() > MAX_FILE {
            return bad(400, "too large");
        }
        let bytes = std::fs::read(file).map_err(io)?;
        let raw = String::from_utf8_lossy(&bytes);
        let hash: String = Sha256::digest(raw.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        if let Some(o) = old.filter(|o| o.hash == hash) {
            self.s.txn(vec![doc_op(&Doc { mtime, size: st.len(), ..o.clone() })], &[])?;
            return Ok(None);
        }
        let (text, masked) = mask(&raw);
        let p = parse(path.rsplit('/').next().unwrap_or(path), &text);
        // a sub-folder is a topic under the folder's own
        let mut topic = f.topic.clone();
        let dirs: Vec<&str> = path.split('/').collect();
        for d in dirs[..dirs.len() - 1].iter().take(6) {
            if !slug(d).is_empty() {
                topic = self.reuse_topic(&topic, d, "sync")?.key;
            }
        }
        let id = match old {
            Some(o) => o.id,
            None => self.s.seq_next(D, 1)?,
        };
        let doc = Doc { id, folder: f.id, path: path.into(), title: p.title, description: p.description, topic: topic.clone(), parts: p.parts.len(), masked, read: self.now(), hash, mtime, size: st.len() };
        let mut ops: Vec<TxnOp> = if old.is_some() { self.parts_of(id).into_iter().map(|x| del(I, x)).collect() } else { vec![] };
        let first = if p.parts.is_empty() { 0 } else { self.s.seq_next(I, p.parts.len() as u64)? };
        let title = doc.heading();
        for (i, x) in p.parts.into_iter().enumerate() {
            let part = Item { id: first + i as u64, kind: "part".into(), topic: topic.clone(), doc: Some(id), n: Some(i), heading: x.heading, text: x.text, status: "confirmed".into(), ..Default::default() };
            ops.push(self.item_op(&part, &title)?);
        }
        ops.push(doc_op(&doc));
        self.write(ops, "sync", if old.is_some() { "file.change" } else { "file.add" }, id)?;
        Ok(Some(masked))
    }
    pub fn docs(&self, topic: &str) -> Result<Vec<Doc>, Bad> {
        let mut out: Vec<Doc> = self.many(D, &self.docs_where("topic", text_val(ix(topic))))?;
        out.sort_by(|a, b| by_name(&a.path, &b.path));
        Ok(out)
    }
    fn doc_items(&self, id: u64) -> Result<Vec<Item>, Bad> {
        let mut out: Vec<Item> = self.many(I, &self.parts_of(id))?;
        out.sort_by_key(|x| x.n);
        Ok(out)
    }
    pub fn doc(&self, id: u64) -> Result<(Doc, Vec<Item>), Bad> {
        match self.one::<Doc>(D, id)? {
            Some(d) => Ok((d, self.doc_items(id)?)),
            None => bad(404, format!("no document D{id}")),
        }
    }

    // -------------------------------------------------------------- search
    /// By the words and, with the model, by the meaning: the two lists are joined by rank, the first places counting most.
    fn hits(&self, text: &str, filters: Vec<Filter>, k: usize) -> Result<Vec<(u64, f64)>, Bad> {
        let terms = terms_ru_en(text);
        let base = Query { filters, k, ..Default::default() };
        let words = if terms.is_empty() { vec![] } else { self.s.search(I, &Query { text: Some(given(&terms)), ..base.clone() })? };
        if self.model.is_none() {
            return Ok(words.into_iter().map(|h| (h.id, h.score as f64)).collect());
        }
        let meaning = self.s.search(I, &Query { vector: Some(self.s.embed(text)?), min_cos: Some(MIN_COS), ..base })?;
        let mut score: BTreeMap<u64, f64> = BTreeMap::new();
        for list in [words, meaning] {
            for (i, h) in list.iter().enumerate() {
                *score.entry(h.id).or_default() += 1.0 / (11 + i) as f64;
            }
        }
        let mut out: Vec<(u64, f64)> = score.into_iter().collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(out)
    }
    /// Facts and file parts, best first; at most two parts a file, no text twice and no near-copies of a file part;
    /// until `k` or `budget` is full.
    pub fn search(&self, q: &str, o: &Search) -> Result<Vec<Found>, Bad> {
        self.need_topic(&o.topic)?;
        let text = cut(q.trim(), 2000);
        if text.is_empty() {
            return Ok(vec![]);
        }
        let (then, today) = (a_day(o.at.as_ref())?, self.today());
        let mut filters = match then {
            Some(_) => vec![is("kind", &["fact"]), is("status", &["confirmed", "retired"])],
            None => vec![is("status", &LIVE)],
        };
        if !o.topic.is_empty() {
            filters.push(is("under", &[&o.topic]));
        }
        let titles: HashMap<String, String> = self.topics()?.into_iter().map(|t| (t.key, t.title)).collect();
        let mut docs: HashMap<u64, (Doc, usize)> = HashMap::new();
        let mut kept: Vec<(HashSet<String>, String, bool)> = Vec::new();
        let (mut out, mut used) = (Vec::new(), 0);
        for (id, score) in self.hits(&text, filters, (o.k * 8 + 20).min(400))? {
            if out.len() >= o.k {
                break;
            }
            let Some(mut x) = self.one::<Item>(I, id)? else { continue };
            let fact = x.is_fact();
            if fact && !then.as_ref().map_or_else(|| not_over(&x, &today), |d| true_on(&x, d)) {
                continue;
            }
            if x.doc.is_some_and(|d| docs.get(&d).is_some_and(|(_, n)| *n >= 2)) {
                continue;
            }
            let (words, same): (HashSet<String>, String) = (terms_ru_en(&x.text).into_iter().collect(), plain(&x.text));
            if kept.iter().any(|(w, s, part)| *s == same || (!fact && *part && alike(w, &words) >= 0.85)) {
                continue;
            }
            let cost = tokens(&x.text) + if fact { tokens(&claim::about(&x)) } else { 0 };
            if o.budget.is_some_and(|b| used + cost > b) {
                continue;
            }
            used += cost;
            kept.push((words, same, !fact));
            let (mut title, mut path) = (None, None);
            if let Some(d) = x.doc {
                if let std::collections::hash_map::Entry::Vacant(e) = docs.entry(d) {
                    e.insert((self.one::<Doc>(D, d)?.unwrap_or_default(), 0));
                }
                if let Some((doc, n)) = docs.get_mut(&d) {
                    *n += 1;
                    (title, path) = (Some(doc.title.clone()), Some(doc.path.clone()));
                }
            }
            x.history.clear();
            out.push(Found { topic_title: path_title(&x.topic, &titles), item: x, score, tokens: cost, title, path });
        }
        Ok(out)
    }
    /// The facts always given for a topic: its own and those above it.
    pub fn always(&self, topic: &str) -> Result<Vec<Item>, Bad> {
        let (up, today) = (under(topic), self.today());
        let mut xs: Vec<Item> = self.many(I, &self.list("always", Val::Int(1)))?;
        xs.retain(|x| x.status == "confirmed" && not_over(x, &today) && up.iter().any(|k| k == ix(&x.topic)));
        Ok(xs)
    }

    // -------------------------------------------------------------- what the page shows
    pub fn tree(&self) -> Result<Vec<Branch>, Bad> {
        #[derive(Deserialize)]
        struct Slim {
            kind: String,
            topic: String,
            status: String,
        }
        let mut n: HashMap<String, Own> = HashMap::new();
        for x in self.all::<Slim>(I)? {
            let c = n.entry(x.topic).or_default();
            match (x.kind.as_str(), x.status.as_str()) {
                ("part", _) => c.chunks += 1,
                (_, "confirmed") => c.confirmed += 1,
                (_, "proposed") => c.proposed += 1,
                _ => {}
            }
        }
        let mut out: Vec<Branch> = self.topics()?.into_iter().map(|t| Branch { own: n.get(&t.key).copied().unwrap_or_default(), topic: t }).collect();
        out.sort_by(|a, b| by_name(&a.topic.title, &b.topic.title));
        Ok(out)
    }

    // -------------------------------------------------------------- a branch as a file, and back
    pub fn export_branch(&self, key: &str) -> Result<Value, Bad> {
        let top = self.need_topic(key)?;
        // the key within the branch
        let rel = |k: &str| match key {
            "" => Some(k.to_string()),
            _ if k == key => Some(String::new()),
            _ => k.strip_prefix(key)?.strip_prefix('/').map(str::to_string),
        };
        let mut topics: Vec<(String, String)> = self.topics()?.into_iter().filter(|t| t.key != key).filter_map(|t| Some((rel(&t.key)?, t.title))).collect();
        topics.sort_by_key(|(k, _)| k.chars().count());
        let mut facts = Vec::new();
        for x in self.items("status", "confirmed")?.into_iter().filter(Item::is_fact) {
            let Some(topic) = rel(&x.topic) else { continue };
            let mut f = json!({ "topic": topic, "text": x.text });
            for (name, v) in [("said", x.said.filter(|s| s != "you")), ("from", x.from), ("to", x.to)] {
                if let Some(v) = v {
                    f[name] = v.into();
                }
            }
            facts.push(f);
        }
        let topics: Vec<Value> = topics.into_iter().map(|(key, title)| json!({ "key": key, "title": title })).collect();
        Ok(json!({ "schema": "kurwa.memory/v1", "made": iso(self.now()), "title": top.title, "topics": topics, "facts": facts }))
    }
    /// Another person's branch: its facts come in as proposed, to be looked at one by one.
    pub fn import_branch(&mut self, into: &str, file: &Value) -> Result<Value, Bad> {
        self.need_topic(into)?;
        let list = |k: &str| file.get(k).and_then(Value::as_array);
        let (Some(topics), Some(facts), Some("kurwa.memory/v1")) = (list("topics"), list("facts"), file.get("schema").and_then(Value::as_str)) else {
            return bad(400, "not a file that kurwa ui exported");
        };
        if facts.len() > 5000 || topics.len() > 2000 {
            return bad(400, "the file is too large");
        }
        let str_of = |v: &Value, k: &str| v.get(k).map(text_of).unwrap_or_default();
        let title = Some(cut(&str_of(file, "title"), 120)).filter(|t| !t.is_empty()).unwrap_or_else(|| "Imported".into());
        let base = self.reuse_topic(into, &title, "import")?.key;
        let mut keys = HashMap::from([(String::new(), base.clone())]);
        let (mut added, mut known, mut refused) = (0, 0, 0);
        let mut topics: Vec<(String, String)> = topics.iter().map(|t| (str_of(t, "key"), str_of(t, "title"))).collect();
        topics.sort_by_key(|(k, _)| k.chars().count());
        for (key, title) in topics {
            let up = keys.get(parent(&key)).unwrap_or(&base).clone();
            match self.reuse_topic(&up, &title, "import") {
                Ok(t) => {
                    keys.insert(key, t.key);
                }
                Err(_) => refused += 1,
            }
        }
        let by = By { kind: "import".into(), name: format!("import: {title}") };
        for f in facts {
            let topic = keys.get(&str_of(f, "topic")).unwrap_or(&base).clone();
            // what it rests on is not taken from another person's file
            let claim = ClaimIn { basis: None, ..ClaimIn::of(f) };
            match self.add(&topic, &str_of(f, "text"), false, &claim, &by) {
                Ok(a) if a.duplicate => known += 1,
                Ok(_) => added += 1,
                Err(_) => refused += 1,
            }
        }
        Ok(json!({ "topic": base, "added": added, "known": known, "refused": refused }))
    }
}

fn path_title(key: &str, titles: &HashMap<String, String>) -> String {
    let name = |k: &String| titles.get(if k == "/" { "" } else { k }).cloned().unwrap_or_else(|| k.clone());
    let ks = under(key);
    if key.is_empty() {
        return name(&ks[0]);
    }
    ks[1..].iter().map(name).collect::<Vec<_>>().join(" › ")
}
