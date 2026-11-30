//! Snapshots for first tasks (1.24): a guest booted once per VMM, CPU
//! count, memory size and network card, saved where it waits for its
//! disks, and restored instead of a cold boot.
//!
//! The saved guest booted in snap mode (see `pumasi_guest`) with
//! placeholder disks of the sizes every warm guest's disks have: the image
//! (cached root filesystems are lengthened to [`IMAGE_BYTES`], sparsely),
//! the writable layer, the control disk and the output disk. It found its
//! control disk by what is on it, said so on its console and polls that
//! disk; nothing else of any disk was read. The agent saves it there
//! (Firecracker: a full snapshot through its API; QEMU: its state migrated
//! to a file) and stops it.
//!
//! A restore starts the VMM from the saved state with the task's real
//! disks in the same places (Firecracker: loaded paused, its drives
//! pointed at the real files, then resumed; QEMU: the same command line
//! with `-incoming`), and a control disk that already holds the wake
//! block: the guest sets its clock and reseeds its random numbers from it,
//! drops whatever it cached of the disks, and carries on as a warm guest.
//!
//! Snapshots live under `snapshots/` in the VM directory, keyed by what
//! they were made from (kernel, guest init, VMM binary, agent version), so
//! an upgrade makes new ones. Firecracker reopens the placeholder disks
//! when it loads a snapshot, so they stay next to the snapshots. A
//! snapshot that fails to restore turns snapshots off on that node, and
//! first tasks boot cold as before.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use tracing::{debug, info, warn};

use super::{ctl, vmm::Backend};

/// What every image disk is lengthened to, so a restored guest finds the
/// size it saw when it was saved. Larger images boot cold.
pub const IMAGE_BYTES: u64 = 64 << 30;
/// Snapshots kept at most (each holds a guest's memory).
const MAX_SNAPSHOTS: usize = 6;
/// How long a guest booted for a snapshot has to say it may be saved.
const SAVE_TIMEOUT: Duration = Duration::from_secs(90);
/// How long saving it may take.
const SAVING_TIMEOUT: Duration = Duration::from_secs(120);
/// The snapshot format, part of each snapshot's key.
const FORMAT: &str = "pumasi-snap-1";

/// What a snapshot is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapKey {
    pub backend: Backend,
    pub vcpus: u32,
    pub mem_mib: u64,
    pub net: bool,
}

impl SnapKey {
    fn name(&self) -> String {
        format!(
            "{}-{}c-{}m{}",
            self.backend,
            self.vcpus,
            self.mem_mib,
            if self.net { "-net" } else { "" }
        )
    }
}

/// The disk sizes of a warm guest, which a snapshot's placeholders have.
#[derive(Debug, Clone, Copy)]
pub struct DiskSizes {
    pub scratch: u64,
    pub control: u64,
    pub output: u64,
}

/// The placeholder disks, in the order every warm guest gets its disks.
pub struct Placeholders {
    pub image: PathBuf,
    pub scratch: PathBuf,
    pub control: PathBuf,
    pub output: PathBuf,
}

impl Placeholders {
    pub fn all(&self) -> [&Path; 4] {
        [&self.image, &self.scratch, &self.control, &self.output]
    }
}

/// The files of one saved guest.
#[derive(Debug, Clone)]
pub struct Saved {
    pub key: SnapKey,
    /// Firecracker's VM state, or QEMU's migration stream.
    pub state: PathBuf,
    /// Firecracker's memory file.
    pub memory: Option<PathBuf>,
}

#[derive(Default)]
struct State {
    making: HashSet<SnapKey>,
    broken: Option<String>,
}

/// The snapshots of one VM directory, for one kernel, init and VMM.
pub struct Snapshots {
    /// `snapshots/<base>` in the VM directory.
    dir: PathBuf,
    sizes: DiskSizes,
    state: Mutex<State>,
}

