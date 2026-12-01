//! Signed releases (1.28): what `pumasi upgrade latest` and the install
//! scripts check before they use a published release.
//!
//! The release workflow signs, with the project's release key (Ed25519),
//! a small JSON document, `release.json`: the release's tag, the SHA-256
//! of its `SHA256SUMS`, and when the signature was made and expires. The
//! binaries carry the public key ([`builtin_keys`], baked in when they are
//! built), so a binary checks the next release against the key it was
//! built with, whatever the release site serves:
//!
//! - a changed binary or `SHA256SUMS` no longer matches the signed digest;
//! - an old release's files served under a newer tag carry the old tag;
//! - `upgrade latest` refuses an expired signature: the workflow signs the
//!   newest release again every week, so a mirror that stopped following
//!   (or an attacker replaying an old "newest") is noticed within
//!   [`EXPIRES_AFTER`].
//!
//! A release may also carry `keys.json`, a key list signed by a trusted
//! key, which adds keys: to replace the release key, the owner signs a
//! list with the old key that names the new one, and binaries built with
//! the old key take releases signed by the new one.
//!
//! Before the owner sets the key, releases are not signed and binaries
//! carry no key; such a binary takes releases without `release.json` as
//! before (the SHA-256 sums still apply).

use anyhow::{Context, Result, bail, ensure};
use data_encoding::{BASE64, HEXLOWER_PERMISSIVE};
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

/// The signed metadata asset of a release.
pub const RELEASE_ASSET: &str = "release.json";
/// The signed key list asset, when the release key was replaced.
pub const KEYS_ASSET: &str = "keys.json";
/// How long a release signature is good for; the workflow signs the newest
/// release again weekly.
pub const EXPIRES_AFTER: u64 = 45 * 24 * 3600;
/// Largest metadata document read.
pub const MAX_META_BYTES: usize = 64 * 1024;

const RELEASE_KIND: &str = "pumasi-release";
const KEYS_KIND: &str = "pumasi-keys";

/// The release keys this binary trusts, baked in at build time
/// (`PUMASI_RELEASE_PUBKEY`). Empty for builds without one.
pub fn builtin_keys() -> Vec<[u8; 32]> {
    parse_keys(env!("PUMASI_RELEASE_KEYS")).unwrap_or_default()
}

/// Ed25519 public keys in hex, separated by commas or spaces.
pub fn parse_keys(s: &str) -> Result<Vec<[u8; 32]>> {
    s.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(parse_key)
        .collect()
}

pub fn parse_key(s: &str) -> Result<[u8; 32]> {
    let b = HEXLOWER_PERMISSIVE
        .decode(s.trim().as_bytes())
        .with_context(|| format!("{s:?} is not a hex key"))?;
    let k: [u8; 32] = b
        .try_into()
        .map_err(|_| anyhow::anyhow!("a release key is 32 bytes (64 hex digits)"))?;
    PublicKey::from_bytes(&k).context("not an Ed25519 public key")?;
    Ok(k)
}

pub fn key_hex(k: &[u8; 32]) -> String {
    crate::release::hex(k)
}

/// What a release signature covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseMeta {
    #[serde(rename = "type")]
    pub kind: String,
    /// The release tag, like `v1.28.0`.
    pub tag: String,
    /// SHA-256 of the release's `SHA256SUMS`, in hex.
    pub sums_sha256: String,
    pub issued_unix: u64,
    pub expires_unix: u64,
}

/// A key list: release keys besides the ones built in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyList {
    #[serde(rename = "type")]
    pub kind: String,
    /// Ed25519 public keys in hex.
    pub keys: Vec<String>,
    pub expires_unix: u64,
}

/// One signature over [`Signed::signed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sig {
    /// The signing key, in hex.
    pub key: String,
    /// The Ed25519 signature, in base64.
    pub sig: String,
}

/// A signed document: the exact bytes signed (JSON, in base64, so no
/// reformatting can change them) and the signatures.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signed {
    pub signed: String,
    pub signatures: Vec<Sig>,
}

/// Domain separation: a release signature can never pass as anything else
/// the key might sign.
fn message(payload: &[u8]) -> Vec<u8> {
    let mut m = b"pumasi/signed/v1\0".to_vec();
    m.extend_from_slice(payload);
    m
}

