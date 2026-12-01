//! DNS-01 for `pumasi ui --acme` (1.28): the dashboard proves it holds a
//! name by putting a TXT record at `_acme-challenge.<name>`, which is the
//! only way to get a wildcard certificate (`--acme '*.example.com'`) and
//! needs no port open to the CA.
//!
//! Two ways to change the zone:
//!
//! - **Cloudflare's API** with an API token that may edit the zone's DNS
//!   (`Zone.DNS:Edit`). The zone is found from the name.
//! - **RFC 2136 dynamic updates** signed with a TSIG key (HMAC-SHA256), as
//!   BIND, Knot, PowerDNS and Windows DNS take them.
//!
//! The records are removed again once the order is done.

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use data_encoding::{BASE64, BASE64URL_NOPAD};
use serde_json::Value;

/// Cloudflare's API.
pub const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
/// How long a TXT record lives (seconds).
const TTL: u32 = 60;

/// Where the TXT records go.
#[derive(Clone)]
pub enum DnsProvider {
    Cloudflare {
        /// An API token that may edit the zone's DNS.
        token: String,
        /// [`CLOUDFLARE_API`], or a stand-in in tests.
        api: String,
    },
    Rfc2136 {
        /// The primary server that takes updates (`ns1.example.com:53`
        /// resolved, or an address).
        server: SocketAddr,
        /// The zone the names are in (`example.com`).
        zone: String,
        /// The TSIG key's name and secret.
        key_name: String,
        key: Vec<u8>,
    },
}

impl std::fmt::Debug for DnsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cloudflare { api, .. } => write!(f, "Cloudflare ({api})"),
            Self::Rfc2136 {
                server,
                zone,
                key_name,
                ..
            } => write!(f, "RFC 2136 ({server}, zone {zone}, key {key_name})"),
        }
    }
}

/// DNS-01 settings: where the records go, and how long to wait after
/// adding them before asking the CA to look (for the zone's other
/// servers to catch up).
#[derive(Clone, Debug)]
pub struct DnsSettings {
    pub provider: DnsProvider,
    pub wait: Duration,
}

/// A record that was added, to remove afterwards.
#[derive(Debug, Clone)]
pub enum Added {
    Cloudflare { zone_id: String, record_id: String },
    Rfc2136 { name: String, value: String },
}

/// The TXT value for a DNS-01 challenge: the key authorization's SHA-256,
/// base64url (RFC 8555, 8.4).
pub fn txt_value(token: &str, thumbprint: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{token}.{thumbprint}").as_bytes(),
    );
    BASE64URL_NOPAD.encode(digest.as_ref())
}

/// `_acme-challenge.<name>`, for a name or a wildcard's base.
pub fn record_name(name: &str) -> String {
    format!(
        "_acme-challenge.{}",
        name.trim_start_matches("*.").trim_end_matches('.')
    )
}

impl DnsProvider {
    /// Parses `--acme-dns`: `cloudflare` (the token from
    /// `CLOUDFLARE_API_TOKEN`) or `rfc2136://SERVER[:PORT]` (zone and key
    /// given apart).
    pub fn parse(
        spec: &str,
        cloudflare_token: Option<String>,
        zone: Option<String>,
        tsig: Option<String>,
    ) -> Result<Self> {
        if let Some(rest) = spec.strip_prefix("cloudflare") {
            let api = match rest.strip_prefix('=') {
                Some(url) => url.trim_end_matches('/').to_string(),
                None if rest.is_empty() => CLOUDFLARE_API.to_string(),
                None => bail!("--acme-dns {spec:?}: use cloudflare or rfc2136://SERVER"),
            };
            let token = cloudflare_token.filter(|t| !t.trim().is_empty()).context(
                "--acme-dns cloudflare needs an API token in CLOUDFLARE_API_TOKEN (Zone.DNS:Edit)",
            )?;
            return Ok(Self::Cloudflare {
                token: token.trim().to_string(),
                api,
            });
        }
        if let Some(addr) = spec.strip_prefix("rfc2136://") {
            let addr = addr.trim_end_matches('/');
            let server = match addr.parse::<SocketAddr>() {
                Ok(a) => a,
                Err(_) => {
                    let with_port = if addr
                        .rsplit_once(':')
                        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
                    {
                        addr.to_string()
                    } else {
                        format!("{addr}:53")
                    };
                    std::net::ToSocketAddrs::to_socket_addrs(&with_port)
                        .with_context(|| format!("resolve {with_port}"))?
                        .next()
                        .with_context(|| format!("{with_port} has no address"))?
                }
            };
            let zone = zone
                .map(|z| z.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|z| !z.is_empty())
                .context("--acme-dns rfc2136:// needs --acme-dns-zone")?;
            let tsig = tsig.context(
                "--acme-dns rfc2136:// needs a TSIG key in PUMASI_ACME_TSIG (NAME:BASE64SECRET, hmac-sha256)",
            )?;
            let (key_name, secret) = tsig
                .trim()
                .split_once(':')
                .context("the TSIG key is NAME:BASE64SECRET")?;
            let secret = secret.strip_prefix("hmac-sha256:").unwrap_or(secret);
            let key = BASE64
                .decode(secret.trim().as_bytes())
                .context("the TSIG secret is not base64")?;
            ensure!(!key.is_empty(), "the TSIG secret is empty");
            return Ok(Self::Rfc2136 {
                server,
                zone,
                key_name: key_name.trim().trim_end_matches('.').to_ascii_lowercase(),
                key,
            });
        }
        bail!("--acme-dns {spec:?}: use cloudflare or rfc2136://SERVER")
    }

