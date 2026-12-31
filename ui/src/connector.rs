//! The format of a connector, `kurwa.connector/v1` (docs/adr/0024-connectors.md): a signed file of knowledge that
//! somebody publishes. It is read and checked here; nothing in it is ever run.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::claim::{a_day, a_ground, squeeze, MAX_BASIS};
use crate::secrets::is_secret;

pub const SCHEMA: &str = "kurwa.connector/v1";
/// A package is written to the store in one transaction, so it has to be of a size that fits in one.
pub const MAX_PACK: usize = 5 * 1024 * 1024;
pub const MAX_ITEMS: usize = 5000;
pub const MAX_ITEM: usize = 2000;
const MAX_TOPICS: usize = 2000;
const MAX_NOTES: usize = 5000;
/// Every quote is looked for in its note, so the size of a note is what the check of a hostile file costs.
const MAX_NOTE: usize = 20_000;
const MAX_LEVELS: usize = 8;
/// A file that is wrong all over is not listed to its end.
const MAX_PROBLEMS: usize = 50;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Topic {
    pub key: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub key: String,
    pub title: String,
    pub text: String,
    /// Only the sentences that are quoted, not the whole note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excerpt: bool,
}

/// What an item rests on: a quote from a note of the same package, or an address.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rests {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PackItem {
    pub key: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub topic: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub basis: Vec<Rests>,
}

/// A question the package must answer, and the items an answer needs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    pub ask: String,
    pub needs: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Withdrawn {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sign {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pack {
    pub schema: String,
    pub id: String,
    pub version: u32,
    pub title: String,
    pub language: String,
    pub solves: Vec<String>,
    pub not_for: Vec<String>,
    pub made: String,
    pub licence: String,
    #[serde(default)]
    pub topics: Vec<Topic>,
    #[serde(default)]
    pub notes: Vec<Note>,
    pub items: Vec<PackItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<Withdrawn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trial: Vec<Trial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<Sign>,
}

impl Pack {
    pub fn publisher(&self) -> &str {
        self.id.split('/').next().unwrap_or("")
    }
}

// ------------------------------------------------------------------------------------------------ signatures

/// The text that is signed: keys sorted, no white space, whole numbers only. Refused: a number with a fraction, which
/// two programs may write in two ways.
pub fn canonical(v: &Value) -> Result<String, String> {
    fn go(v: &Value, out: &mut String) -> Result<(), String> {
        match v {
            Value::Number(n) if !n.is_i64() && !n.is_u64() => return Err(format!("{n} is not a whole number")),
            Value::Array(xs) => {
                out.push('[');
                for (i, x) in xs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    go(x, out)?;
                }
                out.push(']');
            }
            Value::Object(m) => {
                let mut ks: Vec<&String> = m.keys().collect();
                ks.sort();
                out.push('{');
                for (i, k) in ks.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::from(k.as_str()).to_string());
                    out.push(':');
                    go(&m[k], out)?;
                }
                out.push('}');
            }
            v => out.push_str(&v.to_string()),
        }
        Ok(())
    }
    let mut out = String::new();
    go(v, &mut out)?;
    Ok(out)
}

