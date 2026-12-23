//! Secret hygiene: values that look like credentials are masked before they are shown.
//!
//! The store has no "secret" flag on a value, so masking is by shape:
//! * a JSON field whose name says it holds a secret (password, token, api_key, authorization, cookie, private_key,
//!   client_secret, accessToken…) has its string value masked whatever it looks like;
//! * any text (a JSON string, a body that is not JSON, a cache value, a chain row) has token-shaped parts masked:
//!   private keys, GitHub/GitLab/Slack/AWS/OpenAI-style keys, JWTs, `Bearer …`, `password=…`, passwords in URLs, and
//!   long random-looking strings.
//!
//! `--show-secrets` turns masking off. Masking is a safety net for looking at a store, not a guarantee.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

pub struct Masker {
    pub on: bool,
}

fn secret_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(.*_)?(password|passwd|pass|pwd|passphrase|secret|secrets|token|api_?key|apikey|auth|authorization|cookie|cookies|credential|credentials|private_?key|privkey|session|session_?id|client_?secret|access_?key|secret_?key|refresh_?token|access_?token|id_?token|bearer|signature|dsn|webhook_?url|pat|otp|totp|seed|mnemonic)$",
        )
        .unwrap()
    })
}

/// Token-shaped parts of a text: the group `s`, when a pattern has one, is the part masked (the rest, such as
/// `password=`, is kept); otherwise the whole match.
fn patterns() -> &'static [Regex] {
    static R: OnceLock<Vec<Regex>> = OnceLock::new();
    R.get_or_init(|| {
        [
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}",
            r"\bgithub_pat_[A-Za-z0-9_]{20,}",
            r"\bglpat-[A-Za-z0-9_\-]{16,}",
            r"\bxox[abposr]-[A-Za-z0-9\-]{10,}",
            r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_\-]{20,}",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"\bAIza[0-9A-Za-z_\-]{30,}",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
            r"(?i)\b(?:bearer|basic|token)\s+(?P<s>[A-Za-z0-9._~+/=\-]{12,})",
            r#"(?i)\b(?:password|passwd|pwd|secret|token|api[_-]?key|apikey|access[_-]?key|secret[_-]?key|private[_-]?key|client[_-]?secret)\s*[=:]\s*["']?(?P<s>[^\s"',;&]{4,})"#,
            r"://[^/\s:@]{1,64}:(?P<s>[^@\s/]{1,128})@",
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    })
}

fn long_token() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[A-Za-z0-9+/_=\-]{32,}").unwrap())
}

/// A long run of letters and digits with upper case, lower case and digits mixed: random, not a word, a path or a
/// hex hash (hashes are lower-case hex and stay visible).
fn random_looking(s: &str) -> bool {
    let up = s.bytes().filter(|b| b.is_ascii_uppercase()).count();
    let lo = s.bytes().filter(|b| b.is_ascii_lowercase()).count();
    let dg = s.bytes().filter(|b| b.is_ascii_digit()).count();
    up >= 3 && lo >= 3 && dg >= 2 && !s.contains("__") && !s.starts_with('-')
}

pub fn hidden(n: usize) -> String {
    format!("<masked {n} chars>")
}

fn snake(k: &str) -> String {
    let mut out = String::with_capacity(k.len() + 4);
    for (i, c) in k.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(if c == '-' { '_' } else { c.to_ascii_lowercase() });
    }
    out
}

pub fn is_secret_name(k: &str) -> bool {
    secret_name().is_match(&snake(k))
}

impl Masker {
    pub fn text(&self, s: &str) -> String {
        if !self.on {
            return s.to_string();
        }
        let mut t = s.to_string();
        for re in patterns() {
            if re.is_match(&t) {
                t = re
                    .replace_all(&t, |c: &regex::Captures| {
                        let all = c.get(0).unwrap();
                        match c.name("s") {
                            Some(sec) => {
                                let a = all.as_str();
                                let (from, to) = (sec.start() - all.start(), sec.end() - all.start());
                                format!("{}{}{}", &a[..from], hidden(sec.as_str().chars().count()), &a[to..])
                            }
                            None => hidden(all.as_str().chars().count()),
                        }
                    })
                    .into_owned();
            }
        }
        if long_token().is_match(&t) {
            t = long_token().replace_all(&t, |c: &regex::Captures| {
                let m = c.get(0).unwrap().as_str();
                if random_looking(m) {
                    hidden(m.len())
                } else {
                    m.to_string()
                }
            })
            .into_owned();
        }
        t
    }

