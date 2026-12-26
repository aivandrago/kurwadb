//! The Raft log and the state machine: openraft's storage conformance suite, restarts, truncation and purge, bundles.

use std::sync::Arc;

use kurwa_cluster::bundle;
use kurwa_cluster::command::{CounterW, Op};
use kurwa_cluster::logstore::LogStore;
use kurwa_cluster::sm::StateMachine;
use kurwa_cluster::types::{Entry, Kc, LogId};
use kurwa_cluster::Cmd;
use openraft::storage::{IOFlushed, RaftLogReader, RaftLogStorage, RaftStateMachine};
use openraft::testing::log::{StoreBuilder, Suite};
use openraft::type_config::TypeConfigExt;
use openraft::{EntryPayload, StorageError};
use tempfile::TempDir;

struct Builder;

fn opts() -> kurwa_core::Options {
    kurwa_core::Options { durability: kurwa_core::Durability::Replicated, compact_bytes: 16 << 20 }
}

impl StoreBuilder<Kc, LogStore, StateMachine, TempDir> for Builder {
    async fn build(&self) -> Result<(TempDir, LogStore, StateMachine), StorageError<Kc>> {
        let d = TempDir::new().unwrap();
        let log = LogStore::open(&d.path().join("raft")).unwrap();
        let sm = StateMachine::open(d.path(), opts()).unwrap();
        Ok((d, log, sm))
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

#[test]
fn openraft_storage_suite() {
    rt().block_on(async { Suite::test_all(Builder).await.unwrap() });
}

fn lid(term: u64, index: u64) -> LogId {
    openraft::LogId { leader_id: openraft::impls::leader_id_adv::LeaderId { term, node_id: 0 }, index }
}

fn entry(term: u64, index: u64, op: Op) -> Entry {
    Entry { log_id: lid(term, index), payload: EntryPayload::Normal(Cmd { at: 1_700_000_000_000 + index as i64, ver: 1, client: None, op }) }
}

fn add(n: i64) -> Op {
    Op::CounterAdd { items: vec![CounterW { name: "c".into(), delta: n, limit: None, expires_at: None }] }
}

async fn append(log: &mut LogStore, es: Vec<Entry>) {
    let (tx, rx) = Kc::oneshot();
    log.append(es, IOFlushed::signal(tx)).await.unwrap();
    rx.await.unwrap().unwrap();
}

#[test]
fn log_survives_restart_truncate_and_purge() {
    rt().block_on(async {
        let d = TempDir::new().unwrap();
        let raft = d.path().join("raft");
        {
            let mut log = LogStore::open(&raft).unwrap();
            // big entries: several segment files
            let big = |t, i| entry(t, i, Op::CacheSet { key: format!("k{i}"), val: vec![7u8; 300_000], ttl_ms: 0 });
            append(&mut log, (1..=60).map(|i| big(1, i)).collect()).await;
            let st = log.get_log_state().await.unwrap();
            assert_eq!(st.last_log_id.unwrap().index, 60);
            log.truncate_after(Some(lid(1, 41))).await.unwrap();
            append(&mut log, (42..=45).map(|i| entry(2, i, add(1))).collect()).await;
            log.purge(lid(1, 10)).await.unwrap();
        }
        let mut log = LogStore::open(&raft).unwrap();
        let st = log.get_log_state().await.unwrap();
        assert_eq!(st.last_purged_log_id.unwrap().index, 10);
        assert_eq!(st.last_log_id.unwrap(), lid(2, 45));
        let es = log.try_get_log_entries(11..=45).await.unwrap();
        assert_eq!(es.len(), 35);
        assert_eq!(es[0].log_id.index, 11);
        assert_eq!(es[30].log_id, lid(1, 41));
        assert_eq!(es[31].log_id, lid(2, 42));
        // a purge past the end (after a snapshot install) empties the log
        log.purge(lid(3, 100)).await.unwrap();
        let st = log.get_log_state().await.unwrap();
        assert_eq!(st.last_log_id.unwrap().index, 100);
        append(&mut log, vec![entry(3, 101, add(1))]).await;
        drop(log);
        let mut log = LogStore::open(&raft).unwrap();
        assert_eq!(log.get_log_state().await.unwrap().last_log_id.unwrap().index, 101);
        assert_eq!(log.try_get_log_entries(0..200).await.unwrap().len(), 1);
    });
}

#[test]
fn state_machine_replays_from_its_snapshot_after_a_restart() {
    rt().block_on(async {
        let d = TempDir::new().unwrap();
        let es: Vec<Entry> = (1..=20).map(|i| entry(1, i, add(i as i64))).collect();
        {
            let mut sm = StateMachine::open(d.path(), opts()).unwrap();
            let s = futures_util::stream::iter(es[..10].iter().cloned().map(|e| Ok((e, None))));
            sm.apply(s).await.unwrap();
            let mut b = sm.get_snapshot_builder().await;
            use openraft::storage::RaftSnapshotBuilder;
            let snap = b.build_snapshot().await.unwrap();
            assert_eq!(snap.meta.last_log_id.unwrap().index, 10);
            let s = futures_util::stream::iter(es[10..].iter().cloned().map(|e| Ok((e, None))));
            sm.apply(s).await.unwrap();
            assert_eq!(sm.with_store(|s| s.counter_get("c")).unwrap(), 210);
            sm.close();
        }
        // a restart trusts only the snapshot: the store is back at entry 10, and the log is applied again
        let mut sm = StateMachine::open(d.path(), opts()).unwrap();
        let (applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(applied.unwrap().index, 10);
        assert_eq!(sm.with_store(|s| s.counter_get("c")).unwrap(), 55);
        let s = futures_util::stream::iter(es[10..].iter().cloned().map(|e| Ok((e, None))));
        sm.apply(s).await.unwrap();
        assert_eq!(sm.with_store(|s| s.counter_get("c")).unwrap(), 210);
    });
}

#[test]
fn a_damaged_bundle_is_refused() {
    let d = TempDir::new().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    {
        let s = kurwa_core::Store::open(&src, opts()).unwrap();
        s.chain_append("audit", 1, None, "a".into(), "k".into(), "null".into()).unwrap();
        s.cache_set("x", b"y", 0).unwrap();
    }
    let b = d.path().join("b.bundle");
    bundle::pack(&src, b"{}", &b).unwrap();
    let out = d.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    assert_eq!(bundle::unpack(&b, &out).unwrap(), b"{}");
    let s = kurwa_core::Store::open(&out, opts()).unwrap();
    assert_eq!(s.cache_get("x").unwrap(), b"y");
    assert!(s.chain_verify("audit").unwrap().ok);
    drop(s);
    let mut bytes = std::fs::read(&b).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(&b, &bytes).unwrap();
    assert!(bundle::verify(&b).is_err());
}

#[test]
fn leases_fence_with_the_log_index_and_refuse_stale_fences() {
    rt().block_on(async {
        let d = TempDir::new().unwrap();
        let mut sm = StateMachine::open(d.path(), opts()).unwrap();
        let t0 = 1_700_000_000_000i64;
        let cmds = vec![
            (t0, Op::LeaseAcquire { key: "job".into(), owner: "a".into(), ttl_ms: 1000 }),
            (t0 + 10, Op::LeaseAcquire { key: "job".into(), owner: "b".into(), ttl_ms: 1000 }),
            (t0 + 20, Op::Fenced { key: "job".into(), owner: "a".into(), fence: 1, op: Box::new(add(1)) }),
            (t0 + 1500, Op::LeaseAcquire { key: "job".into(), owner: "b".into(), ttl_ms: 1000 }),
            (t0 + 1510, Op::Fenced { key: "job".into(), owner: "a".into(), fence: 1, op: Box::new(add(1)) }),
            (t0 + 1520, Op::LeaseRenew { key: "job".into(), owner: "a".into(), fence: 1, ttl_ms: 1000 }),
            (t0 + 1530, Op::Fenced { key: "job".into(), owner: "b".into(), fence: 4, op: Box::new(add(10)) }),
            (t0 + 1540, Op::LeaseRelease { key: "job".into(), owner: "b".into(), fence: 4 }),
        ];
        let mut got = Vec::new();
        for (i, (at, op)) in cmds.into_iter().enumerate() {
            let e = Entry { log_id: lid(1, i as u64 + 1), payload: EntryPayload::Normal(Cmd { at, ver: 1, client: None, op }) };
            sm.apply(futures_util::stream::iter([Ok((e, None))])).await.unwrap();
            got.push(sm.meta().leases.get("job").cloned());
        }
        let l = |i: usize| got[i].clone();
        assert_eq!(l(0).unwrap().fence, 1);
        assert_eq!(l(1).unwrap().owner, "a", "b is refused while a holds it");
        assert_eq!(l(3).unwrap().fence, 4, "after expiry b gets it with the log index as fence");
        assert_eq!(sm.with_store(|s| s.counter_get("c")).unwrap(), 11, "a's write with the old fence after expiry is refused; b's applies");
        assert!(l(7).is_none(), "released");
    });
}

#[test]
fn identical_commands_give_identical_stores() {
    // the same log applied on two replicas whose system clocks differ: the same state
    rt().block_on(async {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        let mut sa = StateMachine::open(a.path(), opts()).unwrap();
        let mut sb = StateMachine::open(b.path(), opts()).unwrap();
        let t0 = 1_700_000_000_000i64;
        let mut es = Vec::new();
        for i in 1..=200u64 {
            let op = match i % 4 {
                0 => Op::ChainAppend { stream: "audit".into(), at: 0, task: None, actor: "x".into(), kind: "k".into(), data: format!("{{\"i\":{i}}}") },
                1 => Op::CacheSet { key: format!("c{i}"), val: vec![1], ttl_ms: 50 },
                2 => Op::CounterAdd { items: vec![CounterW { name: "b".into(), delta: 3, limit: Some(250), expires_at: Some(t0 + 300) }] },
                _ => Op::SetMark { set: "seen".into(), key: format!("e{}", i % 7).into_bytes(), ttl_ms: 40 },
            };
            es.push(Entry { log_id: lid(1, i), payload: EntryPayload::Normal(Cmd { at: t0 + i as i64, ver: 1, client: if i % 10 == 0 { Some((9, i % 50)) } else { None }, op }) });
        }
        kurwa_core::set_clock(t0 - 5_000_000);
        sa.apply(futures_util::stream::iter(es.clone().into_iter().map(|e| Ok((e, None))))).await.unwrap();
        kurwa_core::set_clock(t0 + 9_000_000);
        sb.apply(futures_util::stream::iter(es.into_iter().map(|e| Ok((e, None))))).await.unwrap();
        kurwa_core::set_clock(0);
        let dump = |sm: &StateMachine| {
            sm.with_store(|s| {
                let st = s.stats();
                (st.cache_entries, st.counters, s.counter_get("b"), s.chain_last("audit").unwrap(), s.set_len("seen"), st.lsn)
            })
            .unwrap()
        };
        assert_eq!(dump(&sa), dump(&sb));
        let _ = Arc::new(());
    });
}
