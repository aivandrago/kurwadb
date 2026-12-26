//! Checkers for client histories (ADR 0016 §9.1): the simulation and `kurwa-bench` record what clients did and
//! these decide whether a linearizable store could have answered that way.
//!
//! The counter is increment-only and every add returns the value after it, so the values put the adds in one
//! order; a history is linearizable exactly when that order agrees with real time, leaves no gap that an add with
//! an unknown outcome does not explain, and every read sits between the adds that finished before it started and
//! those that started after it finished. This is the specialised form of a general checker (Porcupine's search)
//! for this one data type: it needs no search and checks long histories in milliseconds.

use serde::{Deserialize, Serialize};

/// Times are any monotonic unit (µs, ms) shared by all clients of one history.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CounterHistory {
    /// acknowledged adds: (invoke, complete, delta, value after)
    pub adds: Vec<(u128, u128, i64, i64)>,
    /// adds whose outcome is unknown (a timeout, a lost answer): they may or may not have happened
    pub unknown_adds: usize,
    /// linearizable reads: (invoke, complete, value)
    pub reads: Vec<(u128, u128, i64)>,
}

pub fn check_counter(h: &CounterHistory) -> Result<(), String> {
    let mut adds = h.adds.clone();
    adds.sort_by_key(|a| a.3);
    for w in adds.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.3 == b.3 {
            return Err(format!("two adds returned {}", a.3));
        }
        if b.3 - b.2 < a.3 {
            return Err(format!("add +{} -> {} overlaps add -> {}", b.2, b.3, a.3));
        }
        if h.unknown_adds == 0 && b.3 - b.2 != a.3 {
            return Err(format!("a gap between {} and {}", a.3, b.3 - b.2));
        }
    }
    if h.unknown_adds == 0 {
        if let Some(a) = adds.first() {
            if a.3 - a.2 != 0 {
                return Err("the first add does not start at 0".into());
            }
        }
    }
    // real time: an add that finished before another started is earlier in the value order. With the adds in
    // value order, it is enough that no add finished before the start of an earlier one: keep the latest start so far.
    let mut max_invoke: Option<(u128, i64)> = None;
    for a in &adds {
        if let Some((inv, v)) = max_invoke {
            if a.1 < inv {
                return Err(format!("add -> {} finished before add -> {v} started, but is later in the order", a.3));
            }
        }
        if max_invoke.is_none_or(|(inv, _)| a.0 > inv) {
            max_invoke = Some((a.0, a.3));
        }
    }
    // reads: by start time, against the adds sorted by completion and by invocation
    let mut by_complete: Vec<(u128, i64)> = adds.iter().map(|a| (a.1, a.3)).collect();
    by_complete.sort();
    let mut done_max = vec![i64::MIN; by_complete.len()];
    let mut m = i64::MIN;
    for (i, (_, v)) in by_complete.iter().enumerate() {
        m = m.max(*v);
        done_max[i] = m;
    }
    let mut by_invoke: Vec<(u128, i64)> = adds.iter().map(|a| (a.0, a.3 - a.2)).collect();
    by_invoke.sort();
    let mut later_min = vec![i64::MAX; by_invoke.len() + 1];
    for i in (0..by_invoke.len()).rev() {
        later_min[i] = later_min[i + 1].min(by_invoke[i].1);
    }
    for rd in &h.reads {
        // adds that completed before the read started: the read sees at least the largest of them
        let k = by_complete.partition_point(|(c, _)| *c < rd.0);
        if k > 0 && rd.2 < done_max[k - 1] {
            return Err(format!("read {} started after an add -> {} finished", rd.2, done_max[k - 1]));
        }
        // adds that started after the read finished: the read sees none of them
        let j = by_invoke.partition_point(|(i, _)| *i <= rd.1);
        if j < by_invoke.len() && rd.2 > later_min[j] {
            return Err(format!("read {} finished before an add from {} started", rd.2, later_min[j]));
        }
    }
    let mut reads = h.reads.clone();
    reads.sort_by_key(|r| r.1);
    let mut best = i64::MIN;
    let mut by_start = h.reads.clone();
    by_start.sort_by_key(|r| r.0);
    let mut k = 0;
    for r in &by_start {
        while k < reads.len() && reads[k].1 < r.0 {
            best = best.max(reads[k].2);
            k += 1;
        }
        if r.2 < best {
            return Err(format!("read {} after a read of {best} had finished", r.2));
        }
    }
    Ok(())
}

