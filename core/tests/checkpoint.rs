//! Chain retention (ADR 0017 §5.1, need 3): checkpoints close old rows, the rest still verifies.

use kurwa_core::readonly::ReadOptions;
use kurwa_core::*;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

fn fill(s: &Store, n: u64, from: u64) {
    for i in from..from + n {
        s.chain_append("audit", 1_000 + i as i64, Some(format!("t{}", i % 7)), "worker".into(), "session.out".into(), format!("{{\"i\":{i},\"pad\":\"{}\"}}", "x".repeat(200))).unwrap();
    }
}

#[test]
fn checkpoint_closes_rows_and_the_rest_verifies() {
    let d = tempfile::tempdir().unwrap();
    let key: &[u8] = b"0123456789abcdef0123456789abcdef";
    let rows_before;
    {
        let s = Store::open(d.path(), opts()).unwrap();
        fill(&s, 100, 1);
        rows_before = s.chain_read("audit", 1, 1000).unwrap();
        assert_eq!(rows_before.len(), 100);
        assert!(s.chain_checkpoint("audit", 0, None, false).is_err());
        assert!(s.chain_checkpoint("audit", 101, None, false).is_err());
        let c = s.chain_checkpoint("audit", 40, Some(("k1", key)), false).unwrap();
        assert_eq!((c.seq, c.rows, c.hash, c.at), (40, 40, rows_before[39].hash, rows_before[39].at));
        assert_eq!(c.prev, chain::GENESIS);
        assert!(c.signed_by(key) && !c.signed_by(b"other"));
        assert!(s.chain_checkpoint("audit", 40, None, false).is_err(), "a checkpoint must move forward");
        assert_eq!(s.chain_first("audit").unwrap(), 41);
        assert_eq!(s.chain_len("audit").unwrap(), 100);
        // reads start at the first row kept; the rows are the same rows
        let r = s.chain_read("audit", 1, 1000).unwrap();
        assert_eq!(r.len(), 60);
        assert_eq!(r, rows_before[40..].to_vec());
        assert_eq!(s.chain_read("audit", 50, 3).unwrap(), rows_before[49..52].to_vec());
        assert_eq!(s.chain_seq_at("audit", 1_000 + 70).unwrap(), 70);
        let v = s.chain_verify("audit").unwrap();
        assert!(v.ok, "{v:?}");
        assert_eq!((v.rows, v.from, v.checkpoints, v.unchecked), (100, 41, 1, 1));
        // appends go on from the last row as before
        fill(&s, 10, 101);
        assert_eq!(s.chain_last("audit").unwrap().0, 110);
    }
    let file_after_one;
    {
        let s = Store::open(d.path(), opts()).unwrap();
        file_after_one = s.stats().chain_bytes;
        assert_eq!(s.chain_first("audit").unwrap(), 41);
        assert_eq!(s.chain_len("audit").unwrap(), 110);
        let k = |id: &str| (id == "k1").then(|| key.to_vec());
        let v = s.chain_verify_with("audit", &k).unwrap();
        assert!(v.ok && v.unchecked == 0, "{v:?}");
        let bad = |_: &str| Some(b"wrong".to_vec());
        let v = s.chain_verify_with("audit", &bad).unwrap();
        assert!(!v.ok && v.broken_at == Some(40), "{v:?}");
        // a second checkpoint, unsigned, with an archive of the rows it closes
        let c2 = s.chain_checkpoint("audit", 90, None, true).unwrap();
        assert_eq!((c2.rows, c2.prev), (50, s.chain_checkpoints("audit").unwrap()[0].id));
        assert_eq!(c2.key_id, "");
        assert!(s.chain_verify_with("audit", &k).unwrap().ok);
        assert_eq!(s.chain_read("audit", 1, 1000).unwrap().len(), 20);
        // the chain file holds 20 rows of the 70 it held
        assert!(s.stats().chain_bytes * 3 < file_after_one, "{} of {file_after_one}", s.stats().chain_bytes);
    }
    // the archive holds rows 41..=90 as the same frames: its last row's hash is the checkpoint's
    let arch = d.path().join("chain-audit.000000000041-000000000090.arch");
    assert!(arch.exists());
    let mut seqs = vec![];
    let mut last = [0u8; 32];
    log::Log::open_read_only(&arch, |_, b| {
        let mut r = enc::R::new(b);
        seqs.push(r.u64().unwrap());
        last = b[b.len() - 32..].try_into().unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(seqs, (41..=90).collect::<Vec<_>>());
    assert_eq!(last, rows_before[89].hash);
    // a read-only open sees the same chain
    let (ro, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
    assert_eq!(ro.chain_first("audit").unwrap(), 91);
    let v = ro.chain_verify("audit").unwrap();
    assert!(v.ok && v.rows == 110 && v.checkpoints == 2, "{v:?}");
}

#[test]
fn a_crash_before_the_chain_file_is_written_again_is_repaired_on_open() {
    let d = tempfile::tempdir().unwrap();
    let saved = d.path().join("saved.log");
    let rows;
    {
        let s = Store::open(d.path(), opts()).unwrap();
        fill(&s, 30, 1);
        rows = s.chain_read("audit", 1, 100).unwrap();
        // the chain file as it was before the checkpoint: as if the rename never happened
        std::fs::copy(d.path().join("chain-audit.log"), &saved).unwrap();
        s.chain_checkpoint("audit", 12, None, false).unwrap();
    }
    std::fs::rename(&saved, d.path().join("chain-audit.log")).unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        assert_eq!(s.chain_first("audit").unwrap(), 13);
        assert_eq!(s.chain_read("audit", 1, 100).unwrap(), rows[12..].to_vec());
        assert!(s.chain_verify("audit").unwrap().ok);
        fill(&s, 1, 31);
    }
    // the open wrote the file again without the closed rows
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.chain_len("audit").unwrap(), 31);
    assert!(s.chain_verify("audit").unwrap().ok);
    let mut n = 0;
    log::Log::open_read_only(&d.path().join("chain-audit.log"), |_, _| {
        n += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(n, 19);
}

#[test]
fn a_changed_checkpoint_or_a_row_that_does_not_follow_it_is_found() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        fill(&s, 20, 1);
        s.chain_checkpoint("audit", 10, None, false).unwrap();
        fill(&s, 5, 21);
    }
    // a checkpoint whose fields were changed (the frame is valid, its id no longer matches): refused at open
    let cp = d.path().join("chain-audit.ckpt");
    let mut frames = vec![];
    log::Log::open_read_only(&cp, |_, b| {
        frames.push(b.to_vec());
        Ok(())
    })
    .unwrap();
    let mut b = frames[0].clone();
    b[8] ^= 1; // a byte of the row hash
    std::fs::remove_file(&cp).unwrap();
    {
        let (mut l, _) = log::Log::open(&cp, |_, _| Ok(())).unwrap();
        l.append(&b).unwrap();
        l.dirty = true;
        l.sync().unwrap();
    }
    match Store::open(d.path(), opts()) {
        Err(Error::Corrupt(m)) => assert!(m.contains("checkpoint"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("a changed checkpoint was accepted"),
    }
}

#[test]
fn transactions_and_compaction_with_checkpoints() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        for i in 0..20 {
            let r = s.txn(vec![TxnOp::ChainAppend { stream: "work".into(), at: i, task: None, actor: "a".into(), kind: "k".into(), data: format!("{{\"i\":{i}}}") }], &[]).unwrap();
            assert!(r.ok);
        }
        s.chain_checkpoint("work", 15, None, false).unwrap();
        let r = s.txn(vec![TxnOp::ChainAppend { stream: "work".into(), at: 99, task: None, actor: "a".into(), kind: "k".into(), data: "null".into() }], &[]).unwrap();
        assert!(r.ok);
    }
    // the log still holds the transactions' chain rows (no compaction yet): replay skips the closed ones
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!((s.chain_first("work").unwrap(), s.chain_len("work").unwrap()), (16, 21));
    assert!(s.chain_verify("work").unwrap().ok);
    s.compact().unwrap();
    drop(s);
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.chain_len("work").unwrap(), 21);
    assert!(s.chain_verify("work").unwrap().ok);
}
