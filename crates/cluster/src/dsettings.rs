//! Dataset settings on the control plane (1.26): retention (how many
//! versions to keep and for how long), pinned versions, shares with other
//! accounts, each dataset's cap in node caches, and how the private image
//! cache is kept.
//!
//! Settings live in their own table, by dataset name; the cluster's
//! default retention is the row named "" (no dataset has that name). The
//! owner of a dataset is the account of its latest version: it pays for
//! every version, and a write through a share adds a version in its name.

use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use pumasi_proto::{
    datasets::{
        DatasetCache, DatasetPatch, DatasetSettings, DatasetSettingsView, ImageCachePolicy, Keep,
        StoreSettingsView,
    },
    economy::validate_account,
    job::JobId,
    store::{DatasetView, validate_dataset_name},
};
use tracing::{info, warn};

use crate::{
    datasets::job_dataset_name,
    state::{State, now_unix},
    store::IMAGE_CACHE_META,
};

/// How often retention looks for versions to remove.
const PRUNE_EVERY: Duration = Duration::from_secs(60);
/// Most shares one dataset may have.
const MAX_SHARES: usize = 256;
/// Most pinned versions one dataset may have.
const MAX_PINS: usize = 1024;

/// The settings part of [`crate::datasets::FileState`].
#[derive(Debug, Default)]
pub(crate) struct SettingsState {
    pub by_name: BTreeMap<String, DatasetSettings>,
    pub default_keep: Option<Keep>,
    pub images: ImageCachePolicy,
    pub last_prune: Option<Instant>,
}

impl State {
    /// Loads dataset settings and the image cache policy at startup.
    pub(crate) fn load_ds_settings(&mut self) -> Result<()> {
        let mut s = SettingsState::default();
        for (name, d) in self.store.ds_settings()? {
            if name.is_empty() {
                s.default_keep = d.keep;
            } else {
                s.by_name.insert(name, d);
            }
        }
        if let Some(p) = self
            .store
            .meta_record::<ImageCachePolicy>(IMAGE_CACHE_META)?
        {
            s.images = p;
        }
        self.files.settings = s;
        Ok(())
    }

    /// The account of a dataset's latest version.
    pub fn dataset_owner(&self, name: &str) -> Option<&str> {
        self.dataset(name, None).ok().map(|d| d.account.as_str())
    }

    pub fn dataset_settings(&self, name: &str) -> Option<&DatasetSettings> {
        self.files.settings.by_name.get(name)
    }

    /// Whether `account` may read dataset `name`: it owns it or the dataset
    /// is shared with it.
    pub fn may_read_dataset(&self, account: &str, name: &str) -> bool {
        self.dataset_owner(name) == Some(account)
            || self
                .dataset_settings(name)
                .is_some_and(|s| s.share_of(account).is_some())
    }

    /// Whether `account` may add versions to dataset `name`.
    pub fn may_write_dataset(&self, account: &str, name: &str) -> bool {
        self.dataset_owner(name) == Some(account)
            || self
                .dataset_settings(name)
                .and_then(|s| s.share_of(account))
                .is_some_and(|s| s.write)
    }

