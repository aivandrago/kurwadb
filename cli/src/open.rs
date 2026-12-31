//! Opening a store for the CLI: always read-only, from the directory itself or from a private copy of it.

use std::path::{Path, PathBuf};

use kurwa_core::readonly::{OpenReport, ReadOptions};
use kurwa_core::Store;

pub enum Writer {
    /// A process holds the directory's lock (its pid, when /proc/locks shows one in our namespace).
    Active(Option<u32>),
    None,
    /// Not on Linux, or /proc/locks cannot be read.
    Unknown,
}

pub struct Opened {
    pub store: Store,
    pub rep: OpenReport,
    pub dir: PathBuf,
    /// The private copy that was read (`--snapshot`); removed when this is dropped.
    pub copy: Option<TempDir>,
    /// RSS this process grew by while opening (the state is held in memory, as the writer holds it).
    pub rss_added: Option<u64>,
    pub writer: Writer,
}

pub struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn rss() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
    // Safety: sysconf only reads a system value.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * if page > 0 { page as u64 } else { 4096 })
}

/// Copy the store's files (snapshot, logs, chains) into a new private temporary directory. Any order of copying
/// gives a state the writer had: a snapshot alone is one, and so is a snapshot with a prefix of its log; the
/// read-only open checks the rest.
pub fn copy_dir(src: &Path) -> Result<TempDir, String> {
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let dst = base.join(format!("kurwa-copy-{}-{nanos}", std::process::id()));
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    let t = TempDir(dst.clone());
    let rd = std::fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))?;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        let keep = n == "snapshot" || (n.starts_with("wal-") && n.ends_with(".log")) || (n.starts_with("chain-") && n.ends_with(".log"))
            || ((n.starts_with("bodies-") || n.starts_with("exact-")) && n.ends_with(".seg"));
        if !keep || !e.file_type().map(|f| f.is_file()).unwrap_or(false) {
            continue;
        }
        match std::fs::copy(e.path(), dst.join(&n)) {
            Ok(_) => {}
            // removed by a compaction while we copied: the snapshot that replaced it is copied too
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("{}: {err}", e.path().display())),
        }
    }
    Ok(t)
}

/// Is the directory's lock held? Read from /proc/locks only: taking the lock to find out would stop a writer that
/// starts at that moment.
pub fn writer(dir: &Path) -> Writer {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::metadata(dir.join("LOCK")) else { return Writer::None };
    let Ok(locks) = std::fs::read_to_string("/proc/locks") else { return Writer::Unknown };
    let dev = m.dev();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let want = format!("{major:02x}:{minor:02x}:{}", m.ino());
    let ino = format!(":{}", m.ino());
    // the device as /proc/locks shows it can differ from stat's on stacked file systems (overlayfs): the inode alone
    // is the fallback
    let mut by_ino = None;
    for line in locks.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.contains(&"->") || !t.contains(&"FLOCK") {
            continue;
        }
        let pid_at = |i: usize| if i > 0 { t[i - 1].parse::<u32>().ok().filter(|p| *p > 0) } else { None };
        if let Some(i) = t.iter().position(|x| *x == want) {
            return Writer::Active(pid_at(i));
        }
        if let Some(i) = t.iter().position(|x| x.ends_with(&ino) && x.matches(':').count() == 2) {
            by_ino.get_or_insert(pid_at(i));
        }
    }
    by_ino.map_or(Writer::None, Writer::Active)
}

pub fn open(dir: &Path, snapshot: bool, history: bool) -> Result<Opened, String> {
    if !dir.is_dir() {
        return Err(format!("{}: not a store directory", dir.display()));
    }
    let w = writer(dir);
    let copy = if snapshot { Some(copy_dir(dir)?) } else { None };
    let from = copy.as_ref().map_or(dir.to_path_buf(), |t| t.0.clone());
    let before = rss();
    let (store, rep) = Store::open_read_only(&from, ReadOptions { history, ..Default::default() }).map_err(|e| e.to_string())?;
    let rss_added = match (before, rss()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    Ok(Opened { store, rep, dir: dir.to_path_buf(), copy, rss_added, writer: w })
}
