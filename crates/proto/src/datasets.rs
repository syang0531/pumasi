//! Dataset settings (1.26): how many versions of a dataset to keep and for
//! how long, versions pinned against that, other accounts a dataset is
//! shared with, the most of it a node's cache holds; and how the control
//! plane keeps the private images it pulled.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::store::{BlobHash, format_size, format_size_short, parse_size};

/// How long a dataset's versions stay. A version goes once it is older
/// than `days`, or once `versions` newer versions exist; the latest
/// version and pinned versions always stay. Neither set: every version
/// stays (what datasets did before 1.26).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keep {
    pub versions: Option<u32>,
    pub days: Option<u32>,
}

/// Most versions or days a [`Keep`] may name.
pub const MAX_KEEP: u32 = 1_000_000;

impl Keep {
    /// Every version stays.
    pub fn all() -> Self {
        Self::default()
    }

    pub fn keeps_all(&self) -> bool {
        self.versions.is_none() && self.days.is_none()
    }

    pub fn validate(&self) -> Result<()> {
        for (what, v) in [("versions", self.versions), ("days", self.days)] {
            if let Some(n) = v {
                ensure!(
                    (1..=MAX_KEEP).contains(&n),
                    "keep {what} must be 1 to {MAX_KEEP}"
                );
            }
        }
        Ok(())
    }

    /// `5 versions, 90 days`, `every version`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.versions {
            parts.push(format!("{v} version{}", if v == 1 { "" } else { "s" }));
        }
        if let Some(d) = self.days {
            parts.push(format!("{d} day{}", if d == 1 { "" } else { "s" }));
        }
        if parts.is_empty() {
            "every version".into()
        } else {
            parts.join(", ")
        }
    }

    /// Which of a dataset's versions go: `(version, created unix,
    /// pinned)`, any order. The latest stays, and pinned ones.
    pub fn victims(&self, versions: &[(u32, u64, bool)], now_unix: u64) -> Vec<u32> {
        if self.keeps_all() || versions.is_empty() {
            return vec![];
        }
        let mut sorted: Vec<&(u32, u64, bool)> = versions.iter().collect();
        sorted.sort_by_key(|(v, _, _)| std::cmp::Reverse(*v));
        let cutoff = self
            .days
            .map(|d| now_unix.saturating_sub(d as u64 * 86_400));
        let mut out = Vec::new();
        for (i, (v, created, pinned)) in sorted.iter().enumerate() {
            if i == 0 || *pinned {
                continue;
            }
            let too_many = self.versions.is_some_and(|n| i >= n as usize);
            let too_old = cutoff.is_some_and(|c| *created < c);
            if too_many || too_old {
                out.push(*v);
            }
        }
        out.sort_unstable();
        out
    }
}

/// `versions=5,days=90`, `5 versions`, `90d`, `5,90d`, `all`: what the CLI
/// and the dashboard take.
pub fn parse_keep(s: &str) -> Result<Keep> {
    let s = s.trim();
    if matches!(s, "all" | "every" | "forever" | "everything") {
        return Ok(Keep::all());
    }
    // "3 versions" reads as "3versions".
    let b: Vec<char> = s.chars().collect();
    let mut joined = String::with_capacity(s.len());
    for (i, c) in b.iter().enumerate() {
        let after_digit = b[..i]
            .iter()
            .rev()
            .find(|c| **c != ' ')
            .is_some_and(char::is_ascii_digit);
        let before_letter = b[i..]
            .iter()
            .find(|c| **c != ' ')
            .is_some_and(char::is_ascii_alphabetic);
        if *c == ' ' && after_digit && before_letter {
            continue;
        }
        joined.push(*c);
    }
    let mut k = Keep::default();
    for part in joined.split([',', ' ']).filter(|p| !p.is_empty()) {
        let (key, val) = match part.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => {
                let digits = part.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                let unit = &part[digits.len()..];
                match unit {
                    "" | "v" | "versions" | "version" => ("versions", digits),
                    "d" | "days" | "day" => ("days", digits),
                    _ => bail!("not a retention: {part:?} (try versions=5,days=90)"),
                }
            }
        };
        let n: u32 = val
            .trim_end_matches('d')
            .parse()
            .with_context(|| format!("not a number: {val:?}"))?;
        match key {
            "versions" | "v" => k.versions = Some(n),
            "days" | "d" => k.days = Some(n),
            other => bail!("unknown retention field {other:?} (versions or days)"),
        }
    }
    ensure!(
        !k.keeps_all(),
        "give versions, days or both (or `all` to keep every version)"
    );
    k.validate()?;
    Ok(k)
}

/// Another account a dataset is shared with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub account: String,
    /// May add versions too (they are stored and billed as the owner's).
    #[serde(default)]
    pub write: bool,
}

/// A dataset's own settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetSettings {
    /// `None`: the cluster's default ([`StoreSettingsView::default_keep`]).
    pub keep: Option<Keep>,
    /// The most bytes of this dataset's versions one node's cache holds.
    pub cache: Option<u64>,
    /// Versions retention never removes (nor the job they came from
    /// going, nor an S3 or WebDAV write replacing them).
    pub pinned: Vec<u32>,
    pub shares: Vec<Share>,
}

