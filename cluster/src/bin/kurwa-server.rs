//! `kurwa-server`: one replica of a KurwaDB cluster (ADR 0016), and the operations on replicas.
//!
//! ```text
//! kurwa-server [serve] --id 0 --dir /data --peers a:7701,b:7701,c:7701 [--advertise a:7701] [--voters 3]
//!              [--bootstrap] [--init-from DIR|BUNDLE] [--client 0.0.0.0:7700] [--peer 0.0.0.0:7701]
//!              [--http 0.0.0.0:7702] [--read linearizable|lease|stale:MS] [--model DIR] [--lease-reads]
//!              [--heartbeat-ms 250] [--election-ms 1000-2000] [--snapshot-every 10000] [--snapshot-bytes 33554432]
//!              [--compact-log-bytes 16777216] [--compact-cold-bytes 4194304]
//!              [--tls-dir DIR [--tls-clients NAME,..] [--tls-peers NAME,..] [--tls-reload-s 30]]
//!              [--client-tokens FILE] [--checkpoint-keys FILE] [--auto-enable-version] [--feed-acl FILE]
//!              [--backup-to s3://BUCKET/PREFIX --backup-recipients FILE [--backup-every-s 3600] [--backup-keep 48]
//!              [--backup-keep-daily 0] [--backup-keep-weekly 0]]
//!              [--backup-endpoint URL] [--backup-region R] [--backup-path-style] [--backup-ca FILE]
//!              [--backup-part-mb 256] [--age-identity FILE]   (--init-from s3://… restores the newest backup)
//!
//! kurwa-server certs --release NAME --names DNS,.. [--clients NAME,..] [--namespace NS | --out DIR]
//!              [--days 90] [--renew-days 30] [--ca-days 3650] [--ca-renew-days 365] [--promote-after-s 86400]
//!
//! kurwa-server cluster init --from <embedded dir | backup bundle> --dir <empty replica dir>
//! kurwa-server cluster restore --from <backup bundle> --dir <empty replica dir>
//! kurwa-server cluster init --from-backup s3://BUCKET/PREFIX[/OBJECT] --age-identity FILE --dir <empty dir>
//!              [--backup-endpoint URL --backup-region R --backup-path-style --backup-ca FILE]
//! kurwa-server cluster export --dir <stopped replica dir> --id N --out <bundle>
//! kurwa-server cluster force-new --from <stopped replica dir> --id N --dir <empty replica dir>
//!
//! kurwa-server status | ready | prestop | snapshot | transfer-leader [N] | backup NAME | backup now | enable-version N
//! kurwa-server backup keygen          (an age identity for restores; its recipient line for --backup-recipients)
//! kurwa-server backup-mark (--ok | --failed [--error TEXT]) --target TEXT [--at SECONDS|MS] [--bytes N] [--index N]
//!              (a backup taken outside the cluster's schedule, recorded as its last backup: clusterStatus.lastBackup)
//! kurwa-server member add N HOST:7701 | member promote N | member remove N
//! kurwa-server admin [GET|POST] /path?query          (all of these: --to host:7702[,host:7702...])
//! ```
//! `--id ordinal`: the id is the number at the end of the host name (a StatefulSet pod `kurwa-2` is 2); the peer
//! list may hold `{i}` (`kurwa-{i}.kurwa-peers:7701` with `--replicas 3`). Ordinal 0 bootstraps by default.
//! Every flag also reads from the environment: `--snapshot-every` is `KURWA_SNAPSHOT_EVERY`. `KURWA_ADMIN_TOKEN`
//! (environment only): the admin calls on the HTTP port need `authorization: Bearer <token>`.
//!
//! `--tls-dir`: mutual TLS on the client and peer ports with `ca.crt`, `tls.crt`, `tls.key` from the directory (a
//! Kubernetes TLS Secret, cert-manager's or `certs`'), read again when they change; `--tls-clients` / `--tls-peers`:
//! the certificate names (`*` wildcards) let in on each port (default: any certificate the CA signed).
//! `--client-tokens FILE`: `name token` lines; a client connection must call `auth` with one of them first.
//! `--checkpoint-keys FILE`: `keyId base64-key` lines, the same on every replica: the keys of signed chain
//! checkpoints (cluster/src/ckeys.rs). `--auto-enable-version`: the leader enables a new command version once every
//! voter applies it (instead of `enable-version N`). `--feed-acl FILE`: `principal prefix,prefix` lines, what each
//! connection may read from the change feed (`changes`; cluster/src/feed.rs).
//! `--backup-to`: one follower takes a consistent backup every `--backup-every-s`, encrypts it with age for the
//! recipients (`age1…` lines) and uploads it to S3-compatible storage, keeping the newest `--backup-keep` plus the
//! newest of each of the last `--backup-keep-daily` UTC days and `--backup-keep-weekly` ISO weeks (cluster/src/backup.rs; credentials `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` from the environment).
//! `--from-backup` / `--init-from s3://…` restore the newest one under the prefix (or the object named).
//! `certs`: make and renew the CA and the certificates as Kubernetes Secrets (in a pod, its service account) or
//! files under `--out DIR` (see cluster/src/certs.rs).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use kurwa_cluster::server::{Config, Srv};
use kurwa_cluster::{ops, ReadMode, Tuning};

