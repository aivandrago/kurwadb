//! Transactions (ADR 0017 §3): all or nothing, also when the process is killed at any point of a commit; conditions;
//! versions; the snapshot format only changes once a transaction was used.

use kurwa_core::*;
use proptest::prelude::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn doc(body: &str, fields: &[(&str, Val)]) -> DocIn {
    DocIn { body: body.as_bytes().to_vec(), fields: fields.iter().map(|(n, v)| (n.to_string(), v.clone())).collect(), ..Default::default() }
}

fn put(coll: &str, id: u64, d: DocIn) -> TxnOp {
    TxnOp::Put { coll: coll.into(), id: TxnId::Id(id), doc: d }
}

fn add(name: &str, delta: i64, limit: Option<i64>) -> TxnOp {
    TxnOp::CounterAdd(CounterItem { name: name.into(), delta, limit, expires_at: None })
}

fn row(stream: &str, n: u64) -> TxnOp {
    TxnOp::ChainAppend { stream: stream.into(), at: 1_700_000_000_000 + n as i64, task: Some(format!("T-{n}")), actor: "core".into(), kind: "step.approved".into(), data: format!("{{\"n\":{n}}}") }
}

fn magic(dir: &std::path::Path) -> Vec<u8> {
    std::fs::read(dir.join("snapshot")).unwrap()[0..4].to_vec()
}

#[test]
fn conditions_ops_in_order_and_refusals() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), never()).unwrap();
    // approval + step state + audit row + spend in one write
    let r = s
        .txn(vec![put("task.steps", 1, doc("{\"state\":\"pending\"}", &[("state", Val::Str("pending".into()))])), add("spend:T-1", 5, Some(100)), row("audit", 1)], &[Cond::Absent { coll: "task.steps".into(), id: 1 }])
        .unwrap();
    assert!(r.ok, "{r:?}");
    let v1 = s.version("task.steps", 1).unwrap();
    assert_eq!(v1, r.lsn);
    assert_eq!(r.outs[1], TxnOut::Counter(5));
    let TxnOut::Chain(ch) = &r.outs[2] else { panic!() };
    assert_eq!(ch.seq, 1);
    assert_eq!(s.chain_last("audit").unwrap(), (1, ch.hash));

    // compare-and-set: the first of two writers with the same version wins
    let approve = |by: &str| {
        s.txn(
            vec![put("task.steps", 1, doc(&format!("{{\"state\":\"approved\",\"by\":\"{by}\"}}"), &[("state", Val::Str("approved".into()))])), row("audit", 2)],
            &[Cond::Version { coll: "task.steps".into(), id: 1, version: v1 }, Cond::FieldEq { coll: "task.steps".into(), id: 1, field: "state".into(), value: Val::Str("pending".into()) }],
        )
        .unwrap()
    };
    assert!(approve("ann").ok);
    let second = approve("bob");
    assert!(!second.ok);
    assert_eq!(second.failed.as_ref().unwrap().kind, FailKind::Cond);
    assert_eq!(second.failed.unwrap().index, 0);
    assert!(String::from_utf8(s.get("task.steps", 1).unwrap().body).unwrap().contains("ann"));
    assert_eq!(s.chain_len("audit").unwrap(), 2, "the refused transaction wrote no chain row");

    // a counter over its limit refuses everything, also the puts before it
    let lsn = s.stats().lsn;
    let r = s.txn(vec![put("x", 9, doc("{}", &[])), add("spend:T-1", 96, Some(100)), row("audit", 3)], &[]).unwrap();
    assert!(!r.ok);
    assert_eq!(r.failed.as_ref().unwrap().kind, FailKind::Limit);
    assert_eq!(r.failed.unwrap().index, 1);
    assert!(s.get("x", 9).is_none());
    assert_eq!(s.counter_get("spend:T-1"), 5);
    assert_eq!(s.stats().lsn, lsn, "nothing was logged");

    // counter bounds as a condition
    assert!(!s.txn(vec![put("x", 1, doc("{}", &[]))], &[Cond::Counter { name: "spend:T-1".into(), min: None, max: Some(4) }]).unwrap().ok);
    assert!(s.txn(vec![put("x", 1, doc("{}", &[]))], &[Cond::Counter { name: "spend:T-1".into(), min: Some(5), max: Some(5) }]).unwrap().ok);

    // operations see earlier ones: put then delete leaves it absent; delete then put leaves it there
    let r = s.txn(vec![put("x", 2, doc("{}", &[])), TxnOp::Delete { coll: "x".into(), id: 2 }, TxnOp::Delete { coll: "x".into(), id: 2 }, TxnOp::Delete { coll: "x".into(), id: 1 }, put("x", 1, doc("{\"again\":1}", &[]))], &[]).unwrap();
    assert_eq!(r.outs[1..4], [TxnOut::Deleted(true), TxnOut::Deleted(false), TxnOut::Deleted(true)]);
    assert!(s.get("x", 2).is_none());
    assert_eq!(s.get("x", 1).unwrap().body, b"{\"again\":1}");

    // two rows of the same stream in one transaction link to each other
    let r = s.txn(vec![row("audit", 4), row("audit", 5), row("other", 1)], &[]).unwrap();
    let rows: Vec<&chain::Row> = r.outs.iter().map(|o| if let TxnOut::Chain(r) = o { r } else { panic!() }).collect();
    assert_eq!((rows[0].seq, rows[1].seq, rows[2].seq), (3, 4, 1));
    assert_eq!(rows[1].prev, rows[0].hash);
    assert!(s.chain_verify("audit").unwrap().ok);

    // wrong input is an error, not a refusal
    assert!(s.txn(vec![add("", 1, None)], &[]).is_err());
    assert!(s.txn(vec![put("", 1, doc("{}", &[]))], &[]).is_err());
    assert!(s.txn(vec![TxnOp::ChainAppend { stream: "bad/name".into(), at: 1, task: None, actor: "a".into(), kind: "k".into(), data: "null".into() }], &[]).is_err());
}

