//! SPAKE2 (RFC 9382) over P-256 with SHA-256 / HKDF-SHA256 / HMAC-SHA256 — the
//! device side of pin-less pairing. Byte-compatible with the Go server
//! (`server/internal/spake2`) and Android (`Spake2.kt`); held to the shared
//! vectors in `testdata/protocol-vectors.json` (`spake2`) and, in Go, to the
//! RFC's own test vector.
//!
//! The one-time pairing code is the password: the server must prove it knows
//! the code (key confirmation) before the device accepts the SPKI pin it sends,
//! and the pairing result (token + pin) comes back sealed under the shared key.
//! An on-path attacker on the unauthenticated first connection learns nothing
//! and cannot impersonate the server — no trust-on-first-use.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::Aes128Gcm;
use argon2::{Algorithm, Argon2, Params, Version};
use hmac::{Hmac, Mac};
use p256::elliptic_curve::group::Group;
use p256::elliptic_curve::ops::Reduce;
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::elliptic_curve::{Field, PrimeField};
use p256::{AffinePoint, EncodedPoint, ProjectivePoint, Scalar};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Which RFC 9382 party we are: A (the device) blinds with M, B (server) with N.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    A,
    B,
}

const M_HEX: &str = "02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f";
const N_HEX: &str = "03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49";

fn constant(hex_point: &str) -> ProjectivePoint {
    let bytes = hex::decode(hex_point).expect("spake2 constant hex");
    let ep = EncodedPoint::from_bytes(&bytes).expect("spake2 constant encoding");
    let ap = AffinePoint::from_encoded_point(&ep).expect("spake2 constant on curve");
    ProjectivePoint::from(ap)
}

/// The keys of a completed exchange. Verify the peer's confirmation before using `ke`.
pub struct Keys {
    pub ke: [u8; 16],
    pub conf_a: [u8; 32],
    pub conf_b: [u8; 32],
    pub tt: Vec<u8>,
}

impl Keys {
    /// Check the confirmation MAC the peer of `self_role` sent.
    pub fn verify(&self, self_role: Role, peer_conf: &[u8]) -> anyhow::Result<()> {
        let want: &[u8] = match self_role {
            Role::A => &self.conf_b,
            Role::B => &self.conf_a,
        };
        use subtle_ct::ct_eq;
        if !ct_eq(want, peer_conf) {
            anyhow::bail!("SPAKE2 key confirmation failed (wrong pairing code, or someone in the middle)");
        }
        Ok(())
    }
}

mod subtle_ct {
    /// Constant-time equality for short MACs.
    pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut d = 0u8;
        for (x, y) in a.iter().zip(b) {
            d |= x ^ y;
        }
        d == 0
    }
}

/// One party's in-flight exchange.
pub struct State {
    role: Role,
    id_a: Vec<u8>,
    id_b: Vec<u8>,
    w: Scalar,
    x: Scalar,
    msg: Vec<u8>,
}

impl State {
    /// Begin with a fresh random ephemeral scalar.
    pub fn start(role: Role, id_a: &[u8], id_b: &[u8], w: Scalar) -> State {
        let x = Scalar::random(&mut rand::rngs::OsRng);
        Self::start_scalar(role, id_a, id_b, w, x)
    }

    /// Begin with an explicit ephemeral scalar — ONLY for test vectors.
    pub fn start_scalar(role: Role, id_a: &[u8], id_b: &[u8], w: Scalar, x: Scalar) -> State {
        let blind = match role {
            Role::A => constant(M_HEX),
            Role::B => constant(N_HEX),
        };
        let p = blind * w + ProjectivePoint::GENERATOR * x;
        let msg = p.to_affine().to_encoded_point(false).as_bytes().to_vec();
        State { role, id_a: id_a.to_vec(), id_b: id_b.to_vec(), w, x, msg }
    }

    /// Our public message (pA for A, pB for B): 65-byte uncompressed SEC1.
    pub fn msg(&self) -> &[u8] {
        &self.msg
    }

