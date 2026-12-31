//! What connectors bring: other people's knowledge, on a shelf of its own (docs/adr/0024-connectors.md §4).
//!
//!   mem.connectors  a package that is connected: { id, name: "anna/returning-customers", version, key, paused, off, … }
//!   mem.borrowed    its items: { id, conn, key, topic, text, version, gone, … }
//!
//! They are never among the person's own facts: another collection, so that connecting, updating and removing a package
//! changes neither a fact nor what the search finds among the facts. "Make it mine" copies one item over; the copy rests
//! on the item, so that it is put in doubt when its publisher changes it or takes it back.

use std::collections::{BTreeMap, HashMap, HashSet};

use kurwa_core::text::terms_ru_en;
use kurwa_core::{Filter, Query, Schema, Store, TxnOp, Unique, Val};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::claim::{squeeze, ClaimIn, Ground};
use crate::connector::{check, hex, Checked, Pack, PackItem, Topic};
use crate::memory::{cut, del, given, joined, plain, put, text_val, tokens, Added, By, Item, Memory, Near, Past, B};
use crate::{bad, Bad};

const C: &str = "mem.connectors";
/// An item is about a question when it shares this many of its words (one, when the question has only one) …
const WORDS: usize = 2;
/// … or when it is this close by meaning. Higher than for the person's own notes: what is borrowed must not come up
/// beside every question. Measured on 20 questions about a package of 76 items and 20 about other things: at 0.35 the
/// others brought up 23 items, at 0.42 it is 14 and every question about the package still finds something; at 0.45 two do not.
const COS: f32 = 0.42;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Connector {
    pub id: u64,
    pub name: String,
    pub version: u32,
    pub title: String,
    pub language: String,
    pub solves: Vec<String>,
    pub not_for: Vec<String>,
    pub licence: String,
    pub made: String,
    /// The publisher's public key. An update signed with another one is refused until the person agrees.
    pub key: String,
    pub hash: String,
    pub topics: Vec<Topic>,
    pub added: i64,
    pub updated: i64,
    pub paused: bool,
    /// Topics that are not used, with those under them.
    pub off: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Held {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Borrowed {
    pub id: u64,
    pub conn: u64,
    /// "anna/returning-customers#missed-visit": it stays the same when the package is removed and connected again.
    pub name: String,
    pub key: String,
    pub topic: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub basis: Vec<Held>,
    /// The version that last changed it.
    pub version: u32,
    /// Its publisher took it back, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Past>,
}

/// A borrowed item that was found.
#[derive(Clone, Debug, Serialize)]
pub struct Lent {
    #[serde(flatten)]
    pub item: Borrowed,
    /// The package: "anna/returning-customers".
    pub source: String,
    #[serde(rename = "sourceTitle")]
    pub source_title: String,
    #[serde(rename = "sourceVersion")]
    pub source_version: u32,
    #[serde(rename = "topicTitle")]
    pub topic_title: String,
    /// The person's own fact that shares the most words with it: it counts more.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beside: Option<Near>,
}

pub(crate) fn schemas(s: &Store) -> Result<(), kurwa_core::Error> {
    for coll in [C, B] {
        let unique = Unique { name: "name".into(), fields: vec!["name".into()], unless: None };
        s.schema_set(coll, Some(Schema { version: 1, unique: vec![unique], ..Default::default() }))?;
    }
    Ok(())
}

fn conn_op(c: &Connector) -> TxnOp {
    put(C, c.id, c, vec![("name", text_val(&c.name))])
}

fn off(c: &Connector, topic: &str) -> bool {
    c.off.iter().any(|o| topic == o || topic.strip_prefix(o.as_str()).is_some_and(|r| r.starts_with('/')))
}

fn topic_title(c: &Connector, key: &str) -> String {
    let title = |k: &str| c.topics.iter().find(|t| t.key == k).map(|t| t.title.clone());
    let ups = key.match_indices('/').map(|(i, _)| &key[..i]).chain(Some(key).filter(|k| !k.is_empty()));
    ups.filter_map(title).collect::<Vec<_>>().join(" › ")
}

/// The item as it goes on the shelf: a quote with the title of its note.
fn borrow(p: &Pack, titles: &HashMap<&str, &str>, x: &PackItem) -> Borrowed {
    let title = |k: &String| titles.get(k.as_str()).map(|t| t.to_string());
    let basis = x.basis.iter().map(|g| Held { quote: g.quote.clone(), title: g.note.as_ref().and_then(title), link: g.link.clone() }).collect();
    Borrowed {
        name: format!("{}#{}", p.id, x.key),
        key: x.key.clone(),
        topic: x.topic.clone(),
        text: x.text.trim().into(),
        said: x.said.as_ref().map(|s| s.trim().to_string()),
        from: x.from.clone(),
        to: x.to.clone(),
        basis,
        version: p.version,
        ..Default::default()
    }
}

fn same(a: &Borrowed, b: &Borrowed) -> bool {
    (&a.text, &a.topic, &a.said, &a.from, &a.to, &a.basis) == (&b.text, &b.topic, &b.said, &b.from, &b.to, &b.basis)
}

/// What connecting a package would do.
struct Plan {
    checked: Checked,
    hash: String,
    old: Option<Connector>,
    /// The key this publisher signed with until now, when it is another one.
    other_key: Option<String>,
    add: Vec<Borrowed>,
    /// As it is on the shelf → as it will be.
    change: Vec<(Borrowed, Borrowed)>,
    gone: Vec<Borrowed>,
}

impl Memory {
    fn connector_rows(&self) -> Result<Vec<Connector>, Bad> {
        self.all(C)
    }
    pub fn connector(&self, id: u64) -> Result<Connector, Bad> {
        self.one(C, id)?.map_or_else(|| bad(404, "no such connector"), Ok)
    }
    fn shelf_of(&self, conn: u64) -> Result<Vec<Borrowed>, Bad> {
        let v = Some(Val::Int(conn as i64));
        self.many(B, &self.s.list(B, "conn", v.clone(), v, usize::MAX, false))
    }
    fn borrowed_named(&self, name: &str) -> Result<Option<Borrowed>, Bad> {
        self.s.get_unique(B, "name", &[text_val(name)])?.map(|d| Ok(serde_json::from_slice(&d.body)?)).transpose()
    }

    fn borrowed_op(&self, x: &Borrowed, topic_title: &str) -> Result<TxnOp, Bad> {
        let mut f = vec![("conn", Val::Int(x.conn as i64)), ("name", text_val(&x.name))];
        if x.gone.is_none() {
            f.push(("live", Val::Int(1)));
        }
        let mut op = put(B, x.id, x, f);
        if let TxnOp::Put { doc, .. } = &mut op {
            let words = joined(&[topic_title, &x.text, x.said.as_deref().unwrap_or("")]);
            doc.text = vec![(1.0, given(&terms_ru_en(&words)))];
            doc.index_only = true;
            if let Some(m) = &self.model {
                doc.vector = Some(self.s.embed(&joined(&[topic_title, &x.text]))?);
                doc.fields.push(("vec".into(), text_val(m)));
            }
        }
        Ok(op)
    }
    /// The same items once more, now with a vector of the model.
    pub(crate) fn borrowed_again(&self, ids: &[u64]) -> Result<Vec<TxnOp>, Bad> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let conns: HashMap<u64, Connector> = self.connector_rows()?.into_iter().map(|c| (c.id, c)).collect();
        let one = |x: Borrowed| self.borrowed_op(&x, &conns.get(&x.conn).map(|c| topic_title(c, &x.topic)).unwrap_or_default());
        self.many::<Borrowed>(B, ids)?.into_iter().map(one).collect()
    }

    // -------------------------------------------------------------- connect, update, remove
    fn plan(&self, bytes: &[u8]) -> Result<Plan, Vec<String>> {
        let checked = check(bytes)?;
        let fail = |e: Bad| vec![e.msg];
        let p = &checked.pack;
        let hash = hex(&Sha256::digest(bytes));
        let rows = self.connector_rows().map_err(fail)?;
        let other_key = rows.iter().find(|c| c.name.split('/').next() == Some(p.publisher()) && c.key != checked.key).map(|c| c.key.clone());
        let old = rows.into_iter().find(|c| c.name == p.id);
        if let Some(o) = &old {
            if o.version > p.version {
                return Err(vec![format!("version {} of {} is connected already, and this is the older version {}", o.version, p.id, p.version)]);
            }
            if o.version == p.version && o.hash != hash {
                return Err(vec![format!("this is another file than the version {} of {} that is connected: a publisher gives a changed package a new number", p.version, p.id)]);
            }
        }
        let mut there: BTreeMap<String, Borrowed> = match &old {
            Some(o) => self.shelf_of(o.id).map_err(fail)?.into_iter().map(|x| (x.key.clone(), x)).collect(),
            None => BTreeMap::new(),
        };
        let (mut add, mut change) = (vec![], vec![]);
        let titles: HashMap<&str, &str> = p.notes.iter().map(|n| (n.key.as_str(), n.title.as_str())).collect();
        for x in &p.items {
            let n = borrow(p, &titles, x);
            match there.remove(&x.key) {
                None => add.push(n),
                Some(o) if o.gone.is_none() && same(&o, &n) => {}
                Some(o) => change.push((o, n)),
            }
        }
        let gone = there.into_values().filter(|x| x.gone.is_none()).collect();
        Ok(Plan { checked, hash, old, other_key, add, change, gone })
    }
    /// What a file holds and what it would do here, before anything is written.
    pub fn look_at(&self, bytes: &[u8]) -> Value {
        let plan = match self.plan(bytes) {
            Ok(x) => x,
            Err(ps) => return json!({ "ok": false, "problems": ps }),
        };
        let p = &plan.checked.pack;
        let titles: HashMap<&str, &str> = p.topics.iter().map(|t| (t.key.as_str(), t.title.as_str())).collect();
        let first: Vec<Value> = p.items.iter().take(5).map(|x| json!({ "text": x.text, "topic": titles.get(x.topic.as_str()) })).collect();
        json!({
            "ok": true, "name": p.id, "version": p.version, "title": p.title, "language": p.language, "solves": p.solves, "not_for": p.not_for,
            "licence": p.licence, "made": p.made, "key": plan.checked.key, "otherKey": plan.other_key, "notes": plan.checked.notes, "items": p.items.len(), "first": first,
            "trial": p.trial.iter().map(|t| &t.ask).collect::<Vec<_>>(),
            "have": plan.old.as_ref().map(|o| o.version), "added": plan.add.len(), "gone": plan.gone.iter().map(|x| &x.text).collect::<Vec<_>>(),
            "changed": plan.change.iter().map(|(o, n)| json!({ "old": o.text, "text": n.text })).collect::<Vec<_>>(),
        })
    }
    /// Connects a package, or brings the connected one to a newer version: all of it or nothing. `agreed` is the key the
    /// person accepts when the publisher signs with another one than before.
    pub fn connect(&mut self, bytes: &[u8], agreed: Option<&str>) -> Result<Connector, Bad> {
        let plan = self.plan(bytes).or_else(|ps| bad(400, ps.join("; ")))?;
        let p = &plan.checked.pack;
        if plan.other_key.is_some() && agreed != Some(plan.checked.key.as_str()) {
            return bad(409, format!("{} signed with another key until now: agree to the new one first", p.publisher()));
        }
        if let Some(o) = plan.old.as_ref().filter(|o| o.version == p.version) {
            return Ok(o.clone());
        }
        let at = self.now();
        let old = plan.old.clone().unwrap_or_default();
        let topics: HashSet<&str> = p.topics.iter().map(|t| t.key.as_str()).collect();
        let c = Connector {
            id: if old.id > 0 { old.id } else { self.s.seq_next(C, 1)? },
            name: p.id.clone(),
            version: p.version,
            title: p.title.clone(),
            language: p.language.clone(),
            solves: p.solves.clone(),
            not_for: p.not_for.clone(),
            licence: p.licence.clone(),
            made: p.made.clone(),
            key: plan.checked.key.clone(),
            hash: plan.hash,
            topics: p.topics.clone(),
            added: if old.id > 0 { old.added } else { at },
            updated: at,
            paused: old.paused,
            off: old.off.into_iter().filter(|k| topics.contains(k.as_str())).collect(),
        };
        let mut ops = vec![conn_op(&c)];
        // the other packages of this publisher go on with the key the person agreed to
        if plan.other_key.is_some() {
            for mut o in self.connector_rows()?.into_iter().filter(|o| o.id != c.id && o.name.split('/').next() == Some(p.publisher())) {
                o.key = c.key.clone();
                ops.push(conn_op(&o));
            }
        }
        let mut touched = Vec::new();
        let first = if plan.add.is_empty() { 0 } else { self.s.seq_next(B, plan.add.len() as u64)? };
        for (i, mut x) in plan.add.into_iter().enumerate() {
            (x.id, x.conn) = (first + i as u64, c.id);
            touched.push(x.name.clone());
            ops.push(self.borrowed_op(&x, &topic_title(&c, &x.topic))?);
        }
        let past = |x: &Borrowed, action: String| {
            let mut h = x.history.clone();
            h.push(Past { at, by: p.id.clone(), action, text: x.text.clone() });
            h.split_off(h.len().saturating_sub(20))
        };
        for (o, mut x) in plan.change {
            (x.id, x.conn) = (o.id, o.conn);
            x.history = if o.text == x.text && o.gone.is_none() { o.history.clone() } else { past(&o, format!("changed in version {}", p.version)) };
            touched.push(x.name.clone());
            ops.push(self.borrowed_op(&x, &topic_title(&c, &x.topic))?);
        }
        for mut x in plan.gone {
            let why = p.withdrawn.iter().find(|w| w.key == x.key).map(|w| w.why.trim()).filter(|w| !w.is_empty());
            x.gone = Some(why.map_or_else(|| format!("it is not in version {} any more", p.version), str::to_string));
            touched.push(x.name.clone());
            ops.push(self.borrowed_op(&x, "")?);
        }
        self.write(ops, "you", if old.id > 0 { "connector.update" } else { "connector.add" }, format!("{} {}", c.name, c.version))?;
        self.recheck(&touched)?;
        Ok(c)
    }
    /// Paused, and which of its topics are not used.
    pub fn set_connector(&mut self, id: u64, paused: Option<bool>, off: Option<Vec<String>>) -> Result<Connector, Bad> {
        let mut c = self.connector(id)?;
        if let Some(p) = paused {
            c.paused = p;
        }
        if let Some(o) = off {
            if let Some(k) = o.iter().find(|k| !c.topics.iter().any(|t| t.key == **k)) {
                return bad(404, format!("no topic \"{}\" in this connector", cut(k, 60)));
            }
            c.off = o;
        }
        self.write(vec![conn_op(&c)], "you", "connector.set", &c.name)?;
        Ok(c)
    }
    /// The whole shelf of it goes. The person's facts stay as they are, also those made from it.
    pub fn disconnect(&mut self, id: u64) -> Result<(), Bad> {
        let c = self.connector(id)?;
        let mut ops: Vec<TxnOp> = self.shelf_of(id)?.into_iter().map(|x| del(B, x.id)).collect();
        ops.push(del(C, id));
        self.write(ops, "you", "connector.remove", &c.name)
    }

    // -------------------------------------------------------------- what the page shows
    pub fn connectors(&self) -> Result<Vec<Value>, Bad> {
        let mut out = Vec::new();
        for c in self.connector_rows()? {
            let items = self.shelf_of(c.id)?;
            let mut v = json!(c);
            v["items"] = items.iter().filter(|x| x.gone.is_none()).count().into();
            out.push(v);
        }
        Ok(out)
    }
    pub fn connector_items(&self, id: u64) -> Result<Value, Bad> {
        let c = self.connector(id)?;
        let mut items = self.shelf_of(id)?;
        items.sort_by(|a, b| (&a.topic, a.id).cmp(&(&b.topic, b.id)));
        let mut mine: HashMap<String, Vec<u64>> = HashMap::new();
        for x in &items {
            for f in self.items("on", &x.name)?.into_iter().filter(|f| f.status != "retired") {
                mine.entry(x.name.clone()).or_default().push(f.id);
            }
        }
        let row = |x: &Borrowed| {
            let mut v = json!(x);
            v["topicTitle"] = topic_title(&c, &x.topic).into();
            v["mine"] = json!(mine.get(&x.name));
            v
        };
        let mut v = json!(c);
        v["items"] = items.iter().map(row).collect::<Vec<_>>().into();
        Ok(v)
    }

    // -------------------------------------------------------------- search
    /// Borrowed items about the question, best first. Fewer rather than more: an item that only shares one common word with
    /// it is left out. What the person's own memory says in the same words is not said again.
    pub fn borrowed(&self, q: &str, k: usize, budget: Option<usize>) -> Result<Vec<Lent>, Bad> {
        let conns: HashMap<u64, Connector> = self.connector_rows()?.into_iter().filter(|c| !c.paused).map(|c| (c.id, c)).collect();
        let text = cut(q.trim(), 2000);
        if conns.is_empty() || text.is_empty() {
            return Ok(vec![]);
        }
        let mut ids: Vec<u64> = conns.keys().copied().collect();
        ids.sort_unstable();
        let filters = vec![Filter::In("live".into(), vec![Val::Int(1)]), Filter::In("conn".into(), ids.into_iter().map(|c| Val::Int(c as i64)).collect())];
        let base = Query { filters, k: 100, ..Default::default() };
        let asked: HashSet<String> = terms_ru_en(&text).into_iter().collect();
        let words = if asked.is_empty() {
            vec![]
        } else {
            let mut terms: Vec<String> = asked.iter().cloned().collect();
            terms.sort_unstable();
            self.s.search(B, &Query { text: Some(given(&terms)), ..base.clone() })?
        };
        let meaning = if self.model.is_some() { self.s.search(B, &Query { vector: Some(self.s.embed(&text)?), min_cos: Some(COS), ..base })? } else { vec![] };
        let near: HashSet<u64> = meaning.iter().map(|h| h.id).collect();
        let mut score: BTreeMap<u64, f64> = BTreeMap::new();
        for list in [&words, &meaning] {
            for (i, h) in list.iter().enumerate() {
                *score.entry(h.id).or_default() += 1.0 / (11 + i) as f64;
            }
        }
        let mut order: Vec<(u64, f64)> = score.into_iter().collect();
        order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let today = self.today();
        let (mut out, mut used, mut said) = (Vec::new(), 0, HashSet::new());
        for (id, _) in order {
            if out.len() >= k {
                break;
            }
            let Some(mut x) = self.one::<Borrowed>(B, id)? else { continue };
            let Some(c) = conns.get(&x.conn) else { continue };
            if off(c, &x.topic) || x.to.as_ref().is_some_and(|t| *t <= today) {
                continue;
            }
            let title = topic_title(c, &x.topic);
            let has: HashSet<String> = terms_ru_en(&joined(&[&title, &x.text])).into_iter().collect();
            if !near.contains(&id) && asked.intersection(&has).count() < WORDS.min(asked.len()) {
                continue;
            }
            let cost = tokens(&x.text) + 20 + x.basis.iter().map(|g| tokens(g.quote.as_deref().unwrap_or(""))).sum::<usize>();
            if budget.is_some_and(|b| used + cost > b) || !said.insert(plain(&x.text)) {
                continue;
            }
            // the closest fact of the person's, by the words they share (ADR 0022)
            let beside = self.near(&x.text, &[])?.into_iter().find(|n| n.status == "confirmed");
            if beside.as_ref().is_some_and(|n| plain(&n.text) == plain(&x.text)) {
                continue;
            }
            used += cost;
            x.history.clear();
            out.push(Lent { source: c.name.clone(), source_title: c.title.clone(), source_version: c.version, topic_title: title, beside, item: x });
        }
        Ok(out)
    }

    // -------------------------------------------------------------- make it mine
    /// Copies one item among the person's own facts, on their word. It rests on the item it came from.
    pub fn make_mine(&mut self, id: u64, topic: &str) -> Result<Added, Bad> {
        let Some(x) = self.one::<Borrowed>(B, id)? else { return bad(404, format!("no borrowed item B{id}")) };
        if x.gone.is_some() {
            return bad(409, "its publisher took it back");
        }
        let c = self.connector(x.conn)?;
        let said = x.said.clone().unwrap_or_else(|| c.name.split('/').next().unwrap_or("").to_string());
        let claim = ClaimIn { said: Some(json!(said)), from: x.from.map(Value::from), to: x.to.map(Value::from), basis: Some(json!([{ "borrowed": x.name }])) };
        self.add(topic, &x.text, false, &claim, &By::you())
    }
    /// Does the connector still say what was taken from it? Unknown when it is not connected.
    pub(crate) fn look_borrowed(&self, mut g: Ground) -> Result<Ground, Bad> {
        let name = g.borrowed.clone().unwrap_or_default();
        let Some(x) = self.borrowed_named(&name)? else {
            (g.ok, g.at) = (None, None);
            return Ok(g);
        };
        let quote = g.quote.get_or_insert_with(|| x.text.clone());
        g.ok = Some(x.gone.is_none() && squeeze(quote) == squeeze(&x.text));
        g.title = Some(self.connector(x.conn)?.title);
        Ok(g)
    }
    /// A fact as it is shown: whether what it took from a connector stands there now. Removing a connector writes nothing to
    /// the facts, so this is asked when they are read.
    pub fn as_shown(&self, x: &mut Item) -> Result<(), Bad> {
        for g in x.basis.iter_mut().filter(|g| g.borrowed.is_some()) {
            *g = self.look_borrowed(std::mem::take(g))?;
        }
        Ok(())
    }
    pub(crate) fn why_borrowed(&self, name: &str) -> Result<String, Bad> {
        let from = name.split('#').next().unwrap_or(name);
        Ok(match self.borrowed_named(name)? {
            Some(Borrowed { gone: Some(why), .. }) => format!("{from} took it back: {}", why.trim_end_matches('.')),
            Some(x) => format!("{from} now says: \"{}\"", cut(&x.text, 300)),
            None => format!("{from} is not connected"),
        })
    }
}
