//! Backups to S3-compatible object storage (ADR 0016 §6): a consistent snapshot bundle of a follower, encrypted with
//! age for the configured recipients, uploaded as `<prefix><cluster id>/<UTC time>-<applied index>.kbk.age`, then
//! retention: an object stays when `keep` (the newest N), `keep_daily` (the newest of each of the last N UTC days
//! with a backup) or `keep_weekly` (the same per ISO week) keeps it; the others are deleted (see [`retain`]). Restore: `fetch` finds the newest object under a prefix (or takes the named one),
//! downloads and decrypts it to a bundle for `cluster init`.
//!
//! The S3 client is a small SigV4 one over HTTP/1.1 (one request per connection), for AWS and any compatible
//! endpoint (MinIO, Ceph, R2, …), virtual-host or path-style; objects over `part_bytes` go up in parts. Credentials:
//! `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN` from the environment.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

type Result<T> = std::io::Result<T>;

fn ioe(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

// ------------------------------------------------------------------------------------------------ configuration

#[derive(Clone, Debug)]
pub struct S3Conf {
    /// `https://host[:port]` or `http://host[:port]` (default: AWS for the region).
    pub endpoint: String,
    pub region: String,
    /// Path-style URLs (`endpoint/bucket/key`), the usual for MinIO and others; else `bucket.host/key`.
    pub path_style: bool,
    /// Extra CA certificates (PEM) to trust for the endpoint, besides the public roots.
    pub ca: Option<PathBuf>,
    /// Objects larger than this go up in parts (at least 5 MiB).
    pub part_bytes: u64,
}

impl Default for S3Conf {
    fn default() -> Self {
        S3Conf { endpoint: String::new(), region: "us-east-1".into(), path_style: false, ca: None, part_bytes: 256 << 20 }
    }
}

#[derive(Clone, Debug)]
pub struct BackupConf {
    /// `s3://bucket/prefix`
    pub to: S3Url,
    pub s3: S3Conf,
    /// age recipients (`age1…` per line), read for every backup.
    pub recipients: PathBuf,
    pub every: std::time::Duration,
    /// Backups kept under the cluster's prefix (the newest), at least 1.
    pub keep: usize,
    /// Also keep the newest backup of each of the last N UTC days that have one (0: off).
    pub keep_daily: usize,
    /// Also keep the newest backup of each of the last N ISO weeks (Monday to Sunday, UTC) that have one (0: off).
    pub keep_weekly: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct S3Url {
    pub bucket: String,
    /// The key or the prefix, without a leading `/`.
    pub key: String,
}

impl S3Url {
    pub fn parse(s: &str) -> Result<S3Url> {
        let rest = s.strip_prefix("s3://").ok_or_else(|| ioe(format!("{s}: not an s3://bucket/prefix URL")))?;
        let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
        if !(3..=63).contains(&bucket.len()) || !bucket.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.') {
            return Err(ioe(format!("{s}: a bucket name (3 to 63 lowercase letters, digits, - .)")));
        }
        Ok(S3Url { bucket: bucket.into(), key: key.trim_start_matches('/').into() })
    }
    /// The key as a prefix: ends with `/` unless empty.
    pub fn prefix(&self) -> String {
        if self.key.is_empty() || self.key.ends_with('/') {
            self.key.clone()
        } else {
            format!("{}/", self.key)
        }
    }
}

impl std::fmt::Display for S3Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s3://{}/{}", self.bucket, self.key)
    }
}

// ------------------------------------------------------------------------------------------------ age

fn read_lines(p: &Path, what: &str) -> Result<Vec<String>> {
    let t = std::fs::read_to_string(p).map_err(|e| ioe(format!("{what} {}: {e}", p.display())))?;
    Ok(t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect())
}

/// Encrypt `plain` to `out` for the recipients in `recipients` (`age1…` per line).
pub fn encrypt(plain: &Path, out: &Path, recipients: &Path) -> Result<()> {
    let keys = read_lines(recipients, "age recipients")?;
    let rs: Vec<age::x25519::Recipient> = keys.iter().map(|k| k.parse::<age::x25519::Recipient>().map_err(|e| ioe(format!("age recipient in {}: {e}", recipients.display())))).collect::<Result<_>>()?;
    if rs.is_empty() {
        return Err(ioe(format!("{}: no age recipient (age1…)", recipients.display())));
    }
    let enc = age::Encryptor::with_recipients(rs.iter().map(|r| r as &dyn age::Recipient)).map_err(ioe)?;
    let f = std::fs::File::create(out)?;
    let mut w = enc.wrap_output(std::io::BufWriter::with_capacity(1 << 20, f))?;
    std::io::copy(&mut std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(plain)?), &mut w)?;
    let mut f = w.finish()?;
    f.flush()?;
    f.into_inner().map_err(|e| ioe(e.to_string()))?.sync_all()
}

