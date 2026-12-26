//! Certificates for mutual TLS without cert-manager (ADR 0016 §5.2): `kurwa-server certs` makes a CA, a replica
//! certificate and client certificates, and keeps them current. The chart runs it as a hook Job at install and as
//! a daily CronJob; it is safe to run again and again (it changes only what is missing or due).
//!
//! Secrets (Kubernetes TLS layout, as cert-manager writes them):
//! * `<release>-ca`: `ca.crt`, `ca.key` (never mounted into a pod), and during a CA rotation `next.crt`/`next.key`
//!   (`next.since`) or `prev.crt`.
//! * `<release>-tls`: `ca.crt` (the trust bundle), `tls.crt`, `tls.key` — mounted into the replicas.
//! * `<release>-client-<name>`: the same for each client; the client's principal is `<name>`.
//!
//! A certificate is issued again when it is missing, expires within `renew_days`, does not carry the names asked
//! for, or the trust bundle changed. A CA due to expire within `ca_renew_days` is rotated in two runs, so that no
//! replica ever meets a certificate it does not trust: first the next CA joins the bundle (certificates still from
//! the old one), then — `promote_after` later, when every pod has the bundle — certificates come from the next CA,
//! and the old one stays in the bundle until it expires.
//!
//! Without Kubernetes (`--out DIR`) the same files are written to `DIR/<secret>/<key>`.

use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SerialNumber};
use serde_json::{json, Value};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::tls::cert_info;

fn ioe(m: impl std::fmt::Display) -> Error {
    Error::other(m.to_string())
}

pub type Data = BTreeMap<String, Vec<u8>>;

fn serial() -> SerialNumber {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b[0] &= 0x7f;
    b[0] |= 0x01;
    SerialNumber::from_slice(&b)
}

/// A new self-signed CA: (cert PEM, key PEM).
pub fn new_ca(cn: &str, days: i64) -> Result<(String, String)> {
    let key = KeyPair::generate().map_err(ioe)?;
    let mut p = CertificateParams::new(Vec::<String>::new()).map_err(ioe)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    let now = OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::hours(1);
    p.not_after = now + time::Duration::days(days);
    p.serial_number = Some(serial());
    let c = p.self_signed(&key).map_err(ioe)?;
    Ok((c.pem(), key.serialize_pem()))
}

/// A certificate for `names` (DNS names; the first is the principal), signed by the CA: (cert PEM, key PEM).
/// `server`: usable as a server too (the replicas'); clients' are client-only.
pub fn issue(ca_crt: &str, ca_key: &str, names: &[String], days: i64, server: bool) -> Result<(String, String)> {
    let ca_key = KeyPair::from_pem(ca_key).map_err(ioe)?;
    let ca = CertificateParams::from_ca_cert_pem(ca_crt).map_err(ioe)?.self_signed(&ca_key).map_err(ioe)?;
    let key = KeyPair::generate().map_err(ioe)?;
    let mut p = CertificateParams::new(names.to_vec()).map_err(ioe)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, names.first().cloned().unwrap_or_default());
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
    p.extended_key_usages = if server { vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth] } else { vec![ExtendedKeyUsagePurpose::ClientAuth] };
    let now = OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::hours(1);
    p.not_after = now + time::Duration::days(days);
    p.serial_number = Some(serial());
    p.use_authority_key_identifier_extension = true;
    let c = p.signed_by(&key, &ca, &ca_key).map_err(ioe)?;
    Ok((c.pem(), key.serialize_pem()))
}

fn first_cert(pem: &[u8]) -> Result<Vec<u8>> {
    use rustls::pki_types::pem::PemObject;
    let c = rustls::pki_types::CertificateDer::pem_slice_iter(pem).next().ok_or_else(|| ioe("no certificate"))?.map_err(|e| ioe(format!("{e:?}")))?;
    Ok(c.to_vec())
}

/// (names, expiry in s since the epoch) of the first certificate in a PEM.
pub fn pem_info(pem: &[u8]) -> Result<(Vec<String>, i64)> {
    let (n, t, _) = cert_info(&first_cert(pem)?)?;
    Ok((n, t))
}

