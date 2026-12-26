//! Mutual TLS for the client port and between replicas (ADR 0016 §5.2): rustls (TLS 1.3, ring), certificates
//! from files in the layout of a Kubernetes TLS Secret — `ca.crt`, `tls.crt`, `tls.key` — as cert-manager writes
//! them and as `kurwa-server certs` (the chart's job for clusters without cert-manager) writes them.
//!
//! * Both sides present a certificate signed by the CA; a replica checks the other side's certificate names (DNS or
//!   URI SANs) against an allow list per port: peers (7701) only the replicas' names, clients (7700) the names given
//!   (`--tls-clients`, default: any certificate the CA signed). The first name of a client certificate is the
//!   principal of its connection (the change feed checks it, `acl.rs`).
//! * A replica connecting to a peer checks the peer's certificate against the host name it dialled.
//! * Rotation: the files are read again when they change (checked every `reload` seconds; a Secret volume is
//!   updated in place by the kubelet). New connections use the new certificates; open ones keep theirs. A file set
//!   that does not load (a half-written update, a key that does not match) is logged and the old one kept.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// A connection: plain TCP or TLS over it.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Io for T {}
pub type Stream = Box<dyn Io>;

#[derive(Clone, Debug)]
pub struct TlsConf {
    /// A directory with `ca.crt`, `tls.crt` and `tls.key`.
    pub dir: PathBuf,
    /// Names a client certificate must have one of (`*` matches any run of characters); empty: any.
    pub allow_clients: Vec<String>,
    /// Names a peer certificate must have one of; empty: any certificate the CA signed.
    pub allow_peers: Vec<String>,
    /// How often the files are checked for a change.
    pub reload: Duration,
}

/// Which port a connection came in on: the allow list that applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Port {
    Client,
    Peer,
}

struct Loaded {
    server: Arc<rustls::ServerConfig>,
    client: Arc<rustls::ClientConfig>,
    /// Fingerprint of the three files (sizes, times, contents' hash).
    fp: [u8; 32],
    /// The own certificate: its expiry (s since the epoch), serial (hex) and names.
    not_after: i64,
    serial: String,
    names: Vec<String>,
}

pub struct Tls {
    pub conf: TlsConf,
    cur: RwLock<Arc<Loaded>>,
    pub reloads: std::sync::atomic::AtomicU64,
    pub refused: std::sync::atomic::AtomicU64,
}

fn ioe(m: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(m.to_string())
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new({
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
    })
}

/// Every certificate in a PEM file.
pub fn read_certs(p: &Path) -> std::io::Result<Vec<CertificateDer<'static>>> {
    let b = std::fs::read(p).map_err(|e| ioe(format!("{}: {e}", p.display())))?;
    let v: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&b).collect::<Result<_, _>>().map_err(|e| ioe(format!("{}: {e:?}", p.display())))?;
    if v.is_empty() {
        return Err(ioe(format!("{}: no certificate", p.display())));
    }
    Ok(v)
}

/// The private key in a PEM file (PKCS#8, PKCS#1 or SEC1).
pub fn read_key(p: &Path) -> std::io::Result<PrivateKeyDer<'static>> {
    let b = std::fs::read(p).map_err(|e| ioe(format!("{}: {e}", p.display())))?;
    PrivateKeyDer::from_pem_slice(&b).map_err(|e| ioe(format!("{}: no private key ({e:?})", p.display())))
}

/// The DNS, URI and IP names of a certificate, and its expiry and serial.
pub fn cert_info(der: &[u8]) -> std::io::Result<(Vec<String>, i64, String)> {
    let (_, c) = x509_parser::parse_x509_certificate(der).map_err(|e| ioe(format!("a certificate: {e}")))?;
    let mut names = Vec::new();
    if let Ok(Some(san)) = c.subject_alternative_name() {
        for n in &san.value.general_names {
            match n {
                x509_parser::extensions::GeneralName::DNSName(s) => names.push(s.to_string()),
                x509_parser::extensions::GeneralName::URI(s) => names.push(s.to_string()),
                x509_parser::extensions::GeneralName::IPAddress(b) if b.len() == 4 => names.push(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])),
                _ => {}
            }
        }
    }
    Ok((names, c.validity().not_after.timestamp(), c.raw_serial_as_string().replace(':', "")))
}

/// `*` matches any run of characters (also dots: `*.kurwa-peers.ns.svc.cluster.local`, `dop-*`).
pub fn glob(pat: &str, s: &str) -> bool {
    match pat.split_once('*') {
        None => pat.eq_ignore_ascii_case(s),
        Some((pre, rest)) => {
            if s.len() < pre.len() || !s[..pre.len()].eq_ignore_ascii_case(pre) {
                return false;
            }
            let tail = &s[pre.len()..];
            (0..=tail.len()).filter(|i| tail.is_char_boundary(*i)).any(|i| glob(rest, &tail[i..]))
        }
    }
}

fn fingerprint(dir: &Path) -> std::io::Result<[u8; 32]> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    for f in ["ca.crt", "tls.crt", "tls.key"] {
        h.update(std::fs::read(dir.join(f)).map_err(|e| ioe(format!("{}: {e}", dir.join(f).display())))?);
    }
    Ok(h.finalize().into())
}