/// Decrypt `enc` to `out` with the identities in `identity` (`AGE-SECRET-KEY-1…` per line).
pub fn decrypt(enc: &Path, out: &Path, identity: &Path) -> Result<()> {
    let keys = read_lines(identity, "age identity")?;
    let ids: Vec<age::x25519::Identity> = keys.iter().filter(|k| k.starts_with("AGE-SECRET-KEY-")).map(|k| k.parse::<age::x25519::Identity>().map_err(|e| ioe(format!("age identity in {}: {e}", identity.display())))).collect::<Result<_>>()?;
    if ids.is_empty() {
        return Err(ioe(format!("{}: no age identity (AGE-SECRET-KEY-…)", identity.display())));
    }
    let d = age::Decryptor::new_buffered(std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(enc)?)).map_err(ioe)?;
    let mut r = d.decrypt(ids.iter().map(|i| i as &dyn age::Identity)).map_err(|e| ioe(format!("{}: {e}", enc.display())))?;
    let mut w = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(out)?);
    std::io::copy(&mut r, &mut w)?;
    w.flush()?;
    w.into_inner().map_err(|e| ioe(e.to_string()))?.sync_all()
}

// ------------------------------------------------------------------------------------------------ S3

pub struct S3 {
    https: bool,
    /// host[:port] of the endpoint
    host: String,
    region: String,
    path_style: bool,
    key_id: String,
    secret: String,
    token: Option<String>,
    tls: Option<Arc<rustls::ClientConfig>>,
    part_bytes: u64,
}

struct Answer {
    code: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, n: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str())
    }
    fn check(self, what: &str) -> Result<Answer> {
        if (200..300).contains(&self.code) {
            Ok(self)
        } else {
            let b = String::from_utf8_lossy(&self.body);
            let code = tag(&b, "Code").unwrap_or_default();
            let msg = tag(&b, "Message").unwrap_or_default();
            Err(ioe(format!("{what}: HTTP {} {code} {msg}", self.code)))
        }
    }
}

enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    File { path: &'a Path, off: u64, len: u64 },
}

impl Body<'_> {
    fn len(&self) -> u64 {
        match self {
            Body::Empty => 0,
            Body::Bytes(b) => b.len() as u64,
            Body::File { len, .. } => *len,
        }
    }
}

const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~";

fn enc(s: &str, keep_slash: bool) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if UNRESERVED.contains(&b) || (keep_slash && b == b'/') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hmac(k: &[u8], m: &[u8]) -> Vec<u8> {
    let mut h = <Hmac<Sha256> as Mac>::new_from_slice(k).expect("any key length");
    h.update(m);
    h.finalize().into_bytes().to_vec()
}

fn sha256_file(p: &Path, off: u64, len: u64) -> Result<String> {
    use std::io::Seek;
    let mut f = std::fs::File::open(p)?;
    f.seek(std::io::SeekFrom::Start(off))?;
    let mut h = Sha256::new();
    let mut left = len;
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = f.read(&mut buf[..(left.min(1 << 20)) as usize])?;
        if n == 0 {
            return Err(ioe(format!("{}: shorter than expected", p.display())));
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex(&h.finalize()))
}

/// The text of the first `<name>…</name>` in `xml`, entities decoded.
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let i = xml.find(&open)? + open.len();
    let j = xml[i..].find(&format!("</{name}>"))? + i;
    Some(unxml(&xml[i..j]))
}

fn unxml(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#34;", "\"").replace("&#39;", "'").replace("&amp;", "&")
}