impl Snapshots {
    /// The snapshots for these files; `None` when snapshots are off
    /// (`PUMASI_VM_SNAPSHOTS=0`). Removes older bases' snapshots.
    pub fn open(
        vm_dir: &Path,
        kernel: &Path,
        initrd: &Path,
        vmm_bin: &Path,
        sizes: DiskSizes,
    ) -> Option<Arc<Self>> {
        if std::env::var("PUMASI_VM_SNAPSHOTS").is_ok_and(|v| v == "0") {
            return None;
        }
        let mut h = blake3::Hasher::new();
        h.update(FORMAT.as_bytes());
        h.update(env!("CARGO_PKG_VERSION").as_bytes());
        h.update(&std::fs::read(kernel).ok()?);
        h.update(initrd.file_name()?.as_encoded_bytes());
        let meta = std::fs::metadata(vmm_bin).ok()?;
        h.update(vmm_bin.as_os_str().as_encoded_bytes());
        h.update(&meta.len().to_le_bytes());
        if let Ok(m) = meta.modified()
            && let Ok(d) = m.duration_since(std::time::UNIX_EPOCH)
        {
            h.update(&d.as_secs().to_le_bytes());
        }
        let base = h.finalize().to_hex()[..16].to_string();
        let root = vm_dir.join("snapshots");
        // Other bases older than a day: an earlier version's.
        if let Ok(entries) = std::fs::read_dir(&root) {
            for e in entries.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age > Duration::from_secs(86_400));
                if e.file_name() != base.as_str() && old {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let dir = root.join(base);
        std::fs::create_dir_all(&dir).ok()?;
        Some(Arc::new(Self {
            dir,
            sizes,
            state: Mutex::default(),
        }))
    }

    fn entry(&self, key: &SnapKey) -> PathBuf {
        self.dir.join(key.name())
    }

    /// The saved guest for `key`, if there is one and snapshots work here.
    pub fn ready(&self, key: &SnapKey) -> Option<Saved> {
        if self.state.lock().unwrap().broken.is_some() {
            return None;
        }
        let dir = self.entry(key);
        if !dir.join("ok").is_file() {
            return None;
        }
        // Most recently used, for keeping the newest ones.
        let _ = std::fs::write(dir.join("ok"), b"");
        let (state, memory) = match key.backend {
            Backend::Firecracker => (dir.join("vmstate"), Some(dir.join("memory"))),
            _ => (dir.join("state"), None),
        };
        Some(Saved {
            key: key.clone(),
            state,
            memory,
        })
    }

    /// Starts making the snapshot for `key` unless it is being made, made
    /// or snapshots are off; returns whether it should be made now (then
    /// [`Self::made`] or [`Self::failed`] follows).
    pub fn start(&self, key: &SnapKey) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.broken.is_some() || st.making.contains(key) || self.entry(key).join("ok").is_file() {
            return false;
        }
        st.making.insert(key.clone());
        true
    }

    pub fn made(&self, key: &SnapKey) {
        self.state.lock().unwrap().making.remove(key);
        self.prune();
    }

    pub fn failed(&self, key: &SnapKey, why: &str) {
        self.state.lock().unwrap().making.remove(key);
        self.break_with(format!("making a snapshot failed: {why}"));
    }

    /// Turns snapshots off for this agent run.
    pub fn break_with(&self, why: String) {
        let mut st = self.state.lock().unwrap();
        if st.broken.is_none() {
            warn!("microVM snapshots are off on this machine: {why}. First tasks boot cold");
            st.broken = Some(why);
        }
    }

    pub fn broken(&self) -> bool {
        self.state.lock().unwrap().broken.is_some()
    }

