//! A Markdown (or text) file cut into the parts the search finds: one part per heading, long ones by paragraphs.

use std::sync::OnceLock;

use regex::Regex;

const MAX: usize = 1400;

pub struct Part {
    pub heading: String,
    pub text: String,
}

pub struct Parsed {
    pub title: String,
    pub description: String,
    pub parts: Vec<Part>,
}

macro_rules! re {
    ($s:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        R.get_or_init(|| Regex::new($s).unwrap())
    }};
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// `---` front matter: only its flat `key: value` lines (name, title, description).
fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(m) = re!(r"\A---\r?\n([\s\S]*?)\r?\n---[ \t]*(?:\r?\n|\z)").captures(text) else { return (Vec::new(), text) };
    let mut meta = Vec::new();
    for line in m[1].lines() {
        if let Some(kv) = re!(r"\A([A-Za-z_][A-Za-z0-9_\-]*):\s*(.+)\z").captures(line) {
            let v = kv[2].trim();
            let bare = ['"', '\''].iter().find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(v);
            meta.push((kv[1].to_string(), bare.to_string()));
        }
    }
    (meta, &text[m[0].len()..])
}

fn pieces(text: &str) -> Vec<String> {
    if chars(text) <= MAX {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let (mut cur, mut len) = (String::new(), 0);
    let mut flush = |cur: &mut String, len: &mut usize| {
        if !cur.trim().is_empty() {
            out.push(cur.trim().to_string());
        }
        cur.clear();
        *len = 0;
    };
    // paragraphs, then lines, then a hard cut: a part never grows far past MAX
    for p in re!(r"\n\s*\n").split(text) {
        let long = chars(p) > MAX;
        let lines: Vec<&str> = if long { p.split('\n').collect() } else { vec![p] };
        for line in lines {
            let mut rest = line;
            while !rest.is_empty() {
                let cut = rest.char_indices().nth(MAX).map_or(rest.len(), |(i, _)| i);
                let (bit, more) = rest.split_at(cut);
                rest = more;
                let n = chars(bit);
                if len > 0 && len + n > MAX {
                    flush(&mut cur, &mut len);
                }
                if len > 0 {
                    let sep = if long { "\n" } else { "\n\n" };
                    cur.push_str(sep);
                    len += sep.len();
                }
                cur.push_str(bit);
                len += n;
            }
        }
    }
    flush(&mut cur, &mut len);
    out
}

pub fn parse(name: &str, raw: &str) -> Parsed {
    let (meta, body) = front_matter(raw);
    let get = |k: &str| meta.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let mut title = get("title").or_else(|| get("name")).unwrap_or_default();
    let mut parts = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut fence = false;
    let mut flush = |buf: &mut Vec<&str>, path: &[String]| {
        let text = buf.join("\n");
        buf.clear();
        let text = text.trim();
        if !text.is_empty() {
            let heading = path.iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(" › ");
            parts.extend(pieces(text).into_iter().map(|t| Part { heading: heading.clone(), text: t }));
        }
    };
    for line in body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
        }
        let Some(m) = (if fence { None } else { re!(r"\A(#{1,6})\s+(.+?)\s*#*\z").captures(line) }) else {
            buf.push(line);
            continue;
        };
        flush(&mut buf, &path);
        let level = m[1].len();
        if title.is_empty() && level == 1 {
            title = m[2].to_string();
        }
        path.resize(level - 1, String::new());
        path.push(m[2].to_string());
    }
    flush(&mut buf, &path);
    if title.is_empty() {
        title = match name.rfind('.') {
            Some(i) if i + 1 < name.len() => name[..i].to_string(),
            _ => name.to_string(),
        };
    }
    Parsed { title, description: get("description").unwrap_or_default(), parts }
}