pub fn amz_now() -> (String, String) {
    let t = time::OffsetDateTime::now_utc();
    let d = format!("{:04}{:02}{:02}", t.year(), u8::from(t.month()), t.day());
    (format!("{d}T{:02}{:02}{:02}Z", t.hour(), t.minute(), t.second()), d)
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

impl S3 {
    pub fn new(c: &S3Conf) -> Result<S3> {
        let key_id = std::env::var("AWS_ACCESS_KEY_ID").map_err(|_| ioe("AWS_ACCESS_KEY_ID is not set"))?;
        let secret = std::env::var("AWS_SECRET_ACCESS_KEY").map_err(|_| ioe("AWS_SECRET_ACCESS_KEY is not set"))?;
        let token = std::env::var("AWS_SESSION_TOKEN").ok().filter(|t| !t.is_empty());
        let ep = if c.endpoint.is_empty() { format!("https://s3.{}.amazonaws.com", c.region) } else { c.endpoint.trim_end_matches('/').to_string() };
        let (https, host) = if let Some(h) = ep.strip_prefix("https://") {
            (true, h.to_string())
        } else if let Some(h) = ep.strip_prefix("http://") {
            (false, h.to_string())
        } else {
            return Err(ioe(format!("backup endpoint {ep}: http:// or https://")));
        };
        if host.contains('/') {
            return Err(ioe(format!("backup endpoint {ep}: no path")));
        }
        let tls = if https {
            let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            if let Some(ca) = &c.ca {
                for cert in crate::tls::read_certs(ca)? {
                    roots.add(cert).map_err(ioe)?;
                }
            }
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new({
                #[allow(deprecated)]
                rustls::crypto::ring::default_provider()
            }))
            .with_safe_default_protocol_versions()
            .map_err(ioe)?
            .with_root_certificates(roots)
            .with_no_client_auth();
            Some(Arc::new(cfg))
        } else {
            None
        };
        Ok(S3 { https, host, region: c.region.clone(), path_style: c.path_style, key_id, secret, token, tls, part_bytes: c.part_bytes.max(5 << 20) })
    }

    fn connect_addr(&self, host: &str) -> String {
        let has_port = if host.starts_with('[') { host.contains("]:") } else { host.contains(':') };
        if has_port {
            host.to_string()
        } else {
            format!("{host}:{}", if self.https { 443 } else { 80 })
        }
    }

    /// (Host header, path) of an object or bucket.
    fn place(&self, bucket: &str, key: &str) -> (String, String) {
        if self.path_style {
            (self.host.clone(), format!("/{bucket}/{}", enc(key, true)))
        } else {
            (format!("{bucket}.{}", self.host), format!("/{}", enc(key, true)))
        }
    }

    async fn req(&self, method: &str, bucket: &str, key: &str, query: &[(&str, String)], body: Body<'_>, extra: &[(&str, String)], to_file: Option<&Path>) -> Result<Answer> {
        let (host, path) = self.place(bucket, key);
        let payload = match &body {
            Body::Empty => hex(&Sha256::digest(b"")),
            Body::Bytes(b) => hex(&Sha256::digest(b)),
            Body::File { path, off, len } => sha256_file(path, *off, *len)?,
        };
        let (amz, day) = amz_now();
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (enc(k, false), enc(v, false))).collect();
        q.sort();
        let cq = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let mut hs: Vec<(String, String)> = vec![("host".into(), host.clone()), ("x-amz-content-sha256".into(), payload.clone()), ("x-amz-date".into(), amz.clone())];
        if let Some(t) = &self.token {
            hs.push(("x-amz-security-token".into(), t.clone()));
        }
        for (k, v) in extra {
            hs.push((k.to_ascii_lowercase(), v.trim().to_string()));
        }
        hs.sort();
        let ch: String = hs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let sh = hs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
        let creq = format!("{method}\n{path}\n{cq}\n{ch}\n{sh}\n{payload}");
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let sts = format!("AWS4-HMAC-SHA256\n{amz}\n{scope}\n{}", hex(&Sha256::digest(creq.as_bytes())));
        let k = hmac(&hmac(&hmac(&hmac(format!("AWS4{}", self.secret).as_bytes(), day.as_bytes()), self.region.as_bytes()), b"s3"), b"aws4_request");
        let sig = hex(&hmac(&k, sts.as_bytes()));
        let auth = format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={sh}, Signature={sig}", self.key_id);

        let tcp = tokio::time::timeout(std::time::Duration::from_secs(20), tokio::net::TcpStream::connect(self.connect_addr(&host))).await.map_err(|_| ioe(format!("{host}: connect timed out")))??;
        let _ = tcp.set_nodelay(true);
        let mut s: Box<dyn Io> = match &self.tls {
            Some(t) => {
                let name_host = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host.as_str(), |(h, _)| h).trim_start_matches('[').trim_end_matches(']').to_string();
                let name = rustls::pki_types::ServerName::try_from(name_host).map_err(ioe)?;
                Box::new(tokio_rustls::TlsConnector::from(t.clone()).connect(name, tcp).await?)
            }
            None => Box::new(tcp),
        };
        let target = if cq.is_empty() { path.clone() } else { format!("{path}?{cq}") };
        let mut head = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n", body.len());
        for (k, v) in &hs {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).await?;
        match body {
            Body::Empty => {}
            Body::Bytes(b) => s.write_all(b).await?,
            Body::File { path, off, len } => {
                use tokio::io::AsyncSeekExt;
                let mut f = tokio::fs::File::open(path).await?;
                f.seek(std::io::SeekFrom::Start(off)).await?;
                let mut f = f.take(len);
                let n = tokio::io::copy(&mut f, &mut s).await?;
                if n != len {
                    return Err(ioe(format!("{}: shorter than expected", path.display())));
                }
            }
        }
        s.flush().await?;
        read_answer(&mut s, to_file).await
    }

    pub async fn put(&self, bucket: &str, key: &str, file: &Path) -> Result<u64> {
        let len = std::fs::metadata(file)?.len();
        if len <= self.part_bytes {
            self.req("PUT", bucket, key, &[], Body::File { path: file, off: 0, len }, &[], None).await?.check(&format!("put s3://{bucket}/{key}"))?;
            return Ok(len);
        }
        let a = self.req("POST", bucket, key, &[("uploads", String::new())], Body::Empty, &[], None).await?.check("start a multipart upload")?;
        let id = tag(&String::from_utf8_lossy(&a.body), "UploadId").ok_or_else(|| ioe("no UploadId"))?;
        let r: Result<()> = async {
            let mut parts = Vec::new();
            let mut off = 0;
            let mut n = 1;
            while off < len {
                let l = self.part_bytes.min(len - off);
                let a = self.req("PUT", bucket, key, &[("partNumber", n.to_string()), ("uploadId", id.clone())], Body::File { path: file, off, len: l }, &[], None).await?.check(&format!("part {n}"))?;
                let etag = a.header("etag").ok_or_else(|| ioe("a part without an ETag"))?.to_string();
                parts.push(format!("<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>", etag.replace('&', "&amp;").replace('<', "&lt;")));
                off += l;
                n += 1;
            }
            let x = format!("<CompleteMultipartUpload>{}</CompleteMultipartUpload>", parts.concat());
            let a = self.req("POST", bucket, key, &[("uploadId", id.clone())], Body::Bytes(x.as_bytes()), &[], None).await?.check("complete the multipart upload")?;
            // an error may come with 200 in the body
            if String::from_utf8_lossy(&a.body).contains("<Error>") {
                return Err(ioe(format!("complete the multipart upload: {}", String::from_utf8_lossy(&a.body))));
            }
            Ok(())
        }
        .await;
        if let Err(e) = r {
            let _ = self.req("DELETE", bucket, key, &[("uploadId", id)], Body::Empty, &[], None).await;
            return Err(e);
        }
        Ok(len)
    }

    pub async fn get(&self, bucket: &str, key: &str, out: &Path) -> Result<u64> {
        self.req("GET", bucket, key, &[], Body::Empty, &[], Some(out)).await?.check(&format!("get s3://{bucket}/{key}"))?;
        Ok(std::fs::metadata(out)?.len())
    }

    /// (key, size) of the objects under `prefix`, in key order.
    pub async fn list(&self, bucket: &str, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2".to_string()), ("prefix", prefix.to_string())];
            if let Some(t) = &token {
                q.push(("continuation-token", t.clone()));
            }
            let a = self.req("GET", bucket, "", &q, Body::Empty, &[], None).await?.check(&format!("list s3://{bucket}/{prefix}"))?;
            let x = String::from_utf8_lossy(&a.body).into_owned();
            let mut rest = x.as_str();
            while let Some(i) = rest.find("<Contents>") {
                let j = rest[i..].find("</Contents>").map_or(rest.len(), |j| i + j);
                let c = &rest[i..j];
                if let Some(k) = tag(c, "Key") {
                    out.push((k, tag(c, "Size").and_then(|s| s.parse().ok()).unwrap_or(0)));
                }
                rest = &rest[j..];
            }
            if tag(&x, "IsTruncated").as_deref() == Some("true") {
                token = tag(&x, "NextContinuationToken");
                if token.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        out.sort();
        Ok(out)
    }

    pub async fn delete(&self, bucket: &str, key: &str) -> Result<()> {
        self.req("DELETE", bucket, key, &[], Body::Empty, &[], None).await?.check(&format!("delete s3://{bucket}/{key}"))?;
        Ok(())
    }
}