impl DatasetSettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn share_of(&self, account: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.account == account)
    }

    /// Applies a change; the caller validates names and versions.
    pub fn apply(&mut self, p: &DatasetPatch) {
        if let Some(k) = p.keep {
            self.keep = k;
        }
        if let Some(c) = p.cache {
            self.cache = c;
        }
        for (v, on) in &p.pin {
            let Some(v) = v else { continue };
            self.pinned.retain(|x| x != v);
            if *on {
                self.pinned.push(*v);
            }
        }
        self.pinned.sort_unstable();
        for (account, mode) in &p.share {
            self.shares.retain(|s| s.account != *account);
            if let Some(write) = mode {
                self.shares.push(Share {
                    account: account.clone(),
                    write: *write,
                });
            }
        }
        self.shares.sort_by(|a, b| a.account.cmp(&b.account));
    }
}

/// A change to a dataset's settings: only what it names changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetPatch {
    /// `Some(None)`: back to the cluster's default.
    pub keep: Option<Option<Keep>>,
    /// `Some(None)`: no cap of its own.
    pub cache: Option<Option<u64>>,
    /// Pin (`true`) or unpin a version (`None`: the latest).
    pub pin: Vec<(Option<u32>, bool)>,
    /// Share with an account (`Some(write)`) or stop sharing (`None`).
    pub share: Vec<(String, Option<bool>)>,
}

impl DatasetPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `keep 5 versions, cache 10G, pin @3, share bob (write)`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        match self.keep {
            Some(Some(k)) => parts.push(format!("keep {}", k.describe())),
            Some(None) => parts.push("keep the default".into()),
            None => {}
        }
        match self.cache {
            Some(Some(c)) => parts.push(format!("cache {}", format_size_short(c))),
            Some(None) => parts.push("no cache cap".into()),
            None => {}
        }
        for (v, on) in &self.pin {
            let v = v.map_or("latest".into(), |v| format!("@{v}"));
            parts.push(format!("{} {v}", if *on { "pin" } else { "unpin" }));
        }
        for (a, m) in &self.share {
            parts.push(match m {
                Some(true) => format!("share {a} (write)"),
                Some(false) => format!("share {a}"),
                None => format!("unshare {a}"),
            });
        }
        parts.join(", ")
    }
}

/// One dataset's settings as `pumasi store settings` shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetSettingsView {
    pub name: String,
    /// The account of its latest version, which pays for every version.
    /// Empty when no version exists yet (settings made ahead).
    pub owner: String,
    pub versions: u32,
    pub settings: DatasetSettings,
    /// What applies: its own retention or the cluster's.
    pub keep: Keep,
}

/// How the control plane keeps the private images it pulled into the
/// store for the next job (1.18): the most images, their most bytes, and
/// how long one nothing ran stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageCachePolicy {
    pub max_images: u32,
    pub max_bytes: Option<u64>,
    pub days: u32,
}

impl Default for ImageCachePolicy {
    fn default() -> Self {
        Self {
            max_images: 32,
            max_bytes: None,
            days: 7,
        }
    }
}

impl ImageCachePolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_images <= 100_000,
            "keep at most 100000 images (0 keeps none)"
        );
        ensure!(
            (1..=3650).contains(&self.days),
            "images stay 1 to 3650 days"
        );
        Ok(())
    }

    /// `32 images, any size, 7 days`.
    pub fn describe(&self) -> String {
        format!(
            "{} images, {}, {} day{}",
            self.max_images,
            self.max_bytes
                .map(|b| format!("up to {}", format_size(b)))
                .unwrap_or_else(|| "any size".into()),
            self.days,
            if self.days == 1 { "" } else { "s" }
        )
    }
}

/// Every dataset's settings and the cluster's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreSettingsView {
    /// Retention for datasets without their own; `None` keeps every
    /// version.
    pub default_keep: Option<Keep>,
    pub images: ImageCachePolicy,
    /// Datasets with settings of their own, or the one asked for.
    pub datasets: Vec<DatasetSettingsView>,
}

/// A dataset's cap in a node's cache: its versions' collections, and the
/// most bytes of them the cache holds (sent with [`crate::msg::ToAgent::CacheDatasets`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetCache {
    pub name: String,
    pub cap: u64,
    pub roots: Vec<BlobHash>,
}

/// The `[datasets.NAME]` table of `cluster.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetFile {
    /// `{ versions = 5, days = 90 }`, or `"all"`.
    pub keep: Option<KeepFile>,
    /// `"10G"`.
    pub cache: Option<String>,
    /// Accounts that may read it.
    #[serde(default)]
    pub share: Vec<String>,
    /// Accounts that may read it and add versions.
    #[serde(default)]
    pub share_write: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum KeepFile {
    Text(String),
    Table {
        versions: Option<u32>,
        days: Option<u32>,
    },
}

