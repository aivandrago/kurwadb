//! Lean records (ADR 0017 §5.1, the index memory of sessions): field names and text values are shared, and a schema
//! can leave the per-field index out (`no_field_index`). Answers must not change: `list` walks the records instead,
//! ordered indexes, unique keys and reads are the same, through compaction, reopen and schema changes.

use kurwa_core::*;
use proptest::prelude::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn ev(task: &str, seq: i64, step: Option<&str>) -> DocIn {
    let mut fields: Vec<(Name, Val)> = vec![("task".into(), Val::Str(task.into())), ("seq".into(), Val::Int(seq))];
    if let Some(s) = step {
        fields.push(("step".into(), Val::Str(s.into())));
    }
    DocIn { body: format!("{{\"task\":\"{task}\",\"seq\":{seq}}}").into_bytes(), fields, ..Default::default() }
}

fn schema(no_field_index: bool) -> Schema {
    Schema {
        version: 1,
        cold_bodies: true,
        no_field_index,
        indexes: vec![Index { name: "by_task".into(), fields: vec!["task".into(), "seq".into()] }, Index { name: "by_step".into(), fields: vec!["task".into(), "step".into(), "seq".into()] }],
        ..Default::default()
    }
}

fn s(v: &str) -> Val {
    Val::Str(v.into())
}

/// Everything a reader could ask of the collection.
fn answers(st: &Store) -> Vec<String> {
    let mut out = vec![];
    for t in ["t0", "t1", "t2", "t3"] {
        out.push(format!("{t} list {:?}", st.list("ev", "task", Some(s(t)), Some(s(t)), 1000, false)));
        out.push(format!("{t} idx {:?}", st.list_index("ev", "by_task", &[s(t)], None, None, 1000, false).unwrap()));
        out.push(format!("{t} step {:?}", st.list_index("ev", "by_step", &[s(t), s("s1")], None, None, 1000, true).unwrap()));
    }
    out.push(format!("seq range {:?}", st.list("ev", "seq", Some(Val::Int(5)), Some(Val::Int(40)), 1000, true)));
    out.push(format!("step open {:?}", st.list("ev", "step", None, None, 7, false)));
    for id in st.ids("ev") {
        let d = st.get("ev", id).unwrap();
        out.push(format!("{id} {:?} {}", d.fields, String::from_utf8_lossy(&d.body)));
    }
    out
}

#[test]
fn without_the_field_index_the_answers_are_the_same() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let with = Store::open(a.path(), never()).unwrap();
    let without = Store::open(b.path(), never()).unwrap();
    with.schema_set("ev", Some(schema(false))).unwrap();
    without.schema_set("ev", Some(schema(true))).unwrap();
    for i in 0..60i64 {
        let step = match i % 3 {
            0 => None,
            1 => Some("s1"),
            _ => Some("s2"),
        };
        let d = ev(&format!("t{}", i % 4), i, step);
        with.put("ev", i as u64, d.clone()).unwrap();
        without.put("ev", i as u64, d).unwrap();
    }
    for i in (0..60u64).step_by(7) {
        with.delete("ev", i).unwrap();
        without.delete("ev", i).unwrap();
    }
    assert_eq!(answers(&with), answers(&without));
    without.compact().unwrap();
    assert_eq!(answers(&with), answers(&without));
    drop(without);
    let without = Store::open(b.path(), never()).unwrap();
    assert!(without.schema("ev").unwrap().no_field_index);
    assert_eq!(answers(&with), answers(&without));
    // the field index comes back when the schema asks for it again, and goes again
    without.schema_set("ev", Some(schema(false))).unwrap();
    assert_eq!(answers(&with), answers(&without));
    without.schema_set("ev", Some(schema(true))).unwrap();
    assert_eq!(answers(&with), answers(&without));
    // a schema removed: a plain collection, with its field index again
    without.schema_set("ev", None).unwrap();
    assert_eq!(without.list("ev", "task", Some(s("t1")), Some(s("t1")), 1000, false), with.list("ev", "task", Some(s("t1")), Some(s("t1")), 1000, false));
}

#[test]
fn shared_values_survive_compaction_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("ev", Some(schema(true))).unwrap();
        for i in 0..200i64 {
            st.put("ev", i as u64, ev(&format!("t{}", i % 4), i, Some("s1"))).unwrap();
        }
        // every record of t3 goes: its value is held by nothing after the next compaction
        for i in (3..200u64).step_by(4) {
            st.delete("ev", i).unwrap();
        }
        st.compact().unwrap();
        st.put("ev", 1000, ev("t3", 1000, Some("s9"))).unwrap();
        st.compact().unwrap();
        assert_eq!(st.list_index("ev", "by_task", &[s("t3")], None, None, 10, false).unwrap(), vec![1000]);
        assert_eq!(st.get("ev", 1000).unwrap().fields, vec![("task".into(), s("t3")), ("seq".into(), Val::Int(1000)), ("step".into(), s("s9"))]);
    }
    let st = Store::open(d.path(), never()).unwrap();
    assert_eq!(st.list_index("ev", "by_step", &[s("t1"), s("s1")], None, None, 1000, false).unwrap().len(), 50);
    assert_eq!(st.list_index("ev", "by_task", &[s("t3")], None, None, 10, false).unwrap(), vec![1000]);
    assert_eq!(st.list("ev", "step", Some(s("s9")), Some(s("s9")), 10, false), vec![1000]);
}

#[test]
fn the_option_is_kept_alone() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("ev", Some(Schema { no_field_index: true, ..Default::default() })).unwrap();
        st.put("ev", 1, ev("t1", 1, None)).unwrap();
    }
    let st = Store::open(d.path(), never()).unwrap();
    let sc = st.schema("ev").unwrap();
    assert!(sc.no_field_index && !sc.cold_bodies);
    assert_eq!(st.list("ev", "task", None, None, 10, false), vec![1]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Random puts, deletes, compactions, reopens and flips of the option: always the answers of a store that keeps
    /// its field index.
    #[test]
    fn model(ops in prop::collection::vec((0u8..10, 0u64..40, 0u8..4, prop::option::of(0u8..3)), 1..120)) {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let with = Store::open(a.path(), never()).unwrap();
        let mut without = Store::open(b.path(), never()).unwrap();
        with.schema_set("ev", Some(schema(false))).unwrap();
        without.schema_set("ev", Some(schema(true))).unwrap();
        let mut lean = true;
        for (k, id, t, step) in ops {
            match k {
                0..=5 => {
                    let st = step.map(|x| format!("s{x}"));
                    let d = ev(&format!("t{t}"), id as i64, st.as_deref());
                    with.put("ev", id, d.clone()).unwrap();
                    without.put("ev", id, d).unwrap();
                }
                6 => {
                    with.delete("ev", id).unwrap();
                    without.delete("ev", id).unwrap();
                }
                7 => without.compact().unwrap(),
                8 => {
                    drop(without);
                    without = Store::open(b.path(), never()).unwrap();
                }
                _ => {
                    lean = !lean;
                    without.schema_set("ev", Some(schema(lean))).unwrap();
                }
            }
        }
        prop_assert_eq!(answers(&with), answers(&without));
    }
}