async fn read_answer(s: &mut Box<dyn Io>, to_file: Option<&Path>) -> Result<Answer> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = vec![0u8; 64 << 10];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 << 10 {
            return Err(ioe("an answer header over 64 KiB"));
        }
        let n = s.read(&mut tmp).await?;
        if n == 0 {
            return Err(ioe("the connection closed before an answer"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut rest = buf[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let code: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or_else(|| ioe("a bad answer line"))?;
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let h = |n: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
    let clen: Option<u64> = h("content-length").and_then(|v| v.parse().ok());
    let chunked = h("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    // a successful download goes to the file (with its length checked); anything else is read into memory
    if let (Some(p), true, Some(len), false) = (to_file, (200..300).contains(&code), clen, chunked) {
        let mut f = tokio::fs::File::create(p).await?;
        let mut got = rest.len() as u64;
        f.write_all(&rest).await?;
        while got < len {
            let n = s.read(&mut tmp).await?;
            if n == 0 {
                return Err(ioe(format!("the download ended after {got} of {len} bytes")));
            }
            f.write_all(&tmp[..n]).await?;
            got += n as u64;
        }
        f.sync_all().await?;
        return Ok(Answer { code, headers, body: Vec::new() });
    }
    if to_file.is_some() && (200..300).contains(&code) {
        return Err(ioe("a download without a Content-Length"));
    }
    match (clen, chunked) {
        (Some(len), false) => {
            while (rest.len() as u64) < len {
                let n = s.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                rest.extend_from_slice(&tmp[..n]);
            }
            rest.truncate(len as usize);
        }
        _ => {
            // to the end of the connection (Connection: close), then undo chunking
            loop {
                match s.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => rest.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e),
                }
            }
            if chunked {
                rest = unchunk(&rest)?;
            }
        }
    }
    Ok(Answer { code, headers, body: rest })
}

fn unchunk(b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let j = b[i..].windows(2).position(|w| w == b"\r\n").ok_or_else(|| ioe("a bad chunk"))? + i;
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[i..j]).split(';').next().unwrap_or("").trim(), 16).map_err(ioe)?;
        if n == 0 {
            return Ok(out);
        }
        let s = j + 2;
        out.extend_from_slice(b.get(s..s + n).ok_or_else(|| ioe("a short chunk"))?);
        i = s + n + 2;
    }
}

