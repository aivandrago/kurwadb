//! Property tests: the hash chain, the counters and recovery from a torn log, against simple models.

use kurwa_core::*;
use proptest::prelude::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

#[derive(Debug, Clone)]
struct Add {
    name: u8,
    delta: i64,
    limit: Option<i64>,
}

fn add() -> impl Strategy<Value = Add> {
    (0u8..4, -50i64..200, proptest::option::of(0i64..1000)).prop_map(|(name, delta, limit)| Add { name, delta, limit })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Every add is applied in full or not at all; a counter never ends above a limit its add named; the values
    /// survive a reopen and a compaction.
    #[test]
    fn counters_match_a_model(batches in proptest::collection::vec(proptest::collection::vec(add(), 1..4), 1..40)) {
        let d = tempfile::tempdir().unwrap();
        let mut model = [0i64; 4];
        {
            let s = Store::open(d.path(), never()).unwrap();
            for (i, b) in batches.iter().enumerate() {
                let items: Vec<CounterItem> = b.iter().map(|a| CounterItem { name: format!("c{}", a.name), delta: a.delta, limit: a.limit, expires_at: None }).collect();
                let mut next = model;
                let mut ok = true;
                for a in b {
                    next[a.name as usize] += a.delta;
                    if a.limit.is_some_and(|l| next[a.name as usize] > l) { ok = false; }
                }
                let r = s.counter_add(&items).unwrap();
                prop_assert_eq!(r.ok, ok);
                if ok { model = next; }
                for k in 0..4 { prop_assert_eq!(s.counter_get(&format!("c{k}")), model[k]); }
                if i == batches.len() / 2 { s.compact().unwrap(); }
            }
        }
        let s = Store::open(d.path(), never()).unwrap();
        for k in 0..4 { prop_assert_eq!(s.counter_get(&format!("c{k}")), model[k]); }
    }

    /// A chain of any rows verifies; changing any one row's content (with a valid frame checksum) is found at that row.
    #[test]
    fn chain_detects_any_change(rows in proptest::collection::vec(("[a-z.]{1,12}", "\\PC{0,40}", proptest::option::of("[A-Z]{2}-[0-9]{1,4}")), 1..30), pick in any::<prop::sample::Index>()) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path(), never()).unwrap();
        let mut out = vec![];
        for (i, (kind, text, task)) in rows.iter().enumerate() {
            let mut data = String::new();
            chain::json_str(&mut data, text);
            out.push(s.chain_append("audit", 1_700_000_000_000 + i as i64, task.clone(), "core".into(), kind.clone(), format!("{{\"t\":{data}}}")).unwrap());
        }
        prop_assert!(s.chain_verify("audit").unwrap().ok);
        // the same rows imported elsewhere give the same hashes
        for r in &out { s.chain_import("copy", r.clone()).unwrap(); }
        prop_assert_eq!(s.chain_last("copy").unwrap(), s.chain_last("audit").unwrap());
        // a changed row is refused on import at that row
        let i = pick.index(out.len());
        let mut bad = out[i].clone();
        bad.kind.push('x');
        let d2 = tempfile::tempdir().unwrap();
        let s2 = Store::open(d2.path(), never()).unwrap();
        for (j, r) in out.iter().enumerate() {
            let res = s2.chain_import("x", if j == i { bad.clone() } else { r.clone() });
            if j < i { prop_assert!(res.is_ok()); } else { prop_assert!(res.is_err()); break; }
        }
    }

    /// A log cut at any byte (a crash mid-write) opens, and holds exactly the writes whose frames are whole.
    #[test]
    fn torn_log_recovers_a_prefix(n in 1usize..30, cut_frac in 0.0f64..1.0) {
        let d = tempfile::tempdir().unwrap();
        let mut ends = vec![];
        {
            let s = Store::open(d.path(), never()).unwrap();
            for i in 0..n {
                s.cache_set(&format!("k{i:03}"), format!("value {i}").as_bytes(), 0).unwrap();
                ends.push(s.stats().wal_bytes);
            }
        }
        let p = d.path().join("wal-00000000.log");
        let len = std::fs::metadata(&p).unwrap().len();
        let cut = (len as f64 * cut_frac) as u64;
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(cut).unwrap();
        let s = Store::open(d.path(), never()).unwrap();
        let whole = ends.iter().filter(|e| **e <= cut).count();
        prop_assert_eq!(s.cache_scan("k", 1000).len(), whole);
        prop_assert_eq!(s.stats().wal_bytes, if whole == 0 { 0 } else { ends[whole - 1] });
        // and it takes new writes after the cut
        s.cache_set("after", b"1", 0).unwrap();
    }
}
