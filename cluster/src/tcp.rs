//! The TCP transport between replicas: one request at a time per connection, connections pooled per peer; over
//! mutual TLS when the replica has certificates (`tls`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, BufReader};

use crate::network::{NetErr, PeerReq, PeerResp, Transport};
use crate::tls::{dial, Stream, Tls};
use crate::types::{NodeId, SnapshotMeta, Vote};
use crate::wire;

pub struct TcpTransport {
    pool: Mutex<HashMap<String, Vec<Stream>>>,
    pub connect_timeout: Duration,
    pub tls: Option<Arc<Tls>>,
}

impl Default for TcpTransport {
    fn default() -> Self {
        TcpTransport { pool: Mutex::new(HashMap::new()), connect_timeout: Duration::from_millis(1000), tls: None }
    }
}

impl TcpTransport {
    pub fn with_tls(tls: Option<Arc<Tls>>) -> Self {
        TcpTransport { tls, ..Default::default() }
    }

    async fn dial(&self, addr: &str) -> Result<Stream, NetErr> {
        // the TLS handshake counts into the connect timeout (twice the TCP one)
        let t = if self.tls.is_some() { self.connect_timeout * 2 } else { self.connect_timeout };
        match tokio::time::timeout(t, dial(addr, self.tls.as_deref(), self.connect_timeout)).await {
            Ok(Ok(s)) => Ok(s),
            Ok(Err(e)) => Err(NetErr::Unreachable(format!("{addr}: {e}"))),
            Err(_) => Err(NetErr::Unreachable(format!("{addr}: connect timed out"))),
        }
    }

    async fn conn(&self, addr: &str) -> Result<Stream, NetErr> {
        if let Some(s) = self.pool.lock().unwrap().get_mut(addr).and_then(|v| v.pop()) {
            return Ok(s);
        }
        self.dial(addr).await
    }

    /// Drop the pooled connections (new certificates: the next requests handshake again).
    pub fn flush(&self) {
        self.pool.lock().unwrap().clear();
    }

    fn put_back(&self, addr: &str, s: Stream) {
        let mut p = self.pool.lock().unwrap();
        let v = p.entry(addr.to_string()).or_default();
        if v.len() < 8 {
            v.push(s);
        }
    }

    /// One request over a pooled connection (a stale pooled connection is tried once more on a new one).
    pub async fn request(&self, addr: &str, kind: u8, body: &[u8], timeout: Duration) -> Result<Vec<u8>, NetErr> {
        for attempt in 0..2 {
            let mut s = self.conn(addr).await?;
            let r = tokio::time::timeout(timeout, async {
                wire::write(&mut s, kind, 0, body).await?;
                wire::read(&mut s).await
            })
            .await;
            match r {
                Ok(Ok(Some((_, _, b)))) => {
                    self.put_back(addr, s);
                    return Ok(b);
                }
                // a pooled connection the peer closed meanwhile: nothing was handled, try a fresh one
                Ok(Ok(None)) if attempt == 0 => continue,
                Ok(Ok(None)) => return Err(NetErr::Lost(format!("{addr}: connection closed"))),
                Ok(Err(e)) if attempt == 0 && e.kind() == std::io::ErrorKind::BrokenPipe => continue,
                Ok(Err(e)) => return Err(NetErr::Lost(format!("{addr}: {e}"))),
                Err(_) => return Err(NetErr::Lost(format!("{addr}: no answer in {timeout:?}"))),
            }
        }
        Err(NetErr::Lost(format!("{addr}: no answer")))
    }

    pub async fn peer(&self, addr: &str, req: &PeerReq, timeout: Duration) -> Result<PeerResp, NetErr> {
        let body = postcard::to_stdvec(req).map_err(|e| NetErr::Unreachable(e.to_string()))?;
        let b = self.request(addr, wire::PEER_REQ, &body, timeout).await?;
        postcard::from_bytes(&b).map_err(|e| NetErr::Lost(format!("{addr}: a bad answer: {e}")))
    }
}

impl Transport for TcpTransport {
    async fn call(&self, _from: NodeId, _target: NodeId, addr: &str, req: PeerReq, timeout: Duration) -> Result<PeerResp, NetErr> {
        self.peer(addr, &req, timeout).await
    }

    async fn snapshot(&self, _from: NodeId, _target: NodeId, addr: &str, vote: Vote, meta: SnapshotMeta, file: &Path) -> Result<PeerResp, NetErr> {
        let mut f = tokio::fs::File::open(file).await.map_err(|e| NetErr::Unreachable(format!("{}: {e}", file.display())))?;
        let size = f.metadata().await.map_err(|e| NetErr::Unreachable(e.to_string()))?.len();
        let s = self.dial(addr).await?;
        let mut s = BufReader::new(s);
        let lost = |e: std::io::Error| NetErr::Lost(format!("{addr}: {e}"));
        let begin = postcard::to_stdvec(&(vote, meta, size)).map_err(|e| NetErr::Unreachable(e.to_string()))?;
        wire::write(s.get_mut(), wire::SNAP_BEGIN, 0, &begin).await.map_err(lost)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut n = 0u64;
        loop {
            let k = f.read(&mut buf).await.map_err(lost)?;
            if k == 0 {
                break;
            }
            wire::write(s.get_mut(), wire::SNAP_CHUNK, n, &buf[..k]).await.map_err(lost)?;
            n += k as u64;
        }
        wire::write(s.get_mut(), wire::SNAP_END, n, &[]).await.map_err(lost)?;
        match tokio::time::timeout(Duration::from_secs(120), wire::read(&mut s)).await {
            Ok(Ok(Some((_, _, b)))) => postcard::from_bytes(&b).map_err(|e| NetErr::Lost(e.to_string())),
            Ok(Ok(None)) => Err(NetErr::Lost(format!("{addr}: closed during a snapshot"))),
            Ok(Err(e)) => Err(lost(e)),
            Err(_) => Err(NetErr::Lost(format!("{addr}: no answer to a snapshot"))),
        }
    }
}