fn usage(m: &str) -> ! {
    eprintln!("kurwa-server: {m}\nsee the header of cluster/src/bin/kurwa-server.rs or cluster/README.md");
    std::process::exit(2)
}

struct Args {
    flags: Vec<(String, Option<String>)>,
    pos: Vec<String>,
}

impl Args {
    fn parse() -> Args {
        let mut flags = Vec::new();
        let mut pos = Vec::new();
        let mut it = std::env::args().skip(1).peekable();
        while let Some(a) = it.next() {
            if a == "-h" || a == "--help" {
                usage("usage");
            }
            let Some(k) = a.strip_prefix("--") else {
                pos.push(a);
                continue;
            };
            let (k, v) = match k.split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                None if it.peek().is_some_and(|n| !n.starts_with("--")) && !BARE.contains(&k) => (k.to_string(), it.next()),
                None => (k.to_string(), None),
            };
            flags.push((k, v));
        }
        Args { flags, pos }
    }
    fn get(&self, k: &str) -> Option<String> {
        self.flags.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone().unwrap_or_else(|| "true".into())).or_else(|| std::env::var(format!("KURWA_{}", k.to_uppercase().replace('-', "_"))).ok())
    }
    fn flag(&self, k: &str) -> bool {
        self.get(k).is_some_and(|v| v != "false" && v != "0")
    }
    fn num(&self, k: &str, d: u64) -> u64 {
        self.get(k).map(|v| v.parse::<u64>().unwrap_or_else(|_| usage(&format!("--{k}: a number")))).unwrap_or(d)
    }
    fn path(&self, k: &str) -> PathBuf {
        PathBuf::from(self.get(k).unwrap_or_else(|| usage(&format!("--{k}"))))
    }
}

/// Flags that take no value.
const BARE: [&str; 7] = ["lease-reads", "bootstrap", "json", "auto-enable-version", "backup-path-style", "ok", "failed"];

