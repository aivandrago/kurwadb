//! `kurwa ui --stdio`: for a client that can only start a command (Claude Desktop). It passes each JSON-RPC line on to
//! the kurwa ui that runs, and its answers back: the store has one writer, so this process never opens it.

use std::io::{BufRead, Write};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::lock;

fn ask(agent: &ureq::Agent, url: Option<String>, line: &str) -> Result<Option<String>, String> {
    let off = || "kurwa ui is not running: start it in a terminal with \"kurwa ui\"".to_string();
    let mut r = agent.post(url.ok_or_else(off)?).header("content-type", "application/json").send(line).map_err(|_| off())?;
    if r.status() == 202 {
        return Ok(None);
    }
    let text = r.body_mut().with_config().limit(64 << 20).read_to_string().map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        return Err(v["error"].as_str().unwrap_or("an answer that cannot be read").into());
    }
    Ok(Some(text))
}

pub fn relay(url: impl Fn() -> Option<String> + Sync, input: impl BufRead, output: impl Write + Send) {
    // this machine only: no proxy
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).http_status_as_error(false).build().into();
    let out = Mutex::new(output);
    let say = |text: &str| {
        let mut o = lock(&out);
        let _ = writeln!(o, "{text}").and_then(|_| o.flush());
    };
    std::thread::scope(|s| {
        for line in input.lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()) {
            let (agent, say, url) = (&agent, &say, &url);
            s.spawn(move || {
                let Ok(m) = serde_json::from_str::<Value>(&line) else {
                    return say(&json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "not JSON" } }).to_string());
                };
                match ask(agent, url(), &line) {
                    Ok(Some(text)) => say(&text),
                    Ok(None) => {}
                    Err(why) => {
                        if let Some(id) = m.get("id") {
                            say(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": why } }).to_string());
                        }
                    }
                }
            });
        }
    });
}