    pub fn json(&self, v: &mut Value) {
        if !self.on {
            return;
        }
        match v {
            Value::String(s) => *s = self.text(s),
            Value::Array(a) => a.iter_mut().for_each(|x| self.json(x)),
            Value::Object(m) => {
                for (k, x) in m.iter_mut() {
                    if is_secret_name(k) {
                        match x {
                            Value::String(s) if !s.is_empty() => *s = hidden(s.chars().count()),
                            Value::Object(_) | Value::Array(_) => *x = Value::String(hidden(x.to_string().len())),
                            _ => {}
                        }
                    } else {
                        self.json(x);
                    }
                }
            }
            _ => {}
        }
    }

    /// Bytes as shown: JSON is masked field by field, other text by shape; binary is described, not shown.
    pub fn value(&self, b: &[u8]) -> Shown {
        // a sealed value is ciphertext: say what it is, never show it (also with --show-secrets: it is not text)
        if let Ok(e) = kurwa_core::sealed::open(b) {
            return Shown::Text(format!("<sealed, key {}, {} bytes>", e.key_id, e.ciphertext.len()));
        }
        match std::str::from_utf8(b) {
            Ok(s) => match serde_json::from_str::<Value>(s) {
                Ok(mut v) if s.trim_start().starts_with(['{', '[']) => {
                    self.json(&mut v);
                    Shown::Json(v)
                }
                _ => Shown::Text(self.text(s)),
            },
            Err(_) => Shown::Binary(b.len()),
        }
    }
}

pub enum Shown {
    Json(Value),
    Text(String),
    Binary(usize),
}

impl Shown {
    pub fn to_json(&self) -> Value {
        match self {
            Shown::Json(v) => v.clone(),
            Shown::Text(s) => Value::String(s.clone()),
            Shown::Binary(n) => Value::String(format!("<{n} bytes, not text>")),
        }
    }
    pub fn pretty(&self) -> String {
        match self {
            Shown::Json(v) => serde_json::to_string_pretty(v).unwrap_or_default(),
            Shown::Text(s) => s.clone(),
            Shown::Binary(n) => format!("<{n} bytes, not text>"),
        }
    }
    pub fn compact(&self) -> String {
        match self {
            Shown::Json(v) => v.to_string(),
            Shown::Text(s) => s.clone(),
            Shown::Binary(n) => format!("<{n} bytes, not text>"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_by_name_and_shape() {
        let m = Masker { on: true };
        let mut v: Value = serde_json::from_str(concat!(r#"{"apiKey":"abc","tokens":12,"note":"use gh"#, r#"p_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345 now","hash":"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08","nested":{"password":"hunter2"},"url":"https://bob:pa55word@example.org/x"}"#)).unwrap();
        m.json(&mut v);
        assert_eq!(v["apiKey"], "<masked 3 chars>");
        assert_eq!(v["tokens"], 12);
        assert_eq!(v["nested"]["password"], "<masked 7 chars>");
        assert!(!v["note"].as_str().unwrap().contains("ghp_"));
        assert_eq!(v["hash"].as_str().unwrap().len(), 64, "hex hashes stay visible");
        assert_eq!(v["url"], "https://bob:<masked 8 chars>@example.org/x");
        assert_eq!(m.text("Authorization: Bearer abcdefghijklmnop1234"), "Authorization: Bearer <masked 20 chars>");
        assert_eq!(m.text("password=s3cr3t!x and more"), "password=<masked 8 chars> and more");
        assert!(m.text("k=Zx8Qp2LmN7vR4tY1uW9sK3jH6gF5dS0a").contains("<masked"));
        assert_eq!(m.text("deploy the api with helm to /srv/very/long/path/name/for/the/service"), "deploy the api with helm to /srv/very/long/path/name/for/the/service");
        let off = Masker { on: false };
        assert_eq!(off.text("password=s3cr3t!x"), "password=s3cr3t!x");
    }
}