impl Signed {
    pub fn sign<T: Serialize>(payload: &T, keys: &[&SecretKey]) -> Self {
        let bytes = serde_json::to_vec(payload).expect("metadata encodes");
        let signatures = keys
            .iter()
            .map(|k| Sig {
                key: key_hex(k.public().as_bytes()),
                sig: BASE64.encode(&k.sign(&message(&bytes)).to_bytes()),
            })
            .collect();
        Self {
            signed: BASE64.encode(&bytes),
            signatures,
        }
    }

    /// The payload, if one of `trusted` signed it; `Err` says why not.
    pub fn verify<T: serde::de::DeserializeOwned>(&self, trusted: &[[u8; 32]]) -> Result<T> {
        let bytes = BASE64
            .decode(self.signed.as_bytes())
            .context("the signed part is not base64")?;
        let msg = message(&bytes);
        let mut seen_keys = Vec::new();
        for s in &self.signatures {
            let Ok(key) = parse_key(&s.key) else { continue };
            seen_keys.push(s.key.clone());
            if !trusted.contains(&key) {
                continue;
            }
            let Ok(sig) = BASE64.decode(s.sig.as_bytes()) else {
                continue;
            };
            let Ok(sig) = <[u8; 64]>::try_from(sig.as_slice()) else {
                continue;
            };
            let pk = PublicKey::from_bytes(&key).expect("checked");
            if pk.verify(&msg, &Signature::from_bytes(&sig)).is_ok() {
                return serde_json::from_slice(&bytes).context("the signed document is not valid");
            }
            bail!("the signature by key {} is wrong", s.key);
        }
        if seen_keys.is_empty() {
            bail!("it carries no signature");
        }
        bail!(
            "it is signed by {} but this binary trusts {}",
            seen_keys.join(", "),
            if trusted.is_empty() {
                "no release key".to_string()
            } else {
                trusted.iter().map(key_hex).collect::<Vec<_>>().join(", ")
            }
        )
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_META_BYTES, "too large");
        serde_json::from_slice(bytes).context("not a signed document")
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("encodes") + "\n"
    }
}

impl ReleaseMeta {
    pub fn new(tag: &str, sums: &[u8], issued_unix: u64) -> Self {
        Self {
            kind: RELEASE_KIND.into(),
            tag: tag.into(),
            sums_sha256: crate::release::hex(&crate::release::sha256(sums)),
            issued_unix,
            expires_unix: issued_unix + EXPIRES_AFTER,
        }
    }
}

impl KeyList {
    pub fn new(keys: &[[u8; 32]], expires_unix: u64) -> Self {
        Self {
            kind: KEYS_KIND.into(),
            keys: keys.iter().map(key_hex).collect(),
            expires_unix,
        }
    }
}

/// What to check a release against.
pub struct Check<'a> {
    /// The keys built in (or given for tests). Empty: nothing is checked.
    pub trusted: &'a [[u8; 32]],
    pub tag: &'a str,
    /// The release's `SHA256SUMS` as downloaded.
    pub sums: &'a [u8],
    pub now_unix: u64,
    /// Refuse an expired signature (the newest release, not one named).
    pub fresh: bool,
}

