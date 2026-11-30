//! Web Push (1.23): alerts as notices on a phone or a browser, with no
//! chat service in between.
//!
//! The dashboard asks the browser for a push subscription with the
//! control plane's VAPID public key and adds it as a webhook of format
//! [`WebhookFormat::WebPush`](pumasi_proto::monitor::WebhookFormat): the
//! push service's endpoint, and after `#` the browser's P-256 key and
//! authentication secret. Each notice is then
//!
//! - encrypted for that browser as RFC 8291 says (`aes128gcm`, RFC 8188:
//!   an ephemeral P-256 key agreed with the browser's, HKDF-SHA-256 with
//!   the authentication secret, AES-128-GCM in one record), and
//! - posted to the endpoint with a VAPID token (RFC 8292): an ES256 JWT
//!   for the endpoint's origin, signed by the control plane's own key,
//!   which the push service checks against the key the subscription was
//!   made with.
//!
//! The VAPID key is made the first time the leader needs it and kept in
//! the database (replicated like the rest), so a failover keeps every
//! subscription working.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use data_encoding::BASE64URL_NOPAD;
use pumasi_proto::monitor::PushTarget;
use ring::{
    aead, agreement, hkdf,
    rand::SystemRandom,
    signature::{self, EcdsaKeyPair, KeyPair},
};

use crate::store::{Store, VAPID_META};

/// Who runs the application server, as VAPID asks (`sub`). Push services
/// may contact it about abuse; Apple's wants an `https:` or `mailto:` URL.
pub const VAPID_SUBJECT: &str = "https://github.com/syang0531/pumasi";
/// How long a notice waits at the push service for a phone that is off.
pub const TTL_SECS: u32 = 24 * 3600;
/// The record size of the encrypted body: one record holds it all.
const RECORD_SIZE: u32 = 4096;
/// The longest plaintext a push service takes (4096 bytes of body less the
/// header, the padding delimiter and the tag).
pub const MAX_PLAINTEXT: usize = 3993;

/// The control plane's VAPID key pair.
pub struct Vapid {
    pkcs8: Vec<u8>,
    public: Vec<u8>,
}

impl Vapid {
    fn from_pkcs8(pkcs8: Vec<u8>) -> Result<Self> {
        let rng = SystemRandom::new();
        let kp =
            EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
                .map_err(|e| anyhow!("bad VAPID key: {e}"))?;
        Ok(Self {
            public: kp.public_key().as_ref().to_vec(),
            pkcs8,
        })
    }

    /// A new key pair.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("cannot make a VAPID key"))?;
        Self::from_pkcs8(doc.as_ref().to_vec())
    }

    /// The key in the database, made and stored first if there is none.
    pub fn load_or_create(store: &Store) -> Result<Self> {
        if let Some(pkcs8) = store.get_meta(VAPID_META)? {
            return Self::from_pkcs8(pkcs8);
        }
        let v = Self::generate()?;
        store
            .put_meta(VAPID_META, &v.pkcs8)
            .context("store the VAPID key")?;
        Ok(v)
    }

    /// The public key as browsers take it (`applicationServerKey`): the
    /// uncompressed point, base64url without padding.
    pub fn public_b64(&self) -> String {
        BASE64URL_NOPAD.encode(&self.public)
    }

    /// An ES256 JWT for `audience` (the push service's origin) that ends
    /// at `exp` (unix seconds).
    pub fn token(&self, audience: &str, exp: u64) -> Result<String> {
        let rng = SystemRandom::new();
        let kp = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &self.pkcs8,
            &rng,
        )
        .map_err(|e| anyhow!("bad VAPID key: {e}"))?;
        let header = BASE64URL_NOPAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = BASE64URL_NOPAD.encode(
            serde_json::json!({ "aud": audience, "exp": exp, "sub": VAPID_SUBJECT })
                .to_string()
                .as_bytes(),
        );
        let input = format!("{header}.{claims}");
        let sig = kp
            .sign(&rng, input.as_bytes())
            .map_err(|_| anyhow!("cannot sign the VAPID token"))?;
        Ok(format!("{input}.{}", BASE64URL_NOPAD.encode(sig.as_ref())))
    }

    /// The `Authorization` header for a request to `target`.
    pub fn authorization(&self, target: &PushTarget, now: u64) -> Result<String> {
        // At most 24 hours ahead, as RFC 8292 asks.
        let token = self.token(&target.origin(), now + 12 * 3600)?;
        Ok(format!("vapid t={token}, k={}", self.public_b64()))
    }
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let info = [info];
    let okm = prk.expand(&info, Len(len)).expect("HKDF output length");
    let mut out = vec![0; len];
    okm.fill(&mut out).expect("HKDF output length");
    out
}

