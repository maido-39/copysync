//! Cross-implementation protocol vectors — the SAME file is checked by the Go
//! server/copyctl (`server/cmd/copyctl/vectors_test.go`) and the Android unit
//! test (`ProtocolVectorsTest.kt`). A drift in this port's wire format, E2E
//! KDF/AEAD or privacy classifier fails here instead of in the field as
//! "the desktop can't decrypt Android clips".

use base64::{engine::general_purpose::STANDARD, Engine as _};
use copysync_core::protocol::{Ack, ClipEvent, HelloOk};
use copysync_core::{e2e, privacy};
use serde_json::Value;

fn vectors() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../testdata/protocol-vectors.json");
    let data = std::fs::read(path).expect("testdata/protocol-vectors.json (generate with the Go test)");
    serde_json::from_slice(&data).unwrap()
}

#[test]
fn e2e_key_derivation_and_open_match_vectors() {
    let v = vectors();
    let e = &v["e2e"];
    let key = e2e::derive_key(e["passphrase"].as_str().unwrap(), e["serverId"].as_str().unwrap());
    assert_eq!(hex::encode(key), e["keyHex"].as_str().unwrap(), "Argon2id KDF drifted");
    assert_eq!(e2e::key_id(&key), e["keyId"].as_str().unwrap(), "keyId fingerprint drifted");
    for s in e["samples"].as_array().unwrap() {
        let raw = STANDARD.decode(s["rawB64"].as_str().unwrap()).unwrap();
        let pt = e2e::open(&key, &raw).expect("open Go-sealed sample");
        assert_eq!(String::from_utf8(pt).unwrap(), s["plaintext"].as_str().unwrap());
        let again = e2e::open(&key, &e2e::seal(&key, s["plaintext"].as_str().unwrap().as_bytes()).unwrap()).unwrap();
        assert_eq!(again, s["plaintext"].as_str().unwrap().as_bytes());
    }
}

#[test]
fn chunked_aead_matches_vectors() {
    let v = vectors();
    let e = &v["e2e"];
    let key = hex::decode(e["keyHex"].as_str().unwrap()).unwrap();
    let cases = e["chunked"].as_array().expect("e2e.chunked vectors (regenerate with the Go test)");
    assert!(!cases.is_empty());
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let pt = hex::decode(c["plaintextHex"].as_str().unwrap()).unwrap();
        let ct = hex::decode(c["ciphertextHex"].as_str().unwrap()).unwrap();
        let prefix: [u8; 8] = hex::decode(c["prefixHex"].as_str().unwrap()).unwrap().try_into().unwrap();
        let chunk = c["chunkSize"].as_u64().unwrap() as u32;
        // byte-exact seal with the fixed prefix
        let mut out = Vec::new();
        e2e::seal_stream_with(&key, prefix, chunk, &mut &pt[..], &mut out).unwrap();
        assert_eq!(hex::encode(&out), hex::encode(&ct), "{name}: chunked ciphertext drifted");
        // open (stream + in-memory dispatch)
        let mut dec = Vec::new();
        assert_eq!(e2e::open_stream(&key, &mut &ct[..], &mut dec).unwrap() as usize, pt.len(), "{name}");
        assert_eq!(dec, pt, "{name}");
        assert_eq!(e2e::open_any(&key, e2e::ALG_CHUNKED, &ct).unwrap(), pt, "{name}");
        // truncation must fail
        assert!(e2e::open_stream(&key, &mut &ct[..ct.len() - 1], &mut Vec::new()).is_err(), "{name}: truncated accepted");
    }
}

#[test]
fn spake2_matches_vectors() {
    use copysync_core::spake2::{scalar_from_bytes, w, Role, State};
    let v = vectors();
    let sp = &v["spake2"];
    let g = |k: &str| sp[k].as_str().unwrap().to_string();
    let ws = w(&g("code"), &g("serverId"), &g("nameplate"));
    assert_eq!(hex::encode(ws.to_bytes()), g("wHex"), "W() derivation drifted");
    let x = scalar_from_bytes(&hex::decode(g("xHex")).unwrap()).unwrap();
    let y = scalar_from_bytes(&hex::decode(g("yHex")).unwrap()).unwrap();
    let a = State::start_scalar(Role::A, g("idA").as_bytes(), g("idB").as_bytes(), ws, x);
    let b = State::start_scalar(Role::B, g("idA").as_bytes(), g("idB").as_bytes(), ws, y);
    assert_eq!(hex::encode(a.msg()), g("pAHex"));
    assert_eq!(hex::encode(b.msg()), g("pBHex"));
    let ka = a.finish(b.msg()).unwrap();
    let kb = b.finish(a.msg()).unwrap();
    assert_eq!(hex::encode(ka.ke), g("keHex"));
    assert_eq!(hex::encode(ka.conf_a), g("confAHex"));
    assert_eq!(hex::encode(kb.conf_b), g("confBHex"));
    ka.verify(Role::A, &kb.conf_b).unwrap();
}