/// A query value with everything but unreserved characters escaped.
fn pct(v: &str) -> String {
    v.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The object storage flags (backups and restores).
fn s3_conf(a: &Args) -> kurwa_cluster::backup::S3Conf {
    let d = kurwa_cluster::backup::S3Conf::default();
    kurwa_cluster::backup::S3Conf {
        endpoint: a.get("backup-endpoint").unwrap_or_default(),
        region: a.get("backup-region").filter(|r| !r.is_empty()).unwrap_or(d.region),
        path_style: a.flag("backup-path-style"),
        ca: a.get("backup-ca").filter(|c| !c.is_empty()).map(PathBuf::from),
        part_bytes: a.num("backup-part-mb", d.part_bytes >> 20) << 20,
    }
}

fn backup_conf(a: &Args) -> Option<kurwa_cluster::backup::BackupConf> {
    let to = a.get("backup-to").filter(|t| !t.is_empty())?;
    Some(kurwa_cluster::backup::BackupConf {
        to: kurwa_cluster::backup::S3Url::parse(&to).unwrap_or_else(|e| usage(&format!("--backup-to: {e}"))),
        s3: s3_conf(a),
        recipients: a.get("backup-recipients").filter(|r| !r.is_empty()).map(PathBuf::from).unwrap_or_else(|| usage("--backup-to needs --backup-recipients FILE (age public keys): backups are always encrypted")),
        every: Duration::from_secs(a.num("backup-every-s", 3600).max(60)),
        keep: a.num("backup-keep", 48).max(1) as usize,
        keep_daily: a.num("backup-keep-daily", 0) as usize,
        keep_weekly: a.num("backup-keep-weekly", 0) as usize,
    })
}

/// One HTTP call to the admin port of a replica; on 421 (not the leader) the next address of `--to` is tried.
fn admin(a: &Args, method: &str, path: &str) -> i32 {
    let to = a.get("to").unwrap_or_else(|| "127.0.0.1:7702".into());
    let token = std::env::var("KURWA_ADMIN_TOKEN").ok().filter(|t| !t.is_empty());
    let mut last = (1, String::new());
    for addr in to.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        let r = (|| -> std::io::Result<(u16, String)> {
            let sa = std::net::ToSocketAddrs::to_socket_addrs(addr)?.next().ok_or_else(|| std::io::Error::other("no address"))?;
            let mut s = std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(3))?;
            s.set_read_timeout(Some(Duration::from_secs(330)))?;
            let auth = token.as_ref().map(|t| format!("authorization: Bearer {t}\r\n")).unwrap_or_default();
            write!(s, "{method} {path} HTTP/1.1\r\nhost: {addr}\r\n{auth}content-length: 0\r\n\r\n")?;
            let mut b = String::new();
            s.read_to_string(&mut b)?;
            let code = b.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
            Ok((code, b.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default()))
        })();
        match r {
            Ok((200, body)) => {
                print!("{body}");
                return 0;
            }
            Ok((421, body)) => last = (3, format!("{addr}: {body}")),
            Ok((code, body)) => {
                eprint!("{addr}: {code} {body}");
                return if code == 503 { 3 } else { 1 };
            }
            Err(e) => last = (3, format!("{addr}: {e}\n")),
        }
    }
    eprint!("{}", last.1);
    last.0
}

fn list(v: Option<String>) -> Vec<String> {
    v.unwrap_or_default().split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

fn certs_cmd(a: &Args) -> i32 {
    use kurwa_cluster::certs;
    let release = a.get("release").unwrap_or_else(|| usage("certs --release NAME"));
    let names = list(a.get("names"));
    if names.is_empty() {
        usage("certs --names: the DNS names of the replicas' certificate");
    }
    let days = |k: &str, d: u64| a.num(k, d) as i64;
    let plan = certs::Plan {
        release: release.clone(),
        server_names: names,
        clients: list(a.get("clients")),
        days: days("days", 90),
        renew_days: days("renew-days", 30),
        ca_days: days("ca-days", 3650),
        ca_renew_days: days("ca-renew-days", 365),
        promote_after: days("promote-after-s", 86400),
        labels: serde_json::json!({"app.kubernetes.io/name": "kurwa-cluster", "app.kubernetes.io/instance": a.get("instance").unwrap_or(release), "app.kubernetes.io/managed-by": "kurwa-server-certs"}),
    };
    let r = rt().block_on(async {
        let sink = match a.get("out") {
            Some(d) => certs::Sink::Dir(PathBuf::from(d)),
            None => certs::Sink::Kube(certs::Kube::in_cluster(a.get("namespace"))?),
        };
        certs::run(&sink, &plan).await
    });
    match r {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("kurwa-server certs: {e}");
            1
        }
    }
}