fn unsigned(v: &Value) -> Result<String, String> {
    let mut v = v.clone();
    if let Some(m) = v.as_object_mut() {
        m.remove("sign");
    }
    canonical(&v)
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// A publisher's key pair, as the bytes that are kept (PKCS#8).
pub fn new_key() -> Result<Vec<u8>, String> {
    Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map(|d| d.as_ref().to_vec()).map_err(|_| "no key could be made".into())
}

pub fn public_key(secret: &[u8]) -> Result<String, String> {
    let k = Ed25519KeyPair::from_pkcs8(secret).map_err(|_| "the publisher's key cannot be read".to_string())?;
    Ok(format!("ed25519:{}", hex(k.public_key().as_ref())))
}

/// The package with its signature, as the text of its file.
pub fn signed(pack: &Pack, secret: &[u8]) -> Result<String, String> {
    let mut v = serde_json::to_value(pack).map_err(|e| e.to_string())?;
    let k = Ed25519KeyPair::from_pkcs8(secret).map_err(|_| "the publisher's key cannot be read".to_string())?;
    let value = hex(k.sign(unsigned(&v)?.as_bytes()).as_ref());
    v["sign"] = json!({ "key": public_key(secret)?, "value": value });
    serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
}

fn signature_holds(v: &Value, s: &Sign) -> bool {
    let (Some(key), Some(value)) = (s.key.strip_prefix("ed25519:").and_then(unhex), unhex(&s.value)) else { return false };
    let Ok(text) = unsigned(v) else { return false };
    UnparsedPublicKey::new(&ED25519, key).verify(text.as_bytes(), &value).is_ok()
}

// ------------------------------------------------------------------------------------------------ the check

fn re(cell: &'static OnceLock<Regex>, s: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(s).unwrap())
}

/// `publisher/name`, both of small Latin letters, digits and dashes.
pub fn is_id(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^[a-z0-9][a-z0-9-]{0,39}/[a-z0-9][a-z0-9-]{0,59}$").is_match(s)
}

fn is_language(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$").is_match(s)
}

/// A character that a person does not see but an AI reads, or that turns the order of a line around.
fn hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

struct Look {
    problems: Vec<String>,
}

impl Look {
    fn no(&mut self, at: &str, why: impl std::fmt::Display) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(format!("{at}: {why}"));
        }
    }
    /// A text of a package: there, not too long, nothing hidden in it, no secret. `long`: may have more than one line.
    fn text(&mut self, at: &str, t: &str, max: usize, long: bool) {
        if t.trim().is_empty() {
            return self.no(at, "is empty");
        }
        if t.chars().count() > max {
            self.no(at, format!("is longer than {max} characters"));
        }
        if let Some(c) = t.chars().find(|c| hidden(*c) || (!long && (*c == '\n' || *c == '\t'))) {
            self.no(at, format!("holds a character that is not shown (U+{:04X})", c as u32));
        }
        if is_secret(t) {
            self.no(at, "looks like it holds a secret");
        }
    }
    fn key(&mut self, at: &str, k: &str, seen: &mut HashSet<String>) {
        self.text(at, k, 200, false);
        if k.trim() != k {
            self.no(at, "a key begins or ends with a space");
        }
        if !seen.insert(k.to_string()) {
            self.no(at, format!("the key \"{}\" is there twice", short(k)));
        }
    }
    fn list(&mut self, at: &str, xs: &[String]) {
        if xs.is_empty() || xs.len() > 20 {
            self.no(at, "needs 1 to 20 lines");
        }
        for x in xs {
            self.text(at, x, 300, false);
        }
    }
}

fn short(s: &str) -> String {
    s.chars().filter(|c| !hidden(*c)).take(60).collect()
}

/// A package that passed, and what its reader should know all the same.
#[derive(Clone, Debug)]
pub struct Checked {
    pub pack: Pack,
    pub key: String,
    pub notes: Vec<String>,
}

