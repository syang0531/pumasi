//! `pumasi release` (1.28): the project's release key, signing a release's
//! `SHA256SUMS`, and checking a downloaded release (the install scripts
//! use `verify` when an older pumasi is already installed). See
//! `pumasi_proto::signing` and docs/release-signatures.md.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use pumasi_proto::{
    release::{hex, parse_sha256sums, sha256_file},
    signing::{self, KeyList, ReleaseMeta, Signed},
};

#[derive(Subcommand)]
pub enum ReleaseCmd {
    /// Make a release signing key (Ed25519, PKCS#8 PEM) and print the
    /// command that stores it as the repository secret the release
    /// workflow signs with.
    Keygen {
        /// Where to write the private key.
        #[arg(long, default_value = "pumasi-release.key")]
        out: PathBuf,
    },
    /// Print the public key of a signing key (hex).
    Pubkey {
        #[command(flatten)]
        key: KeyArg,
    },
    /// Sign a release: writes release.json for SHA256SUMS of TAG.
    Sign {
        #[command(flatten)]
        key: KeyArg,
        /// The release tag, like v1.28.0.
        #[arg(long)]
        tag: String,
        /// The release's SHA256SUMS.
        sums: PathBuf,
        /// Where to write the signed metadata.
        #[arg(long, default_value = signing::RELEASE_ASSET)]
        out: PathBuf,
    },
    /// Sign a key list that adds release keys (to replace the release
    /// key: sign the new key's public key with the old key, publish
    /// keys.json with the releases, then switch the secret to the new key).
    SignKeys {
        #[command(flatten)]
        key: KeyArg,
        /// Public keys (hex) the list adds.
        #[arg(long = "add", required = true)]
        add: Vec<String>,
        /// How long the list holds.
        #[arg(long, default_value = "365d")]
        valid: String,
        #[arg(long, default_value = signing::KEYS_ASSET)]
        out: PathBuf,
    },
    /// Check a downloaded release in DIR: its release.json against the
    /// release keys built into this binary (and any --key), SHA256SUMS
    /// against it, and every file of SHA256SUMS that is in DIR.
    Verify {
        dir: PathBuf,
        #[arg(long)]
        tag: String,
        /// Trust this public key (hex) too.
        #[arg(long = "key")]
        keys: Vec<String>,
        /// Refuse an expired signature (for the newest release).
        #[arg(long)]
        fresh: bool,
    },
}

#[derive(clap::Args)]
pub struct KeyArg {
    /// The signing key file.
    #[arg(long, conflicts_with = "key_env")]
    key: Option<PathBuf>,
    /// An environment variable that holds the signing key (CI).
    #[arg(long)]
    key_env: Option<String>,
}

impl KeyArg {
    fn load(&self) -> Result<iroh::SecretKey> {
        let text = match (&self.key, &self.key_env) {
            (Some(p), _) => {
                std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?
            }
            (None, Some(var)) => {
                std::env::var(var).with_context(|| format!("${var} is not set"))?
            }
            (None, None) => bail!("name the signing key with --key FILE or --key-env VAR"),
        };
        signing::parse_secret(&text)
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write(out: &Path, text: &str) -> Result<()> {
    std::fs::write(out, text).with_context(|| format!("write {}", out.display()))
}

pub fn run(cmd: ReleaseCmd) -> Result<i32> {
    match cmd {
        ReleaseCmd::Keygen { out } => {
            ensure!(
                !out.exists(),
                "{} exists; not overwriting a key",
                out.display()
            );
            let key = iroh::SecretKey::from_bytes(&pumasi_proto::new_secret());
            pumasi_proto::net::write_private(&out, signing::secret_pem(&key).as_bytes())?;
            let public = signing::key_hex(key.public().as_bytes());
            eprintln!("wrote the release signing key to {}", out.display());
            eprintln!("public key: {public}");
            eprintln!();
            eprintln!("store it as the release workflow's secret (once):");
            eprintln!(
                "  gh secret set PUMASI_RELEASE_KEY --repo syang0531/pumasi < {}",
                out.display()
            );
            eprintln!();
            eprintln!(
                "keep the file somewhere safe and offline: binaries built from then on take only releases signed with it"
            );
            println!("{public}");
            Ok(0)
        }
        ReleaseCmd::Pubkey { key } => {
            println!("{}", signing::key_hex(key.load()?.public().as_bytes()));
            Ok(0)
        }
        ReleaseCmd::Sign {
            key,
            tag,
            sums,
            out,
        } => {
            let key = key.load()?;
            let bytes = std::fs::read(&sums).with_context(|| format!("read {}", sums.display()))?;
            ensure!(
                !parse_sha256sums(&String::from_utf8_lossy(&bytes)).is_empty(),
                "{} lists no files",
                sums.display()
            );
            let meta = ReleaseMeta::new(&tag, &bytes, now());
            write(&out, &Signed::sign(&meta, &[&key]).to_json())?;
            eprintln!(
                "signed {tag} with {} until {} (unix)",
                signing::key_hex(key.public().as_bytes()),
                meta.expires_unix
            );
            Ok(0)
        }
        ReleaseCmd::SignKeys {
            key,
            add,
            valid,
            out,
        } => {
            let key = key.load()?;
            let keys = add
                .iter()
                .map(|k| signing::parse_key(k))
                .collect::<Result<Vec<_>>>()?;
            let secs = crate::parse_duration_ms(&valid)? / 1000;
            write(
                &out,
                &Signed::sign(&KeyList::new(&keys, now() + secs), &[&key]).to_json(),
            )?;
            Ok(0)
        }
        ReleaseCmd::Verify {
            dir,
            tag,
            keys,
            fresh,
        } => {
            let mut trusted = signing::builtin_keys();
            for k in &keys {
                trusted.push(signing::parse_key(k)?);
            }
            if trusted.is_empty() {
                eprintln!(
                    "warning: this pumasi trusts no release key (built without one); only SHA256SUMS is checked"
                );
            }
            let read_opt = |name: &str| std::fs::read(dir.join(name)).ok();
            let sums = std::fs::read(dir.join("SHA256SUMS"))
                .with_context(|| format!("read {}", dir.join("SHA256SUMS").display()))?;
            let meta = signing::check_release(
                &signing::Check {
                    trusted: &trusted,
                    tag: &tag,
                    sums: &sums,
                    now_unix: now(),
                    fresh,
                },
                read_opt(signing::RELEASE_ASSET).as_deref(),
                read_opt(signing::KEYS_ASSET).as_deref(),
            )?;
            let mut checked = 0;
            for (name, want) in parse_sha256sums(&String::from_utf8_lossy(&sums)) {
                let path = dir.join(&name);
                if !path.exists() {
                    continue;
                }
                let got = sha256_file(&path)?;
                ensure!(
                    got == want,
                    "{name}: SHA-256 {} does not match SHA256SUMS",
                    hex(&got)
                );
                checked += 1;
            }
            match meta {
                Some(m) => eprintln!(
                    "release {tag}: signature good, {checked} file(s) match (signed until {} unix)",
                    m.expires_unix
                ),
                None => eprintln!("release {tag}: {checked} file(s) match SHA256SUMS (not signed)"),
            }
            Ok(0)
        }
    }
}