    /// Adds a TXT record `name` with `value`, next to any already there.
    pub async fn add(&self, name: &str, value: &str) -> Result<Added> {
        match self {
            Self::Cloudflare { token, api } => {
                let http = http()?;
                let zone_id = cloudflare_zone(&http, api, token, name).await?;
                let body = serde_json::json!({
                    "type": "TXT",
                    "name": name,
                    "content": value,
                    "ttl": TTL,
                    "comment": "pumasi ACME challenge",
                });
                let v = cloudflare(
                    http.post(format!("{api}/zones/{zone_id}/dns_records"))
                        .bearer_auth(token)
                        .header("content-type", "application/json")
                        .body(body.to_string()),
                )
                .await
                .with_context(|| format!("add the TXT record {name} on Cloudflare"))?;
                let record_id = v["result"]["id"]
                    .as_str()
                    .context("Cloudflare answered without a record id")?
                    .to_string();
                Ok(Added::Cloudflare { zone_id, record_id })
            }
            Self::Rfc2136 {
                server,
                zone,
                key_name,
                key,
            } => {
                update(*server, zone, key_name, key, name, value, false)
                    .await
                    .with_context(|| format!("add the TXT record {name} at {server}"))?;
                Ok(Added::Rfc2136 {
                    name: name.to_string(),
                    value: value.to_string(),
                })
            }
        }
    }

    /// Removes a record [`Self::add`] added.
    pub async fn remove(&self, added: &Added) -> Result<()> {
        match (self, added) {
            (Self::Cloudflare { token, api }, Added::Cloudflare { zone_id, record_id }) => {
                cloudflare(
                    http()?
                        .delete(format!("{api}/zones/{zone_id}/dns_records/{record_id}"))
                        .bearer_auth(token),
                )
                .await
                .context("remove the TXT record on Cloudflare")?;
                Ok(())
            }
            (
                Self::Rfc2136 {
                    server,
                    zone,
                    key_name,
                    key,
                },
                Added::Rfc2136 { name, value },
            ) => update(*server, zone, key_name, key, name, value, true)
                .await
                .with_context(|| format!("remove the TXT record {name} at {server}")),
            _ => Ok(()),
        }
    }
}