// ---------------------------------------------------------------------------------------------- where secrets live

/// Secrets in Kubernetes (the pod's service account) or files in a directory.
pub enum Sink {
    Kube(Kube),
    Dir(PathBuf),
}

pub struct Kube {
    addr: String,
    host: String,
    token: String,
    pub ns: String,
    tls: Arc<rustls::ClientConfig>,
}

const SA: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

impl Kube {
    /// The API server of the cluster this pod runs in, with its service account.
    pub fn in_cluster(ns: Option<String>) -> Result<Kube> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| ioe("not in a Kubernetes pod (KUBERNETES_SERVICE_HOST); use --out DIR"))?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let token = std::fs::read_to_string(format!("{SA}/token"))?.trim().to_string();
        let ns = match ns {
            Some(n) => n,
            None => std::fs::read_to_string(format!("{SA}/namespace"))?.trim().to_string(),
        };
        let mut roots = rustls::RootCertStore::empty();
        for c in crate::tls::read_certs(std::path::Path::new(&format!("{SA}/ca.crt")))? {
            roots.add(c).map_err(ioe)?;
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new({
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
    })).with_safe_default_protocol_versions().map_err(ioe)?.with_root_certificates(roots).with_no_client_auth();
        let addr = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        Ok(Kube { addr, host, token, ns, tls: Arc::new(tls) })
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let s = tokio::net::TcpStream::connect(&self.addr).await?;
        let name = rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(ioe)?;
        let mut s = tokio_rustls::TlsConnector::from(self.tls.clone()).connect(name, s).await?;
        let b = body.map(|v| v.to_string()).unwrap_or_default();
        // HTTP/1.0: the answer ends with the connection, never chunked
        let req = format!(
            "{method} {path} HTTP/1.0\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
            self.host,
            self.token,
            b.len()
        );
        s.write_all(req.as_bytes()).await?;
        let mut out = Vec::new();
        match s.read_to_end(&mut out).await {
            Ok(_) => {}
            // the API server may close without close_notify
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {}
            Err(e) => return Err(e),
        }
        let text = String::from_utf8_lossy(&out);
        let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| ioe("a bad answer from the API server"))?;
        let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        Ok((code, serde_json::from_str(body).unwrap_or(Value::Null)))
    }
}

/// A secret: its data, annotations and (Kubernetes) resource version.
#[derive(Default, Clone)]
pub struct Secret {
    pub data: Data,
    pub notes: BTreeMap<String, String>,
    rv: Option<String>,
}

impl Sink {
    pub async fn get(&self, name: &str) -> Result<Option<Secret>> {
        match self {
            Sink::Dir(d) => {
                let p = d.join(name);
                if !p.is_dir() {
                    return Ok(None);
                }
                let mut s = Secret::default();
                for e in std::fs::read_dir(&p)? {
                    let e = e?;
                    let n = e.file_name().to_string_lossy().into_owned();
                    if let Some(k) = n.strip_prefix(".note.") {
                        s.notes.insert(k.to_string(), std::fs::read_to_string(e.path())?);
                    } else if !n.starts_with('.') {
                        s.data.insert(n, std::fs::read(e.path())?);
                    }
                }
                Ok(Some(s))
            }
            Sink::Kube(k) => {
                let (code, v) = k.call("GET", &format!("/api/v1/namespaces/{}/secrets/{name}", k.ns), None).await?;
                match code {
                    404 => Ok(None),
                    200 => {
                        let mut s = Secret { rv: v["metadata"]["resourceVersion"].as_str().map(str::to_string), ..Default::default() };
                        if let Some(m) = v["data"].as_object() {
                            for (key, b) in m {
                                let b = base64::engine::general_purpose::STANDARD.decode(b.as_str().unwrap_or("")).map_err(ioe)?;
                                s.data.insert(key.clone(), b);
                            }
                        }
                        if let Some(m) = v["metadata"]["annotations"].as_object() {
                            for (key, _) in m {
                                if let Some(x) = key.strip_prefix("kurwa.dev/") {
                                    s.notes.insert(x.to_string(), x_str(&m[key]));
                                }
                            }
                        }
                        Ok(Some(s))
                    }
                    c => Err(ioe(format!("GET secret {name}: {c} {}", v["message"].as_str().unwrap_or("")))),
                }
            }
        }
    }

