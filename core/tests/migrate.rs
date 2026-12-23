//! Migrations (ADR 0017 §3): each runs exactly once per store — across restarts, threads and a SIGKILL at any point
//! of its commit.

use kurwa_core::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn rec(v: &str) -> DocIn {
    DocIn { body: v.as_bytes().to_vec(), fields: vec![("v".into(), Val::Str(v.into()))], ..Default::default() }
}

/// Migration `i`: rewrites every record of "c" with a mark of `i` and counts its own runs.
fn step(s: &Store, i: u32) -> Result<(Vec<TxnOp>, Vec<Cond>), Error> {
    let mut ops: Vec<TxnOp> = s
        .ids("c")
        .into_iter()
        .map(|id| {
            let body = String::from_utf8(s.get("c", id).unwrap().body).unwrap();
            TxnOp::Put { coll: "c".into(), id: TxnId::Id(id), doc: rec(&format!("{body}+{i}")) }
        })
        .collect();
    ops.push(TxnOp::CounterAdd(CounterItem { name: format!("ran:{i}"), delta: 1, limit: None, expires_at: None }));
    Ok((ops, vec![]))
}

#[test]
fn a_migration_runs_once() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), never()).unwrap();
        s.put("c", 1, rec("a")).unwrap();
        assert!(s.migrate("0001-mark", 1, |s| step(s, 1)).unwrap());
        assert!(!s.migrate("0001-mark", 1, |_| panic!("not again")).unwrap());
        assert_eq!(s.migration("0001-mark").unwrap().0, 1);
        // a migration whose condition fails is an error and is not marked
        let e = s.migrate("0002-bad", 1, |_| Ok((vec![], vec![Cond::Exists { coll: "c".into(), id: 99 }])));
        assert!(e.is_err());
        assert!(s.migration("0002-bad").is_none());
        // a schema change with a data change, in one migration
        assert!(s
            .migrate("0003-unique", 1, |_| Ok((vec![TxnOp::Schema { coll: "c".into(), schema: Some(Schema { unique: vec![Unique { name: "v".into(), fields: vec!["v".into()], unless: None }], ..Default::default() }) }], vec![])))
            .unwrap());
        s.compact().unwrap();
    }
    let s = Store::open(d.path(), never()).unwrap();
    assert!(!s.migrate("0001-mark", 1, |_| panic!("not after a reopen")).unwrap());
    assert_eq!(s.counter_get("ran:1"), 1);
    assert_eq!(s.get("c", 1).unwrap().body, b"a+1");
    assert!(s.schema("c").is_some());
    assert_eq!(s.migrations().iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), vec!["0001-mark", "0003-unique"]);
}

#[test]
fn many_threads_one_run() {
    let d = tempfile::tempdir().unwrap();
    let s = std::sync::Arc::new(Store::open(d.path(), never()).unwrap());
    let ran = std::sync::atomic::AtomicU32::new(0);
    std::thread::scope(|sc| {
        for _ in 0..8 {
            let s = s.clone();
            let ran = &ran;
            sc.spawn(move || {
                for i in 0..20 {
                    if s.migrate(&format!("m{i}"), 1, |s| step(s, i)).unwrap() {
                        ran.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    assert_eq!(ran.into_inner(), 20);
    for i in 0..20 {
        assert_eq!(s.counter_get(&format!("ran:{i}")), 1, "migration {i}");
    }
}

/// A process that runs 24 migrations at start, killed at each point of a commit: after any number of crashes every
/// migration has run exactly once and its writes are whole.
#[test]
fn exactly_once_across_sigkill() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), never()).unwrap();
        for id in 0..20 {
            s.put("c", id, rec("x")).unwrap();
        }
    }
    for (round, (point, nth)) in [(1u32, 2u32), (2, 3), (4, 2), (2, 1), (1, 4), (4, 1), (2, 2), (0, 0)].into_iter().enumerate() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "migrate_child", "--nocapture", "--test-threads=1"])
            .env("KURWA_MIG_DIR", d.path())
            .env("KURWA_MIG_CRASH", format!("{point}:{nth}"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut done = false;
        for l in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            done |= l.contains("all done");
        }
        let st = child.wait().unwrap();
        assert_eq!(done, point == 0, "round {round}");
        assert_eq!(st.success(), point == 0, "round {round}");
        let s = Store::open(d.path(), never()).unwrap();
        let ran: Vec<u32> = (1..=24).filter(|i| s.migration(&format!("m{i:02}")).is_some()).collect();
        // migrations run in order: the ones that ran are a prefix
        assert_eq!(ran, (1..=ran.len() as u32).collect::<Vec<_>>(), "round {round}");
        for i in 1..=24u32 {
            assert_eq!(s.counter_get(&format!("ran:{i}")), ran.contains(&i) as i64, "round {round}: migration {i}");
        }
        let marks: String = ran.iter().map(|i| format!("+{i}")).collect();
        for id in 0..20 {
            assert_eq!(String::from_utf8(s.get("c", id).unwrap().body).unwrap(), format!("x{marks}"), "round {round}: record {id}");
        }
    }
}

#[test]
fn migrate_child() {
    let Ok(dir) = std::env::var("KURWA_MIG_DIR") else { return };
    let (point, nth) = std::env::var("KURWA_MIG_CRASH").unwrap().split_once(':').map(|(a, b)| (a.parse::<u32>().unwrap(), b.parse::<u32>().unwrap())).unwrap();
    let s = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 4 << 10 }).unwrap();
    if point > 0 {
        set_crash_point(point, nth);
    }
    for i in 1..=24u32 {
        s.migrate(&format!("m{i:02}"), 1, |s| step(s, i)).unwrap();
    }
    let mut o = std::io::stdout().lock();
    writeln!(o, "all done").unwrap();
    o.flush().unwrap();
}