/// glibc gives a thread that allocates under contention a heap (arena) of its own, up to 8 per core, and keeps the
/// freed memory of each: the blocking threads of snapshot builds and installs then hold memory the process no
/// longer uses. Two arenas, unless MALLOC_ARENA_MAX says otherwise.
fn limit_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // Safety: mallopt only sets an allocator parameter; called before the runtime's threads start.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().expect("a runtime")
}

fn cluster_cmd(a: &Args) -> i32 {
    let r: std::io::Result<String> = match a.pos.get(1).map(String::as_str) {
        Some("init") | Some("restore") if a.get("from-backup").is_some() => {
            let url = a.get("from-backup").unwrap_or_default();
            let dir = a.path("dir");
            let id = a.path("age-identity");
            if ops::replica_in_use(&dir).unwrap_or(true) {
                usage(&format!("{}: not an empty replica directory", dir.display()));
            }
            std::fs::create_dir_all(dir.join("raft")).ok();
            let bundle = dir.join("raft").join("incoming-restore.kbk");
            let r = rt().block_on(kurwa_cluster::backup::fetch(&url, &s3_conf(a), &id, &bundle)).and_then(|got| {
                let i = ops::init(&bundle, &dir);
                let _ = std::fs::remove_file(&bundle);
                i.map(|i| format!("new cluster {} in {} from {got}: {} records, {} chains, base {} bytes\nstart this replica first (ordinal 0, --bootstrap); the others join it\n", i.cluster_id, dir.display(), i.docs, i.chains, i.bytes))
            });
            let _ = std::fs::remove_file(&bundle);
            r
        }
        Some("init") | Some("restore") => {
            let from = a.path("from");
            if a.pos[1] == "restore" && !from.is_file() {
                usage("restore --from: a backup bundle (a file)");
            }
            ops::init(&from, &a.path("dir")).map(|i| format!("new cluster {} in {}: {} records, {} chains, base {} bytes\nstart this replica first (ordinal 0, --bootstrap); the others join it\n", i.cluster_id, a.path("dir").display(), i.docs, i.chains, i.bytes))
        }
        Some("export") => {
            let id = a.get("id").and_then(|x| x.parse().ok()).unwrap_or_else(|| usage("--id N: the replica's id"));
            rt().block_on(ops::export(&a.path("dir"), id, &a.path("out"))).map(|m| format!("bundle {} at applied index {:?} of cluster {}\n", a.path("out").display(), m.last_applied.map(|l| l.index), m.cluster_id))
        }
        Some("force-new") => {
            let id = a.get("id").and_then(|x| x.parse().ok()).unwrap_or_else(|| usage("--id N: the replica's id"));
            rt().block_on(ops::force_new(&a.path("from"), id, &a.path("dir"))).map(|(m, i)| {
                format!("new cluster {} in {} from the state of replica {id} at applied index {:?} (cluster {}); entries committed after it are not in it\n", i.cluster_id, a.path("dir").display(), m.last_applied.map(|l| l.index), m.cluster_id)
            })
        }
        _ => usage("cluster init | restore | export | force-new"),
    };
    match r {
        Ok(s) => {
            print!("{s}");
            0
        }
        Err(e) => {
            eprintln!("kurwa-server: {e}");
            1
        }
    }
}

