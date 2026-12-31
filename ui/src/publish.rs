//! A branch of the memory as a signed package for other people (docs/adr/0024-connectors.md §3, §7).
//!
//!   mem.published        { name, topic, version, keys: { fact: key }, file }  the last version, as it was signed
//!   <memory>/publisher.json  the publisher's name and secret key; it never leaves this machine
//!
//! First a draft: everything that would leave the machine. Only what the person has seen is signed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kurwa_core::{Schema, Store, Unique};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::claim::not_over;
use crate::connector::{canonical, check, hex, is_id, new_key, public_key, signed, unhex, Note, Pack, PackItem, Rests, Topic, Trial, Withdrawn, MAX_ITEM, MAX_ITEMS, SCHEMA};
use crate::memory::{parent, put, text_val, Item, Memory};
use crate::{bad, Bad};

const P: &str = "mem.published";
const KEY_FILE: &str = "publisher.json";

/// What the person says about the package.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct About {
    pub publisher: String,
    pub name: String,
    pub title: String,
    pub language: String,
    pub solves: Vec<String>,
    pub not_for: Vec<String>,
    pub licence: String,
    /// The name put on what the person themselves said; none: such a fact does not say who did.
    pub author: String,
    /// One question a line: "Whom do I write to first? = F12, F13".
    pub trial: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Published {
    pub id: u64,
    pub name: String,
    pub topic: String,
    pub about: About,
    pub version: u32,
    /// The key each fact goes out under; it stays when the fact is replaced by its next state.
    pub keys: BTreeMap<u64, String>,
    /// Facts the person left out.
    pub leave: Vec<u64>,
    pub at: i64,
    pub file: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Publisher {
    name: String,
    secret: String,
}

/// Everything that would leave the machine.
#[derive(Clone, Debug, Serialize)]
pub struct Draft {
    pub pack: Pack,
    /// Its items by fact, with what is new or changed since the last version.
    pub items: Vec<Value>,
    /// Facts of the branch that stay here, and why.
    pub left: Vec<Value>,
    pub problems: Vec<String>,
    pub notes: Vec<String>,
    /// Given back to sign this draft and no other.
    pub seen: String,
    #[serde(skip)]
    keys: BTreeMap<u64, String>,
}

pub(crate) fn schemas(s: &Store) -> Result<(), kurwa_core::Error> {
    let unique = Unique { name: "name".into(), fields: vec!["name".into()], unless: None };
    s.schema_set(P, Some(Schema { version: 1, unique: vec![unique], ..Default::default() }))?;
    Ok(())
}

fn lines(xs: &[String]) -> Vec<String> {
    xs.iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// The package without what is new in every version.
fn content(p: &Pack) -> Pack {
    Pack { version: 0, made: String::new(), sign: None, withdrawn: vec![], ..p.clone() }
}

impl Memory {
    fn publisher(&self) -> Result<Option<Publisher>, Bad> {
        match std::fs::read(self.dir.join(KEY_FILE)) {
            Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => bad(500, format!("{KEY_FILE}: {e}")),
        }
    }
    fn last_of(&self, name: &str) -> Result<Option<Published>, Bad> {
        self.s.get_unique(P, "name", &[text_val(name)])?.map(|d| Ok(serde_json::from_slice(&d.body)?)).transpose()
    }
    /// The publisher here, and the packages made, without their files.
    pub fn published(&self) -> Result<Value, Bad> {
        let who = self.publisher()?;
        let key = who.as_ref().and_then(|p| unhex(&p.secret)).and_then(|s| public_key(&s).ok());
        let mut made: Vec<Published> = self.all(P)?;
        made.iter_mut().for_each(|p| p.file.clear());
        Ok(json!({ "publisher": who.map(|p| p.name), "key": key, "keyFile": self.dir.join(KEY_FILE).to_string_lossy(), "made": made }))
    }
    pub fn published_file(&self, id: u64) -> Result<Value, Bad> {
        let p: Published = self.one(P, id)?.map_or_else(|| bad(404, "no such package"), Ok)?;
        Ok(json!({ "name": file_name(&p.name, p.version), "file": p.file }))
    }

    /// The key of each fact: the one it had, or that of the fact it took over from, or a new one.
    fn keys_for(&self, facts: &[Item], old: &BTreeMap<u64, String>) -> Result<BTreeMap<u64, String>, Bad> {
        let mut out: BTreeMap<u64, String> = BTreeMap::new();
        let mut used: HashSet<String> = HashSet::new();
        // a fact that was replaced and then restored had the same key as the one that took over: the newer one keeps it
        let mut had: Vec<(u64, &String)> = facts.iter().filter_map(|x| Some((x.id, old.get(&x.id)?))).collect();
        had.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
        for (id, k) in had {
            if used.insert(k.clone()) {
                out.insert(id, k.clone());
            }
        }
        for x in facts {
            if out.contains_key(&x.id) {
                continue;
            }
            let (mut up, mut key) = (x.replaces, None);
            for _ in 0..100 {
                let Some(id) = up else { break };
                key = old.get(&id).filter(|k| !used.contains(*k)).cloned();
                if key.is_some() {
                    break;
                }
                up = self.one::<Item>(crate::memory::I, id)?.and_then(|o| o.replaces);
            }
            // a key that was given to something else once is never given again
            let taken = |k: &String| used.contains(k) || old.values().any(|o| o == k);
            let key = key.unwrap_or_else(|| {
                let mut k = format!("f{}", x.id);
                while taken(&k) {
                    k.push('a');
                }
                k
            });
            used.insert(key.clone());
            out.insert(x.id, key);
        }
        Ok(out)
    }

    /// The package this branch would make now: its confirmed facts that hold today, without those in `leave`.
    pub fn draft(&self, topic: &str, about: &About, leave: &[u64]) -> Result<Draft, Bad> {
        let top = self.need_topic(topic)?;
        let name = format!("{}/{}", about.publisher.trim(), about.name.trim());
        let last = self.last_of(&name)?;
        let was: Option<Pack> = last.as_ref().map(|l| serde_json::from_str(&l.file)).transpose()?;
        let mut problems = Vec::new();
        if let Some(p) = self.publisher()?.filter(|p| p.name != about.publisher.trim()) {
            problems.push(format!("publisher: you publish as \"{}\"; a name goes with one key", p.name));
        }
        let rel = |k: &str| match topic {
            "" => Some(k.to_string()),
            _ if k == topic => Some(String::new()),
            _ => k.strip_prefix(topic)?.strip_prefix('/').map(str::to_string),
        };

        // which facts go, and why the others stay
        let today = self.today();
        let mut facts: Vec<Item> = self.items("under", if topic.is_empty() { "/" } else { topic })?;
        facts.retain(|x| x.is_fact() && x.status != "retired" && not_over(x, &today));
        facts.sort_by(|a, b| (&a.topic, a.id).cmp(&(&b.topic, b.id)));
        let mut left = Vec::new();
        facts.retain(|x| {
            let why = if leave.contains(&x.id) {
                "you left it out"
            } else if x.status != "confirmed" {
                "not confirmed yet"
            } else if x.doubt.is_some() {
                "in doubt"
            } else if x.basis.iter().any(|g| g.borrowed.is_some()) {
                "it came from another publisher"
            } else if x.text.chars().count() > MAX_ITEM {
                "longer than an item may be"
            } else {
                return true;
            };
            left.push(json!({ "id": x.id, "text": x.text, "why": why, "chosen": leave.contains(&x.id) }));
            false
        });
        if facts.len() > MAX_ITEMS {
            return bad(400, format!("{} facts are too many for one package (at most {MAX_ITEMS}): publish a smaller topic", facts.len()));
        }
        let mut keys = last.as_ref().map(|l| l.keys.clone()).unwrap_or_default();
        let now = self.keys_for(&facts, &keys)?;
        keys.extend(now.iter().map(|(id, k)| (*id, k.clone())));

        // their grounds: of a note only the quoted sentences, a link as it is, and nothing of other facts
        let mut notes: BTreeMap<u64, (String, Vec<String>)> = BTreeMap::new();
        let author = about.author.trim();
        let mut items = Vec::new();
        for x in &facts {
            let mut basis = Vec::new();
            for g in &x.basis {
                if let (Some(d), Some(q), Some(true)) = (g.note, &g.quote, g.ok) {
                    let n = notes.entry(d).or_insert_with(|| (g.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| "A note".into()), vec![]));
                    if !n.1.contains(q) {
                        n.1.push(q.clone());
                    }
                    basis.push(Rests { note: Some(format!("n{d}")), quote: Some(q.clone()), link: None });
                } else if let Some(l) = &g.link {
                    basis.push(Rests { link: Some(l.clone()), ..Default::default() });
                }
            }
            let said = match x.said.as_deref() {
                Some("you") => Some(author.to_string()).filter(|a| !a.is_empty()),
                s => s.map(str::to_string),
            };
            items.push(PackItem { key: now[&x.id].clone(), kind: "fact".into(), topic: rel(&x.topic).unwrap_or_default(), text: x.text.clone(), said, from: x.from.clone(), to: x.to.clone(), basis });
        }
        let one_line = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        let notes = notes.into_iter().map(|(d, (title, qs))| Note { key: format!("n{d}"), title: one_line(&title), text: qs.join("\n\n"), excerpt: true }).collect();

        // only the topics that hold something, and those above them
        let mut need = BTreeSet::new();
        for x in &items {
            let mut k = x.topic.as_str();
            while !k.is_empty() && need.insert(k.to_string()) {
                k = parent(k);
            }
        }
        let topics = self.topics()?.into_iter().filter_map(|t| Some(Topic { key: rel(&t.key).filter(|k| need.contains(k))?, title: t.title }));
        let mut topics: Vec<Topic> = topics.collect();
        topics.sort_by(|a, b| a.key.cmp(&b.key));

        let mut trial = Vec::new();
        for l in lines(&about.trial) {
            let Some((ask, ids)) = l.rsplit_once('=') else {
                problems.push(format!("trial: \"{l}\" does not name the facts it needs: write it as question = F12, F13"));
                continue;
            };
            let mut needs = Vec::new();
            for id in ids.split([',', ' ']).filter(|x| !x.is_empty()) {
                match crate::claim::number(&json!(id), 'F').and_then(|n| now.get(&n)) {
                    Some(k) => needs.push(k.clone()),
                    None => problems.push(format!("trial: {id} is not a fact of this package")),
                }
            }
            trial.push(Trial { ask: ask.trim().into(), needs });
        }

        // what was in the last version and is not in this one
        let live: HashSet<&String> = now.values().collect();
        let mut withdrawn: Vec<Withdrawn> = Vec::new();
        if let Some(w) = &was {
            withdrawn.extend(w.withdrawn.iter().filter(|x| !live.contains(&x.key)).cloned());
            for x in w.items.iter().filter(|x| !live.contains(&x.key)) {
                let ids = keys.iter().filter(|(_, k)| **k == x.key).map(|(id, _)| *id).collect::<Vec<_>>();
                let facts: Vec<Item> = self.many(crate::memory::I, &ids)?;
                let why = if facts.iter().any(|f| f.wrong) {
                    "It was wrong"
                } else if facts.iter().any(|f| f.status == "retired" || !not_over(f, &today)) {
                    "It is no longer true"
                } else {
                    ""
                };
                withdrawn.push(Withdrawn { key: x.key.clone(), why: why.into() });
            }
        }
        let pack = Pack {
            schema: SCHEMA.into(),
            id: name,
            version: last.as_ref().map_or(1, |l| l.version + 1),
            title: if about.title.trim().is_empty() { top.title } else { about.title.trim().into() },
            language: about.language.trim().into(),
            solves: lines(&about.solves),
            not_for: lines(&about.not_for),
            made: today,
            licence: about.licence.trim().into(),
            topics,
            notes,
            items,
            withdrawn,
            trial,
            sign: None,
        };
        // the same check its readers make, with a key made for it and thrown away
        let mut say = Vec::new();
        let fault = |e: String| Bad { status: 500, msg: e };
        match check(signed(&pack, &new_key().map_err(fault)?).map_err(fault)?.as_bytes()) {
            Ok(c) => say = c.notes,
            Err(ps) => problems.extend(ps),
        }
        if problems.is_empty() && was.as_ref().is_some_and(|w| content(w) == content(&pack)) {
            problems.push(format!("nothing has changed since version {}", pack.version - 1));
        }
        let before: HashMap<&str, &PackItem> = was.iter().flat_map(|w| &w.items).map(|x| (x.key.as_str(), x)).collect();
        let rows = facts.iter().zip(&pack.items).map(|(f, x)| {
            let state = match before.get(x.key.as_str()) {
                None => "new",
                Some(o) if *o == x => "same",
                Some(_) => "changed",
            };
            json!({ "id": f.id, "key": x.key, "state": state, "old": before.get(x.key.as_str()).filter(|o| o.text != x.text).map(|o| &o.text) })
        });
        let seen = hex(&Sha256::digest(canonical(&serde_json::to_value(&pack)?).map_err(fault)?.as_bytes()));
        Ok(Draft { items: rows.collect(), left, problems, notes: say, seen, keys, pack })
    }

    /// Signs the draft the person has seen. Returns the file and its name.
    pub fn publish(&mut self, topic: &str, about: &About, leave: &[u64], seen: &str) -> Result<Value, Bad> {
        let d = self.draft(topic, about, leave)?;
        if !d.problems.is_empty() {
            return bad(400, d.problems.join("; "));
        }
        if d.seen != seen {
            return bad(409, "the facts changed since you looked: look at the package once more");
        }
        let fault = |e: String| Bad { status: 500, msg: e };
        let who = match self.publisher()? {
            Some(p) => p,
            None => {
                let p = Publisher { name: about.publisher.trim().into(), secret: hex(&new_key().map_err(fault)?) };
                crate::write_new(&self.dir.join(KEY_FILE), &serde_json::to_string(&p)?).map_err(|e| Bad { status: 500, msg: format!("{KEY_FILE}: {e}") })?;
                p
            }
        };
        let secret = unhex(&who.secret).ok_or(Bad { status: 500, msg: format!("{KEY_FILE} cannot be read") })?;
        let file = signed(&d.pack, &secret).map_err(fault)?;
        check(file.as_bytes()).or_else(|ps| bad(500, ps.join("; ")))?;
        debug_assert!(is_id(&d.pack.id));
        let old = self.last_of(&d.pack.id)?;
        let row = Published {
            id: match &old {
                Some(o) => o.id,
                None => self.s.seq_next(P, 1)?,
            },
            name: d.pack.id.clone(),
            topic: topic.into(),
            about: about.clone(),
            version: d.pack.version,
            keys: d.keys,
            leave: leave.to_vec(),
            at: self.now(),
            file: file.clone(),
        };
        self.write(vec![put(P, row.id, &row, vec![("name", text_val(&row.name))])], "you", "package.make", format!("{} {}", row.name, row.version))?;
        Ok(json!({ "id": row.id, "version": row.version, "name": file_name(&row.name, row.version), "file": file }))
    }
}

fn file_name(name: &str, version: u32) -> String {
    format!("{}-{version}.kurwa.json", name.rsplit('/').next().unwrap_or(name))
}