impl KeepFile {
    pub fn keep(&self) -> Result<Keep> {
        match self {
            KeepFile::Text(t) => parse_keep(t),
            KeepFile::Table { versions, days } => {
                let k = Keep {
                    versions: *versions,
                    days: *days,
                };
                k.validate()?;
                Ok(k)
            }
        }
    }
}

impl DatasetFile {
    /// What the table sets: retention and the cache cap as given (left
    /// out: the cluster's default, no cap) and exactly the shares listed.
    pub fn settings(&self) -> Result<(Option<Keep>, Option<u64>, Vec<Share>)> {
        let keep = self.keep.as_ref().map(KeepFile::keep).transpose()?;
        let cache = self
            .cache
            .as_deref()
            .map(parse_size)
            .transpose()
            .context("cache")?
            .filter(|c| *c > 0);
        let mut shares: Vec<Share> = Vec::new();
        for (list, write) in [(&self.share, false), (&self.share_write, true)] {
            for a in list {
                crate::economy::validate_account(a)?;
                shares.retain(|s| s.account != *a);
                shares.push(Share {
                    account: a.clone(),
                    write,
                });
            }
        }
        shares.sort_by(|a, b| a.account.cmp(&b.account));
        Ok((keep, cache, shares))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_parses_and_describes() {
        assert_eq!(
            parse_keep("versions=5,days=90").unwrap(),
            Keep {
                versions: Some(5),
                days: Some(90)
            }
        );
        assert_eq!(parse_keep("5").unwrap().versions, Some(5));
        assert_eq!(parse_keep("90d").unwrap().days, Some(90));
        assert_eq!(
            parse_keep("3 versions, 7 days").unwrap(),
            Keep {
                versions: Some(3),
                days: Some(7)
            }
        );
        assert_eq!(
            parse_keep("5 90d").unwrap(),
            Keep {
                versions: Some(5),
                days: Some(90)
            }
        );
        assert_eq!(parse_keep("all").unwrap(), Keep::all());
        assert!(parse_keep("").is_err());
        assert!(parse_keep("versions=0").is_err());
        assert!(parse_keep("weeks=2").is_err());
        assert_eq!(
            parse_keep("5,90d").unwrap().describe(),
            "5 versions, 90 days"
        );
        assert_eq!(Keep::all().describe(), "every version");
    }

    #[test]
    fn victims_keep_the_latest_and_pins() {
        let day = 86_400;
        let now = 100 * day;
        // Versions 1..=8, version v made v days ago... newest is 8.
        let vs: Vec<(u32, u64, bool)> = (1..=8u32)
            .map(|v| (v, now - (9 - v as u64) * 10 * day, v == 2))
            .collect();
        let k = Keep {
            versions: Some(3),
            days: None,
        };
        // 8, 7, 6 stay; 2 is pinned.
        assert_eq!(k.victims(&vs, now), vec![1, 3, 4, 5]);
        let k = Keep {
            versions: None,
            days: Some(25),
        };
        // Made 10 and 20 days ago stay (8 and 7), the rest are older.
        assert_eq!(k.victims(&vs, now), vec![1, 3, 4, 5, 6]);
        // The latest stays however old.
        let old = [(4, 0, false), (5, 0, false)];
        assert_eq!(k.victims(&old, now), vec![4]);
        assert!(Keep::all().victims(&vs, now).is_empty());
    }

    #[test]
    fn patches_apply() {
        let mut s = DatasetSettings::default();
        s.apply(&DatasetPatch {
            keep: Some(Some(Keep {
                versions: Some(2),
                days: None,
            })),
            cache: Some(Some(1 << 30)),
            pin: vec![(Some(3), true), (Some(1), true)],
            share: vec![("bob".into(), Some(false)), ("al".into(), Some(true))],
        });
        assert_eq!(s.pinned, vec![1, 3]);
        assert_eq!(s.shares[0].account, "al");
        assert!(s.share_of("bob").is_some_and(|x| !x.write));
        s.apply(&DatasetPatch {
            keep: Some(None),
            pin: vec![(Some(3), false)],
            share: vec![("bob".into(), None)],
            ..Default::default()
        });
        assert_eq!(s.keep, None);
        assert_eq!(s.pinned, vec![1]);
        assert!(s.share_of("bob").is_none());
        assert_eq!(s.cache, Some(1 << 30));
    }

    #[test]
    fn dataset_tables() {
        let f: DatasetFile = toml::from_str(
            r#"keep = { versions = 5, days = 90 }
cache = "10G"
share = ["bob"]
share_write = ["carol"]"#,
        )
        .unwrap();
        let (keep, cache, shares) = f.settings().unwrap();
        assert_eq!(
            keep,
            Some(Keep {
                versions: Some(5),
                days: Some(90)
            })
        );
        assert_eq!(cache, Some(10 << 30));
        assert_eq!(shares.len(), 2);
        assert!(shares[1].write);
        let f: DatasetFile = toml::from_str(r#"keep = "all""#).unwrap();
        assert_eq!(f.settings().unwrap().0, Some(Keep::all()));
        assert!(toml::from_str::<DatasetFile>("other = 1").is_err());
    }
}