fn main() {
    let a = Args::parse();
    let p = |i: usize| a.pos.get(i).cloned().unwrap_or_else(|| usage("an argument is missing"));
    let code = match a.pos.first().map(String::as_str) {
        None | Some("serve") => {
            serve(&a);
            0
        }
        Some("cluster") => cluster_cmd(&a),
        Some("certs") => certs_cmd(&a),
        Some("status") => admin(&a, "GET", "/status"),
        Some("ready") => admin(&a, "GET", "/ready"),
        Some("prestop") => admin(&a, "POST", "/prestop"),
        Some("snapshot") => admin(&a, "POST", "/snapshot"),
        Some("transfer-leader") => admin(&a, "POST", &a.pos.get(1).map(|n| format!("/transfer-leader?to={n}")).unwrap_or_else(|| "/transfer-leader".into())),
        Some("backup") if p(1) == "now" => admin(&a, "POST", "/backup-now"),
        // an age key pair for the backups: the identity (secret) on stdout, the recipient in a comment line
        Some("backup") if p(1) == "keygen" => {
            use age::secrecy::ExposeSecret;
            let id = age::x25519::Identity::generate();
            println!("# recipient (for --backup-recipients): {}\n{}", id.to_public(), id.to_string().expose_secret());
            0
        }
        Some("backup") => admin(&a, "POST", &format!("/backup?name={}", p(1))),
        Some("enable-version") => admin(&a, "POST", &format!("/enable-version?v={}", p(1))),
        Some("backup-mark") => {
            let ok = match (a.flag("ok"), a.flag("failed")) {
                (true, false) => "1",
                (false, true) => "0",
                _ => usage("backup-mark: --ok or --failed"),
            };
            let target = a.get("target").filter(|t| !t.is_empty()).unwrap_or_else(|| usage("backup-mark --target TEXT: where the backup went"));
            let mut q = format!("/backup-mark?ok={ok}&target={}", pct(&target));
            for k in ["at", "bytes", "index"] {
                if let Some(v) = a.get(k) {
                    if v.parse::<u64>().is_err() {
                        usage(&format!("backup-mark --{k}: a whole number"));
                    }
                    q.push_str(&format!("&{k}={v}"));
                }
            }
            if let Some(e) = a.get("error") {
                q.push_str(&format!("&error={}", pct(&e)));
            }
            admin(&a, "POST", &q)
        }
        Some("member") => match a.pos.get(1).map(String::as_str) {
            Some("add") => admin(&a, "POST", &format!("/add-learner?id={}&addr={}", p(2), p(3))),
            Some("promote") => admin(&a, "POST", &format!("/promote?id={}", p(2))),
            Some("remove") => admin(&a, "POST", &format!("/remove?id={}", p(2))),
            _ => usage("member add N HOST:PORT | promote N | remove N"),
        },
        Some("admin") => match a.pos.len() {
            2 => admin(&a, "GET", &p(1)),
            _ => admin(&a, &p(1), &p(2)),
        },
        Some(x) => usage(&format!("unknown command {x}")),
    };
    std::process::exit(code);
}

