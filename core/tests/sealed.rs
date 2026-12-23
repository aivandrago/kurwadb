//! Sealed collections (ADR 0017 §3): only sealed bodies, no text, no vectors; the store keeps the envelope as given.

use kurwa_core::sealed::{open, seal, Envelope};
use kurwa_core::*;

fn never() -> Options {
    Options { durability: Durability::Never, compact_bytes: 1 << 30 }
}

fn env(ct: &[u8]) -> String {
    seal(&Envelope { key_id: "conn-key-1".into(), nonce: vec![7; 12], ciphertext: ct.to_vec() }).unwrap()
}

fn body(b: &str) -> DocIn {
    DocIn { body: b.as_bytes().to_vec(), fields: vec![("name".into(), Val::Str("gitea".into()))], ..Default::default() }
}

#[test]
fn a_sealed_collection_takes_only_sealed_bodies() {
    let d = tempfile::tempdir().unwrap();
    {
        let st = Store::open(d.path(), never()).unwrap();
        st.schema_set("cfg.connections", Some(Schema { sealed: true, ..Default::default() })).unwrap();
        st.put("cfg.connections", 1, body(&env(b"\x01\x02ciphertext"))).unwrap();
        assert_eq!(open(&st.get("cfg.connections", 1).unwrap().body).unwrap().ciphertext, b"\x01\x02ciphertext");
        // plain text, JSON with a secret, a damaged envelope: refused, nothing written
        for bad in ["{\"token\":\"abc\"}", "plain", &env(b"x").replace("conn-key-1", "")] {
            assert!(matches!(st.put("cfg.connections", 2, body(bad)), Err(Error::Invalid(_))), "{bad}");
        }
        assert!(st.get("cfg.connections", 2).is_none());
        // no text or vector next to the ciphertext
        let mut t = body(&env(b"x"));
        t.text = vec![(1.0, "the password".into())];
        assert!(st.put("cfg.connections", 3, t).is_err());
        let mut v = body(&env(b"x"));
        v.vector = Some(vec![1.0, 0.0]);
        assert!(st.put("cfg.connections", 3, v).is_err());
        // in a transaction too
        let r = st.txn(vec![TxnOp::Put { coll: "cfg.connections".into(), id: TxnId::Id(4), doc: body("{\"seed\":\"JBSWY3DPEHPK3PXP\"}") }], &[]);
        assert!(r.is_err());
        // a schema that says sealed over plain records is refused
        st.put("auth.users", 1, body("{\"totp\":\"JBSWY3DPEHPK3PXP\"}")).unwrap();
        assert!(st.schema_set("auth.users", Some(Schema { sealed: true, ..Default::default() })).is_err());
        st.put("auth.users", 1, body(&env(b"seed"))).unwrap();
        st.schema_set("auth.users", Some(Schema { sealed: true, ..Default::default() })).unwrap();
        st.compact().unwrap();
    }
    let st = Store::open(d.path(), never()).unwrap();
    assert!(st.schema("cfg.connections").unwrap().sealed);
    assert!(st.put("cfg.connections", 5, body("plain")).is_err(), "kept across reopen");
    // the ciphertext is never in a log or snapshot as plain text: only its envelope is
    let snap = std::fs::read(d.path().join("snapshot")).unwrap();
    assert!(!snap.windows(4).any(|w| w == b"seed"));
}