/// The keys `keys` adds to `trusted`, when one of `trusted` signed it and it
/// has not expired.
pub fn trusted_keys(trusted: &[[u8; 32]], keys: Option<&[u8]>, now_unix: u64) -> Vec<[u8; 32]> {
    let mut out = trusted.to_vec();
    let Some(bytes) = keys else { return out };
    let list = Signed::parse(bytes).and_then(|s| s.verify::<KeyList>(trusted));
    match list {
        Ok(list) if list.kind == KEYS_KIND && list.expires_unix > now_unix => {
            for k in list.keys.iter().filter_map(|k| parse_key(k).ok()) {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        Ok(_) => tracing::warn!("ignoring an expired release key list"),
        Err(e) => tracing::warn!("ignoring the release key list: {e:#}"),
    }
    out
}

/// Checks a release's signed metadata (`meta`, the `release.json` bytes, or
/// `None` when the release has none) and key list. `Ok(None)`: nothing to
/// check, this binary trusts no key.
pub fn check_release(
    check: &Check<'_>,
    meta: Option<&[u8]>,
    keys: Option<&[u8]>,
) -> Result<Option<ReleaseMeta>> {
    if check.trusted.is_empty() {
        return Ok(None);
    }
    let tag = check.tag;
    let meta = meta.with_context(|| {
        format!("release {tag} is not signed (no {RELEASE_ASSET}), and this binary takes only signed releases")
    })?;
    let trusted = trusted_keys(check.trusted, keys, check.now_unix);
    let m: ReleaseMeta = Signed::parse(meta)
        .and_then(|s| s.verify(&trusted))
        .with_context(|| format!("{RELEASE_ASSET} of release {tag}"))?;
    ensure!(
        m.kind == RELEASE_KIND,
        "{RELEASE_ASSET} of release {tag} is not release metadata"
    );
    ensure!(
        m.tag == tag,
        "{RELEASE_ASSET} of release {tag} was signed for {} (an old release served as another one?)",
        m.tag
    );
    let want = crate::release::hex(&crate::release::sha256(check.sums));
    ensure!(
        m.sums_sha256.eq_ignore_ascii_case(&want),
        "SHA256SUMS of release {tag} is not the one that was signed"
    );
    if check.fresh && m.expires_unix <= check.now_unix {
        bail!(
            "the signature of release {tag} expired {} days ago: the release site may be a stale mirror (name the version to install it anyway)",
            (check.now_unix - m.expires_unix) / 86_400
        );
    }
    Ok(Some(m))
}

/// A release signing key from a file: PKCS#8 PEM (`openssl genpkey
/// -algorithm ed25519`, or `pumasi release keygen`), or 64 hex digits.
pub fn parse_secret(text: &str) -> Result<SecretKey> {
    let t = text.trim();
    if let Some(body) = t
        .strip_prefix("-----BEGIN PRIVATE KEY-----")
        .and_then(|r| r.split("-----END PRIVATE KEY-----").next())
    {
        let der: String = body.split_whitespace().collect();
        let der = BASE64.decode(der.as_bytes()).context("bad PEM")?;
        // PKCS#8 for Ed25519: a fixed 16-byte header, then the seed.
        const HEADER: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        ensure!(
            der.len() == 48 && der[..16] == HEADER,
            "not an Ed25519 private key (make one with `pumasi release keygen`)"
        );
        let seed: [u8; 32] = der[16..].try_into().expect("32 bytes");
        return Ok(SecretKey::from_bytes(&seed));
    }
    let seed = HEXLOWER_PERMISSIVE
        .decode(t.as_bytes())
        .context("not a PEM private key or 64 hex digits")?;
    let seed: [u8; 32] = seed
        .try_into()
        .map_err(|_| anyhow::anyhow!("a hex release key is 32 bytes"))?;
    Ok(SecretKey::from_bytes(&seed))
}

/// The PKCS#8 PEM form of a signing key (what `openssl` reads).
pub fn secret_pem(key: &SecretKey) -> String {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&key.to_bytes());
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        BASE64.encode(&der)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn key(n: u8) -> SecretKey {
        SecretKey::from_bytes(&[n; 32])
    }

    fn pk(k: &SecretKey) -> [u8; 32] {
        *k.public().as_bytes()
    }

    fn meta(k: &SecretKey, tag: &str, sums: &[u8], issued: u64) -> Vec<u8> {
        Signed::sign(&ReleaseMeta::new(tag, sums, issued), &[k])
            .to_json()
            .into_bytes()
    }

    fn check<'a>(trusted: &'a [[u8; 32]], tag: &'a str, sums: &'a [u8]) -> Check<'a> {
        Check {
            trusted,
            tag,
            sums,
            now_unix: NOW,
            fresh: true,
        }
    }

    #[test]
    fn a_good_release_passes() {
        let k = key(1);
        let sums = b"abc  pumasi-linux-x86_64\n";
        let m = meta(&k, "v1.28.0", sums, NOW - 10);
        let got = check_release(&check(&[pk(&k)], "v1.28.0", sums), Some(&m), None)
            .unwrap()
            .unwrap();
        assert_eq!(got.tag, "v1.28.0");
        // A binary without a key checks nothing.
        assert!(
            check_release(&check(&[], "v1.28.0", sums), None, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn wrong_old_expired_and_missing_are_refused() {
        let k = key(1);
        let trusted = [pk(&k)];
        let sums = b"abc  pumasi-linux-x86_64\n";
        // Another key.
        let m = meta(&key(2), "v1.28.0", sums, NOW);
        let e = check_release(&check(&trusted, "v1.28.0", sums), Some(&m), None).unwrap_err();
        assert!(format!("{e:#}").contains("this binary trusts"), "{e:#}");
        // A tampered SHA256SUMS.
        let m = meta(&k, "v1.28.0", sums, NOW);
        let e = check_release(&check(&trusted, "v1.28.0", b"evil"), Some(&m), None).unwrap_err();
        assert!(
            format!("{e:#}").contains("not the one that was signed"),
            "{e:#}"
        );
        // An old release served under a new tag.
        let m = meta(&k, "v1.27.0", sums, NOW);
        let e = check_release(&check(&trusted, "v1.28.0", sums), Some(&m), None).unwrap_err();
        assert!(format!("{e:#}").contains("signed for v1.27.0"), "{e:#}");
        // Expired: refused as the newest, taken when named.
        let m = meta(&k, "v1.28.0", sums, NOW - EXPIRES_AFTER - 86_400);
        let e = check_release(&check(&trusted, "v1.28.0", sums), Some(&m), None).unwrap_err();
        assert!(format!("{e:#}").contains("expired 1 days ago"), "{e:#}");
        let mut named = check(&trusted, "v1.28.0", sums);
        named.fresh = false;
        assert!(check_release(&named, Some(&m), None).is_ok());
        // Not signed at all.
        let e = check_release(&check(&trusted, "v1.28.0", sums), None, None).unwrap_err();
        assert!(format!("{e:#}").contains("is not signed"), "{e:#}");
        // A flipped bit in the signature.
        let mut s = Signed::parse(&meta(&k, "v1.28.0", sums, NOW)).unwrap();
        let mut raw = BASE64.decode(s.signatures[0].sig.as_bytes()).unwrap();
        raw[0] ^= 1;
        s.signatures[0].sig = BASE64.encode(&raw);
        let e = check_release(
            &check(&trusted, "v1.28.0", sums),
            Some(s.to_json().as_bytes()),
            None,
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("is wrong"), "{e:#}");
    }

    #[test]
    fn a_key_list_signed_by_the_old_key_adds_the_new_one() {
        let (old, new) = (key(1), key(2));
        let sums = b"sums";
        let m = meta(&new, "v1.30.0", sums, NOW);
        let list = Signed::sign(&KeyList::new(&[pk(&new)], NOW + 86_400), &[&old])
            .to_json()
            .into_bytes();
        let trusted = [pk(&old)];
        assert!(check_release(&check(&trusted, "v1.30.0", sums), Some(&m), Some(&list)).is_ok());
        // A list signed by an untrusted key adds nothing.
        let forged = Signed::sign(&KeyList::new(&[pk(&new)], NOW + 86_400), &[&new])
            .to_json()
            .into_bytes();
        assert!(check_release(&check(&trusted, "v1.30.0", sums), Some(&m), Some(&forged)).is_err());
        // An expired list adds nothing.
        let stale = Signed::sign(&KeyList::new(&[pk(&new)], NOW - 1), &[&old])
            .to_json()
            .into_bytes();
        assert!(check_release(&check(&trusted, "v1.30.0", sums), Some(&m), Some(&stale)).is_err());
    }

    #[test]
    fn signing_keys_read_from_pem_and_hex() {
        let k = key(9);
        let pem = secret_pem(&k);
        assert_eq!(parse_secret(&pem).unwrap().to_bytes(), k.to_bytes());
        assert_eq!(
            parse_secret(&key_hex(&k.to_bytes())).unwrap().to_bytes(),
            k.to_bytes()
        );
        assert!(parse_secret("nonsense").is_err());
        assert_eq!(
            parse_keys(&format!("{}, ", key_hex(&pk(&k)))).unwrap(),
            vec![pk(&k)]
        );
    }
}
