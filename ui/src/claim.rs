//! A claim is a fact that also says who said it, what it rests on and when it was true (docs/adr/0021-claims.md).
//!   said          a name, or "you"
//!   from, to      days "YYYY-MM-DD": true from the first until the day before the second
//!   basis         [{ note, quote, hash, title, ok, at } | { fact, ok, at } | { link }
//!                 | { borrowed, quote, title, ok, at }]; ok and at: the last check

use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::memory::Item;
use crate::secrets::is_secret;
use crate::{bad, text_of, Bad};

pub const MAX_BASIS: usize = 10;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ground {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// An item of a connector, "anna/returning-customers#missed-visit"; `quote` is its text when it was taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub borrowed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

impl Ground {
    pub fn same(&self, o: &Ground) -> bool {
        (self.note, self.fact, &self.link, &self.borrowed, &self.quote) == (o.note, o.fact, &o.link, &o.borrowed, &o.quote)
    }
    /// As an index value, "D12", "F3" or the name of a borrowed item; none for a link.
    pub fn key(&self) -> Option<String> {
        self.note.map(|n| format!("D{n}")).or_else(|| self.fact.map(|f| format!("F{f}"))).or_else(|| self.borrowed.clone())
    }
}

/// What was given about a claim: `None` stays as it was, an empty value clears it.
#[derive(Clone, Debug, Default)]
pub struct ClaimIn {
    pub said: Option<Value>,
    pub from: Option<Value>,
    pub to: Option<Value>,
    pub basis: Option<Value>,
}

impl ClaimIn {
    pub fn of(v: &Value) -> ClaimIn {
        ClaimIn::named(v, ["said", "from", "to", "basis"])
    }
    pub fn named(v: &Value, [said, from, to, basis]: [&str; 4]) -> ClaimIn {
        let g = |k: &str| v.get(k).cloned();
        ClaimIn { said: g(said), from: g(from), to: g(to), basis: g(basis) }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Claim {
    pub said: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub basis: Option<Vec<Ground>>,
}

/// The calendar day of a time, on this machine's clock.
pub fn day(ms: i64) -> String {
    let t = ms.div_euclid(1000) as _;
    // Safety: localtime_r only writes the struct it is given.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

pub fn a_day(v: Option<&Value>) -> Result<Option<String>, Bad> {
    let s = v.map(text_of).unwrap_or_default();
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let real = || {
        let b = s.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || b.iter().enumerate().any(|(i, c)| i != 4 && i != 7 && !c.is_ascii_digit()) {
            return false;
        }
        let n = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(0);
        let (y, m, d) = (n(0..4), n(5..7), n(8..10));
        let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let last = match m {
            2 => 28 + leap as u32,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => 0,
        };
        (1..=last).contains(&d)
    };
    if !real() {
        return bad(400, format!("\"{}\" is not a day: write it as 2026-12-31", s.chars().take(40).collect::<String>()));
    }
    Ok(Some(s.to_string()))
}

pub fn a_name(v: &Value) -> Result<Option<String>, Bad> {
    let s = text_of(v).split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 120 {
        return bad(400, "who said it: a name of at most 120 characters");
    }
    if is_secret(&s) {
        return bad(400, "that looks like a secret: secrets do not belong in the memory");
    }
    Ok(Some(s).filter(|s| !s.is_empty()))
}

/// The number of an id such as "F12", "f12" or 12.
pub fn number(v: &Value, letter: char) -> Option<u64> {
    let s = text_of(v);
    let s = s.trim();
    let digits = s.strip_prefix([letter, letter.to_ascii_lowercase()]).unwrap_or(s);
    if digits.is_empty() || digits.len() > 15 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// One ground as it was given → as it is kept (not looked at yet).
pub fn a_ground(g: &Value) -> Result<Ground, Bad> {
    let id = |v: &Value, letter| number(v, letter).filter(|n| *n > 0).map_or_else(|| bad(400, format!("a ground looks like {letter}12")), Ok);
    if let Some(note) = g.get("note") {
        let quote = g.get("quote").map(text_of).unwrap_or_default().trim().to_string();
        if squeeze(&quote).chars().count() < 8 {
            return bad(400, "a note as the ground needs a quote from it, of a few words at least");
        }
        if quote.chars().count() > 500 {
            return bad(400, "a quote is at most 500 characters: take the sentence that says it");
        }
        if is_secret(&quote) {
            return bad(400, "that quote looks like it holds a secret");
        }
        return Ok(Ground { note: Some(id(note, 'D')?), quote: Some(quote), ..Default::default() });
    }
    if let Some(f) = g.get("fact") {
        return Ok(Ground { fact: Some(id(f, 'F')?), ..Default::default() });
    }
    if let Some(l) = g.get("link") {
        let Ok(u) = Url::parse(text_of(l).trim()) else { return bad(400, "the link is not an address") };
        let href = u.as_str();
        if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some() || href.len() > 1000 || is_secret(href) {
            return bad(400, "a link is a plain http or https address, without a password or key in it");
        }
        return Ok(Ground { link: Some(href.to_string()), ..Default::default() });
    }
    if let Some(b) = g.get("borrowed") {
        let b = text_of(b);
        if !b.contains('#') || b.chars().count() > 320 {
            return bad(400, "a borrowed item looks like anna/returning-customers#its-key");
        }
        let quote = g.get("quote").map(text_of).filter(|q| !q.is_empty());
        if quote.as_ref().is_some_and(|q| q.chars().count() > crate::connector::MAX_ITEM || is_secret(q)) {
            return bad(400, "that is not the text of a borrowed item");
        }
        return Ok(Ground { borrowed: Some(b), quote, ..Default::default() });
    }
    bad(400, "a ground is a note with a quote, a fact or a link")
}

/// What the text of a quote and of a note are compared by.
pub fn squeeze(t: &str) -> String {
    t.nfc().collect::<String>().to_lowercase().chars().filter(|c| !c.is_whitespace() && !"*_`".contains(*c)).collect()
}

/// Was it true on that day? Never, when it was wrong or is only proposed.
pub fn true_on(x: &Item, d: &str) -> bool {
    if x.wrong || x.status == "proposed" {
        return false;
    }
    let from = x.from.clone().unwrap_or_else(|| day(x.created.unwrap_or(0)));
    let to = x.to.clone().or_else(|| (x.status == "retired").then(|| day(x.updated.unwrap_or(0))));
    from.as_str() <= d && to.is_none_or(|t| d < t.as_str())
}

/// Not over: what is to begin later counts, and says so.
pub fn not_over(x: &Item, d: &str) -> bool {
    x.to.as_deref().is_none_or(|t| d < t)
}

/// The answers of a claim in one line, for the AI.
pub fn about(x: &Item) -> String {
    let short = |t: &str| if t.chars().count() > 160 { format!("{}…", t.chars().take(160).collect::<String>()) } else { t.to_string() };
    let ground = |g: &Ground| {
        let ok = g.ok == Some(true);
        match (g.note, g.fact) {
            (Some(n), _) => format!("D{n} \"{}\"{}", short(g.quote.as_deref().unwrap_or("")), if ok { "" } else { " (no longer there)" }),
            (_, Some(f)) => format!("F{f}{}", if ok { "" } else { " (no longer holds)" }),
            _ => match &g.borrowed {
                Some(b) => format!("{b}{}", if g.ok == Some(false) { " (no longer says it)" } else { "" }),
                None => g.link.clone().unwrap_or_default(),
            },
        }
    };
    let mut out = Vec::new();
    match &x.said {
        Some(s) => out.push(format!("said by {}", if s == "you" { "the person" } else { s })),
        None if x.by.as_ref().is_some_and(|b| b.kind == "ai") => out.push("an AI's own conclusion".into()),
        None => {}
    }
    out.extend(x.from.as_ref().map(|d| format!("true from {d}")));
    out.extend(x.to.as_ref().map(|d| format!("until {d}")));
    if !x.basis.is_empty() {
        out.push(format!("rests on {}", x.basis.iter().map(ground).collect::<Vec<_>>().join("; ")));
    }
    out.extend(x.doubt.as_ref().map(|d| format!("IN DOUBT: {}", d.why)));
    out.join("; ")
}