#[test]
fn versions_survive_reopen_and_compaction_once_a_transaction_was_used() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), never()).unwrap();
        s.put("c", 1, doc("{}", &[])).unwrap();
        s.compact().unwrap();
        assert_eq!(magic(d.path()), b"KWS2", "no transaction yet: the old format, byte for byte");
        assert!(!s.stats().v3);
        s.txn(vec![put("c", 2, doc("{}", &[]))], &[]).unwrap();
        assert!(s.stats().v3);
    }
    let (v1, v2, lsn) = {
        let s = Store::open(d.path(), never()).unwrap();
        assert!(s.stats().v3, "the format mark is in the log");
        let v = (s.version("c", 1).unwrap(), s.version("c", 2).unwrap(), s.stats().lsn);
        s.compact().unwrap();
        assert_eq!(magic(d.path()), b"KWS3");
        v
    };
    let s = Store::open(d.path(), never()).unwrap();
    assert_eq!((s.version("c", 1).unwrap(), s.version("c", 2).unwrap(), s.stats().lsn), (v1, v2, lsn));
    assert!(v2 > v1);
    // the write sequence goes on from where it was, so an old version never comes back
    s.put("c", 1, doc("{}", &[])).unwrap();
    assert!(s.version("c", 1).unwrap() > lsn);
    // read-only opening sees the same versions
    drop(s);
    let (ro, _) = Store::open_read_only(d.path(), Default::default()).unwrap();
    assert!(ro.version("c", 1).unwrap() > lsn);
    assert_eq!(ro.version("c", 2).unwrap(), v2);
}

/// A transaction of every kind of operation, numbered `k`: puts in two collections, the move of a "latest" record,
/// a counter, rows in two chains.
fn big(k: u64) -> Vec<TxnOp> {
    let mut ops = vec![put("a", k, doc(&format!("{{\"k\":{k}}}"), &[("k", Val::Int(k as i64))])), put("b", k, doc("{}", &[])), add("n", 1, None), row("audit", k)];
    if k > 0 {
        ops.push(TxnOp::Delete { coll: "latest".into(), id: k - 1 });
    }
    ops.push(put("latest", k, doc("{}", &[])));
    ops.push(row("other", k));
    ops
}

/// After any crash: the transactions 0..n are there, each one whole, and nothing of a later one.
fn check_whole(s: &Store) -> u64 {
    let n = s.counter_get("n") as u64;
    let want: Vec<u64> = (0..n).collect();
    assert_eq!(s.ids("a"), want, "records of a");
    assert_eq!(s.ids("b"), want, "records of b");
    assert_eq!(s.ids("latest"), if n == 0 { vec![] } else { vec![n - 1] });
    for c in ["audit", "other"] {
        let v = s.chain_verify(c).unwrap();
        assert!(v.ok, "{c}: {v:?}");
        assert_eq!(v.rows, n, "rows of {c}");
        if n > 0 {
            assert_eq!(s.chain_read(c, n, 1).unwrap()[0].data, format!("{{\"n\":{}}}", n - 1));
        }
    }
    n
}