#[test]
fn privacy_classifier_parity() {
    let v = vectors();
    let p = &v["privacy"];
    let custom: Vec<regex::Regex> = p["customPatterns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| regex::Regex::new(s.as_str().unwrap()).unwrap())
        .collect();
    for c in p["cases"].as_array().unwrap() {
        let text = c["text"].as_str().unwrap();
        let want = c["label"].as_str();
        let got = privacy::classify(text, &custom).map(|s| s.label());
        assert_eq!(got, want, "classify({:?})", text.chars().take(40).collect::<String>());
    }
}

#[test]
fn wire_frames_decode_with_the_same_field_names() {
    let v = vectors();
    for f in v["frames"].as_array().unwrap() {
        let name = f["name"].as_str().unwrap();
        let (t, d) = copysync_core::decode(f["frame"].as_str().unwrap().as_bytes()).unwrap();
        assert_eq!(t, f["type"].as_str().unwrap(), "{name}: envelope type");
        let exp = &f["expect"];
        match t.as_str() {
            "clip" => {
                let ev: ClipEvent = serde_json::from_value(d).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(ev.id, exp["id"].as_str().unwrap(), "{name}: id");
                if let Some(o) = exp["originDeviceId"].as_str() {
                    assert_eq!(ev.origin_device, o, "{name}: origin");
                }
                if let Some(s) = exp["seq"].as_u64() {
                    assert_eq!(ev.seq, s, "{name}: seq");
                }
                if let Some(s) = exp["inlineText"].as_str() {
                    assert_eq!(ev.inline_text, s, "{name}: inlineText");
                }
                if let Some(b) = exp["blobId"].as_str() {
                    assert_eq!(ev.blob_id, b, "{name}: blobId");
                }
                if let Some(od) = exp["onDemand"].as_bool() {
                    assert_eq!(ev.on_demand, od, "{name}: onDemand");
                }
                if let Some(k) = exp["encKeyId"].as_str() {
                    assert_eq!(ev.enc.as_ref().map(|e| e.key_id.as_str()), Some(k), "{name}: enc.keyId");
                }
                // Re-encode: camelCase names + the targets union survive the round trip.
                let again = serde_json::to_value(&ev).unwrap();
                for must in ["originDeviceId", "sha256", "targets"] {
                    assert!(again.get(must).is_some(), "{name}: re-encoded frame lacks {must}: {again}");
                }
                if exp["targetsAll"].as_bool() == Some(true) {
                    assert_eq!(again["targets"], Value::String("all".into()), "{name}: targets=all");
                }
                if let Some(ids) = exp["targets"].as_array() {
                    assert_eq!(again["targets"].as_array().unwrap(), ids, "{name}: targets list");
                }
            }
            "hello_ok" => {
                let ok: HelloOk = serde_json::from_value(d).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(ok.server_id, exp["serverId"].as_str().unwrap());
                assert_eq!(ok.e2e, exp["e2e"].as_bool().unwrap());
                assert_eq!(ok.max_msg, exp["maxMsg"].as_i64().unwrap());
                assert_eq!(ok.on_demand_threshold, exp["onDemandThreshold"].as_i64().unwrap());
                assert_eq!(ok.pool, exp["pool"].as_str().unwrap());
                assert_eq!(ok.pools.len(), exp["pools"].as_array().unwrap().len());
            }
            "ack" => {
                let a: Ack = serde_json::from_value(d).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(a.id, exp["id"].as_str().unwrap());
                assert_eq!(a.status, exp["status"].as_str().unwrap());
                assert_eq!(a.message, exp["message"].as_str().unwrap());
            }
            other => panic!("unexpected frame type in vectors: {other}"),
        }
    }
}