    pub async fn put(&self, name: &str, s: &Secret, labels: &Value, tls_type: bool) -> Result<()> {
        match self {
            Sink::Dir(d) => {
                let p = d.join(name);
                std::fs::create_dir_all(&p)?;
                for e in std::fs::read_dir(&p)? {
                    std::fs::remove_file(e?.path())?;
                }
                for (k, b) in &s.data {
                    let f = p.join(k);
                    std::fs::write(&f, b)?;
                    if k.ends_with(".key") {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600))?;
                    }
                }
                for (k, v) in &s.notes {
                    std::fs::write(p.join(format!(".note.{k}")), v)?;
                }
                Ok(())
            }
            Sink::Kube(k) => {
                let data: serde_json::Map<String, Value> = s.data.iter().map(|(k, b)| (k.clone(), json!(base64::engine::general_purpose::STANDARD.encode(b)))).collect();
                let notes: serde_json::Map<String, Value> = s.notes.iter().map(|(k, v)| (format!("kurwa.dev/{k}"), json!(v))).collect();
                let mut meta = json!({"name": name, "namespace": k.ns, "labels": labels, "annotations": notes});
                if let Some(rv) = &s.rv {
                    meta["resourceVersion"] = json!(rv);
                }
                let body = json!({"apiVersion": "v1", "kind": "Secret", "metadata": meta, "type": if tls_type { "kubernetes.io/tls" } else { "Opaque" }, "data": data});
                let (code, v) = match &s.rv {
                    Some(_) => k.call("PUT", &format!("/api/v1/namespaces/{}/secrets/{name}", k.ns), Some(&body)).await?,
                    None => k.call("POST", &format!("/api/v1/namespaces/{}/secrets", k.ns), Some(&body)).await?,
                };
                if (200..300).contains(&code) {
                    Ok(())
                } else {
                    Err(ioe(format!("write secret {name}: {code} {}", v["message"].as_str().unwrap_or(""))))
                }
            }
        }
    }
}

fn x_str(v: &Value) -> String {
    v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())
}

// ---------------------------------------------------------------------------------------------- the plan