/// The whole check of a file. Refused with every reason found (at most 50), each naming the place.
pub fn check(bytes: &[u8]) -> Result<Checked, Vec<String>> {
    let one = |s: String| Err(vec![s]);
    if bytes.len() > MAX_PACK {
        return one(format!("the file is larger than {} MB", MAX_PACK / 1024 / 1024));
    }
    let v: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => return one(format!("not a JSON file: {e}")),
    };
    match v["schema"].as_str() {
        Some(SCHEMA) => {}
        Some(s) => return one(format!("schema: \"{}\" is not one this program knows ({SCHEMA})", short(s))),
        None => return one(format!("not a connector: it has no schema ({SCHEMA})")),
    }
    let p: Pack = match serde_json::from_value(v.clone()) {
        Ok(p) => p,
        Err(e) => return one(format!("not a whole package: {e}")),
    };
    let mut l = Look { problems: vec![] };
    let key = match &p.sign {
        None => {
            l.no("sign", "the package is not signed");
            String::new()
        }
        Some(s) if !signature_holds(&v, s) => {
            l.no("sign", "the signature does not fit: the file was changed after it was signed");
            String::new()
        }
        Some(s) => s.key.to_lowercase(),
    };
    if !is_id(&p.id) {
        l.no("id", "must be publisher/name in small Latin letters, digits and dashes");
    }
    if p.version == 0 {
        l.no("version", "starts at 1");
    }
    if !is_language(&p.language) {
        l.no("language", "must be a code such as en or ru");
    }
    l.text("title", &p.title, 120, false);
    l.text("licence", &p.licence, 300, false);
    l.list("solves", &p.solves);
    l.list("not_for", &p.not_for);
    if !matches!(a_day(Some(&json!(p.made))), Ok(Some(_))) {
        l.no("made", "must be a day such as 2026-12-31");
    }

    if p.topics.len() > MAX_TOPICS {
        l.no("topics", format!("more than {MAX_TOPICS}"));
    }
    let mut topics = HashSet::new();
    for (i, t) in p.topics.iter().enumerate().take(MAX_TOPICS) {
        l.key(&format!("topic {}", i + 1), &t.key, &mut topics);
        l.text(&format!("topic \"{}\"", short(&t.key)), &t.title, 120, false);
    }
    for t in p.topics.iter().take(MAX_TOPICS) {
        if t.key.rfind('/').is_some_and(|i| !topics.contains(&t.key[..i])) {
            l.no(&format!("topic \"{}\"", short(&t.key)), "the topic above it is not there");
        }
        if t.key.split('/').count() > MAX_LEVELS {
            l.no(&format!("topic \"{}\"", short(&t.key)), format!("is more than {MAX_LEVELS} levels deep"));
        }
    }

    if p.notes.len() > MAX_NOTES {
        l.no("notes", format!("more than {MAX_NOTES}"));
    }
    let mut seen = HashSet::new();
    let mut notes: HashMap<&str, String> = HashMap::new();
    for (i, n) in p.notes.iter().enumerate().take(MAX_NOTES) {
        let at = format!("note \"{}\"", short(&n.key));
        l.key(&format!("note {}", i + 1), &n.key, &mut seen);
        l.text(&at, &n.title, 300, false);
        l.text(&at, &n.text, MAX_NOTE, true);
        notes.insert(&n.key, squeeze(&n.text));
    }

    if p.items.is_empty() || p.items.len() > MAX_ITEMS {
        l.no("items", format!("a package has 1 to {MAX_ITEMS} items"));
    }
    let mut items = HashSet::new();
    let mut bare = 0;
    for (i, x) in p.items.iter().enumerate().take(MAX_ITEMS) {
        let at = format!("item \"{}\"", short(&x.key));
        l.key(&format!("item {}", i + 1), &x.key, &mut items);
        l.text(&at, &x.text, MAX_ITEM, true);
        match x.kind.as_str() {
            "fact" => {}
            "event" => l.no(&at, "events come with a feed, not in a package"),
            k => l.no(&at, format!("the kind \"{}\" is not known", short(k))),
        }
        if !x.topic.is_empty() && !topics.contains(&x.topic) {
            l.no(&at, format!("its topic \"{}\" is not in the package", short(&x.topic)));
        }
        if let Some(s) = &x.said {
            l.text(&format!("{at}, said"), s, 120, false);
            // in the memory "you" is the person it belongs to
            if s.trim().eq_ignore_ascii_case("you") {
                l.no(&at, "\"you\" cannot have said it: give a name");
            }
        }
        let day = |d: &Option<String>| d.as_ref().is_none_or(|d| matches!(a_day(Some(&json!(d))), Ok(Some(x)) if x == *d));
        if !day(&x.from) || !day(&x.to) {
            l.no(&at, "a day is written as 2026-12-31");
        } else if x.from.is_some() && x.to.is_some() && x.to <= x.from {
            l.no(&at, "it ends before it begins");
        }
        if x.basis.is_empty() {
            bare += 1;
        }
        if x.basis.len() > MAX_BASIS {
            l.no(&at, format!("rests on more than {MAX_BASIS} things"));
        }
        for g in x.basis.iter().take(MAX_BASIS) {
            match (&g.note, &g.quote, &g.link) {
                (Some(n), Some(q), None) => {
                    l.text(&format!("{at}, quote"), q, 500, true);
                    let sq = squeeze(q);
                    if sq.chars().count() < 8 {
                        l.no(&at, "a quote is of a few words at least");
                    }
                    match notes.get(n.as_str()) {
                        None => l.no(&at, format!("rests on the note \"{}\", which is not in the package", short(n))),
                        Some(t) if !t.contains(&sq) => l.no(&at, format!("the note \"{}\" does not say \"{}\"", short(n), short(q))),
                        _ => {}
                    }
                }
                (None, None, Some(a)) => {
                    if let Err(e) = a_ground(&json!({ "link": a })) {
                        l.no(&at, e.msg);
                    }
                }
                _ => l.no(&at, "rests on a note with a quote, or on a link"),
            }
        }
    }
    let mut gone = HashSet::new();
    if p.withdrawn.len() > MAX_ITEMS {
        l.no("withdrawn", format!("more than {MAX_ITEMS}"));
    }
    for (i, w) in p.withdrawn.iter().enumerate().take(MAX_ITEMS) {
        l.key(&format!("withdrawn {}", i + 1), &w.key, &mut gone);
        if !w.why.is_empty() {
            l.text(&format!("withdrawn \"{}\"", short(&w.key)), &w.why, 300, false);
        }
        if items.contains(&w.key) {
            l.no(&format!("withdrawn \"{}\"", short(&w.key)), "is among the items too");
        }
    }
    if p.trial.len() > 200 {
        l.no("trial", "more than 200 questions");
    }
    for (i, t) in p.trial.iter().enumerate().take(200) {
        let at = format!("trial {}", i + 1);
        l.text(&at, &t.ask, 500, true);
        if t.needs.is_empty() {
            l.no(&at, "names no item its answer needs");
        }
        for n in t.needs.iter().filter(|n| !items.contains(*n)) {
            l.no(&at, format!("needs \"{}\", which is not among the items", short(n)));
        }
    }
    if !l.problems.is_empty() {
        return Err(l.problems);
    }
    let mut say = Vec::new();
    if p.trial.is_empty() {
        say.push("It has no trial questions, so nothing shows that it answers what it promises.".to_string());
    }
    if bare > 0 {
        say.push(format!("{bare} of {} items do not say what they rest on.", p.items.len()));
    }
    if p.notes.iter().any(|n| n.excerpt) {
        say.push("Of the publisher's notes it holds only the quoted sentences, so the quotes cannot be read in their place.".to_string());
    }
    Ok(Checked { pack: p, key, notes: say })
}