/// SIGKILL at each point of a commit (frame appended, frame synced, between chain rows, before memory changes),
/// at different transactions, and at a random moment: every open finds whole transactions only, at least every
/// acknowledged one, and the next transactions go on from there.
#[test]
fn txn_all_or_nothing_under_sigkill() {
    let d = tempfile::tempdir().unwrap();
    let mut acked = 0u64;
    let plan: Vec<(u32, u32)> = vec![(1, 3), (2, 1), (3, 1), (3, 2), (4, 5), (2, 7), (3, 3), (1, 1), (0, 40), (0, 0), (0, 300), (4, 1)];
    for (round, (point, nth)) in plan.into_iter().enumerate() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "txn_crash_child", "--nocapture", "--test-threads=1"])
            .env("KURWA_TXN_DIR", d.path())
            .env("KURWA_TXN_CRASH", format!("{point}:{nth}"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let mut lines = BufReader::new(out).lines();
        let mut n = 0;
        let mut seen = Vec::new();
        while let Some(Ok(l)) = lines.next() {
            seen.push(l.clone());
            // the first one follows libtest's "test txn_crash_child ... " on the same line
            if let Some(v) = l.find("ack ").map(|p| &l[p + 4..]) {
                acked = acked.max(v.parse::<u64>().unwrap() + 1);
                n += 1;
                // point 0: no crash point, killed from outside after `nth` acknowledgements
                if point == 0 && n >= nth {
                    break;
                }
            }
        }
        if point == 0 {
            unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        }
        let st = child.wait().unwrap();
        assert!(!st.success(), "round {round}: the child was to be killed");
        let s = Store::open(d.path(), never()).unwrap();
        let n = check_whole(&s);
        assert!(n >= acked, "round {round} (point {point}): {n} transactions after the crash, {acked} were acknowledged");
        if point >= 2 {
            // the crashing transaction's frame was synced: it is there, whole, though it was never acknowledged
            assert_eq!(n, acked + 1, "round {round} (point {point}): the synced transaction is there; the child said {seen:?}");
        }
        acked = n;
    }
}

#[test]
fn txn_crash_child() {
    let Ok(dir) = std::env::var("KURWA_TXN_DIR") else { return };
    let (point, nth) = std::env::var("KURWA_TXN_CRASH").unwrap().split_once(':').map(|(a, b)| (a.parse::<u32>().unwrap(), b.parse::<u32>().unwrap())).unwrap();
    // a small log, so compactions run in the middle of it
    let s = Store::open(&dir, Options { durability: Durability::Group(5), compact_bytes: 8 << 10 }).unwrap();
    let mut k = s.counter_get("n") as u64;
    if point > 0 {
        set_crash_point(point, nth);
    }
    loop {
        let r = s.txn(big(k), &[]).unwrap();
        assert!(r.ok);
        // a plain write between transactions (group commit)
        s.put("notes", k, doc("{}", &[])).unwrap();
        // acknowledged only once the line has left this process
        let mut o = std::io::stdout().lock();
        writeln!(o, "ack {k}").unwrap();
        o.flush().unwrap();
        drop(o);
        k += 1;
    }
}

#[derive(Debug, Clone)]
enum M {
    Put(u8, u8),
    Del(u8),
    Add(u8, i64, Option<i64>),
}

fn m_op() -> impl Strategy<Value = M> {
    prop_oneof![(0u8..6, any::<u8>()).prop_map(|(i, v)| M::Put(i, v)), (0u8..6).prop_map(M::Del), (0u8..3, -20i64..60, proptest::option::of(0i64..100)).prop_map(|(c, d, l)| M::Add(c, d, l)),]
}

#[derive(Debug, Clone)]
enum MC {
    Absent(u8),
    Exists(u8),
    Field(u8, u8),
}

fn m_cond() -> impl Strategy<Value = MC> {
    prop_oneof![(0u8..6).prop_map(MC::Absent), (0u8..6).prop_map(MC::Exists), (0u8..6, any::<u8>()).prop_map(|(i, v)| MC::Field(i, v % 4)),]
}

type Model = (std::collections::BTreeMap<u8, u8>, [i64; 3]);

/// Apply one transaction to the model: Some(new model) when it commits.
fn model_txn(m: &Model, ops: &[M], conds: &[MC]) -> Option<Model> {
    for c in conds {
        let ok = match c {
            MC::Absent(i) => !m.0.contains_key(i),
            MC::Exists(i) => m.0.contains_key(i),
            MC::Field(i, v) => m.0.get(i).is_some_and(|x| x % 4 == *v),
        };
        if !ok {
            return None;
        }
    }
    let mut n = m.clone();
    for o in ops {
        match o {
            M::Put(i, v) => {
                n.0.insert(*i, *v);
            }
            M::Del(i) => {
                n.0.remove(i);
            }
            M::Add(c, d, l) => {
                n.1[*c as usize] += d;
                if l.is_some_and(|l| n.1[*c as usize] > l) {
                    return None;
                }
            }
        }
    }
    Some(n)
}