    /// Datasets other accounts shared with `account`.
    pub fn datasets_shared_with(&self, account: &str) -> HashSet<String> {
        self.files
            .settings
            .by_name
            .iter()
            .filter(|(n, s)| {
                s.share_of(account).is_some() && self.dataset_owner(n) != Some(account)
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    pub fn is_pinned(&self, name: &str, version: u32) -> bool {
        self.dataset_settings(name)
            .is_some_and(|s| s.pinned.contains(&version))
    }

    /// The retention that applies to a dataset.
    pub fn keep_of(&self, name: &str) -> Keep {
        self.dataset_settings(name)
            .and_then(|s| s.keep)
            .or(self.files.settings.default_keep)
            .unwrap_or_default()
    }

    fn settings_view(&self, name: &str) -> DatasetSettingsView {
        let versions = self.list_datasets(Some(name)).len() as u32;
        DatasetSettingsView {
            name: name.to_string(),
            owner: self.dataset_owner(name).unwrap_or_default().to_string(),
            versions,
            settings: self.dataset_settings(name).cloned().unwrap_or_default(),
            keep: self.keep_of(name),
        }
    }

    /// One dataset's settings (it need not exist yet), or every dataset
    /// with settings of its own.
    pub fn store_settings(&self, name: Option<&str>) -> Result<StoreSettingsView> {
        let datasets = match name {
            Some(n) => {
                validate_dataset_name(n)?;
                vec![self.settings_view(n)]
            }
            None => self
                .files
                .settings
                .by_name
                .keys()
                .map(|n| self.settings_view(n))
                .collect(),
        };
        Ok(StoreSettingsView {
            default_keep: self.files.settings.default_keep,
            images: self.files.settings.images,
            datasets,
        })
    }

    /// Changes a dataset's settings, or the cluster's default retention.
    pub fn set_store_settings(&mut self, name: Option<&str>, patch: &DatasetPatch) -> Result<()> {
        ensure!(!patch.is_empty(), "nothing to change");
        if let Some(Some(k)) = patch.keep {
            k.validate()?;
        }
        let Some(name) = name else {
            ensure!(
                patch.cache.is_none() && patch.pin.is_empty() && patch.share.is_empty(),
                "only retention has a cluster-wide default"
            );
            let keep = patch.keep.flatten().filter(|k| !k.keeps_all());
            let rec = DatasetSettings {
                keep,
                ..Default::default()
            };
            self.store
                .put_ds_settings("", keep.is_some().then_some(&rec))?;
            self.files.settings.default_keep = keep;
            info!(keep = %keep.map_or("every version".into(), |k| k.describe()), "default dataset retention set");
            return Ok(());
        };
        validate_dataset_name(name)?;
        let owner = self.dataset_owner(name).map(str::to_string);
        if let Some(Some(c)) = patch.cache {
            ensure!(c > 0, "a cache cap must be more than 0 (or none)");
        }
        let mut patch = patch.clone();
        for (v, _) in &mut patch.pin {
            let d = self.dataset(name, *v)?;
            *v = Some(d.version);
        }
        for (account, mode) in &patch.share {
            validate_account(account)?;
            if mode.is_some() {
                let owner = owner.as_deref().with_context(|| {
                    format!("no dataset {name} to share (store a version first)")
                })?;
                ensure!(
                    owner != account,
                    "account {account} owns dataset {name} already"
                );
            }
        }
        let mut s = self.dataset_settings(name).cloned().unwrap_or_default();
        s.apply(&patch);
        ensure!(
            s.shares.len() <= MAX_SHARES,
            "a dataset is shared with at most {MAX_SHARES} accounts"
        );
        ensure!(
            s.pinned.len() <= MAX_PINS,
            "a dataset has at most {MAX_PINS} pinned versions"
        );
        self.store
            .put_ds_settings(name, (!s.is_empty()).then_some(&s))?;
        info!(dataset = %name, change = %patch.describe(), "dataset settings changed");
        if s.is_empty() {
            self.files.settings.by_name.remove(name);
        } else {
            self.files.settings.by_name.insert(name.to_string(), s);
        }
        Ok(())
    }

    /// A dataset lost its last version: its shares and pins go, so a new
    /// dataset of the same name (perhaps another account's) is shared with
    /// nobody. Retention and the cache cap stay (an admin may set them
    /// ahead, `cluster.toml`).
    pub(crate) fn forget_ds_settings(&mut self, name: &str) {
        let Some(s) = self.files.settings.by_name.get_mut(name) else {
            return;
        };
        if s.shares.is_empty() && s.pinned.is_empty() {
            return;
        }
        s.shares.clear();
        s.pinned.clear();
        let s = s.clone();
        if s.is_empty() {
            self.files.settings.by_name.remove(name);
        }
        if let Err(e) = self
            .store
            .put_ds_settings(name, (!s.is_empty()).then_some(&s))
        {
            warn!("persist dataset settings: {e:#}");
        }
    }

    /// What retention lets go of one dataset now.
    fn victims_of(&self, name: &str, now: u64) -> Vec<u32> {
        let keep = self.keep_of(name);
        if keep.keeps_all() {
            return vec![];
        }
        let versions: Vec<(u32, u64, bool)> = self
            .files
            .datasets
            .range((name.to_string(), 0)..=(name.to_string(), u32::MAX))
            .map(|((_, v), d)| (*v, d.created_unix, self.is_pinned(name, *v)))
            .collect();
        keep.victims(&versions, now)
    }

    /// Removes (or with `dry_run` lists) the versions retention lets go:
    /// of one dataset, or of every dataset.
    pub fn prune_versions(
        &mut self,
        name: Option<&str>,
        dry_run: bool,
        now: u64,
    ) -> Result<Vec<DatasetView>> {
        let names: Vec<String> = match name {
            Some(n) => {
                self.dataset(n, None)?;
                vec![n.to_string()]
            }
            None => {
                let mut v: Vec<String> =
                    self.files.datasets.keys().map(|(n, _)| n.clone()).collect();
                v.dedup();
                v
            }
        };
        let mut out = Vec::new();
        for n in names {
            for v in self.victims_of(&n, now) {
                if dry_run {
                    if let Ok(d) = self.dataset(&n, Some(v)) {
                        out.push(d.view());
                    }
                    continue;
                }
                match self.remove_datasets(&n, Some(v)) {
                    Ok(gone) => out.extend(gone),
                    Err(e) => warn!(dataset = %format!("{n}@{v}"), "retention: {e:#}"),
                }
            }
        }
        if !dry_run && !out.is_empty() {
            info!(
                versions = out.len(),
                "removed dataset versions past their retention"
            );
        }
        Ok(out)
    }

    /// Retention, from the tick, once a minute.
    pub(crate) fn tick_retention(&mut self) {
        if self
            .files
            .settings
            .last_prune
            .is_some_and(|t| t.elapsed() < PRUNE_EVERY)
        {
            return;
        }
        self.files.settings.last_prune = Some(Instant::now());
        let any = self.files.settings.default_keep.is_some()
            || self
                .files
                .settings
                .by_name
                .values()
                .any(|s| s.keep.is_some());
        if any && let Err(e) = self.prune_versions(None, false, now_unix()) {
            warn!("retention: {e:#}");
        }
    }

    /// Jobs were deleted (`--keep-jobs`): their own output datasets
    /// (`job-<id>`) go with them, except pinned versions.
    pub(crate) fn expire_job_datasets(&mut self, gone: &HashSet<JobId>) {
        for id in gone {
            let name = job_dataset_name(*id);
            let versions: Vec<u32> = self
                .files
                .datasets
                .range((name.clone(), 0)..=(name.clone(), u32::MAX))
                .filter(|(_, d)| d.job == Some(*id))
                .map(|((_, v), _)| *v)
                .filter(|v| !self.is_pinned(&name, *v))
                .collect();
            for v in versions {
                match self.remove_datasets(&name, Some(v)) {
                    Ok(_) => {
                        info!(dataset = %format!("{name}@{v}"), "job output removed with its job")
                    }
                    Err(e) => {
                        warn!(dataset = %format!("{name}@{v}"), "remove a job's output: {e:#}")
                    }
                }
            }
        }
    }

    pub fn image_cache_policy(&self) -> ImageCachePolicy {
        self.files.settings.images
    }

    pub fn set_image_cache_policy(&mut self, p: ImageCachePolicy) -> Result<()> {
        p.validate()?;
        self.store.put_meta_record(IMAGE_CACHE_META, &p)?;
        self.files.settings.images = p;
        info!(policy = %p.describe(), "image cache settings changed");
        Ok(())
    }

    /// Each dataset with a cache cap, with its versions' collections.
    pub(crate) fn dataset_caches(&self) -> Vec<DatasetCache> {
        self.files
            .settings
            .by_name
            .iter()
            .filter_map(|(name, s)| {
                let cap = s.cache?;
                let roots = self
                    .files
                    .datasets
                    .range((name.clone(), 0)..=(name.clone(), u32::MAX))
                    .map(|(_, d)| d.root)
                    .collect();
                Some(DatasetCache {
                    name: name.clone(),
                    cap,
                    roots,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use pumasi_proto::datasets::{Keep, Share};

    use super::*;
    use crate::{datasets::DatasetRecord, store::Store};

    fn state() -> State {
        let path = std::env::temp_dir().join(format!("pumasi-ds-{}.redb", rand::random::<u64>()));
        let key = SecretKey::generate();
        State::load(
            "t".into(),
            key.public().to_string(),
            Store::open(&path).unwrap(),
            key,
        )
        .unwrap()
    }

    fn put(
        st: &mut State,
        name: &str,
        version: u32,
        account: &str,
        created: u64,
        job: Option<JobId>,
    ) {
        let d = DatasetRecord {
            name: name.into(),
            version,
            account: account.into(),
            root: [version as u8; 32],
            size: 10,
            files: 1,
            created_unix: created,
            job,
        };
        st.store.put_dataset(&d).unwrap();
        st.files.datasets.insert((name.into(), version), d);
    }

    fn versions(st: &State, name: &str) -> Vec<u32> {
        st.list_datasets(Some(name))
            .iter()
            .map(|d| d.version)
            .collect::<Vec<_>>()
    }

    fn patch() -> DatasetPatch {
        DatasetPatch::default()
    }

    #[test]
    fn retention_keeps_the_latest_and_pinned_versions() {
        let mut st = state();
        let day = 86_400;
        let now = 200 * day;
        for v in 1..=6 {
            put(
                &mut st,
                "corpus",
                v,
                "alice",
                now - (7 - v as u64) * 20 * day,
                None,
            );
        }
        // Keeps every version until told otherwise.
        assert!(st.prune_versions(None, false, now).unwrap().is_empty());
        let mut p = patch();
        p.keep = Some(Some(Keep {
            versions: Some(3),
            days: None,
        }));
        p.pin = vec![(Some(1), true)];
        st.set_store_settings(Some("corpus"), &p).unwrap();
        let dry = st.prune_versions(Some("corpus"), true, now).unwrap();
        assert_eq!(
            dry.iter().map(|d| d.version).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(
            versions(&st, "corpus").len(),
            6,
            "a dry run removes nothing"
        );
        st.prune_versions(None, false, now).unwrap();
        let mut left = versions(&st, "corpus");
        left.sort();
        assert_eq!(left, vec![1, 4, 5, 6]);
        // Age: 50 days keeps versions 5 and 6 (20 and 40 days old), and
        // the pinned one; once unpinned it goes too.
        let mut p = patch();
        p.keep = Some(Some(Keep {
            versions: None,
            days: Some(50),
        }));
        p.pin = vec![(Some(1), false)];
        st.set_store_settings(Some("corpus"), &p).unwrap();
        st.prune_versions(None, false, now).unwrap();
        let mut left = versions(&st, "corpus");
        left.sort();
        assert_eq!(left, vec![5, 6]);
        // The cluster default applies to datasets without their own.
        put(&mut st, "logs", 1, "bob", now - 3 * day, None);
        put(&mut st, "logs", 2, "bob", now - 2 * day, None);
        put(&mut st, "logs", 3, "bob", now - day, None);
        let mut p = patch();
        p.keep = Some(Some(Keep {
            versions: Some(1),
            days: None,
        }));
        st.set_store_settings(None, &p).unwrap();
        st.prune_versions(None, false, now).unwrap();
        assert_eq!(versions(&st, "logs"), vec![3]);
        assert_eq!(versions(&st, "corpus").len(), 2, "its own retention wins");
        // A cluster default cannot pin or share.
        let mut p = patch();
        p.cache = Some(Some(1 << 30));
        assert!(st.set_store_settings(None, &p).is_err());
    }

    #[test]
    fn shares_let_other_accounts_read_and_write() {
        let mut st = state();
        put(&mut st, "corpus", 1, "alice", 1, None);
        assert!(st.may_read_dataset("alice", "corpus"));
        assert!(!st.may_read_dataset("bob", "corpus"));
        let mut p = patch();
        p.share = vec![("bob".into(), Some(false))];
        st.set_store_settings(Some("corpus"), &p).unwrap();
        assert!(st.may_read_dataset("bob", "corpus"));
        assert!(!st.may_write_dataset("bob", "corpus"));
        assert_eq!(
            st.datasets_shared_with("bob"),
            HashSet::from(["corpus".to_string()])
        );
        p.share = vec![("bob".into(), Some(true))];
        st.set_store_settings(Some("corpus"), &p).unwrap();
        assert!(st.may_write_dataset("bob", "corpus"));
        assert_eq!(
            st.dataset_settings("corpus").unwrap().shares,
            vec![Share {
                account: "bob".into(),
                write: true
            }]
        );
        // The owner cannot share with itself, nor anyone share what does
        // not exist.
        p.share = vec![("alice".into(), Some(false))];
        assert!(st.set_store_settings(Some("corpus"), &p).is_err());
        p.share = vec![("bob".into(), Some(false))];
        assert!(st.set_store_settings(Some("nothing"), &p).is_err());
        // Settings survive a restart.
        let shares = st.dataset_settings("corpus").cloned();
        st.load_ds_settings().unwrap();
        assert_eq!(st.dataset_settings("corpus").cloned(), shares);
        // When the dataset goes, so do its shares: a new dataset of the
        // same name starts private.
        st.remove_datasets("corpus", None).unwrap();
        put(&mut st, "corpus", 1, "carol", 2, None);
        assert!(!st.may_read_dataset("bob", "corpus"));
        p.share = vec![("bob".into(), None)];
        st.set_store_settings(Some("corpus"), &p).ok();
        assert!(st.dataset_settings("corpus").is_none());
    }

    #[test]
    fn a_jobs_output_goes_with_it_unless_pinned() {
        let mut st = state();
        let (a, b) = (JobId(7), JobId(8));
        put(&mut st, &job_dataset_name(a), 1, "alice", 1, Some(a));
        put(&mut st, &job_dataset_name(b), 1, "alice", 1, Some(b));
        put(&mut st, &job_dataset_name(b), 2, "alice", 2, Some(b));
        let mut p = patch();
        p.pin = vec![(Some(1), true)];
        st.set_store_settings(Some(&job_dataset_name(b)), &p)
            .unwrap();
        st.expire_job_datasets(&HashSet::from([a, b]));
        assert!(versions(&st, &job_dataset_name(a)).is_empty());
        assert_eq!(versions(&st, &job_dataset_name(b)), vec![1]);
    }

    #[test]
    fn dataset_cache_caps_list_their_collections() {
        let mut st = state();
        put(&mut st, "corpus", 1, "alice", 1, None);
        put(&mut st, "corpus", 2, "alice", 2, None);
        assert!(st.dataset_caches().is_empty());
        let mut p = patch();
        p.cache = Some(Some(1 << 30));
        st.set_store_settings(Some("corpus"), &p).unwrap();
        let c = st.dataset_caches();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].cap, 1 << 30);
        assert_eq!(c[0].roots.len(), 2);
        p.cache = Some(Some(0));
        assert!(st.set_store_settings(Some("corpus"), &p).is_err());
    }
}