// ------------------------------------------------------------------------------------------------ backup, restore

fn stamp(ms: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(ms / 1000).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!("{:04}{:02}{:02}T{:02}{:02}{:02}Z", t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second())
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub struct Done {
    pub url: String,
    pub bytes: u64,
    pub index: u64,
    pub removed: usize,
}

const SUFFIX: &str = ".kbk.age";

/// The UTC date of a backup object name `<YYYYMMDD>T<HHMMSS>Z-<applied index>.kbk.age` (a key or a file name).
fn backup_date(key: &str) -> Option<time::Date> {
    let name = key.rsplit('/').next()?.strip_suffix(SUFFIX)?;
    let (when, index) = name.split_once('-')?;
    let b = when.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' || !b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit) {
        return None;
    }
    if index.is_empty() || !index.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| when[r].parse::<u32>().ok();
    let (hh, mm, ss) = (n(9..11)?, n(11..13)?, n(13..15)?);
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let month = time::Month::try_from(n(4..6)? as u8).ok()?;
    time::Date::from_calendar_date(n(0..4)? as i32, month, n(6..8)? as u8).ok()
}

/// What retention does with the backup objects of one cluster.
#[derive(Debug, Default, PartialEq)]
pub struct Retain {
    /// Kept, newest first.
    pub keep: Vec<String>,
    /// To delete, newest first.
    pub delete: Vec<String>,
    /// Names that do not parse as a backup: never deleted (left for a person to look at).
    pub unparsed: Vec<String>,
}

/// Retention over the backup objects `keys` of one cluster: an object is kept when any rule keeps it — `keep` (the
/// newest N, any age), `daily` (the newest of each of the last N UTC days that have a backup) or `weekly` (the same
/// per ISO week, so a week that spans New Year is one week). Days and weeks count those with a backup, not the
/// calendar back from today: when backups stop, nothing more ages out. The newest object is always kept; names that
/// do not parse are never deleted. With `daily` and `weekly` 0 this is "the newest `keep`".
pub fn retain(keys: &[String], keep: usize, daily: usize, weekly: usize) -> Retain {
    let mut r = Retain::default();
    let mut dated: Vec<(String, time::Date)> = Vec::new();
    for k in keys {
        match backup_date(k) {
            Some(d) => dated.push((k.clone(), d)),
            None => r.unparsed.push(k.clone()),
        }
    }
    // the names start with the UTC time, then the applied index (zero-padded): the greatest name is the newest
    dated.sort_by(|a, b| b.0.rsplit('/').next().cmp(&a.0.rsplit('/').next()).then_with(|| b.0.cmp(&a.0)));
    dated.dedup_by(|a, b| a.0 == b.0);
    let (mut days, mut weeks) = (Vec::<time::Date>::new(), Vec::<(i32, u8)>::new());
    for (i, (k, d)) in dated.into_iter().enumerate() {
        let mut kept = i < keep.max(1);
        if days.len() < daily && days.last() != Some(&d) {
            days.push(d);
            kept = true;
        }
        let (y, w, _) = d.to_iso_week_date();
        if weeks.len() < weekly && weeks.last() != Some(&(y, w)) {
            weeks.push((y, w));
            kept = true;
        }
        if kept {
            r.keep.push(k);
        } else {
            r.delete.push(k);
        }
    }
    r
}