    /// Consume the peer's message and derive the keys (nothing is authenticated
    /// until `Keys::verify` passes).
    pub fn finish(&self, peer: &[u8]) -> anyhow::Result<Keys> {
        let ep = EncodedPoint::from_bytes(peer).map_err(|_| anyhow::anyhow!("SPAKE2: peer message is not a valid point"))?;
        if ep.is_identity() {
            anyhow::bail!("SPAKE2: peer message is the identity");
        }
        let ap: Option<AffinePoint> = AffinePoint::from_encoded_point(&ep).into();
        let peer_pt = ProjectivePoint::from(ap.ok_or_else(|| anyhow::anyhow!("SPAKE2: peer message is not on the curve"))?);
        // K = x · (peer − w · Blind_peer)
        let blind_peer = match self.role {
            Role::A => constant(N_HEX),
            Role::B => constant(M_HEX),
        };
        let d = peer_pt - blind_peer * self.w;
        if bool::from(d.is_identity()) {
            anyhow::bail!("SPAKE2: degenerate peer message");
        }
        let k = (d * self.x).to_affine().to_encoded_point(false).as_bytes().to_vec();
        let (pa, pb) = match self.role {
            Role::A => (self.msg.as_slice(), peer),
            Role::B => (peer, self.msg.as_slice()),
        };
        Ok(derive(&self.id_a, &self.id_b, pa, pb, &k, &self.w))
    }
}

fn derive(id_a: &[u8], id_b: &[u8], pa: &[u8], pb: &[u8], k: &[u8], w: &Scalar) -> Keys {
    let w_bytes = w.to_bytes();
    let mut tt = Vec::with_capacity(64 + id_a.len() + id_b.len() + pa.len() + pb.len() + k.len() + 32);
    for f in [id_a, id_b, pa, pb, k, w_bytes.as_slice()] {
        tt.extend_from_slice(&(f.len() as u64).to_le_bytes());
        tt.extend_from_slice(f);
    }
    let h = Sha256::digest(&tt);
    let mut ke = [0u8; 16];
    ke.copy_from_slice(&h[..16]);
    let ka = &h[16..];
    let hk = hkdf::Hkdf::<Sha256>::new(None, ka);
    let mut kc = [0u8; 32];
    hk.expand(b"ConfirmationKeys", &mut kc).expect("hkdf 32 bytes");
    let mac = |key: &[u8]| -> [u8; 32] {
        let mut m = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key");
        m.update(&tt);
        m.finalize().into_bytes().into()
    };
    let conf_a = mac(&kc[..16]);
    let conf_b = mac(&kc[16..]);
    Keys { ke, conf_a, conf_b, tt }
}

/// The password scalar: Argon2id(code, salt = sha256("copysync-spake2|serverId|nameplate")),
/// 64 output bytes reduced mod n (same as the Go `spake2.W`).
pub fn w(code: &str, server_id: &str, nameplate: &str) -> Scalar {
    let salt = Sha256::digest(format!("copysync-spake2|{server_id}|{nameplate}").as_bytes());
    let argon = Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(64 * 1024, 1, 4, Some(64)).expect("argon2 params"),
    );
    let mut raw = [0u8; 64];
    argon.hash_password_into(code.as_bytes(), salt.as_slice(), &mut raw).expect("argon2 derive");
    let s = scalar_from_wide(&raw);
    if bool::from(s.is_zero()) {
        Scalar::ONE
    } else {
        s
    }
}

/// Reduce a 512-bit big-endian integer mod n: hi·2^256 + lo, with
/// 2^256 mod n = ((2^256 − 1) mod n) + 1.
fn scalar_from_wide(raw: &[u8; 64]) -> Scalar {
    let hi = <Scalar as Reduce<p256::U256>>::reduce_bytes(p256::FieldBytes::from_slice(&raw[..32]));
    let lo = <Scalar as Reduce<p256::U256>>::reduce_bytes(p256::FieldBytes::from_slice(&raw[32..]));
    let r = <Scalar as Reduce<p256::U256>>::reduce_bytes(p256::FieldBytes::from_slice(&[0xffu8; 32])) + Scalar::ONE;
    hi * r + lo
}

/// A scalar from a 32-byte big-endian value already < n (vectors).
pub fn scalar_from_bytes(b: &[u8]) -> anyhow::Result<Scalar> {
    if b.len() != 32 {
        anyhow::bail!("scalar must be 32 bytes");
    }
    let s: Option<Scalar> = Scalar::from_repr(*p256::FieldBytes::from_slice(b)).into();
    s.ok_or_else(|| anyhow::anyhow!("scalar out of range"))
}