fn to_ops(ops: &[M]) -> Vec<TxnOp> {
    ops.iter()
        .map(|o| match o {
            M::Put(i, v) => put("m", *i as u64, doc(&format!("{v}"), &[("v", Val::Int((*v % 4) as i64))])),
            M::Del(i) => TxnOp::Delete { coll: "m".into(), id: *i as u64 },
            M::Add(c, d, l) => add(&format!("c{c}"), *d, *l),
        })
        .collect()
}

fn to_conds(conds: &[MC]) -> Vec<Cond> {
    conds
        .iter()
        .map(|c| match c {
            MC::Absent(i) => Cond::Absent { coll: "m".into(), id: *i as u64 },
            MC::Exists(i) => Cond::Exists { coll: "m".into(), id: *i as u64 },
            MC::Field(i, v) => Cond::FieldEq { coll: "m".into(), id: *i as u64, field: "v".into(), value: Val::Int(*v as i64) },
        })
        .collect()
}

fn same(s: &Store, m: &Model) -> Result<(), TestCaseError> {
    let ids: Vec<u64> = m.0.keys().map(|i| *i as u64).collect();
    prop_assert_eq!(s.ids("m"), ids);
    for (i, v) in &m.0 {
        prop_assert_eq!(s.get("m", *i as u64).unwrap().body, format!("{v}").into_bytes());
    }
    for c in 0..3 {
        prop_assert_eq!(s.counter_get(&format!("c{c}")), m.1[c]);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Random transactions against a model: the same ones commit, the state is the same, also after a compaction
    /// and a reopen.
    #[test]
    fn txns_match_a_model(txns in proptest::collection::vec((proptest::collection::vec(m_op(), 1..6), proptest::collection::vec(m_cond(), 0..3)), 1..30)) {
        let d = tempfile::tempdir().unwrap();
        let mut m: Model = Default::default();
        {
            let s = Store::open(d.path(), never()).unwrap();
            for (i, (ops, conds)) in txns.iter().enumerate() {
                let want = model_txn(&m, ops, conds);
                let r = s.txn(to_ops(ops), &to_conds(conds)).unwrap();
                prop_assert_eq!(r.ok, want.is_some());
                if let Some(n) = want { m = n; }
                same(&s, &m)?;
                if i == txns.len() / 2 { s.compact().unwrap(); }
            }
        }
        let s = Store::open(d.path(), never()).unwrap();
        same(&s, &m)?;
    }

    /// A log cut at any byte opens with exactly the transactions whose frames are whole: never a part of one.
    #[test]
    fn a_cut_log_holds_whole_transactions(txns in proptest::collection::vec(proptest::collection::vec(m_op(), 1..6), 1..20), cut_frac in 0.0f64..1.0) {
        let d = tempfile::tempdir().unwrap();
        let mut states: Vec<(u64, Model)> = vec![];
        {
            let s = Store::open(d.path(), never()).unwrap();
            let mut m: Model = Default::default();
            s.txn(vec![], &[]).unwrap();
            for ops in &txns {
                if let Some(n) = model_txn(&m, ops, &[]) {
                    let r = s.txn(to_ops(ops), &[]).unwrap();
                    prop_assert!(r.ok);
                    m = n;
                    states.push((s.stats().wal_bytes, m.clone()));
                }
            }
        }
        let p = d.path().join("wal-00000000.log");
        let len = std::fs::metadata(&p).unwrap().len();
        let cut = (len as f64 * cut_frac) as u64;
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(cut).unwrap();
        let s = Store::open(d.path(), never()).unwrap();
        let want = states.iter().rev().find(|(end, _)| *end <= cut).map(|(_, m)| m.clone()).unwrap_or_default();
        same(&s, &want)?;
    }
}

/// Many threads with compare-and-set on one record: every committed increment is counted once, none is lost.
#[test]
fn compare_and_set_from_many_threads() {
    let d = tempfile::tempdir().unwrap();
    let s = std::sync::Arc::new(Store::open(d.path(), never()).unwrap());
    s.txn(vec![put("c", 1, doc("0", &[]))], &[]).unwrap();
    let won = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| {
                for _ in 0..200 {
                    let cur = s.get("c", 1).unwrap();
                    let v: u64 = String::from_utf8(cur.body).unwrap().parse().unwrap();
                    let r = s.txn(vec![put("c", 1, doc(&(v + 1).to_string(), &[]))], &[Cond::Version { coll: "c".into(), id: 1, version: cur.version }]).unwrap();
                    if r.ok {
                        won.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let v: u64 = String::from_utf8(s.get("c", 1).unwrap().body).unwrap().parse().unwrap();
    assert_eq!(v, won.load(std::sync::atomic::Ordering::Relaxed));
    assert!(v > 0);
}