const HELP: &str = "kurwa connector: knowledge that somebody publishes, as one signed file

  kurwa connector check <file>    is it whole, signed, and do its quotes stand in its notes

It is connected in the page of kurwa ui, under Connectors.
";

/// `kurwa connector …`: the arguments after `connector`. Returns the exit code: 0 it passed, 1 it did not, 2 a wrong call.
pub fn run(args: &[std::ffi::OsString]) -> u8 {
    let [what, file] = args else {
        let help = args.first().is_some_and(|a| a == "--help" || a == "-h");
        if help {
            print!("{HELP}");
            return 0;
        }
        eprint!("{HELP}");
        return 2;
    };
    if what != "check" {
        eprint!("{HELP}");
        return 2;
    }
    let read = || -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let mut b = Vec::new();
        std::fs::File::open(file)?.take(MAX_PACK as u64 + 1).read_to_end(&mut b)?;
        Ok(b)
    };
    let bytes = match read() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kurwa connector: {}: {e}", file.to_string_lossy());
            return 2;
        }
    };
    match check(&bytes) {
        Ok(c) => {
            println!("OK: {} version {}, \"{}\"\n{} items, signed by {}", c.pack.id, c.pack.version, c.pack.title, c.pack.items.len(), c.key);
            for n in c.notes {
                println!("Note: {n}");
            }
            0
        }
        Err(ps) => {
            println!("Refused, {}:", if ps.len() >= MAX_PROBLEMS { format!("the first {MAX_PROBLEMS} reasons") } else { format!("{} reason{}", ps.len(), if ps.len() == 1 { "" } else { "s" }) });
            for p in ps {
                println!("  {p}");
            }
            1
        }
    }
}
