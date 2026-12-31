//! `kurwa ui`: your AI's memory on your own machine. One program with everything in it: the store, the page (HTML, CSS
//! and the browser's JavaScript, built in), its API, and the MCP server for the AI. Nothing else has to be installed.

pub mod claim;
pub mod connector;
pub mod markdown;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod publish;
pub mod secrets;
pub mod server;
pub mod shelf;
pub mod stdio;

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use clap::Parser;
use serde_json::{json, Value};

use memory::Memory;
use model::Model;

/// A refusal with the HTTP status that fits it. 500: a fault of this program or the disk, said in the terminal only.
#[derive(Debug, Clone)]
pub struct Bad {
    pub status: u16,
    pub msg: String,
}

pub(crate) fn bad<T>(status: u16, msg: impl Into<String>) -> Result<T, Bad> {
    Err(Bad { status, msg: msg.into() })
}

impl From<kurwa_core::Error> for Bad {
    fn from(e: kurwa_core::Error) -> Bad {
        Bad { status: 500, msg: e.to_string() }
    }
}
impl From<serde_json::Error> for Bad {
    fn from(e: serde_json::Error) -> Bad {
        Bad { status: 500, msg: format!("a record that cannot be read: {e}") }
    }
}

/// A value that should be a text: null is none, a number is its digits.
pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

pub type Shared = Arc<Mutex<Memory>>;

/// The memory, also after a thread that held it failed: each write is one transaction, so the store itself is whole.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const HELP: &str = "kurwa ui: your AI's memory, on this machine only

  kurwa ui [--dir DIR] [--port N] [--folder DIR]... [--get-model] [--no-open]

  --dir DIR      where the memory is kept (default ~/.kurwa/memory, or KURWA_MEMORY)
  --port N       the port on 127.0.0.1 (default 7717)
  --folder DIR   a folder of Markdown notes to read into it (kept in step; never written)
  --get-model    first fetch the multilingual model (530 MB, once, from huggingface.co): with it the search also
                 finds by meaning, and an English note by a Russian question. It runs on this machine
  --model DIR    where that model is kept (default ~/.kurwa/models/potion-multilingual-128M, or KURWA_MODEL)
  --no-open      do not open the browser
  --stdio        for an AI program that can only start a command: passes its requests to the kurwa ui that runs

The AI connects to http://127.0.0.1:7717/mcp, for example:
  claude mcp add --transport http memory http://127.0.0.1:7717/mcp
";

#[derive(Parser)]
#[command(name = "kurwa ui", override_help = HELP)]
struct Args {
    #[arg(long, env = "KURWA_MEMORY")]
    dir: Option<PathBuf>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    folder: Vec<String>,
    #[arg(long)]
    get_model: bool,
    #[arg(long, env = "KURWA_MODEL")]
    model: Option<PathBuf>,
    #[arg(long)]
    no_open: bool,
    #[arg(long)]
    stdio: bool,
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    if let Ok(mut c) = Command::new(cmd).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || c.wait());
    }
}

fn make_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?.write_all(text.as_bytes())
}

/// A new file only this person can read, on the disk before it counts. One that is there already is not written over.
pub(crate) fn write_new(file: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// The address of the kurwa ui that has this directory open, from the note it left there.
fn running(dir: &Path) -> Option<String> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("ui.json")).ok()?).ok()?;
    v["url"].as_str().filter(|u| u.starts_with("http://127.0.0.1:")).map(str::to_string)
}

fn get_model(dir: &Path) -> Result<(), String> {
    if model::here(dir, &model::files()) {
        return Ok(());
    }
    let tty = std::io::stdout().is_terminal();
    let mut said = None;
    let r = model::fetch(dir, model::BASE, &model::files(), &mut |got, size| {
        let p = got * 100 / size;
        if said != Some(p) && (tty || p % 10 == 0) {
            said = Some(p);
            if tty {
                print!("\rFetching the model: {p}%");
                let _ = std::io::stdout().flush();
            } else {
                println!("Fetching the model: {p}%");
            }
        }
    });
    if tty && said.is_some() {
        println!();
    }
    r
}