/// Take a backup of `sm` now: bundle, encrypt, upload, apply retention. Temporary files in `work`.
pub async fn run(sm: crate::sm::StateMachine, work: &Path, c: &BackupConf) -> Result<Done> {
    let s3 = S3::new(&c.s3)?;
    std::fs::create_dir_all(work)?;
    for e in std::fs::read_dir(work)? {
        let _ = std::fs::remove_file(e?.path());
    }
    let plain = work.join("bundle.kbk");
    let sealed = work.join(format!("bundle{SUFFIX}"));
    let r = async {
        let p = plain.clone();
        let meta = tokio::task::spawn_blocking(move || sm.backup(&p)).await.map_err(ioe)??;
        let (p, s, rc) = (plain.clone(), sealed.clone(), c.recipients.clone());
        tokio::task::spawn_blocking(move || {
            let r = encrypt(&p, &s, &rc);
            let _ = std::fs::remove_file(&p);
            r
        })
        .await
        .map_err(ioe)??;
        let index = meta.last_applied.map_or(0, |l| l.index);
        let dir = format!("{}{}/", c.to.prefix(), meta.cluster_id);
        let key = format!("{dir}{}-{index:012}{SUFFIX}", stamp(now_ms()));
        let bytes = s3.put(&c.to.bucket, &key, &sealed).await?;
        let mut removed = 0;
        let all: Vec<String> = s3.list(&c.to.bucket, &dir).await?.into_iter().map(|(k, _)| k).filter(|k| k.ends_with(SUFFIX) && !k[dir.len()..].contains('/')).collect();
        let plan = retain(&all, c.keep, c.keep_daily, c.keep_weekly);
        for k in &plan.unparsed {
            eprintln!("kurwa backup: s3://{}/{k}: not a backup name (<UTC time>-<applied index>{SUFFIX}), left alone", c.to.bucket);
        }
        for k in &plan.delete {
            if *k != key {
                s3.delete(&c.to.bucket, k).await?;
                removed += 1;
            }
        }
        Ok(Done { url: format!("s3://{}/{key}", c.to.bucket), bytes, index, removed })
    }
    .await;
    let _ = std::fs::remove_file(&plain);
    let _ = std::fs::remove_file(&sealed);
    r
}

/// The newest backup object under `url` (or `url` itself when it names one).
pub async fn newest(s3: &S3, url: &S3Url) -> Result<String> {
    if url.key.ends_with(SUFFIX) {
        return Ok(url.key.clone());
    }
    let all = s3.list(&url.bucket, &url.prefix()).await?;
    // names start with the UTC time: the newest has the greatest file name, under any cluster id
    all.into_iter()
        .map(|(k, _)| k)
        .filter(|k| k.ends_with(SUFFIX))
        .max_by(|a, b| a.rsplit('/').next().cmp(&b.rsplit('/').next()))
        .ok_or_else(|| ioe(format!("no backup ({SUFFIX}) under {url}")))
}