/// The content key and nonce of RFC 8291 section 3.4, from the shared
/// secret, the authentication secret, both public keys and the salt.
fn keys(
    ecdh: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf_sha256(auth, ecdh, &key_info, 32);
    let cek = hkdf_sha256(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16);
    let nonce = hkdf_sha256(salt, &ikm, b"Content-Encoding: nonce\0", 12);
    (cek, nonce)
}

/// `plaintext` encrypted for the subscription: the `aes128gcm` body (a
/// header with the salt, record size and the ephemeral public key, then
/// one record).
pub fn encrypt(target: &PushTarget, plaintext: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(
        plaintext.len() <= MAX_PLAINTEXT,
        "a push notice holds at most {MAX_PLAINTEXT} bytes"
    );
    let rng = SystemRandom::new();
    // A fresh random salt for every notice (RFC 8188).
    let salt: [u8; 16] = ring::rand::generate(&rng)
        .map_err(|_| anyhow!("no randomness"))?
        .expose();
    let eph = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow!("cannot make an ECDH key"))?;
    let as_public = eph
        .compute_public_key()
        .map_err(|_| anyhow!("cannot make an ECDH key"))?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &target.p256dh[..]);
    let ecdh = agreement::agree_ephemeral(eph, &peer, |s| s.to_vec())
        .map_err(|_| anyhow!("the subscription's p256dh is not a valid P-256 key"))?;
    seal(&ecdh, target, as_public.as_ref(), &salt, plaintext)
}

fn seal(
    ecdh: &[u8],
    target: &PushTarget,
    as_public: &[u8],
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let (cek, nonce) = keys(ecdh, &target.auth, &target.p256dh, as_public, salt);
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| anyhow!("bad key"))?,
    );
    let nonce = aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| anyhow!("bad nonce"))?;
    let mut record = plaintext.to_vec();
    // The last (and only) record's padding delimiter.
    record.push(2);
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut record)
        .map_err(|_| anyhow!("cannot encrypt"))?;
    let mut out = Vec::with_capacity(21 + as_public.len() + record.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(as_public);
    out.extend_from_slice(&record);
    Ok(out)
}

/// The notice's JSON, cut to what a push service carries.
pub fn fit(body: &str) -> String {
    if body.len() <= MAX_PLAINTEXT {
        return body.to_string();
    }
    let mut v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    if let Some(m) = v
        .get_mut("body")
        .and_then(|m| m.as_str().map(str::to_string))
    {
        let mut cut = m.len().min(MAX_PLAINTEXT / 2);
        while !m.is_char_boundary(cut) {
            cut -= 1;
        }
        v["body"] = serde_json::Value::String(format!("{}…", &m[..cut]));
    }
    v.to_string()
}