/// An acknowledged lease grant: (owner, fence, start, end) in the cluster's command time (`end` = `exp`).
pub type Grant = (String, u64, i64, i64);

/// Two owners never hold a lease at the same command time, and a later grant to another owner has a larger fence.
/// Renewals by the holder keep its fence. (Histories without releases: a release ends a holding early.)
pub fn check_leases(grants: &[Grant]) -> Result<(), String> {
    let mut g = grants.to_vec();
    g.sort_by_key(|x| (x.2, x.1));
    for (i, a) in g.iter().enumerate() {
        for b in &g[i + 1..] {
            if b.2 >= a.3 {
                break;
            }
            if a.0 != b.0 {
                return Err(format!("{} (fence {}) and {} (fence {}) both hold it at {}", a.0, a.1, b.0, b.1, b.2));
            }
        }
    }
    let mut by_fence: Vec<&Grant> = g.iter().collect();
    by_fence.sort_by_key(|x| x.1);
    for w in by_fence.windows(2) {
        if w[0].1 == w[1].1 && w[0].0 != w[1].0 {
            return Err(format!("fence {} granted to {} and {}", w[0].1, w[0].0, w[1].0));
        }
        if w[0].1 < w[1].1 && w[1].2 < w[0].2 && w[0].0 != w[1].0 {
            return Err(format!("fence {} starts before fence {}", w[1].1, w[0].1));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_histories() {
        let ok = CounterHistory { adds: vec![(0, 10, 1, 1), (5, 20, 1, 2), (21, 30, 2, 4)], unknown_adds: 0, reads: vec![(11, 12, 1), (31, 32, 4), (0, 40, 2)] };
        check_counter(&ok).unwrap();
        // the second add finished before the first started but got the larger value
        let rt = CounterHistory { adds: vec![(50, 60, 1, 1), (0, 10, 1, 2)], ..Default::default() };
        assert!(check_counter(&rt).is_err());
        // a stale read: it started after the add to 2 finished
        let stale = CounterHistory { adds: vec![(0, 10, 1, 1), (11, 20, 1, 2)], unknown_adds: 0, reads: vec![(21, 22, 1)] };
        assert!(check_counter(&stale).is_err());
        // a read from the future
        let future = CounterHistory { adds: vec![(0, 10, 1, 1), (30, 40, 1, 2)], unknown_adds: 0, reads: vec![(11, 12, 2)] };
        assert!(check_counter(&future).is_err());
        // a gap is fine only with unknown adds
        let gap = CounterHistory { adds: vec![(0, 10, 1, 1), (20, 30, 1, 3)], unknown_adds: 0, reads: vec![] };
        assert!(check_counter(&gap).is_err());
        check_counter(&CounterHistory { unknown_adds: 1, ..gap }).unwrap();
        // reads going back
        let back = CounterHistory { adds: vec![(0, 10, 1, 1), (0, 10, 1, 2)], unknown_adds: 0, reads: vec![(11, 12, 2), (13, 14, 1)] };
        assert!(check_counter(&back).is_err());
    }

    #[test]
    fn lease_histories() {
        let g = |o: &str, f, s, e| (o.to_string(), f, s, e);
        check_leases(&[g("a", 5, 0, 100), g("a", 5, 50, 150), g("b", 9, 150, 250)]).unwrap();
        assert!(check_leases(&[g("a", 5, 0, 100), g("b", 9, 99, 200)]).is_err());
        assert!(check_leases(&[g("a", 9, 0, 100), g("b", 5, 100, 200)]).is_err());
    }
}