/// SIGINT and SIGTERM, kept back in every thread from now on, so that `wait_for_stop` takes them.
fn stop_signals() -> libc::sigset_t {
    // Safety: the calls only fill the set given and change this thread's mask, which later threads inherit.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

fn wait_for_stop(set: &libc::sigset_t) {
    let mut sig = 0;
    // Safety: waits for one of the signals of a set made above.
    while unsafe { libc::sigwait(set, &mut sig) } != 0 {}
}

fn start(a: Args) -> Result<(), String> {
    let home = || std::env::var_os("HOME").map(PathBuf::from).filter(|h| !h.as_os_str().is_empty()).ok_or("no home directory: give --dir and --model".to_string());
    let dir = match a.dir.filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d,
        None => home()?.join(".kurwa").join("memory"),
    };
    let port = a.port.unwrap_or(7717);
    if a.stdio {
        let url = move || match a.port {
            Some(p) => Some(format!("http://127.0.0.1:{p}/mcp")),
            None => running(&dir).map(|u| format!("{u}mcp")),
        };
        stdio::relay(url, std::io::stdin().lock(), std::io::stdout());
        return Ok(());
    }
    let models = match a.model.filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d,
        None => home()?.join(".kurwa").join("models").join(model::NAME),
    };
    if a.get_model {
        get_model(&models)?;
    }
    make_dir(&dir)?;
    let mem = match Memory::open(&dir) {
        Ok(m) => m,
        Err(kurwa_core::Error::Locked(_)) => {
            let url = running(&dir).ok_or_else(|| format!("another program has {} open", dir.display()))?;
            println!("It runs already: {url}");
            if !a.no_open {
                open_browser(&url);
            }
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };
    let signals = stop_signals();
    let mem: Shared = Arc::new(Mutex::new(mem));
    let model = Model::new(mem.clone(), &models);
    let port = server::serve(mem.clone(), model.clone(), port).map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => format!("port {port} is taken; give another one with --port"),
        _ => e.to_string(),
    })?;
    let url = format!("http://127.0.0.1:{port}/");
    let note = lock(&mem).dir.join("ui.json");
    write_private(&note, &json!({ "url": url, "pid": std::process::id() }).to_string()).map_err(|e| format!("{}: {e}", note.display()))?;
    println!("Your memory:  {url}\nFor the AI:   claude mcp add --transport http memory {url}mcp\nKept in:      {}\nCtrl+C stops it.", dir.display());
    model.load();
    if let Some(e) = model.error() {
        eprintln!("kurwa ui: {e}");
    }
    let by_meaning = lock(&mem).model.is_some();
    println!("Search:       {}", if by_meaning { "by words and by meaning" } else { "by words (start with --get-model to find by meaning and across languages too)" });
    for f in &a.folder {
        match lock(&mem).add_folder(f, "") {
            Ok((folder, s)) => {
                let masked = if s.masked > 0 { format!(" ({} secret-looking parts masked)", s.masked) } else { String::new() };
                println!("Read {} files from {}{masked}", s.added, folder.dir);
            }
            Err(e) => println!("{f}: {}", e.msg),
        }
    }
    let (m, mo) = (mem.clone(), model.clone());
    std::thread::spawn(move || loop {
        mo.load();
        if let Err(e) = lock(&m).sync_all() {
            eprintln!("reading the folders: {}", e.msg);
        }
        std::thread::sleep(Duration::from_secs(15));
    });
    if !a.no_open {
        open_browser(&url);
    }
    wait_for_stop(&signals);
    let _ = std::fs::remove_file(&note);
    // whatever is being written is finished first
    let mut m = lock(&mem);
    let _ = m.s.close();
    std::process::exit(0);
}

/// `kurwa ui …`: the arguments after `ui`. Returns the exit code.
pub fn run(args: impl IntoIterator<Item = OsString>) -> u8 {
    let a = match Args::try_parse_from(std::iter::once(OsString::from("kurwa ui")).chain(args)) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return e.exit_code() as u8;
        }
    };
    match start(a) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("kurwa ui: {e}");
            1
        }
    }
}
