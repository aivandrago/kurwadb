//! Key sets (ADR 0017 step 2): `seen`, `once_post`, `deny` as compact point reads.

use std::collections::HashMap;

use kurwa_core::readonly::ReadOptions;
use kurwa_core::*;
use proptest::prelude::*;

fn opts() -> Options {
    Options { durability: Durability::Never, compact_bytes: 16 << 20 }
}

#[test]
fn mark_get_delete_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = Store::open(d.path(), opts()).unwrap();
        assert!(!s.stats().v3);
        // the first time a key is marked it is put; again while it counts: not
        assert!(s.set_mark("fx.seen", b"gitea\0issue-1", 100, 200, 100).unwrap());
        assert!(s.stats().v3, "key sets use the phase-3 format");
        assert!(!s.set_mark("fx.seen", b"gitea\0issue-1", 150, 250, 150).unwrap());
        assert_eq!(s.set_get("fx.seen", b"gitea\0issue-1").unwrap(), keyset::Entry { at: 100, exp: 200, val: None });
        // past its expiry by the caller's clock it counts as never seen: marked again
        assert!(s.set_mark("fx.seen", b"gitea\0issue-1", 200, 300, 200).unwrap());
        assert_eq!(s.set_get("fx.seen", b"gitea\0issue-1").unwrap().at, 200);
        assert!(s.set_get("fx.seen", b"gitea\0issue-2").is_none());
        assert!(s.set_get("other", b"gitea\0issue-1").is_none());
        s.set_put("fx.deny", &[(b"repo:a".as_slice(), 5, 0, Some("frozen")), (b"repo:b".as_slice(), 6, 0, Some("owner said no"))]).unwrap();
        let (i, e) = s.set_first("fx.deny", &[b"repo:x".as_slice(), b"repo:b".as_slice(), b"repo:a".as_slice()], 10).unwrap();
        assert_eq!((i, e.val.as_deref()), (1, Some("owner said no")));
        assert!(s.set_first("fx.deny", &[b"repo:x".as_slice()], 10).is_none());
        assert_eq!(s.set_len("fx.deny"), 2);
        assert_eq!(s.set_del("fx.deny", &[b"repo:a".as_slice(), b"repo:zz".as_slice()]).unwrap(), 1);
        assert_eq!(s.set_len("fx.deny"), 1);
        s.set_put("fx.once_post", &[(b"k1".as_slice(), 1, 0, None)]).unwrap();
        s.set_drop("fx.once_post").unwrap();
        assert_eq!(s.set_len("fx.once_post"), 0);
        assert_eq!(s.stats().set_keys, 2);
        s.sync().unwrap();
    }
    let check = |s: &Store| {
        assert_eq!(s.set_get("fx.seen", b"gitea\0issue-1").unwrap(), keyset::Entry { at: 200, exp: 300, val: None });
        assert_eq!(s.set_get("fx.deny", b"repo:b").unwrap().val.as_deref(), Some("owner said no"));
        assert!(s.set_get("fx.deny", b"repo:a").is_none());
        assert_eq!(s.set_len("fx.once_post"), 0);
    };
    {
        let s = Store::open(d.path(), opts()).unwrap();
        check(&s);
        let (ro, _) = Store::open_read_only(d.path(), ReadOptions::default()).unwrap();
        check(&ro);
        drop(ro);
        s.compact().unwrap();
        check(&s);
    }
    let s = Store::open(d.path(), opts()).unwrap();
    check(&s);
    // the scan gives the key hashes (SHA-256's first 128 bits) in order
    let mut hs = vec![];
    s.set_scan("fx.deny", |h, e| hs.push((format!("{h:032x}"), e.val.clone())));
    assert_eq!(hs, vec![(format!("{:032x}", keyset::key_hash(b"repo:b")), Some("owner said no".into()))]);
    // SHA-256("abc") = ba7816bf8f01cfea414140de5dae2223 b00361a3…
    assert_eq!(format!("{:032x}", keyset::key_hash(b"abc")), "ba7816bf8f01cfea414140de5dae2223");
}

#[test]
fn entries_stay_until_deleted_whatever_the_store_clock() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let now = now_ms();
    s.set_put("fx.seen", &[(b"old".as_slice(), now - 10, now - 1, None), (b"new".as_slice(), now, now + 3_600_000, None), (b"forever".as_slice(), now, 0, None)]).unwrap();
    assert_eq!(s.set_len("fx.seen"), 3);
    s.compact().unwrap();
    // a follower deletes by its own clock (dop's sweep): the store keeps what the follower still has
    assert_eq!(s.set_len("fx.seen"), 3);
    assert_eq!(s.set_get("fx.seen", b"old").unwrap().exp, now - 1);
    assert!(s.set_mark("fx.seen", b"old", now, now + 10, now).unwrap(), "expired by the caller's now: marked again");
    assert_eq!(s.set_del("fx.seen", &[b"forever".as_slice()]).unwrap(), 1);
    drop(s);
    let s = Store::open(d.path(), opts()).unwrap();
    assert_eq!(s.set_len("fx.seen"), 2);
}

#[test]
fn thirty_thousand_keys_fit_in_four_megabytes() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path(), opts()).unwrap();
    let keys: Vec<String> = (0..30_000).map(|i| format!("gitea-intake\0https://git.example.com/org/repo-{}/issues/{i}#comment-{}", i % 97, i * 7)).collect();
    for part in keys.chunks(1000) {
        let items: Vec<(&[u8], i64, i64, Option<&str>)> = part.iter().map(|k| (k.as_bytes(), 1, 2_000_000_000_000, None)).collect();
        s.set_put("fx.seen", &items).unwrap();
    }
    assert_eq!(s.set_len("fx.seen"), 30_000);
    let m = s.set_memory();
    assert!(m <= 4 << 20, "{m} bytes");
    s.compact().unwrap();
    assert!(s.set_memory() <= 4 << 20);
    assert!(s.set_get("fx.seen", keys[12_345].as_bytes()).is_some());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]
    #[test]
    fn marks_match_a_model(steps in prop::collection::vec((0u8..5, 0u8..20, 0i64..50), 1..120)) {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path(), opts()).unwrap();
        // the caller's clock moves on; expiries are far from the store's clock, so compaction keeps everything
        let base = now_ms() + 1_000_000_000;
        let mut model: HashMap<u8, (i64, i64)> = HashMap::new();
        let mut t = base;
        for (op, k, dt) in steps {
            t += dt;
            let key = [b'k', k];
            match op {
                0 | 1 => {
                    let fresh = model.get(&k).map_or(true, |e| e.1 <= t);
                    prop_assert_eq!(s.set_mark("s", &key, t, t + 30, t).unwrap(), fresh);
                    if fresh { model.insert(k, (t, t + 30)); }
                }
                2 => { prop_assert_eq!(s.set_del("s", &[key.as_slice()]).unwrap(), usize::from(model.remove(&k).is_some())); }
                3 => s.compact().unwrap(),
                _ => { drop(s); s = Store::open(d.path(), opts()).unwrap(); }
            }
            for i in 0u8..20 {
                prop_assert_eq!(s.set_get("s", &[b'k', i]).map(|e| (e.at, e.exp)), model.get(&i).copied());
            }
        }
    }
}
