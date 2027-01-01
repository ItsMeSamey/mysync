//! Offline contract only. No device, provider, real media or enrollment.
//! python3 -B ../mygallery/desktop/fixtures/provider_cases.py > /tmp/gallery.json
//! GALLERY_CASES=/tmp/gallery.json cargo test --test gallery_policy -- --include-ignored
#[path = "../src/service/gallery_record.rs"]
mod policy;
use base64::{Engine, engine::general_purpose::STANDARD};
use policy::{Decision::*, Operation::*, Origin, Pair, Prior, decide};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[test]
fn requires_current_pair_and_verified_prior_before_access() {
    let (a, p, d) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
    let pair = Pair {
        account: &a,
        phone: &p,
        desktop: &d,
    };
    let phone = Origin {
        account: &a,
        device: &p,
    };
    let desktop = Origin {
        account: &a,
        device: &d,
    };
    let other = Origin {
        account: &d,
        device: &p,
    };
    let key = format!("head.{p}");
    assert!(pair.wakes(&d, &p, &key));
    assert!(pair.wakes(&p, &d, &format!("ack.{d}.{p}")));
    assert!(!pair.wakes(&p, &d, &format!("stored.{d}.{p}")));
    assert!(!pair.wakes(&d, &p, &format!("head.{p}.extra")));
    assert!(!pair.wakes(&d, &d, &key));
    let get = |binding, actor, prior| decide(binding, actor, &key, prior, Get);
    assert_eq!(get(Some(pair), Some(desktop), Prior::Absent), Absent);
    assert_eq!(get(None, Some(phone), Prior::Absent), Reject);
    assert_eq!(get(Some(pair), None, Prior::Absent), Reject);
    assert_eq!(get(Some(pair), Some(other), Prior::Absent), Reject);
    assert_eq!(
        get(
            Some(Pair {
                desktop: &p,
                ..pair
            }),
            Some(phone),
            Prior::Absent
        ),
        Reject
    );
    for prior in [
        Prior::Unverified,
        Prior::Verified(other, b"1 0"),
        Prior::Verified(desktop, b"1 0"),
        Prior::Verified(phone, b"1 01"),
    ] {
        assert_eq!(get(Some(pair), Some(desktop), prior), Reject);
    }
    assert_eq!(
        decide(
            Some(pair),
            Some(phone),
            &key,
            Prior::Unverified,
            Put(b"1 2")
        ),
        Reject
    );
    assert_eq!(
        decide(
            Some(pair),
            Some(phone),
            &key,
            Prior::Verified(phone, b"1 9"),
            Put(b"1 10")
        ),
        Commit { wake: Some(&d) }
    );
}

#[test]
fn exact_keys_and_numeric_bounds() {
    let (a, p, d, h) = (
        "a".repeat(64),
        "b".repeat(64),
        "c".repeat(64),
        "d".repeat(64),
    );
    let pair = Pair {
        account: &a,
        phone: &p,
        desktop: &d,
    };
    let put = |device, key: &str, value: &[u8]| {
        decide(
            Some(pair),
            Some(Origin {
                account: &a,
                device,
            }),
            key,
            Prior::Absent,
            Put(value),
        )
    };
    let part = format!("part.{h}.0");
    let full = vec![0; 1 << 20];
    assert_eq!(put(&p, &part, &full), Commit { wake: None });
    assert_eq!(put(&p, &part, &[]), Reject);
    assert_eq!(put(&p, &part, &vec![0; (1 << 20) + 1]), Reject);
    assert_eq!(
        put(&p, &format!("part.{h}.8796093022207"), b"x"),
        Commit { wake: None }
    );
    for k in [
        format!("part.{h}.8796093022208"),
        format!("part.{h}.01"),
        format!("part.{h}.0."),
        format!("part.{}.1", h.to_uppercase()),
    ] {
        assert_eq!(put(&p, &k, b"x"), Reject);
    }
    let head = format!("head.{p}");
    for invalid in [
        "1 +1",
        "1 01",
        "1 -1",
        "1 1\n",
        "1 9223372036854775808",
        "2 1",
        "1 ",
    ] {
        assert_eq!(put(&p, &head, invalid.as_bytes()), Reject);
    }
    assert_eq!(
        put(&p, &head, b"1 9223372036854775807"),
        Commit { wake: Some(&d) }
    );
    assert_eq!(put(&d, &format!("ack.{d}.{d}"), b"1 1"), Reject);
    let stored = format!("stored.{d}.{h}");
    for invalid in [format!("1 {h} 0"), format!("1 {a} 1"), format!("1 {h} 01")] {
        assert_eq!(put(&d, &stored, invalid.as_bytes()), Reject);
    }
    assert_eq!(
        put(&d, &stored, format!("1 {h} 9223372036854775807").as_bytes()),
        Commit { wake: None }
    );
    let key = format!("image.{p}.0");
    let value = format!("1 {h} 1");
    let old = || {
        Prior::Verified(
            Origin {
                account: &a,
                device: &p,
            },
            value.as_bytes(),
        )
    };
    let actor = Some(Origin {
        account: &a,
        device: &p,
    });
    assert_eq!(
        decide(Some(pair), actor, &key, old(), Put(value.as_bytes())),
        Unchanged
    );
    assert_eq!(decide(Some(pair), actor, &key, old(), Delete), Reject);
    assert_eq!(
        decide(
            Some(pair),
            actor,
            &key,
            old(),
            Put(format!("1 {h} 2").as_bytes())
        ),
        Reject
    );
}