pub struct Plan {
    /// Secret names start with it (the Helm release's full name).
    pub release: String,
    /// The names of the replicas' certificate (DNS; wildcards allowed).
    pub server_names: Vec<String>,
    /// Client principals: one certificate each.
    pub clients: Vec<String>,
    pub days: i64,
    pub renew_days: i64,
    pub ca_days: i64,
    pub ca_renew_days: i64,
    /// Seconds between adding the next CA to the bundle and issuing from it.
    pub promote_after: i64,
    /// Labels on the secrets made.
    pub labels: Value,
}

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn s(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Bring the CA and the certificates up to date. Returns what was done, one line each.
pub async fn run(sink: &Sink, p: &Plan) -> Result<Vec<String>> {
    let mut log = Vec::new();
    for c in &p.clients {
        if c.is_empty() || !c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(ioe(format!("client name {c:?}: lowercase letters, digits and '-' only")));
        }
    }
    let ca_name = format!("{}-ca", p.release);
    let t = now();
    let mut ca = sink.get(&ca_name).await?.unwrap_or_default();
    let mut ca_changed = false;
    if !ca.data.contains_key("ca.crt") || !ca.data.contains_key("ca.key") {
        let (c, k) = new_ca(&format!("{} CA", p.release), p.ca_days)?;
        ca.data = BTreeMap::from([("ca.crt".into(), c.into_bytes()), ("ca.key".into(), k.into_bytes())]);
        ca.notes.clear();
        ca_changed = true;
        log.push(format!("{ca_name}: new CA, valid {} days", p.ca_days));
    }
    let since = ca.notes.get("next-since").and_then(|x| x.parse::<i64>().ok());
    if ca.data.contains_key("next.crt") && since.is_some_and(|x| t - x >= p.promote_after) {
        let old = ca.data.remove("ca.crt").unwrap_or_default();
        let c = ca.data.remove("next.crt").unwrap_or_default();
        let k = ca.data.remove("next.key").unwrap_or_default();
        ca.data.insert("ca.crt".into(), c);
        ca.data.insert("ca.key".into(), k);
        ca.data.insert("prev.crt".into(), old);
        ca.notes.remove("next-since");
        ca_changed = true;
        log.push(format!("{ca_name}: the next CA is now the current one; the old one stays trusted until it expires"));
    } else if !ca.data.contains_key("next.crt") {
        let (_, exp) = pem_info(&ca.data["ca.crt"])?;
        if exp - t < p.ca_renew_days * 86400 {
            let (c, k) = new_ca(&format!("{} CA", p.release), p.ca_days)?;
            ca.data.insert("next.crt".into(), c.into_bytes());
            ca.data.insert("next.key".into(), k.into_bytes());
            ca.notes.insert("next-since".into(), t.to_string());
            ca_changed = true;
            log.push(format!("{ca_name}: the CA expires in {} days: the next CA joins the trust bundle; certificates move to it in {} s", (exp - t) / 86400, p.promote_after));
        }
    }
    if let Some(prev) = ca.data.get("prev.crt") {
        if pem_info(prev).map(|(_, e)| e <= t).unwrap_or(true) {
            ca.data.remove("prev.crt");
            ca_changed = true;
            log.push(format!("{ca_name}: the old CA expired: out of the trust bundle"));
        }
    }
    if ca_changed {
        sink.put(&ca_name, &ca, &p.labels, false).await?;
    }
    let mut bundle = ca.data["ca.crt"].clone();
    for k in ["next.crt", "prev.crt"] {
        if let Some(c) = ca.data.get(k) {
            bundle.extend_from_slice(c);
        }
    }
    let ca_crt = s(&ca.data["ca.crt"]);
    let ca_key = s(&ca.data["ca.key"]);
    let mut wanted: Vec<(String, Vec<String>, bool)> = vec![(format!("{}-tls", p.release), p.server_names.clone(), true)];
    for c in &p.clients {
        wanted.push((format!("{}-client-{c}", p.release), vec![c.clone()], false));
    }
    for (name, names, server) in wanted {
        let cur = sink.get(&name).await?;
        let why = match &cur {
            None => Some("missing".to_string()),
            Some(x) if x.data.get("ca.crt") != Some(&bundle) => Some("the trust bundle changed".into()),
            Some(x) => match x.data.get("tls.crt").map(|c| pem_info(c)) {
                Some(Ok((n, exp))) => {
                    let (mut a, mut b) = (n.clone(), names.clone());
                    a.sort();
                    b.sort();
                    if a != b {
                        Some(format!("names {n:?}, wanted {names:?}"))
                    } else if exp - t < p.renew_days * 86400 {
                        Some(format!("expires in {} days", (exp - t) / 86400))
                    } else if x.notes.get("issuer") != Some(&issuer_id(&ca_crt)?) {
                        Some("issued by another CA".into())
                    } else {
                        None
                    }
                }
                _ => Some("no readable certificate".into()),
            },
        };
        let Some(why) = why else { continue };
        let (c, k) = issue(&ca_crt, &ca_key, &names, p.days, server)?;
        let mut sec = cur.unwrap_or_default();
        sec.data = BTreeMap::from([("ca.crt".into(), bundle.clone()), ("tls.crt".into(), c.into_bytes()), ("tls.key".into(), k.into_bytes())]);
        sec.notes = BTreeMap::from([("issuer".into(), issuer_id(&ca_crt)?), ("issued-at".into(), t.to_string())]);
        sink.put(&name, &sec, &p.labels, true).await?;
        log.push(format!("{name}: issued for {names:?}, valid {} days ({why})", p.days));
    }
    if log.is_empty() {
        log.push("all certificates current".into());
    }
    Ok(log)
}

/// The serial of a CA certificate, the mark of what issued a certificate.
fn issuer_id(ca_pem: &str) -> Result<String> {
    Ok(cert_info(&first_cert(ca_pem.as_bytes())?)?.2)
}