fn serve(a: &Args) {
    let get = |k: &str| a.get(k);
    let flag = |k: &str| a.flag(k);
    let num = |k: &str, d: u64| a.num(k, d);
    let id = match get("id").as_deref() {
        None => usage("--id N or --id ordinal"),
        Some("ordinal") => {
            let h = std::env::var("HOSTNAME").ok().or_else(|| std::fs::read_to_string("/etc/hostname").ok()).unwrap_or_default();
            let h = h.trim();
            h.rsplit('-').next().and_then(|x| x.parse().ok()).unwrap_or_else(|| usage(&format!("host name {h} does not end in -<ordinal>")))
        }
        Some(x) => x.parse::<u64>().unwrap_or_else(|_| usage("--id: a number")),
    };
    let replicas = num("replicas", 0);
    let mut peers: Vec<String> = get("peers").unwrap_or_default().split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect();
    if peers.len() == 1 && peers[0].contains("{i}") {
        if replicas == 0 {
            usage("a peer pattern with {i} needs --replicas");
        }
        let p = peers.remove(0);
        peers = (0..replicas).map(|i| p.replace("{i}", &i.to_string())).collect();
    }
    let advertise = get("advertise").or_else(|| peers.get(id as usize).cloned()).unwrap_or_else(|| usage("--advertise host:port (or --peers in ordinal order)"));
    if !peers.contains(&advertise) {
        peers.push(advertise.clone());
    }
    let read_default = match get("read").as_deref().unwrap_or("linearizable") {
        "linearizable" => ReadMode::Linearizable,
        "lease" => ReadMode::Lease,
        x if x.starts_with("stale") => ReadMode::Stale(x.split_once(':').and_then(|(_, m)| m.parse().ok()).unwrap_or(500)),
        x => usage(&format!("--read {x}: linearizable, lease or stale:MS")),
    };
    let mut tuning = Tuning::default();
    tuning.heartbeat_ms = num("heartbeat-ms", tuning.heartbeat_ms);
    if let Some(e) = get("election-ms") {
        let (a, b) = e.split_once('-').unwrap_or_else(|| usage("--election-ms MIN-MAX"));
        tuning.election_min_ms = a.parse().unwrap_or_else(|_| usage("--election-ms MIN-MAX"));
        tuning.election_max_ms = b.parse().unwrap_or_else(|_| usage("--election-ms MIN-MAX"));
    }
    tuning.snapshot_every = num("snapshot-every", tuning.snapshot_every);
    tuning.snapshot_bytes = num("snapshot-bytes", tuning.snapshot_bytes);
    tuning.keep_after_snapshot = num("keep-after-snapshot", tuning.keep_after_snapshot);
    tuning.compaction.log_bytes = num("compact-log-bytes", tuning.compaction.log_bytes);
    tuning.compaction.cold_bytes = num("compact-cold-bytes", tuning.compaction.cold_bytes);
    tuning.write_timeout = Duration::from_millis(num("write-timeout-ms", tuning.write_timeout.as_millis() as u64));
    tuning.lease_reads = flag("lease-reads");
    if matches!(read_default, ReadMode::Lease) && !tuning.lease_reads {
        usage("--read lease needs --lease-reads (lease reads trust bounded clock drift; off by default, ADR 0016 §5.3)");
    }
    let cfg = Config {
        id,
        dir: PathBuf::from(get("dir").unwrap_or_else(|| usage("--dir"))),
        advertise,
        listen_client: get("client").unwrap_or_else(|| "0.0.0.0:7700".into()),
        listen_peer: get("peer").unwrap_or_else(|| "0.0.0.0:7701".into()),
        listen_http: get("http").unwrap_or_else(|| "0.0.0.0:7702".into()),
        voters: num("voters", if replicas > 0 { replicas } else { peers.len() as u64 }),
        peers,
        bootstrap: get("bootstrap").map(|v| v != "false" && v != "0").unwrap_or(id == 0),
        read_default,
        tuning,
        model: get("model").map(PathBuf::from),
        // from the environment only (a flag would show in the process list)
        admin_token: std::env::var("KURWA_ADMIN_TOKEN").ok().filter(|t| !t.is_empty()),
        init_from: get("init-from").map(PathBuf::from),
        tls: get("tls-dir").filter(|d| !d.is_empty()).map(|d| kurwa_cluster::tls::TlsConf {
            dir: PathBuf::from(d),
            allow_clients: list(get("tls-clients")),
            allow_peers: list(get("tls-peers")),
            reload: Duration::from_secs(num("tls-reload-s", 30).max(1)),
        }),
        client_tokens: get("client-tokens").filter(|d| !d.is_empty()).map(PathBuf::from),
        checkpoint_keys: get("checkpoint-keys").filter(|d| !d.is_empty()).map(PathBuf::from),
        feed_acl: get("feed-acl").filter(|d| !d.is_empty()).map(PathBuf::from),
        auto_enable_version: flag("auto-enable-version"),
        exit_on_fatal: true,
        backup: backup_conf(a),
        restore_s3: s3_conf(a),
        age_identity: get("age-identity").filter(|d| !d.is_empty()).map(PathBuf::from),
    };
    limit_arenas();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(num("threads", 2) as usize).build().expect("a runtime");
    let r = rt.block_on(async move {
        eprintln!("kurwa-server {}: {} (peers {:?}), clients on {}", cfg.id, cfg.dir.display(), cfg.peers, cfg.listen_client);
        let srv = Srv::start(cfg).await?;
        srv.run().await
    });
    if let Err(e) = r {
        eprintln!("kurwa-server: {e}");
        std::process::exit(1);
    }
}