pub(crate) fn http() -> Result<reqwest::Client> {
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(pumasi_proto::registry::root_certs())
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .user_agent(concat!("pumasi/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("build HTTP client")
}

/// Sends a Cloudflare API request; its JSON answer when `success`.
async fn cloudflare(req: reqwest::RequestBuilder) -> Result<Value> {
    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("HTTP {status}: not a Cloudflare answer"))?;
    if v["success"].as_bool() != Some(true) {
        let errors = v["errors"]
            .as_array()
            .map(|e| {
                e.iter()
                    .filter_map(|e| e["message"].as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        bail!("HTTP {status}: {errors}");
    }
    Ok(v)
}

/// The id of the Cloudflare zone `name` is in: the longest of its parent
/// names the token sees as a zone.
async fn cloudflare_zone(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    name: &str,
) -> Result<String> {
    let labels: Vec<&str> = name.trim_end_matches('.').split('.').collect();
    for i in 1..labels.len().saturating_sub(1) + 1 {
        let zone = labels[i..].join(".");
        if !zone.contains('.') {
            break;
        }
        let v = cloudflare(
            // A DNS name: nothing in it needs escaping.
            http.get(format!("{api}/zones?name={zone}"))
                .bearer_auth(token),
        )
        .await
        .context("look up the zone on Cloudflare")?;
        if let Some(id) = v["result"]
            .as_array()
            .and_then(|r| r.first())
            .and_then(|z| z["id"].as_str())
        {
            return Ok(id.to_string());
        }
    }
    Err(anyhow!(
        "Cloudflare has no zone for {name} that this token may see (it needs Zone.DNS:Edit on it)"
    ))
}

// ---------------------------------------------------------------------------
// RFC 2136 dynamic update with a TSIG signature (RFC 8945, HMAC-SHA256).
// ---------------------------------------------------------------------------

const TYPE_SOA: u16 = 6;
const TYPE_TXT: u16 = 16;
const TYPE_TSIG: u16 = 250;
const CLASS_IN: u16 = 1;
const CLASS_NONE: u16 = 254;
const CLASS_ANY: u16 = 255;
const OPCODE_UPDATE: u16 = 5;
const FUDGE: u16 = 300;
const HMAC_SHA256: &str = "hmac-sha256";

/// A name in wire form, lowercase (the canonical form TSIG signs).
fn wire_name(name: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        ensure!(
            !label.is_empty() && label.len() < 64,
            "{name:?} is not a DNS name"
        );
        out.push(label.len() as u8);
        out.extend(label.to_ascii_lowercase().bytes());
    }
    out.push(0);
    ensure!(out.len() <= 255, "{name:?} is too long");
    Ok(out)
}

fn txt_rdata(value: &str) -> Result<Vec<u8>> {
    ensure!(value.len() < 256, "a TXT string is at most 255 bytes");
    let mut out = vec![value.len() as u8];
    out.extend(value.as_bytes());
    Ok(out)
}

/// An UPDATE that adds (or with `remove`, deletes) the TXT record
/// `name` = `value` in `zone`, unsigned: the message and its id.
pub fn update_message(
    id: u16,
    zone: &str,
    name: &str,
    value: &str,
    remove: bool,
) -> Result<Vec<u8>> {
    let zone_w = wire_name(zone)?;
    let name_l = name.trim_end_matches('.').to_ascii_lowercase();
    let zone_l = zone.trim_end_matches('.').to_ascii_lowercase();
    ensure!(
        name_l == zone_l || name_l.ends_with(&format!(".{zone_l}")),
        "{name} is not in the zone {zone}"
    );
    let mut m = Vec::new();
    m.extend(id.to_be_bytes());
    m.extend((OPCODE_UPDATE << 11).to_be_bytes());
    m.extend(1u16.to_be_bytes()); // zone
    m.extend(0u16.to_be_bytes()); // prerequisites
    m.extend(1u16.to_be_bytes()); // updates
    m.extend(0u16.to_be_bytes()); // additional (the TSIG goes in later)
    m.extend(&zone_w);
    m.extend(TYPE_SOA.to_be_bytes());
    m.extend(CLASS_IN.to_be_bytes());
    m.extend(wire_name(name)?);
    m.extend(TYPE_TXT.to_be_bytes());
    // Adding: class IN with a TTL; deleting one record: class NONE, TTL 0.
    let (class, ttl) = if remove {
        (CLASS_NONE, 0)
    } else {
        (CLASS_IN, TTL)
    };
    m.extend(class.to_be_bytes());
    m.extend(ttl.to_be_bytes());
    let rdata = txt_rdata(value)?;
    m.extend((rdata.len() as u16).to_be_bytes());
    m.extend(rdata);
    Ok(m)
}

/// The TSIG MAC over `message` (as sent, before the TSIG record) and the
/// TSIG variables (RFC 8945, 4.3.3).
pub fn tsig_mac(message: &[u8], key_name: &str, key: &[u8], time: u64) -> Result<Vec<u8>> {
    let mut data = message.to_vec();
    data.extend(wire_name(key_name)?);
    data.extend(CLASS_ANY.to_be_bytes());
    data.extend(0u32.to_be_bytes());
    data.extend(wire_name(HMAC_SHA256)?);
    data.extend(&time.to_be_bytes()[2..]);
    data.extend(FUDGE.to_be_bytes());
    data.extend(0u16.to_be_bytes()); // error
    data.extend(0u16.to_be_bytes()); // other length
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    Ok(ring::hmac::sign(&key, &data).as_ref().to_vec())
}

/// `message` with its TSIG record appended.
pub fn sign(message: &[u8], key_name: &str, key: &[u8], time: u64) -> Result<Vec<u8>> {
    ensure!(message.len() >= 12, "short DNS message");
    let mac = tsig_mac(message, key_name, key, time)?;
    let mut out = message.to_vec();
    let ar = u16::from_be_bytes([out[10], out[11]]) + 1;
    out[10..12].copy_from_slice(&ar.to_be_bytes());
    out.extend(wire_name(key_name)?);
    out.extend(TYPE_TSIG.to_be_bytes());
    out.extend(CLASS_ANY.to_be_bytes());
    out.extend(0u32.to_be_bytes());
    let mut rdata = wire_name(HMAC_SHA256)?;
    rdata.extend(&time.to_be_bytes()[2..]);
    rdata.extend(FUDGE.to_be_bytes());
    rdata.extend((mac.len() as u16).to_be_bytes());
    rdata.extend(&mac);
    rdata.extend(message[0..2].iter()); // original id
    rdata.extend(0u16.to_be_bytes()); // error
    rdata.extend(0u16.to_be_bytes()); // other length
    out.extend((rdata.len() as u16).to_be_bytes());
    out.extend(rdata);
    Ok(out)
}

const RCODES: [&str; 11] = [
    "NOERROR", "FORMERR", "SERVFAIL", "NXDOMAIN", "NOTIMP", "REFUSED", "YXDOMAIN", "YXRRSET",
    "NXRRSET", "NOTAUTH", "NOTZONE",
];

/// Sends a signed update over UDP and checks the answer's response code.
async fn update(
    server: SocketAddr,
    zone: &str,
    key_name: &str,
    key: &[u8],
    name: &str,
    value: &str,
    remove: bool,
) -> Result<()> {
    let id: u16 = rand::random();
    let message = update_message(id, zone, name, value, remove)?;
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let signed = sign(&message, key_name, key, time)?;
    let bind: SocketAddr = if server.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    let sock = tokio::net::UdpSocket::bind(bind).await?;
    sock.connect(server).await?;
    let mut buf = vec![0u8; 4096];
    for _ in 0..3 {
        sock.send(&signed).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let n = match tokio::time::timeout_at(deadline, sock.recv(&mut buf)).await {
                Ok(r) => r?,
                Err(_) => break,
            };
            if n < 12 || buf[0..2] != id.to_be_bytes() || buf[2] & 0x80 == 0 {
                continue;
            }
            let rcode = (buf[3] & 0x0f) as usize;
            ensure!(
                rcode == 0,
                "the server refused the update: {}",
                RCODES.get(rcode).copied().unwrap_or("error")
            );
            return Ok(());
        }
    }
    bail!("no answer from {server}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_records() {
        assert_eq!(record_name("*.example.com"), "_acme-challenge.example.com");
        assert_eq!(
            record_name("a.example.com."),
            "_acme-challenge.a.example.com"
        );
        // RFC 8555's example key authorization, hashed.
        assert_eq!(txt_value("token", "thumb").len(), 43);
    }

    /// The MAC matches one computed independently (Python's hmac over the
    /// same bytes, RFC 8945's layout).
    #[test]
    fn tsig_signs_the_message_and_variables() {
        let m = update_message(
            0x1234,
            "example.com",
            "_acme-challenge.example.com",
            "abc",
            false,
        )
        .unwrap();
        let signed = sign(&m, "acme-key", b"0123456789abcdef", 1_700_000_000).unwrap();
        // One additional record now, the rest unchanged.
        assert_eq!(&signed[10..12], &1u16.to_be_bytes());
        assert_eq!(&signed[12..m.len()], &m[12..]);
        let mac = tsig_mac(&m, "acme-key", b"0123456789abcdef", 1_700_000_000).unwrap();
        let hex = data_encoding::HEXLOWER.encode(&mac);
        assert_eq!(
            hex,
            "db08ffbb4f7d751173626d20af6f09d6d7f840904dd961f658556c49ebd8a83d"
        );
        assert!(update_message(1, "example.com", "other.org", "x", false).is_err());
    }

    #[test]
    fn parses_providers() {
        assert!(DnsProvider::parse("cloudflare", None, None, None).is_err());
        assert!(matches!(
            DnsProvider::parse("cloudflare", Some("t".into()), None, None).unwrap(),
            DnsProvider::Cloudflare { api, .. } if api == CLOUDFLARE_API
        ));
        let p = DnsProvider::parse(
            "rfc2136://127.0.0.1:5353",
            None,
            Some("Example.com.".into()),
            Some("acme-key:hmac-sha256:MDEyMzQ1Njc4OWFiY2RlZg==".into()),
        )
        .unwrap();
        let DnsProvider::Rfc2136 {
            server,
            zone,
            key_name,
            key,
        } = p
        else {
            panic!()
        };
        assert_eq!(server.port(), 5353);
        assert_eq!(zone, "example.com");
        assert_eq!(key_name, "acme-key");
        assert_eq!(key, b"0123456789abcdef");
        assert!(
            DnsProvider::parse("rfc2136://127.0.0.1", None, None, Some("k:AA==".into())).is_err()
        );
        assert!(DnsProvider::parse("route53", None, None, None).is_err());
    }
}