    /// Keeps the most recently used snapshots.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut done: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let t = e.path().join("ok").metadata().ok()?.modified().ok()?;
                Some((t, e.path()))
            })
            .collect();
        done.sort();
        while done.len() > MAX_SNAPSHOTS {
            let (_, p) = done.remove(0);
            debug!(path = %p.display(), "removing an old microVM snapshot");
            let _ = std::fs::remove_dir_all(p);
        }
    }

    /// The placeholder disks, made once.
    pub fn placeholders(&self) -> Result<Placeholders> {
        let dir = self.dir.join("disks");
        std::fs::create_dir_all(&dir)?;
        let p = Placeholders {
            image: dir.join("image.img"),
            scratch: dir.join("scratch.img"),
            control: dir.join("control.img"),
            output: dir.join("output.img"),
        };
        let sizes = [
            IMAGE_BYTES,
            self.sizes.scratch,
            self.sizes.control,
            self.sizes.output,
        ];
        for (path, size) in p.all().into_iter().zip(sizes) {
            if std::fs::metadata(path).is_ok_and(|m| m.len() == size) {
                continue;
            }
            let tmp = path.with_extension(format!("tmp{}", std::process::id()));
            let mut f = super::create_sparse(&tmp, size)?;
            if path == p.control {
                use std::io::Write;
                f.write_all(&pumasi_guest::snap_wait_head())?;
                f.sync_all()?;
            }
            drop(f);
            std::fs::rename(&tmp, path)?;
        }
        Ok(p)
    }

    /// A fresh directory to save a snapshot in, moved into place by
    /// [`Self::keep`].
    pub fn work_dir(&self, key: &SnapKey) -> Result<PathBuf> {
        let dir = self
            .dir
            .join(format!(".new-{}-{}", key.name(), std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Moves a saved snapshot into place, unless another agent was first.
    pub fn keep(&self, key: &SnapKey, work: &Path) -> Result<()> {
        std::fs::write(work.join("ok"), b"")?;
        let dest = self.entry(key);
        if std::fs::rename(work, &dest).is_err() {
            let _ = std::fs::remove_dir_all(work);
            ensure!(dest.join("ok").is_file(), "could not keep the snapshot");
        }
        Ok(())
    }

    /// Forgets a snapshot that did not restore.
    pub fn discard(&self, key: &SnapKey) {
        let _ = std::fs::remove_dir_all(self.entry(key));
    }
}

/// Lengthens an image to [`IMAGE_BYTES`] (sparse; ext4 ignores the end),
/// so it fits a snapshot. `false` when it is larger.
pub fn fit_image(rootfs: &Path) -> Result<bool> {
    let len = std::fs::metadata(rootfs)?.len();
    if len > IMAGE_BYTES {
        return Ok(false);
    }
    if len < IMAGE_BYTES {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(rootfs)
            .with_context(|| format!("open {}", rootfs.display()))?;
        f.set_len(IMAGE_BYTES)?;
    }
    Ok(true)
}

/// Saves the guest running under `sock` once its console (`console`)
/// says it may be: into `work` (`vmstate` and `memory` for Firecracker,
/// `state` for QEMU). The caller stops the VM afterwards.
pub async fn save(
    backend: Backend,
    sock: &Path,
    console: &Path,
    work: &Path,
    child: &mut tokio::process::Child,
) -> Result<()> {
    let start = Instant::now();
    let mut seen = 0u64;
    loop {
        if super::pool::console_has(console, pumasi_guest::SNAP_READY_LINE, &mut seen) {
            break;
        }
        if !matches!(child.try_wait(), Ok(None)) {
            bail!("the VM stopped before it could be saved");
        }
        if start.elapsed() > SAVE_TIMEOUT {
            bail!(
                "the guest did not get ready to be saved within {} s",
                SAVE_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    match backend {
        Backend::Firecracker => {
            ctl::firecracker(sock, "PATCH", "/vm", Some(&json!({ "state": "Paused" }))).await?;
            let body = json!({
                "snapshot_type": "Full",
                "snapshot_path": work.join("vmstate"),
                "mem_file_path": work.join("memory"),
            });
            ctl::firecracker(sock, "PUT", "/snapshot/create", Some(&body)).await?;
        }
        Backend::Qemu => {
            ctl::qmp(sock, "stop", json!({})).await?;
            let uri = format!("file:{}", work.join("state").display());
            ctl::qmp(sock, "migrate", json!({ "uri": uri })).await?;
            let deadline = Instant::now() + SAVING_TIMEOUT;
            loop {
                let r = ctl::qmp(sock, "query-migrate", json!({})).await?;
                match r["status"].as_str().unwrap_or("") {
                    "completed" => break,
                    s @ ("failed" | "cancelled") => {
                        bail!(
                            "saving the VM {s}: {}",
                            r["error-desc"].as_str().unwrap_or("no reason given")
                        )
                    }
                    _ if Instant::now() > deadline => bail!("saving the VM took too long"),
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }
        Backend::Vz => bail!("vz saves VMs only from macOS 14"),
    }
    info!(
        ms = start.elapsed().as_millis() as u64,
        "saved a booted microVM as a snapshot"
    );
    Ok(())
}

/// Finishes restoring a Firecracker snapshot whose VMM was started with
/// only its API socket: loads it paused, points its drives at `disks`
/// (in the saved order) and resumes it. QEMU needs nothing here.
pub async fn load_firecracker(sock: &Path, saved: &Saved, disks: &[&Path]) -> Result<()> {
    let memory = saved.memory.as_ref().context("no memory file")?;
    let body = json!({
        "snapshot_path": saved.state,
        "mem_backend": { "backend_type": "File", "backend_path": memory },
        "enable_diff_snapshots": false,
        "resume_vm": false,
    });
    ctl::firecracker(sock, "PUT", "/snapshot/load", Some(&body)).await?;
    for (i, d) in disks.iter().enumerate() {
        let body = json!({ "drive_id": format!("d{i}"), "path_on_host": d });
        ctl::firecracker(sock, "PATCH", &format!("/drives/d{i}"), Some(&body)).await?;
    }
    ctl::firecracker(sock, "PATCH", "/vm", Some(&json!({ "state": "Resumed" }))).await?;
    Ok(())
}

/// Finishes restoring a QEMU VM started with `-incoming`: once its state
/// is loaded, runs it (it was saved stopped, and stays stopped).
pub async fn resume_qemu(sock: &Path) -> Result<()> {
    let deadline = Instant::now() + SAVING_TIMEOUT;
    loop {
        let r = ctl::qmp(sock, "query-status", json!({})).await?;
        match r["status"].as_str().unwrap_or("") {
            "running" => return Ok(()),
            "paused" | "postmigrate" | "prelaunch" => {
                ctl::qmp(sock, "cont", json!({})).await?;
            }
            // "inmigrate" while it loads.
            _ if Instant::now() > deadline => bail!("the saved VM did not load in time"),
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// The wake block for a restored guest, with the time now and fresh
/// random bytes.
pub fn wake() -> Vec<u8> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seed: [u8; 32] = rand010::random();
    pumasi_guest::wake_block(nanos, &seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_are_kept_by_key_and_pruned() {
        let vm = crate::tempdir::TempDir::new("snaps").unwrap();
        let kernel = vm.path().join("vmlinux");
        std::fs::write(&kernel, b"kernel").unwrap();
        let initrd = vm.path().join("initrd-0123.cpio");
        std::fs::write(&initrd, b"init").unwrap();
        let sizes = DiskSizes {
            scratch: 1 << 30,
            control: 2 << 20,
            output: 1 << 20,
        };
        let s = Snapshots::open(vm.path(), &kernel, &initrd, &kernel, sizes).unwrap();
        let key = |mem| SnapKey {
            backend: Backend::Qemu,
            vcpus: 1,
            mem_mib: mem,
            net: false,
        };
        assert!(s.ready(&key(256)).is_none());
        assert!(s.start(&key(256)));
        assert!(!s.start(&key(256)), "being made");
        let work = s.work_dir(&key(256)).unwrap();
        std::fs::write(work.join("state"), b"saved").unwrap();
        s.keep(&key(256), &work).unwrap();
        s.made(&key(256));
        let saved = s.ready(&key(256)).unwrap();
        assert_eq!(std::fs::read(&saved.state).unwrap(), b"saved");
        assert!(saved.memory.is_none());
        assert!(!s.start(&key(256)), "made");
        // Placeholders: the sizes asked for, the control disk waiting.
        let p = s.placeholders().unwrap();
        assert_eq!(std::fs::metadata(&p.image).unwrap().len(), IMAGE_BYTES);
        assert_eq!(std::fs::metadata(&p.scratch).unwrap().len(), 1 << 30);
        let head = std::fs::read(&p.control).unwrap();
        assert!(head.starts_with(pumasi_guest::SNAP_WAIT_MAGIC));
        // Only the newest few stay.
        for mem in 300..300 + MAX_SNAPSHOTS as u64 + 2 {
            assert!(s.start(&key(mem)));
            let w = s.work_dir(&key(mem)).unwrap();
            s.keep(&key(mem), &w).unwrap();
            s.made(&key(mem));
        }
        let kept = std::fs::read_dir(&s.dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().join("ok").is_file())
            .count();
        assert_eq!(kept, MAX_SNAPSHOTS);
        // A failure turns them off.
        s.failed(&key(999), "test");
        assert!(s.broken());
        assert!(s.ready(&key(300 + MAX_SNAPSHOTS as u64 + 1)).is_none());

        // Another kernel: another base.
        std::fs::write(&kernel, b"kernel 2").unwrap();
        let s2 = Snapshots::open(vm.path(), &kernel, &initrd, &kernel, sizes).unwrap();
        assert_ne!(s2.dir, s.dir);
    }

    #[test]
    fn images_are_lengthened_to_fit() {
        let dir = crate::tempdir::TempDir::new("fit").unwrap();
        let p = dir.path().join("rootfs.ext4");
        super::super::create_sparse(&p, 2 << 30).unwrap();
        assert!(fit_image(&p).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().len(), IMAGE_BYTES);
        assert!(fit_image(&p).unwrap());
        super::super::create_sparse(&p, IMAGE_BYTES + 4096).unwrap();
        assert!(!fit_image(&p).unwrap());
        let w = wake();
        assert!(pumasi_guest::parse_wake(&w).is_some());
    }
}
