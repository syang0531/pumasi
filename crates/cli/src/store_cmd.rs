//! `pumasi store` commands of 1.26: retention (`keep`, `prune`), pinned
//! versions, shares with other accounts, a dataset's cap in node caches,
//! the private image cache, and the steps to mount the store as a folder
//! (`mount`).

use std::{io::Write as _, path::Path};

use anyhow::{Context, Result, bail};
use pumasi_proto::{
    datasets::{DatasetPatch, ImageCachePolicy, StoreSettingsView, parse_keep},
    economy::validate_account,
    msg::{AdminOp, AdminResponse},
    store::{StoreRef, format_size, format_size_short, parse_size},
};

use crate::{AdminArgs, connect_admin};

// Written, not printed: account names count as sensitive to CodeQL's log
// checks, as in `pumasi quota`.
macro_rules! out {
    ($($t:tt)*) => {{
        let _ = writeln!(std::io::stdout().lock(), $($t)*);
    }};
}

const OLD: &str = "this control plane has no dataset settings (they came in 1.26); upgrade it with `pumasi upgrade`";

fn dataset_ref(s: &str) -> Result<StoreRef> {
    let r: StoreRef = s.parse()?;
    anyhow::ensure!(r.path.is_none(), "give a dataset as NAME or NAME@VERSION");
    Ok(r)
}

async fn set(
    home: &Path,
    admin: &AdminArgs,
    name: Option<String>,
    patch: DatasetPatch,
) -> Result<StoreSettingsView> {
    let client = connect_admin(home, admin).await?;
    let r = client
        .call(AdminOp::SetStoreSettings {
            name,
            patch: Box::new(patch),
        })
        .await;
    client.close().await;
    match r {
        Ok(AdminResponse::StoreSettings(v)) => Ok(*v),
        Ok(_) => bail!("unexpected response"),
        Err(e) if format!("{e:#}").contains("unknown variant") => Err(e.context(OLD)),
        Err(e) => Err(e),
    }
}

/// `pumasi store keep [NAME] RETENTION` (`--default` for the cluster's).
pub async fn keep(home: &Path, admin: &AdminArgs, args: &[String], default: bool) -> Result<i32> {
    let (name, text) = match (default, args) {
        (true, [k]) => (None, k.as_str()),
        (false, [n, k]) => (Some(n.clone()), k.as_str()),
        (true, _) => bail!("give one retention with --default (versions=5,days=90, or all)"),
        (false, _) => bail!("give a dataset and a retention (versions=5,days=90, all or default)"),
    };
    let keep = match text {
        "default" if name.is_some() => None,
        "none" | "off" if name.is_none() => None,
        t => Some(parse_keep(t)?),
    };
    let v = set(
        home,
        admin,
        name.clone(),
        DatasetPatch {
            keep: Some(keep),
            ..Default::default()
        },
    )
    .await?;
    match name {
        Some(n) => {
            let d = v.datasets.iter().find(|d| d.name == n);
            let own = d.and_then(|d| d.settings.keep).is_some();
            eprintln!(
                "{n} keeps {}{}",
                d.map(|d| d.keep.describe()).unwrap_or_default(),
                if own { "" } else { " (the cluster's default)" }
            );
        }
        None => eprintln!(
            "datasets without their own retention keep {}",
            v.default_keep
                .map(|k| k.describe())
                .unwrap_or_else(|| "every version".into())
        ),
    }
    eprintln!(
        "(the latest version and pinned versions always stay; `pumasi store prune --dry-run` lists what goes)"
    );
    Ok(0)
}

/// `pumasi store pin|unpin NAME[@VERSION]`.
pub async fn pin(home: &Path, admin: &AdminArgs, dataset: &str, on: bool) -> Result<i32> {
    let r = dataset_ref(dataset)?;
    let v = set(
        home,
        admin,
        Some(r.name.clone()),
        DatasetPatch {
            pin: vec![(r.version, on)],
            ..Default::default()
        },
    )
    .await?;
    let pinned = v
        .datasets
        .first()
        .map(|d| d.settings.pinned.clone())
        .unwrap_or_default();
    eprintln!(
        "{} {}; pinned versions: {}",
        r.name,
        if on { "pinned" } else { "unpinned" },
        if pinned.is_empty() {
            "none".into()
        } else {
            pinned
                .iter()
                .map(|v| format!("@{v}"))
                .collect::<Vec<_>>()
                .join(" ")
        }
    );
    Ok(0)
}