fn load(dir: &Path) -> std::io::Result<Loaded> {
    let fp = fingerprint(dir)?;
    let ca = read_certs(&dir.join("ca.crt"))?;
    let chain = read_certs(&dir.join("tls.crt"))?;
    let key = read_key(&dir.join("tls.key"))?;
    let mut roots = rustls::RootCertStore::empty();
    for c in &ca {
        roots.add(c.clone()).map_err(|e| ioe(format!("ca.crt: {e}")))?;
    }
    let roots = Arc::new(roots);
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots.clone(), provider()).build().map_err(ioe)?;
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(ioe)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain.clone(), key.clone_key())
        .map_err(|e| ioe(format!("tls.crt / tls.key: {e}")))?;
    let client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(ioe)?
        .with_root_certificates(roots)
        .with_client_auth_cert(chain.clone(), key)
        .map_err(|e| ioe(format!("tls.crt / tls.key: {e}")))?;
    let (names, not_after, serial) = cert_info(&chain[0])?;
    Ok(Loaded { server: Arc::new(server), client: Arc::new(client), fp, not_after, serial, names })
}

impl Tls {
    pub fn open(conf: TlsConf) -> std::io::Result<Arc<Tls>> {
        let l = load(&conf.dir)?;
        Ok(Arc::new(Tls { conf, cur: RwLock::new(Arc::new(l)), reloads: Default::default(), refused: Default::default() }))
    }

    fn cur(&self) -> Arc<Loaded> {
        self.cur.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Read the files again if they changed. Ok(true): new certificates are in use.
    pub fn reload(&self) -> std::io::Result<bool> {
        let fp = fingerprint(&self.conf.dir)?;
        if fp == self.cur().fp {
            return Ok(false);
        }
        let l = load(&self.conf.dir)?;
        *self.cur.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(l);
        self.reloads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(true)
    }

    pub fn not_after(&self) -> i64 {
        self.cur().not_after
    }
    pub fn serial(&self) -> String {
        self.cur().serial.clone()
    }
    pub fn names(&self) -> Vec<String> {
        self.cur().names.clone()
    }

    /// Accept a TLS connection on `port`: the handshake (the client's certificate signed by the CA), then its names
    /// against the port's allow list. Returns the stream and the principal (the certificate's first name).
    pub async fn accept(&self, s: TcpStream, port: Port) -> std::io::Result<(Stream, String)> {
        let acc = tokio_rustls::TlsAcceptor::from(self.cur().server.clone());
        let t = match tokio::time::timeout(Duration::from_secs(10), acc.accept(s)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                self.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(e);
            }
            Err(_) => return Err(ioe("TLS handshake timed out")),
        };
        let names = match t.get_ref().1.peer_certificates().and_then(|c| c.first()) {
            Some(c) => cert_info(c)?.0,
            None => Vec::new(),
        };
        let allow = match port {
            Port::Client => &self.conf.allow_clients,
            Port::Peer => &self.conf.allow_peers,
        };
        if !allow.is_empty() && !names.iter().any(|n| allow.iter().any(|p| glob(p, n))) {
            self.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(ioe(format!("a certificate for {names:?} is not allowed on the {port:?} port")));
        }
        Ok((Box::new(t), names.into_iter().next().unwrap_or_default()))
    }

    /// Connect over TLS to `addr` (`host:port`): the server's certificate must be valid for `host`.
    pub async fn connect(&self, s: TcpStream, addr: &str) -> std::io::Result<Stream> {
        let host = host_of(addr);
        let name = ServerName::try_from(host.to_string()).map_err(|e| ioe(format!("{host}: {e}")))?;
        let c = tokio_rustls::TlsConnector::from(self.cur().client.clone());
        match tokio::time::timeout(Duration::from_secs(10), c.connect(name, s)).await {
            Ok(r) => r.map(|t| Box::new(t) as Stream),
            Err(_) => Err(ioe(format!("{addr}: TLS handshake timed out"))),
        }
    }

    /// Seconds until the own certificate expires (negative: expired).
    pub fn expires_in(&self) -> i64 {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        self.not_after() - now
    }
}

/// The host of `host:port` (`[v6]:port` too).
pub fn host_of(addr: &str) -> &str {
    let h = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    h.trim_start_matches('[').trim_end_matches(']')
}

/// Dial `addr`: TLS when `tls` is given.
pub async fn dial(addr: &str, tls: Option<&Tls>, timeout: Duration) -> std::io::Result<Stream> {
    let s = tokio::time::timeout(timeout, TcpStream::connect(addr)).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{addr}: connect timed out")))??;
    let _ = s.set_nodelay(true);
    match tls {
        Some(t) => t.connect(s, addr).await,
        None => Ok(Box::new(s)),
    }
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn globs() {
        assert!(glob("*.kurwa-peers.ns.svc.cluster.local", "kurwa-1.kurwa-peers.ns.svc.cluster.local"));
        assert!(glob("*.kurwa-peers.ns.svc.cluster.local", "*.kurwa-peers.ns.svc.cluster.local"));
        assert!(!glob("*.kurwa-peers.ns.svc.cluster.local", "kurwa-1.kurwa-peers.other.svc.cluster.local"));
        assert!(glob("dop-*", "dop-pollers-intakes"));
        assert!(!glob("dop-*", "dopx"));
        assert!(glob("dop-core", "DOP-core"));
        assert!(glob("*", "anything"));
    }
}
