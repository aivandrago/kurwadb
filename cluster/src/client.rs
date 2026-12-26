//! A small client of `kurwa-server` (the tests, the tools; the Node binding has its own in JavaScript).
//!
//! Every write carries this client's id and a sequence number, so a retry after an unknown outcome (a lost answer,
//! a leader change) is applied once: the replicas keep the answer of each (client, seq) for ten minutes.

use std::time::Duration;

use serde_json::{json, Value};
use std::sync::Arc;

use tokio::io::BufReader;

use crate::api::ApiErr;
use crate::tls::{dial, Stream, Tls};
use crate::wire;

pub struct Client {
    pub addrs: Vec<String>,
    pub id: u64,
    seq: u64,
    cur: usize,
    conn: Option<BufReader<Stream>>,
    /// Mutual TLS: this client's certificate and the CA the replicas' certificates must chain to.
    pub tls: Option<Arc<Tls>>,
    /// A client token (`--client-tokens` of the replicas): sent with `auth` on every new connection.
    pub token: Option<String>,
    pub timeout: Duration,
    /// How long a call keeps retrying while there is no leader.
    pub retry_for: Duration,
}

fn rand_id() -> u64 {
    let mut b = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    u64::from_le_bytes(b) >> 1
}

impl Client {
    pub fn new(addrs: Vec<String>) -> Client {
        Client { addrs, id: rand_id(), seq: 0, cur: 0, conn: None, tls: None, token: None, timeout: Duration::from_secs(10), retry_for: Duration::from_secs(15) }
    }

    pub fn with_tls(addrs: Vec<String>, tls: Option<Arc<Tls>>) -> Client {
        Client { tls, ..Client::new(addrs) }
    }

    async fn once(&mut self, body: &[u8]) -> Result<Value, ApiErr> {
        let lost = |e: String| ApiErr { code: "KURWA_CONN", msg: e };
        if self.conn.is_none() {
            let a = &self.addrs[self.cur % self.addrs.len()];
            if let Some(t) = &self.tls {
                // new certificates on disk are used from the next connection on
                let _ = t.reload();
            }
            let s = tokio::time::timeout(Duration::from_secs(4), dial(a, self.tls.as_deref(), Duration::from_secs(2))).await.map_err(|_| lost(format!("{a}: connect timed out")))?.map_err(|e| lost(format!("{a}: {e}")))?;
            let mut c = BufReader::new(s);
            if let Some(t) = &self.token {
                let auth = json!({"m": "auth", "a": [{"token": t}]}).to_string();
                let r = tokio::time::timeout(self.timeout, async {
                    wire::write(c.get_mut(), wire::CLIENT_REQ, 0, auth.as_bytes()).await?;
                    wire::read(&mut c).await
                })
                .await;
                match r {
                    Ok(Ok(Some((_, _, b)))) => {
                        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                        if v.get("err").is_some() {
                            return Err(ApiErr { code: "KURWA_DENIED", msg: v["err"]["msg"].as_str().unwrap_or("").to_string() });
                        }
                    }
                    Ok(Ok(None)) => return Err(lost(format!("{a}: closed during auth"))),
                    Ok(Err(e)) => return Err(lost(format!("{a}: {e}"))),
                    Err(_) => return Err(lost(format!("{a}: no answer to auth"))),
                }
            }
            self.conn = Some(c);
        }
        let c = self.conn.as_mut().unwrap();
        let r = tokio::time::timeout(self.timeout, async {
            wire::write(c.get_mut(), wire::CLIENT_REQ, 1, body).await?;
            wire::read(c).await
        })
        .await;
        let b = match r {
            Ok(Ok(Some((_, _, b)))) => b,
            Ok(Ok(None)) => {
                self.conn = None;
                return Err(lost("connection closed".into()));
            }
            Ok(Err(e)) => {
                self.conn = None;
                return Err(lost(e.to_string()));
            }
            Err(_) => {
                self.conn = None;
                return Err(ApiErr { code: "KURWA_UNKNOWN", msg: "no answer in time".into() });
            }
        };
        let v: Value = serde_json::from_slice(&b).map_err(|e| lost(format!("a bad answer: {e}")))?;
        if let Some(e) = v.get("err") {
            let code = match e.get("code").and_then(Value::as_str).unwrap_or("") {
                "KURWA_INVALID" => "KURWA_INVALID",
                "KURWA_CONFLICT" => "KURWA_CONFLICT",
                "KURWA_FENCED" => "KURWA_FENCED",
                "KURWA_VERSION" => "KURWA_VERSION",
                "KURWA_NOT_LEADER" => "KURWA_NOT_LEADER",
                "KURWA_UNAVAILABLE" => "KURWA_UNAVAILABLE",
                "KURWA_UNKNOWN" => "KURWA_UNKNOWN",
                "KURWA_STOPPED" => "KURWA_STOPPED",
                "KURWA_DENIED" => "KURWA_DENIED",
                _ => "KURWA_ERROR",
            };
            return Err(ApiErr { code, msg: e.get("msg").and_then(Value::as_str).unwrap_or("").to_string() });
        }
        Ok(v.get("ok").cloned().unwrap_or(Value::Null))
    }

    /// Call `m` with `a`; `c`: a read mode (`linearizable`, `lease`, `stale:MS`), None: the server's default.
    /// Retries on another replica while there is no leader or the connection fails; a write retried after an
    /// unknown outcome keeps its sequence number.
    pub async fn call(&mut self, m: &str, a: Value, c: Option<&str>) -> Result<Value, ApiErr> {
        self.seq += 1;
        let mut req = json!({"m": m, "a": a, "r": [self.id, self.seq]});
        if let Some(c) = c {
            match c.split_once(':') {
                Some((mode, ms)) => {
                    req["c"] = json!(mode);
                    req["ms"] = json!(ms.parse::<u64>().unwrap_or(500));
                }
                None => req["c"] = json!(c),
            }
        }
        let body = req.to_string().into_bytes();
        let end = tokio::time::Instant::now() + self.retry_for;
        loop {
            match self.once(&body).await {
                Ok(v) => return Ok(v),
                Err(e) if matches!(e.code, "KURWA_CONN" | "KURWA_UNAVAILABLE" | "KURWA_NOT_LEADER" | "KURWA_UNKNOWN" | "KURWA_STOPPED") && tokio::time::Instant::now() < end => {
                    if e.code != "KURWA_UNKNOWN" {
                        self.conn = None;
                        self.cur += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}