/// `pumasi store share NAME ACCOUNT [--write]` and `unshare`.
pub async fn share(
    home: &Path,
    admin: &AdminArgs,
    name: &str,
    account: &str,
    mode: Option<bool>,
) -> Result<i32> {
    validate_account(account)?;
    set(
        home,
        admin,
        Some(name.to_string()),
        DatasetPatch {
            share: vec![(account.to_string(), mode)],
            ..Default::default()
        },
    )
    .await?;
    match mode {
        Some(true) => out!(
            "{name} is shared with {account}, who may read it and add versions (stored and billed as yours)"
        ),
        Some(false) => out!("{name} is shared with {account}, who may read it"),
        None => out!("{name} is no longer shared with {account}"),
    }
    Ok(0)
}

/// `pumasi store cache NAME SIZE|none`.
pub async fn cache(home: &Path, admin: &AdminArgs, name: &str, size: &str) -> Result<i32> {
    let bytes = match size {
        "none" | "off" => None,
        s => Some(parse_size(s)?).filter(|b| *b > 0),
    };
    set(
        home,
        admin,
        Some(name.to_string()),
        DatasetPatch {
            cache: Some(bytes),
            ..Default::default()
        },
    )
    .await?;
    match bytes {
        Some(b) => eprintln!(
            "{name} takes at most {} of each node's cache (nodes of 1.26 and later)",
            format_size(b)
        ),
        None => eprintln!("{name} has no cache cap of its own"),
    }
    Ok(0)
}