/// Download and decrypt the backup at `url` (an object or the newest under a prefix) to the bundle `out`.
pub async fn fetch(url: &str, s3c: &S3Conf, identity: &Path, out: &Path) -> Result<String> {
    let u = S3Url::parse(url)?;
    let s3 = S3::new(s3c)?;
    let key = newest(&s3, &u).await?;
    let sealed = out.with_extension("age.tmp");
    let r = async {
        s3.get(&u.bucket, &key, &sealed).await?;
        let (s, o, i) = (sealed.clone(), out.to_path_buf(), identity.to_path_buf());
        tokio::task::spawn_blocking(move || decrypt(&s, &o, &i)).await.map_err(ioe)?
    }
    .await;
    let _ = std::fs::remove_file(&sealed);
    r.map(|_| format!("s3://{}/{key}", u.bucket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_encoding() {
        let u = S3Url::parse("s3://my-bucket/a/b").unwrap();
        assert_eq!((u.bucket.as_str(), u.key.as_str(), u.prefix().as_str()), ("my-bucket", "a/b", "a/b/"));
        assert_eq!(S3Url::parse("s3://bkt").unwrap().prefix(), "");
        assert!(S3Url::parse("s3://b/x").is_err(), "a bucket name has 3 characters at least");
        assert!(S3Url::parse("https://b/x").is_err());
        assert!(S3Url::parse("s3://Bad_Bucket/x").is_err());
        assert_eq!(enc("a b/c~d+e", true), "a%20b/c~d%2Be");
        assert_eq!(enc("a/b", false), "a%2Fb");
        assert_eq!(unchunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(), b"abcde");
        assert_eq!(stamp(0), "19700101T000000Z");
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|n| format!("dop/c1/{n}{SUFFIX}")).collect()
    }

    fn short(v: &[String]) -> Vec<&str> {
        v.iter().map(|k| k.rsplit('/').next().unwrap().strip_suffix(SUFFIX).unwrap_or(k)).collect()
    }

    #[test]
    fn backup_names_parse() {
        assert_eq!(backup_date("p/c/20261231T235959Z-000000000042.kbk.age"), time::Date::from_calendar_date(2026, time::Month::December, 31).ok());
        assert_eq!(backup_date("20270101T000000Z-1.kbk.age"), time::Date::from_calendar_date(2027, time::Month::January, 1).ok());
        for bad in ["p/c/notes.kbk.age", "p/c/20261231T235959Z.kbk.age", "p/c/20261231T235959Z-.kbk.age", "p/c/20261231T235959Z-12x.kbk.age", "p/c/20261332T000000Z-1.kbk.age", "p/c/20260230T000000Z-1.kbk.age", "p/c/20261231T245959Z-1.kbk.age", "p/c/2026123T235959Z-1.kbk.age", "p/c/20261231T235959Z-1.kbk"] {
            assert_eq!(backup_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn retention_newest_only_as_before() {
        // hourly backups in S3's (ascending) order; daily/weekly off: the newest `keep`, like the old rule
        let all: Vec<String> = (0..30).map(|i| format!("dop/c1/20261226T{:02}0000Z-{:012}{SUFFIX}", i % 24, i)).collect();
        let all: Vec<String> = all.into_iter().enumerate().map(|(i, k)| if i >= 24 { k.replace("20261226", "20261227") } else { k }).collect();
        let r = retain(&all, 5, 0, 0);
        assert_eq!(r.keep, all[25..].iter().rev().cloned().collect::<Vec<_>>());
        assert_eq!(r.delete.len(), 25);
        assert!(r.unparsed.is_empty());
        // keep 0 still keeps the newest
        let r = retain(&all, 0, 0, 0);
        assert_eq!(r.keep, vec![all[29].clone()]);
        assert!(retain(&[], 3, 7, 4).keep.is_empty());
    }

    #[test]
    fn retention_daily() {
        let all = names(&[
            "20261220T010000Z-000000000001",
            "20261220T230000Z-000000000002",
            "20261222T050000Z-000000000003", // no backup on the 21st
            "20261223T100000Z-000000000004",
            "20261223T110000Z-000000000005",
            "20261224T000000Z-000000000006",
            "20261224T120000Z-000000000007",
            "20261224T235959Z-000000000008",
        ]);
        let r = retain(&all, 1, 3, 0);
        // the newest of the last three days with a backup: 24th, 23rd, 22nd
        assert_eq!(short(&r.keep), ["20261224T235959Z-000000000008", "20261223T110000Z-000000000005", "20261222T050000Z-000000000003"]);
        assert_eq!(r.delete.len(), 5);
        // more days asked than there are: one per day, the newest of each
        let r = retain(&all, 1, 10, 0);
        assert_eq!(short(&r.keep), ["20261224T235959Z-000000000008", "20261223T110000Z-000000000005", "20261222T050000Z-000000000003", "20261220T230000Z-000000000002"]);
        // keep 3 + daily 2: union (8, 7, 6 by keep; 5 by daily)
        let r = retain(&all, 3, 2, 0);
        assert_eq!(short(&r.keep), ["20261224T235959Z-000000000008", "20261224T120000Z-000000000007", "20261224T000000Z-000000000006", "20261223T110000Z-000000000005"]);
    }

    #[test]
    fn retention_weekly_across_new_year() {
        // ISO weeks: Mon 2026-12-28 .. Sun 2027-01-03 is 2026-W53; Mon 2027-01-04 starts 2027-W01
        let all = names(&[
            "20261214T120000Z-000000000001", // 2026-W51
            "20261220T120000Z-000000000002", // 2026-W51 (Sunday)
            "20261221T120000Z-000000000003", // 2026-W52
            "20261228T120000Z-000000000004", // 2026-W53
            "20261231T120000Z-000000000005", // 2026-W53
            "20270102T120000Z-000000000006", // 2026-W53 (another calendar year, same week)
            "20270104T080000Z-000000000007", // 2027-W01
            "20270105T080000Z-000000000008", // 2027-W01
        ]);
        let r = retain(&all, 1, 0, 3);
        assert_eq!(short(&r.keep), ["20270105T080000Z-000000000008", "20270102T120000Z-000000000006", "20261221T120000Z-000000000003"]);
        let r = retain(&all, 1, 0, 4);
        assert_eq!(short(&r.keep), ["20270105T080000Z-000000000008", "20270102T120000Z-000000000006", "20261221T120000Z-000000000003", "20261220T120000Z-000000000002"]);
        assert_eq!(short(&r.delete), ["20270104T080000Z-000000000007", "20261231T120000Z-000000000005", "20261228T120000Z-000000000004", "20261214T120000Z-000000000001"]);
        // daily and weekly together: 24 + 7 + 4 as in a production setting keeps everything here
        assert!(retain(&all, 24, 7, 4).delete.is_empty());
        // daily 2 + weekly 2: days 01-05, 01-04; weeks W01 (01-05), W53 (01-02)
        let r = retain(&all, 1, 2, 2);
        assert_eq!(short(&r.keep), ["20270105T080000Z-000000000008", "20270104T080000Z-000000000007", "20270102T120000Z-000000000006"]);
    }

    #[test]
    fn retention_leaves_unparsable_names_and_keeps_the_newest() {
        let mut all = names(&["20261224T000000Z-000000000001", "20261225T000000Z-000000000002", "20261226T000000Z-000000000003"]);
        all.insert(1, format!("dop/c1/manual-copy{SUFFIX}"));
        all.push(format!("dop/c1/20261399T000000Z-000000000009{SUFFIX}"));
        let r = retain(&all, 1, 0, 0);
        assert_eq!(short(&r.keep), ["20261226T000000Z-000000000003"]);
        assert_eq!(short(&r.delete), ["20261225T000000Z-000000000002", "20261224T000000Z-000000000001"]);
        assert_eq!(short(&r.unparsed), ["manual-copy", "20261399T000000Z-000000000009"]);
        // the list order does not matter (S3 sorts, other stores may not); duplicates count once
        let mut shuffled = all.clone();
        shuffled.reverse();
        shuffled.push(all[0].clone());
        let r2 = retain(&shuffled, 1, 0, 0);
        assert_eq!(r2.keep, r.keep);
        assert_eq!(r2.delete, r.delete);
        // same second, a later applied index is newer
        let tie = names(&["20261226T000000Z-000000000010", "20261226T000000Z-000000000011"]);
        assert_eq!(short(&retain(&tie, 1, 0, 0).keep), ["20261226T000000Z-000000000011"]);
    }

    #[test]
    fn sigv4_signing_key() {
        // the AWS documentation's example signing key (sigv4 "deriving the signing key")
        let k = hmac(&hmac(&hmac(&hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20120215"), b"us-east-1"), b"iam"), b"aws4_request");
        assert_eq!(hex(&k), "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d");
    }

    #[test]
    fn age_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let id = age::x25519::Identity::generate();
        use age::secrecy::ExposeSecret;
        std::fs::write(d.path().join("id"), format!("# test\n{}\n", id.to_string().expose_secret())).unwrap();
        std::fs::write(d.path().join("rc"), format!("{}\n", id.to_public())).unwrap();
        let plain: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
        std::fs::write(d.path().join("p"), &plain).unwrap();
        encrypt(&d.path().join("p"), &d.path().join("e"), &d.path().join("rc")).unwrap();
        let e = std::fs::read(d.path().join("e")).unwrap();
        assert!(e.starts_with(b"age-encryption.org/v1"));
        assert!(!e.windows(16).any(|w| w == &plain[4000..4016]), "encrypted");
        decrypt(&d.path().join("e"), &d.path().join("o"), &d.path().join("id")).unwrap();
        assert_eq!(std::fs::read(d.path().join("o")).unwrap(), plain);
        let other = age::x25519::Identity::generate();
        std::fs::write(d.path().join("id2"), format!("{}\n", other.to_string().expose_secret())).unwrap();
        assert!(decrypt(&d.path().join("e"), &d.path().join("o2"), &d.path().join("id2")).is_err(), "another key cannot read it");
    }
}