#[test]
#[ignore = "requires MyGallery's generated provider_cases.json"]
fn gallery_vectors() {
    let raw = std::fs::read(std::env::var("GALLERY_CASES").unwrap()).unwrap();
    let fixture: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(fixture["resource"], "mygallery-images-v1");
    assert_eq!(fixture["namespace"], "mygallery");
    let pair = Pair {
        account: fixture["account"].as_str().unwrap(),
        phone: fixture["phone"].as_str().unwrap(),
        desktop: fixture["desktop"].as_str().unwrap(),
    };
    let cases = fixture["operations"].as_array().unwrap();
    assert_eq!(cases.len(), 72);
    let mut rows = HashMap::<&str, (Origin, Vec<u8>)>::new();
    let state = |row: Option<&(Origin, Vec<u8>)>| {
        row.map(|(actor,data)|json!({"origin":actor.device,"sha256":hex::encode(Sha256::digest(data))})).unwrap_or(Value::Null)
    };
    for (i, event) in cases.iter().enumerate() {
        let key = event["key"].as_str().unwrap();
        let actor = Origin {
            account: pair.account,
            device: event["actor"].as_str().unwrap(),
        };
        let value = event["value_base64"]
            .as_str()
            .map(|s| STANDARD.decode(s).unwrap());
        let op = match event["operation"].as_str().unwrap() {
            "get" => Get,
            "delete" => Delete,
            "put" => Put(value.as_deref().unwrap()),
            _ => panic!(),
        };
        let row = rows.get(key);
        assert_eq!(state(row), event["before"], "case {i}");
        let prior = row.map_or(Prior::Absent, |(o, v)| Prior::Verified(*o, v));
        let decision = decide(Some(pair), Some(actor), key, prior, op);
        assert_eq!(
            json!(matches!(decision, Commit { .. })),
            event["revision_changed"],
            "case {i}"
        );
        let (result, wake) = match decision {
            Reject => ("reject", None),
            Read => {
                assert_eq!(row.unwrap().1, value.unwrap());
                ("read", None)
            }
            Commit { wake } => {
                rows.insert(key, (actor, value.unwrap()));
                ("commit", wake)
            }
            Unchanged => ("unchanged", None),
            Absent => ("absent", None),
        };
        assert_eq!(result, event["expected"], "case {i}");
        assert_eq!(json!(wake), event["wake"], "case {i}");
        assert_eq!(state(rows.get(key)), event["after"], "case {i}");
    }
}

#[test]
fn receipt_requires_exact_desktop_signature_even_after_relay() {
    use ed25519_dalek::{Signer, SigningKey};
    use policy::Record;
    let phone = SigningKey::from_bytes(&[3; 32]);
    let desktop = SigningKey::from_bytes(&[4; 32]);
    let p = hex::encode(phone.verifying_key().as_bytes());
    let d = hex::encode(desktop.verifying_key().as_bytes());
    let pair = Pair {
        account: &"a".repeat(64),
        phone: &p,
        desktop: &d,
    };
    let hash = "b".repeat(64);
    let key = format!("stored.{d}.{hash}");
    let value = format!("1 {hash} 7");
    let record = Record {
        pair,
        incarnation: &"c".repeat(64),
        key: &key,
        counter: 7,
        writer: &d,
    };
    let signed = record
        .seal(value.as_bytes(), |m| desktop.sign(m).to_bytes())
        .unwrap();
    assert_eq!(record.verify(&signed), Some(value.as_bytes()));
    let forged = record
        .seal(value.as_bytes(), |m| phone.sign(m).to_bytes())
        .unwrap();
    assert!(record.verify(&forged).is_none());
    for wrong in [
        Record {
            counter: 8,
            ..record
        },
        Record {
            incarnation: &"d".repeat(64),
            ..record
        },
        Record {
            pair: Pair {
                account: &"e".repeat(64),
                ..pair
            },
            ..record
        },
        Record {
            pair: Pair {
                phone: &"f".repeat(64),
                ..pair
            },
            ..record
        },
        Record {
            writer: &p,
            ..record
        },
        Record {
            key: &format!("image.{p}.0"),
            ..record
        },
    ] {
        assert!(wrong.verify(&signed).is_none());
    }
    assert!(record.verify(&signed[..63]).is_none());
    let mut altered = signed;
    *altered.last_mut().unwrap() = b'8';
    assert!(record.verify(&altered).is_none());
}

#[test]
fn signed_parts_cannot_move_between_slots() {
    use ed25519_dalek::{Signer, SigningKey};
    use policy::Record;
    let phone = SigningKey::from_bytes(&[8; 32]);
    let p = hex::encode(phone.verifying_key().as_bytes());
    let pair = Pair {
        account: &"a".repeat(64),
        phone: &p,
        desktop: &"d".repeat(64),
    };
    let prefix = format!("part.{}", "f".repeat(64));
    let record = Record {
        pair,
        incarnation: &"b".repeat(64),
        key: &format!("{prefix}.0"),
        counter: 1,
        writer: &p,
    };
    let part = vec![7; 1 << 20];
    let signed = record.seal(&part, |m| phone.sign(m).to_bytes()).unwrap();
    assert_eq!(record.verify(&signed).unwrap().len(), part.len());
    assert!(
        Record {
            key: &format!("{prefix}.1"),
            ..record
        }
        .verify(&signed)
        .is_none()
    );
}