/// `pumasi store settings [NAME]`.
pub async fn settings(home: &Path, admin: &AdminArgs, name: Option<String>) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let r = client.call(AdminOp::StoreSettings { name }).await;
    client.close().await;
    let AdminResponse::StoreSettings(v) = r.context(OLD)? else {
        bail!("unexpected response");
    };
    out!(
        "default retention: {}",
        v.default_keep
            .map(|k| k.describe())
            .unwrap_or_else(|| "every version".into())
    );
    out!("image cache: {}", v.images.describe());
    if v.datasets.is_empty() {
        out!("(no dataset has settings of its own)");
        return Ok(0);
    }
    out!(
        "{:<24} {:<14} {:>8} {:<22} {:>7} {:<12} SHARED WITH",
        "DATASET",
        "OWNER",
        "VERSIONS",
        "KEEP",
        "CACHE",
        "PINNED"
    );
    for d in &v.datasets {
        let s = &d.settings;
        let keep = if s.keep.is_some() {
            d.keep.describe()
        } else {
            format!("{} (default)", d.keep.describe())
        };
        out!(
            "{:<24} {:<14} {:>8} {:<22} {:>7} {:<12} {}",
            d.name,
            if d.owner.is_empty() { "-" } else { &d.owner },
            d.versions,
            keep,
            s.cache.map(format_size_short).unwrap_or_else(|| "-".into()),
            if s.pinned.is_empty() {
                "-".into()
            } else {
                s.pinned
                    .iter()
                    .map(|v| format!("@{v}"))
                    .collect::<Vec<_>>()
                    .join(",")
            },
            if s.shares.is_empty() {
                "-".into()
            } else {
                s.shares
                    .iter()
                    .map(|x| {
                        if x.write {
                            format!("{} (write)", x.account)
                        } else {
                            x.account.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
    }
    Ok(0)
}

/// `pumasi store prune [NAME] [--dry-run]`.
pub async fn prune(
    home: &Path,
    admin: &AdminArgs,
    name: Option<String>,
    dry_run: bool,
) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let r = client.call(AdminOp::StorePrune { name, dry_run }).await;
    client.close().await;
    let AdminResponse::Datasets(list) = r.context(OLD)? else {
        bail!("unexpected response");
    };
    for d in &list {
        out!(
            "{} {}@{} ({}, {} files)",
            if dry_run { "would remove" } else { "removed" },
            d.name,
            d.version,
            format_size(d.size),
            d.files
        );
    }
    if list.is_empty() {
        eprintln!("nothing is past its retention");
    }
    Ok(0)
}

/// `pumasi store images [--max N] [--max-size SIZE] [--days D]`.
pub async fn images(
    home: &Path,
    admin: &AdminArgs,
    max: Option<u32>,
    max_size: Option<String>,
    days: Option<u32>,
) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let cur = client.call(AdminOp::StoreSettings { name: None }).await;
    let cur = match cur.context(OLD)? {
        AdminResponse::StoreSettings(v) => v.images,
        _ => bail!("unexpected response"),
    };
    if max.is_none() && max_size.is_none() && days.is_none() {
        client.close().await;
        out!("image cache: {}", cur.describe());
        return Ok(0);
    }
    let p = ImageCachePolicy {
        max_images: max.unwrap_or(cur.max_images),
        max_bytes: match max_size.as_deref() {
            None => cur.max_bytes,
            Some("none" | "off") => None,
            Some(s) => Some(parse_size(s)?).filter(|b| *b > 0),
        },
        days: days.unwrap_or(cur.days),
    };
    p.validate()?;
    let r = client.call(AdminOp::SetImageCache(p)).await;
    client.close().await;
    let AdminResponse::StoreSettings(v) = r? else {
        bail!("unexpected response");
    };
    eprintln!("image cache: {}", v.images.describe());
    Ok(0)
}

/// `pumasi store mount [URL] [--create-key]`: how to mount the store on
/// this machine.
pub async fn mount(
    home: &Path,
    admin: &AdminArgs,
    url: Option<String>,
    create_key: bool,
) -> Result<i32> {
    let base = url.unwrap_or_else(|| "http://127.0.0.1:7400".into());
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/dav").unwrap_or(base).to_string();
    let dav = format!("{base}/dav/");
    let https = dav.starts_with("https://");
    let (user, pass) = if create_key {
        let client = connect_admin(home, admin).await?;
        let r = client
            .call(AdminOp::S3KeyCreate {
                label: "webdav".into(),
            })
            .await;
        client.close().await;
        let AdminResponse::S3Key { secret, view } = r? else {
            bail!("unexpected response");
        };
        (view.id, secret)
    } else {
        ("KEY_ID".to_string(), "SECRET".to_string())
    };
    out!("The file store as a folder: `pumasi ui` serves WebDAV at {dav}");
    out!("(each dataset is a folder holding its latest version; a save makes a new version).");
    out!("");
    if create_key {
        out!("A new S3 key for this (shown once; `pumasi s3 revoke-key {user}` ends it):");
        out!("  user name: {user}");
        out!("  password:  {pass}");
    } else {
        out!("Sign in with an S3 key (`pumasi s3 create-key --label webdav`, or run this");
        out!("again with --create-key): its id as the user name, its secret as the password.");
        out!("Clients that take long passwords may use a Pumasi ticket instead (any user name).");
    }
    out!("");
    if cfg!(windows) {
        out!("Windows (File Explorer: This PC > Map network drive, folder {dav}), or:");
        out!("  net use P: {dav} /user:{user} {pass} /persistent:yes");
        if !https {
            out!("Windows sends passwords over plain HTTP only after this (an administrator");
            out!("PowerShell, once), as the WebClient service refuses it otherwise:");
            out!(
                "  Set-ItemProperty HKLM:\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters BasicAuthLevel 2"
            );
            out!("  Restart-Service WebClient");
        }
        out!("Files over 50 MB need a larger limit (bytes; here 4 GB):");
        out!(
            "  Set-ItemProperty HKLM:\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters FileSizeLimitInBytes 4294967295"
        );
    } else if cfg!(target_os = "macos") {
        out!("macOS: Finder > Go > Connect to Server (Cmd-K), {dav}, then the user name and");
        out!("password above. Or in a terminal:");
        out!("  mkdir -p ~/pumasi && mount_webdav -i {dav} ~/pumasi");
    } else {
        let host = dav
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        out!(
            "GNOME Files: Other Locations > Connect to Server: {}://{host}",
            if https { "davs" } else { "dav" }
        );
        out!(
            "KDE Dolphin: {}://{host}",
            if https { "webdavs" } else { "webdav" }
        );
        out!("davfs2 (sudo apt install davfs2):");
        out!("  sudo mkdir -p /mnt/pumasi");
        out!(
            "  # Newer kernels read folders in 32 KiB: without this, ls says \"Invalid argument\"."
        );
        out!("  echo 'buf_size 64' | sudo tee -a /etc/davfs2/davfs2.conf");
        out!("  sudo mount -t davfs -o uid=$(id -u),gid=$(id -g) {dav} /mnt/pumasi");
        out!(
            "rclone: rclone mount :webdav:/ ~/pumasi --webdav-url {dav} --webdav-user {user} --webdav-pass $(rclone obscure '{pass}')"
        );
    }
    if !https
        && !base.contains("://127.0.0.1")
        && !base.contains("://localhost")
        && !base.contains("://[::1]")
    {
        out!("");
        out!("This URL is plain HTTP on the network: passwords cross it as they are. Serve");
        out!("`pumasi ui` over HTTPS (--tls-cert/--tls-key, or --acme) for other machines.");
    }
    Ok(0)
}