/// Open the sealed pairing result: AES-128-GCM under `ke`, `nonce(12) ‖ ct‖tag`, AAD = sid.
pub fn open_result(ke: &[u8; 16], aad: &[u8], raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    if raw.len() < 12 {
        anyhow::bail!("sealed result too short");
    }
    let cipher = Aes128Gcm::new_from_slice(ke).expect("aes-128 key");
    cipher
        .decrypt(aes_gcm::Nonce::from_slice(&raw[..12]), Payload { msg: &raw[12..], aad })
        .map_err(|_| anyhow::anyhow!("sealed pairing result does not verify (tampered?)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9382 Appendix C, first P-256 vector (A="server", B="client").
    #[test]
    fn rfc9382_vector() {
        let w = scalar_from_bytes(&hex::decode("2ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5f").unwrap()).unwrap();
        let x = scalar_from_bytes(&hex::decode("43dd0fd7215bdcb482879fca3220c6a968e66d70b1356cac18bb26c84a78d729").unwrap()).unwrap();
        let y = scalar_from_bytes(&hex::decode("dcb60106f276b02606d8ef0a328c02e4b629f84f89786af5befb0bc75b6e66be").unwrap()).unwrap();
        let a = State::start_scalar(Role::A, b"server", b"client", w, x);
        let b = State::start_scalar(Role::B, b"server", b"client", w, y);
        assert_eq!(hex::encode(a.msg()), "04a56fa807caaa53a4d28dbb9853b9815c61a411118a6fe516a8798434751470f9010153ac33d0d5f2047ffdb1a3e42c9b4e6be662766e1eeb4116988ede5f912c");
        assert_eq!(hex::encode(b.msg()), "0406557e482bd03097ad0cbaa5df82115460d951e3451962f1eaf4367a420676d09857ccbc522686c83d1852abfa8ed6e4a1155cf8f1543ceca528afb591a1e0b7");
        let ka = a.finish(b.msg()).unwrap();
        let kb = b.finish(a.msg()).unwrap();
        assert_eq!(hex::encode(ka.ke), "0e0672dc86f8e45565d338b0540abe69");
        assert_eq!(hex::encode(ka.conf_a), "58ad4aa88e0b60d5061eb6b5dd93e80d9c4f00d127c65b3b35b1b5281fee38f0");
        assert_eq!(hex::encode(ka.conf_b), "d3e2e547f1ae04f2dbdbf0fc4b79f8ecff2dff314b5d32fe9fcef2fb26dc459b");
        assert_eq!(ka.tt, kb.tt);
        ka.verify(Role::A, &kb.conf_b).unwrap();
        kb.verify(Role::B, &ka.conf_a).unwrap();
    }

    /// Same password scalar as the Go server's `spake2.W` (cross-language vector).
    #[test]
    fn password_scalar_matches_go() {
        assert_eq!(
            hex::encode(w("12345678", "srv_test", "321").to_bytes()),
            "7099086cece4351a62fbfc5c103222ccbd93cc0ce1a907313958223401807d18"
        );
    }

    #[test]
    fn wrong_password_fails_and_bad_points_rejected() {
        let good = w("12345678", "srv", "042");
        let a = State::start(Role::A, b"dev", b"srv", good);
        let b = State::start(Role::B, b"dev", b"srv", good);
        let ka = a.finish(b.msg()).unwrap();
        let kb = b.finish(a.msg()).unwrap();
        assert_eq!(ka.ke, kb.ke);
        ka.verify(Role::A, &kb.conf_b).unwrap();
        let bad = State::start(Role::A, b"dev", b"srv", w("12345679", "srv", "042"));
        let kbad = bad.finish(b.msg()).unwrap();
        let kb2 = b.finish(bad.msg()).unwrap();
        assert_ne!(kbad.ke, kb2.ke);
        assert!(kbad.verify(Role::A, &kb2.conf_b).is_err());
        assert!(a.finish(&[0u8; 65]).is_err());
        assert!(a.finish(&[]).is_err());
    }
}
