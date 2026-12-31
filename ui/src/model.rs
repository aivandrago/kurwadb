//! The multilingual model: with it the search also finds by meaning and across languages. It is a table of numbers that
//! runs in this process; nothing is sent anywhere. It is fetched once, only when the person asks, from a fixed revision,
//! and kept only if its checksum is the expected one.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{lock, make_dir, Shared};

pub const NAME: &str = "potion-multilingual-128M";
pub const BASE: &str = "https://huggingface.co/minishlab/potion-multilingual-128M/resolve/73908c3438cf03b6a01bcb9611d62b23d0726f08/";
/// The name kept with each vector: the model and its revision.
const MADE_WITH: &str = "potion-multilingual-128M@73908c34";

#[derive(Clone, Debug)]
pub struct File {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

pub fn files() -> Vec<File> {
    [
        ("tokenizer.json", 18_616_131, "19f1909063da3cfe3bd83a782381f040dccea475f4816de11116444a73e1b6a1"),
        ("model.safetensors", 512_361_560, "14b5eb39cb4ce5666da8ad1f3dc6be4346e9b2d601c073302fa0a31bf7943397"),
    ]
    .map(|(name, size, sha256)| File { name: name.into(), size, sha256: sha256.into() })
    .into()
}

pub fn here(dir: &Path, files: &[File]) -> bool {
    files.iter().all(|f| dir.join(&f.name).exists())
}

/// What a start that was stopped in the middle left behind: "<file>.<process>.part" of a process that is gone.
fn sweep(dir: &Path) {
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        let pid = name.strip_suffix(".part").and_then(|n| n.rsplit('.').next()?.parse::<i32>().ok()).filter(|p| *p > 0);
        // Safety: signal 0 only asks whether the process is there.
        if pid.is_some_and(|p| unsafe { libc::kill(p, 0) } != 0) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// Fetches the files that are not there; `progress` gets the bytes so far and all of them.
pub fn fetch(dir: &Path, base: &str, files: &[File], progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    // the provider kurwa-server uses too; an error only says that it is set already
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let all = files.iter().map(|f| f.size).sum();
    let mut got = 0;
    let mut one = |f: &File| -> Result<(), String> {
        let to = dir.join(&f.name);
        if to.exists() {
            got += f.size;
            return Ok(());
        }
        let part = dir.join(format!("{}.{}.part", f.name, std::process::id()));
        let mut load = || -> Result<(), String> {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_recv_response(Some(Duration::from_secs(60)))
                .timeout_recv_body(Some(Duration::from_secs(6 * 3600)))
                .build()
                .into();
            let r = agent.get(format!("{base}{}", f.name)).call().map_err(|e| e.to_string())?;
            if !r.status().is_success() {
                return Err(format!("the server answered {}", r.status().as_u16()));
            }
            let mut from = r.into_body().into_reader();
            let mut out = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&part).map_err(|e| e.to_string())?;
            let (mut hash, mut n, mut buf) = (Sha256::new(), 0, vec![0; 1 << 16]);
            loop {
                let k = from.read(&mut buf).map_err(|e| e.to_string())?;
                if k == 0 {
                    break;
                }
                n += k as u64;
                if n > f.size {
                    return Err(format!("{} is larger than it should be", f.name));
                }
                hash.update(&buf[..k]);
                out.write_all(&buf[..k]).map_err(|e| e.to_string())?;
                got += k as u64;
                progress(got, all);
            }
            if hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>() != f.sha256 {
                return Err(format!("{} is not the expected file", f.name));
            }
            out.sync_all().and_then(|_| std::fs::rename(&part, &to)).map_err(|e| e.to_string())
        };
        let r = load();
        let _ = std::fs::remove_file(&part);
        r
    };
    make_dir(dir).map(|_| sweep(dir)).and_then(|_| files.iter().try_for_each(&mut one)).map_err(|e| format!("the model was not fetched: {e}"))
}

#[derive(Default)]
struct State {
    getting: bool,
    got: u64,
    error: Option<String>,
}

pub struct Model {
    mem: Shared,
    /// Where the model is, or will be, kept.
    dir: PathBuf,
    base: String,
    files: Vec<File>,
    state: Mutex<State>,
}

impl Model {
    pub fn new(mem: Shared, dir: &Path) -> Arc<Model> {
        Model::from(mem, dir, BASE, files())
    }
    pub fn from(mem: Shared, dir: &Path, base: &str, files: Vec<File>) -> Arc<Model> {
        Arc::new(Model { mem, dir: dir.into(), base: base.into(), files, state: Mutex::default() })
    }
    pub fn error(&self) -> Option<String> {
        lock(&self.state).error.clone()
    }
    /// Uses the model if its files are there (another start may have fetched them), and makes the missing vectors in
    /// the background, a few at a time so that the page and the AI are answered in between.
    pub fn load(&self) {
        {
            let s = lock(&self.state);
            if s.getting || s.error.is_some() || !here(&self.dir, &self.files) {
                return;
            }
        }
        let used = {
            let mut m = lock(&self.mem);
            if m.model.is_some() {
                return;
            }
            m.use_model(&self.dir, MADE_WITH)
        };
        if let Err(e) = used {
            lock(&self.state).error = Some(format!("the model cannot be used: {}", e.msg));
            return;
        }
        let mem = self.mem.clone();
        std::thread::spawn(move || loop {
            let more = lock(&mem).vectors();
            match more {
                Ok(true) => std::thread::sleep(Duration::from_millis(2)),
                Ok(false) => return,
                Err(e) => return eprintln!("reading the memory with the model: {}", e.msg),
            }
        });
    }
    pub fn status(&self) -> Value {
        let (on, left) = {
            let m = lock(&self.mem);
            (m.model.is_some(), m.left())
        };
        let s = lock(&self.state);
        let state = match (s.getting, on, left) {
            (true, ..) => "getting",
            (_, true, 0) => "on",
            (_, true, _) => "reading",
            _ => "off",
        };
        json!({ "state": state, "name": NAME, "got": s.got, "size": self.files.iter().map(|f| f.size).sum::<u64>(), "left": left, "error": s.error, "dir": self.dir })
    }
    /// Fetches the model in the background, then uses it.
    pub fn get(self: &Arc<Self>) {
        if lock(&self.mem).model.is_some() {
            return;
        }
        {
            let mut s = lock(&self.state);
            if s.getting {
                return;
            }
            *s = State { getting: true, ..Default::default() };
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let r = fetch(&me.dir, &me.base, &me.files, &mut |got, _| lock(&me.state).got = got);
            {
                let mut s = lock(&me.state);
                s.getting = false;
                s.error = r.err();
            }
            me.load();
        });
    }
}