/// Posts one notice to a push service; `urgent` asks it to wake the
/// phone at once.
pub async fn send(
    url: &str,
    vapid: Option<&Vapid>,
    body: &str,
    urgent: bool,
) -> Result<(), String> {
    let target = PushTarget::parse(url).map_err(|e| format!("{e:#}"))?;
    let vapid = vapid.ok_or("the control plane has no VAPID key")?;
    let payload = encrypt(&target, fit(body).as_bytes()).map_err(|e| format!("{e:#}"))?;
    let client = pumasi_proto::registry::http_client().map_err(|e| format!("{e:#}"))?;
    let mut last = String::new();
    for attempt in 0..=crate::prometheus::RETRY_WAITS.len() {
        if attempt > 0 {
            tokio::time::sleep(crate::prometheus::RETRY_WAITS[attempt - 1]).await;
        }
        let auth = vapid
            .authorization(&target, crate::state::now_unix())
            .map_err(|e| format!("{e:#}"))?;
        let res = client
            .post(&target.endpoint)
            .header("content-type", "application/octet-stream")
            .header("content-encoding", "aes128gcm")
            .header("ttl", TTL_SECS.to_string())
            .header("urgency", if urgent { "high" } else { "normal" })
            .header("authorization", auth)
            .body(payload.clone())
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => return Ok(()),
            Ok(r) => {
                let status = r.status();
                if status.as_u16() == 404 || status.as_u16() == 410 {
                    return Err(format!(
                        "HTTP {status}: the subscription has ended; turn notifications on again on that device"
                    ));
                }
                last = format!("HTTP {status}");
                if status.is_client_error() && status.as_u16() != 429 {
                    break;
                }
            }
            // Leave the URL out: the endpoint names the subscription.
            Err(e) => last = format!("{}", e.without_url()),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a browser does with a notice: the inverse of [`encrypt`], with
    /// its own one-time key.
    fn decrypt(
        ua: agreement::EphemeralPrivateKey,
        ua_public: &[u8],
        auth: &[u8],
        body: &[u8],
    ) -> Vec<u8> {
        let salt = &body[..16];
        let rs = u32::from_be_bytes(body[16..20].try_into().unwrap());
        assert_eq!(rs, RECORD_SIZE);
        let idlen = body[20] as usize;
        let as_public = &body[21..21 + idlen];
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public);
        let ecdh = agreement::agree_ephemeral(ua, &peer, |s| s.to_vec()).unwrap();
        let (cek, nonce) = keys(&ecdh, auth, ua_public, as_public, salt);
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let mut record = body[21 + idlen..].to_vec();
        let plain = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                aead::Aad::empty(),
                &mut record,
            )
            .unwrap();
        assert_eq!(plain.last(), Some(&2), "last record delimiter");
        plain[..plain.len() - 1].to_vec()
    }

    #[test]
    fn a_notice_decrypts_with_the_browsers_key() {
        let rng = SystemRandom::new();
        let ua = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_public = ua.compute_public_key().unwrap().as_ref().to_vec();
        let auth: [u8; 16] = ring::rand::generate(&rng).unwrap().expose();
        let url = PushTarget::url(
            "https://push.example.com/send/abc",
            &BASE64URL_NOPAD.encode(&ua_public),
            &BASE64URL_NOPAD.encode(&auth),
        );
        let target = PushTarget::parse(&url).unwrap();
        let text = br#"{"title":"[home] firing: node_offline","body":"node imac is offline"}"#;
        let body = encrypt(&target, text).unwrap();
        assert_eq!(body.len(), 16 + 4 + 1 + 65 + text.len() + 1 + 16);
        assert_eq!(decrypt(ua, &ua_public, &auth, &body), text);
    }

    /// RFC 8291's example (appendix A): the same keys, salt and message
    /// give the same body.
    #[test]
    fn the_rfc_8291_example_derives_the_same_keys() {
        let b = |s: &str| BASE64URL_NOPAD.decode(s.as_bytes()).unwrap();
        let ua_public = b(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let as_public = b(
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
        );
        let ecdh = b("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs");
        let auth = b("BTBZMqHH6r4Tts7J_aSIgg");
        let salt: [u8; 16] = b("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let (cek, nonce) = keys(&ecdh, &auth, &ua_public, &as_public, &salt);
        assert_eq!(BASE64URL_NOPAD.encode(&cek), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(BASE64URL_NOPAD.encode(&nonce), "4h_95klXJ5E_qnoN");
        let target = PushTarget {
            endpoint: "https://push.example.net/push/JzLQ3raZJfFBR0aqvOMsLrt54w4rJUsV".into(),
            p256dh: ua_public.try_into().unwrap(),
            auth: auth.try_into().unwrap(),
        };
        let body = seal(
            &ecdh,
            &target,
            &as_public,
            &salt,
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        assert_eq!(
            BASE64URL_NOPAD.encode(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn the_vapid_token_verifies_with_the_public_key() {
        let v = Vapid::generate().unwrap();
        let t = v
            .token("https://fcm.googleapis.com", 2_000_000_000)
            .unwrap();
        let parts: Vec<&str> = t.split('.').collect();
        assert_eq!(parts.len(), 3);
        let claims: serde_json::Value =
            serde_json::from_slice(&BASE64URL_NOPAD.decode(parts[1].as_bytes()).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], VAPID_SUBJECT);
        let sig = BASE64URL_NOPAD.decode(parts[2].as_bytes()).unwrap();
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, &v.public)
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .unwrap();
        assert_eq!(v.public_b64().len(), 87);
        // The key survives the database.
        let again = Vapid::from_pkcs8(v.pkcs8.clone()).unwrap();
        assert_eq!(again.public, v.public);
    }

    #[test]
    fn long_notices_are_cut_to_fit() {
        let body = serde_json::json!({ "title": "t", "body": "가".repeat(3000) }).to_string();
        let fitted = fit(&body);
        assert!(fitted.len() <= MAX_PLAINTEXT, "{}", fitted.len());
        let v: serde_json::Value = serde_json::from_str(&fitted).unwrap();
        assert!(v["body"].as_str().unwrap().ends_with('…'));
    }
}
