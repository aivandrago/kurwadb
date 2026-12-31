//! Token-shaped parts of a text, by the same shapes as the CLI's masking (cli/src/mask.rs). The memory is read by an AI
//! and may be shared, so a secret is refused in a fact and masked in an imported file. A safety net, not a guarantee.

use std::sync::OnceLock;

use regex::Regex;

/// `keep` is the part before the secret that stays, `end` one after it. With `digit` the value must have a digit
/// before the next space or quote, so that "password rotation" or "token: something" stay as they are.
struct Shape {
    re: Regex,
    digit: bool,
}

fn shapes() -> &'static [Shape] {
    static R: OnceLock<Vec<Shape>> = OnceLock::new();
    R.get_or_init(|| {
        [
            (r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)", false),
            (r"(?-u:\b)(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}", false),
            (r"(?-u:\b)github_pat_[A-Za-z0-9_]{20,}", false),
            (r"(?-u:\b)glpat-[A-Za-z0-9_\-]{16,}", false),
            (r"(?-u:\b)xox[abposr]-[A-Za-z0-9\-]{10,}", false),
            (r"(?-u:\b)sk-(?:ant-|proj-)?[A-Za-z0-9_\-]{20,}", false),
            (r"(?-u:\b)(?:AKIA|ASIA)[0-9A-Z]{16}(?-u:\b)", false),
            (r"(?-u:\b)AIza[0-9A-Za-z_\-]{30,}", false),
            (r"(?-u:\b)eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}", false),
            (r"(?P<keep>(?i:(?-u:\b)bearer\s+))[A-Za-z0-9._~+/=\-]{12,}", false),
            (
                r#"(?P<keep>(?i:(?-u:\b)(?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|secret[_-]?key|private[_-]?key|client[_-]?secret))\s*[=:]\s*["'`]?)[^\s"'`,;&<>()/]{8,}"#,
                true,
            ),
            (r"(?P<keep>://[^/\s:@]{1,64}:)[^@\s/]{1,128}(?P<end>@)", false),
        ]
        .into_iter()
        .map(|(re, digit)| Shape { re: Regex::new(re).unwrap(), digit })
        .collect()
    })
}

fn has_digit(value: &str) -> bool {
    value.chars().take_while(|c| !c.is_whitespace() && !"\"'`,;&".contains(*c)).any(|c| c.is_ascii_digit())
}

/// The text with every secret-looking part replaced, and how many there were.
pub fn mask(text: &str) -> (String, usize) {
    let mut n = 0;
    let mut cur = text.to_string();
    for s in shapes() {
        if !s.re.is_match(&cur) {
            continue;
        }
        let mut out = String::with_capacity(cur.len());
        let (mut from, mut at) = (0, 0);
        while let Some(c) = s.re.captures_at(&cur, at) {
            let all = c.get(0).unwrap();
            let start = c.name("keep").map_or(all.start(), |k| k.end());
            if s.digit && !has_digit(&cur[start..]) {
                // another name may stand inside this value
                at = all.start() + cur[all.start()..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            n += 1;
            out.push_str(&cur[from..start]);
            out.push_str("[masked]");
            from = c.name("end").map_or(all.end(), |e| e.start());
            at = from;
        }
        out.push_str(&cur[from..]);
        cur = out;
    }
    (cur, n)
}

pub fn is_secret(text: &str) -> bool {
    mask(text).1 > 0
}
