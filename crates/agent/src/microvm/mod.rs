//! The microVM executor: runs the same OCI images as the Docker executor,
//! but every task boots its own lightweight VM with its own kernel, so the
//! job never touches the host kernel. This is what lets other people's
//! machines run container jobs.
//!
//! Per image (once, cached by manifest digest):
//!
//! 1. resolve the reference and download the layers
//!    ([`pumasi_proto::registry`]), or take them from the cluster's file
//!    store for a private image,
//! 2. boot a *build* VM that unpacks the layers onto an empty ext4 disk.
//!    The untrusted tarballs are unpacked inside the VM, never on the host.
//!
//! Per task:
//!
//! 1. make an empty ext4 scratch disk (the task's writable layer), a tar
//!    disk with the run spec, stdin and input files, and an output disk,
//! 2. boot a *run* VM: the guest init stacks an overlay of the scratch
//!    disk on the read-only image disk, runs the command, and writes stdout,
//!    stderr, `/output` and the exit status to the output disk,
//! 3. read the output disk back (as data: nothing from it is unpacked).
//!
//! The VM has no network device unless the job asks for one
//! (`network = true`): then QEMU or vz gives it a virtio-net card whose
//! other end is the agent's filtering gateway ([`net`]), which lets it
//! reach public addresses only. Timeouts and cancellation kill the VMM
//! process. See `pumasi_guest` for the disk protocol.

pub mod ctl;
pub mod ext4;
pub mod net;
pub mod ping;
pub mod pool;
pub mod setup;
pub mod snap;
#[cfg(target_os = "linux")]
pub mod tap;
pub mod tee;
pub mod vmm;
pub mod vz;

use std::{
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use pumasi_guest::{
    BASE_LABEL, ControlLayout, GuestOutcome, OUTPUT_DISK_BYTES, OUTPUT_MARK, RunSpec,
    SCRATCH_LABEL, StopRequest,
};
use pumasi_proto::{
    economy::vcpus,
    job::{DockerSpec, FileEntry, Limits, TaskInput},
    msg::{Outcome, TaskRef},
    store::{IMAGE_MANIFEST, ImageManifest, MAX_STORE_OUTPUT_BYTES, image_layer_name},
    vmdisk::{
        GuestOutput, note_dropped, outcome_of, parse_output_with, run_spec, write_input_tar_with,
        write_layers_tar,
    },
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

pub use pumasi_proto::registry::{ContainerConfig, Registry};
pub use vmm::{Backend, Disk, TeeVm, VmSpec, Vmm};

use crate::{
    executor::{ConfidentialIo, LiveOutput, LocalImage, RunResult, StopSignal, TaskIo},
    tempdir::TempDir,
};
use pool::{PoolKey, WarmConfig, WarmPool, WarmVm};

/// Guest kernel file name in the VM directory. macOS needs another kernel
/// (virtio-pci for Virtualization.framework, a bzImage on Intel), so it has
/// its own name there and a phase 3 install is not mistaken for it.
pub const KERNEL_FILE: &str = if cfg!(target_os = "macos") {
    "vz-kernel"
} else {
    "vmlinux"
};
/// Guest init file name (in the VM directory or next to the agent).
pub const GUEST_FILE: &str = "pumasi-guest";
/// The GPU guest kernel and driver disk (`pumasi vm setup --gpu-bundle`),
/// in this subdirectory of the VM directory.
pub const GPU_DIR: &str = "gpu";
pub const GPU_KERNEL_FILE: &str = "vmlinux";
pub const GPU_DRIVER_FILE: &str = "drivers.ext4";
/// Memory a GPU VM needs on top of the task's limit (the driver).
const GPU_VM_OVERHEAD_MIB: u64 = 512;
/// Firecracker binary name (in the VM directory or on `PATH`).
pub const FIRECRACKER_FILE: &str = "firecracker";

/// Memory the guest kernel and init need on top of the task's limit.
const VM_OVERHEAD_MIB: u64 = 96;
const MIN_VM_MIB: u64 = 128;
/// Size of a task's writable layer. The file is sparse; only what the task
/// writes takes space.
const SCRATCH_BYTES: u64 = 10 << 30;
const BUILD_VM_MIB: u64 = 512;
const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_VCPUS: u32 = 32;
/// Last part of the VM console kept for error messages.
const CONSOLE_TAIL: usize = 2048;
/// What the probe VM copies, and how long it may take.
const PROBE_BYTES: usize = 4 << 20;
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);

/// Where the executor finds its kernel and init, and keeps its cache.
#[derive(Debug, Clone, Default)]
pub struct MicrovmConfig {
    /// Holds `vmlinux`, optionally `pumasi-guest` and `firecracker`, and the
    /// image cache (`images/`) and per-task scratch space (`run/`).
    pub dir: PathBuf,
    /// `None` picks Firecracker when it is installed and KVM is usable,
    /// otherwise QEMU.
    pub backend: Option<Backend>,
    /// Confidential VMs (phase 16).
    pub confidential: tee::TeeOptions,
    /// Warm microVMs (1.14).
    pub warm: WarmConfig,
}

// `EMBEDDED_GUEST`: the guest init built into this binary, if any.
include!(concat!(env!("OUT_DIR"), "/guest.rs"));

/// Where the guest init comes from.
#[derive(Debug, Clone)]
pub enum GuestSource {
    /// Built into this binary (release builds), so it always matches the
    /// agent's version.
    Embedded,
    File(PathBuf),
}

impl std::fmt::Display for GuestSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuestSource::Embedded => write!(
                f,
                "built into this binary ({} KiB)",
                EMBEDDED_GUEST.map_or(0, |g| g.len() >> 10)
            ),
            GuestSource::File(p) => write!(f, "{}", p.display()),
        }
    }
}

impl GuestSource {
    pub fn read(&self) -> Result<Vec<u8>> {
        match self {
            GuestSource::Embedded => Ok(EMBEDDED_GUEST.unwrap_or_default().to_vec()),
            GuestSource::File(p) => {
                std::fs::read(p).with_context(|| format!("read {}", p.display()))
            }
        }
    }
}

/// Where `pumasi vm setup` installs QEMU on Windows, inside the VM directory.
pub const QEMU_DIR: &str = "qemu";

/// What is installed, for `pumasi vm setup` and error messages.
#[derive(Debug, Clone)]
pub struct Assets {
    pub kernel: Option<PathBuf>,
    pub guest: Option<GuestSource>,
    pub firecracker: Option<PathBuf>,
    pub qemu: Option<PathBuf>,
    pub kvm: bool,
    /// Windows only: whether QEMU can use the Windows Hypervisor Platform,
    /// or why not.
    pub whpx: Option<std::result::Result<(), String>>,
    /// macOS only: whether Virtualization.framework can run VMs, or why
    /// not.
    pub vz: Option<std::result::Result<(), String>>,
}

impl Assets {
    pub fn find(dir: &Path) -> Self {
        let beside_exe = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.join(GUEST_FILE)))
            .filter(|p| p.is_file());
        let guest = if EMBEDDED_GUEST.is_some() {
            Some(GuestSource::Embedded)
        } else {
            Some(dir.join(GUEST_FILE))
                .filter(|p| p.is_file())
                .or(beside_exe)
                .map(GuestSource::File)
        };
        let qemu_extra: &[&str] = if cfg!(windows) {
            &[r"C:\Program Files\qemu"]
        } else {
            &["/opt/homebrew/bin", "/usr/local/bin", "/usr/libexec"]
        };
        Self {
            kernel: Some(dir.join(KERNEL_FILE)).filter(|p| p.is_file()),
            guest,
            firecracker: if cfg!(target_os = "linux") {
                vmm::find_program(FIRECRACKER_FILE, Some(dir), &[])
            } else {
                None
            },
            qemu: vmm::find_program(&vmm::qemu_name(), Some(&dir.join(QEMU_DIR)), qemu_extra),
            kvm: vmm::kvm_usable(),
            whpx: cfg!(windows).then(crate::platform::whpx_status),
            vz: cfg!(target_os = "macos").then(vz::status),
        }
    }

    /// Whether QEMU gets a hardware accelerator here.
    pub fn qemu_accelerated(&self) -> bool {
        self.kvm || cfg!(target_os = "macos") || matches!(self.whpx, Some(Ok(())))
    }

    /// The VMM to use, or why there is none. `dir` is the VM directory,
    /// where the Virtualization.framework helper lives.
    pub fn pick(&self, want: Option<Backend>, dir: &Path) -> Result<Vmm> {
        let vz = || -> Result<Vmm> {
            match &self.vz {
                None => bail!("the vz backend (Virtualization.framework) runs only on macOS"),
                Some(Err(why)) => bail!("{why}"),
                Some(Ok(())) => Ok(Vmm {
                    backend: Backend::Vz,
                    bin: vz::ensure_helper(dir)?,
                    accelerated: true,
                    tsc_khz: None,
                }),
            }
        };
        if want == Some(Backend::Vz) || (want.is_none() && matches!(self.vz, Some(Ok(())))) {
            return vz();
        }
        let firecracker = |bin: &PathBuf| -> Result<Vmm> {
            ensure!(
                self.kvm,
                "Firecracker needs /dev/kvm, which this user cannot open (is KVM enabled, and is the user in the `kvm` group?)"
            );
            Ok(Vmm {
                backend: Backend::Firecracker,
                bin: bin.clone(),
                accelerated: true,
                tsc_khz: None,
            })
        };
        let qemu = |bin: &PathBuf| {
            let accelerated = self.qemu_accelerated();
            Vmm {
                backend: Backend::Qemu,
                bin: bin.clone(),
                accelerated,
                tsc_khz: (cfg!(windows) && cfg!(target_arch = "x86_64") && accelerated)
                    .then(|| crate::platform::measure_tsc_khz(Duration::from_millis(50)))
                    .flatten(),
            }
        };
        let no_qemu = if cfg!(windows) {
            "QEMU is not installed; run `pumasi vm setup`"
        } else {
            "QEMU is not installed (Linux: the qemu-system package; macOS: `brew install qemu`)"
        };
        match want {
            Some(Backend::Firecracker) => match &self.firecracker {
                Some(b) => firecracker(b),
                None if cfg!(target_os = "linux") => {
                    bail!("Firecracker is not installed; run `pumasi vm setup`")
                }
                None => bail!("Firecracker runs only on Linux; use the qemu backend"),
            },
            Some(Backend::Vz) => unreachable!("handled above"),
            Some(Backend::Qemu) => match &self.qemu {
                Some(b) => Ok(qemu(b)),
                None => bail!("{no_qemu}"),
            },
            None => match (&self.firecracker, &self.qemu) {
                (Some(b), _) if self.kvm => firecracker(b),
                (_, Some(b)) => Ok(qemu(b)),
                (Some(b), None) => firecracker(b),
                (None, None) if cfg!(target_os = "linux") => bail!(
                    "no VM monitor found: run `pumasi vm setup` (Firecracker) or install QEMU"
                ),
                (None, None) if cfg!(target_os = "macos") => {
                    let why = match &self.vz {
                        Some(Err(why)) => why.clone(),
                        _ => "Virtualization.framework is not usable".into(),
                    };
                    bail!("no VM monitor: {why}")
                }
                (None, None) => bail!("no VM monitor found: {no_qemu}"),
            },
        }
    }
}

/// The GPU guest kernel, its driver disk, and QEMU with KVM to boot them.
#[derive(Debug, Clone)]
struct GpuAssets {
    kernel: PathBuf,
    drivers: PathBuf,
    vmm: Vmm,
}

impl GpuAssets {
    fn find(dir: &Path, assets: &Assets) -> Option<Self> {
        if !cfg!(target_os = "linux") || !assets.kvm {
            return None;
        }
        let gpu = dir.join(GPU_DIR);
        let kernel = Some(gpu.join(GPU_KERNEL_FILE)).filter(|p| p.is_file())?;
        let drivers = Some(gpu.join(GPU_DRIVER_FILE)).filter(|p| p.is_file())?;
        let vmm = Vmm {
            backend: Backend::Qemu,
            bin: assets.qemu.clone()?,
            accelerated: true,
            tsc_khz: None,
        };
        Some(Self {
            kernel,
            drivers,
            vmm,
        })
    }
}

/// Firecracker as the VMM of VMs with a network, when this agent can make
/// TAP devices for it (1.18).
fn firecracker_tap(vmm: &Vmm) -> Option<Vmm> {
    #[cfg(target_os = "linux")]
    {
        tap::remove_stale();
        if tap::available() {
            return Some(vmm.clone());
        }
    }
    let _ = vmm;
    None
}

/// A pulled image, ready to boot.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImageEntry {
    digest: String,
    config: ContainerConfig,
    #[serde(skip)]
    rootfs: PathBuf,
}

#[derive(Clone)]
pub struct MicrovmExecutor {
    vmm: Vmm,
    /// The VMM for VMs with a network card (QEMU or vz: the main one; or
    /// the QEMU next to Firecracker), if any.
    net_vmm: Option<Vmm>,
    /// What GPU passthrough needs, when it is all there.
    gpu: Option<GpuAssets>,
    kernel: PathBuf,
    initrd: PathBuf,
    images: PathBuf,
    /// This agent's scratch space (cleared at start).
    run_dir: PathBuf,
    registry: Registry,
    /// One image pull and build at a time.
    pull_lock: Arc<tokio::sync::Mutex<()>>,
    /// The TEEs confidential tasks can run in here, and QEMU for them.
    tee: tee::TeeAssets,
    tee_vmm: Option<Vmm>,
    /// Guests booted ahead of time (1.14).
    pool: Arc<WarmPool>,
    /// Saved booted guests, restored instead of booting (1.24).
    snaps: Option<Arc<snap::Snapshots>>,
}

/// A VMM process that was started, and what keeps it from outliving the
/// agent on Windows (a job object; `kill_on_drop` covers the rest).
pub struct RunningVm {
    pub child: tokio::process::Child,
    _job: Option<crate::platform::ProcessJob>,
}

/// How a checkpointing run is asked to stop: through its control disk.
struct StopCtl<'a> {
    signal: &'a StopSignal,
    control: &'a Path,
}

/// How long a guest told to stop has after its grace period to write its
/// result and checkpoint before the host stops the VM.
const AFTER_GRACE: Duration = Duration::from_secs(60);

/// What a warm guest's disks are sized for: everything a task can bring
/// (the file store's output and checkpoint caps, and this much input). The
/// files are sparse.
const POOL_INPUT_BYTES: u64 = 16 << 30;

/// A VM that runs a task, warm or just booted.
struct Launched {
    vmm: Vmm,
    running: RunningVm,
    /// The task's directory with its disks and console.
    dir: TempDir,
    output: PathBuf,
    control: Option<PathBuf>,
    /// When the task's run began.
    start: Instant,
    warm: bool,
    /// The network gateway, closed with the VM.
    gateway: Option<net::Gateway>,
    /// Firecracker's TAP device, removed with the VM (1.18).
    #[cfg(target_os = "linux")]
    tap: Option<tap::Tap>,
    /// A warm guest's control socket, removed with the VM (1.24).
    _sock: Option<ctl::SockFile>,
}

/// Why a warm guest did not take a task.
enum HandOver {
    /// This guest: the task boots its own VM.
    Failed(anyhow::Error),
    /// Warm guests do not work on this machine at all.
    Broken(String),
}

/// How a VM run ended, as seen from the host.
enum VmEnd {
    /// The guest shut down: the VMM exited by itself (with this status), or
    /// the guest console said it was restarting and the host stopped a VMM
    /// that did not exit.
    Exited(String),
    Timeout,
    Cancelled,
}

/// Lines the guest kernel prints (at emergency level, so even with
/// `quiet`) when it is done.
const GUEST_DONE: &[&str] = &[
    pumasi_guest::DONE_LINE,
    "reboot: Restarting system",
    "reboot: Power down",
    "Kernel panic",
];
/// How long a VMM may keep running after the guest said it was done.
const AFTER_GUEST_DONE: Duration = Duration::from_secs(3);

/// Follows the task's output while the VM runs. Firecracker and QEMU
/// guests write it to the live region at the end of the output disk
/// (1.15, [`pumasi_guest::live_head`]); vz guests, and guests from before
/// 1.15, print it on the console as [`pumasi_guest::live_frame`] lines,
/// which go to the task's live output as long as each continues the last.
/// After a lost or damaged line that stream stops here; the result has
/// all of it.
struct LiveTail {
    path: PathBuf,
    /// The output disk, when the guest was asked for a live region.
    disk: Option<PathBuf>,
    read: u64,
    partial: Vec<u8>,
    next: [u64; 2],
    broken: [bool; 2],
    live: LiveOutput,
}

impl LiveTail {
    fn new(path: PathBuf, live: LiveOutput) -> Self {
        Self {
            path,
            disk: None,
            read: 0,
            partial: Vec::new(),
            next: [0; 2],
            broken: [false; 2],
            live,
        }
    }

    fn with_disk(mut self, disk: Option<PathBuf>) -> Self {
        self.disk = disk;
        self
    }

    /// Reads what the console and the output disk got since the last call.
    fn poll(&mut self) {
        if let Some(disk) = self.disk.clone() {
            self.poll_disk(&disk);
        }
        use std::io::{Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return;
        };
        if f.seek(SeekFrom::Start(self.read)).is_err() {
            return;
        }
        let mut new = Vec::new();
        if f.read_to_end(&mut new).is_err() || new.is_empty() {
            return;
        }
        self.read += new.len() as u64;
        self.feed(&new);
    }

    /// The new bytes the live region's header counts.
    fn poll_disk(&mut self, disk: &Path) {
        let Ok(f) = std::fs::File::open(disk) else {
            return;
        };
        let Some(region) = f
            .metadata()
            .ok()
            .and_then(|m| pumasi_guest::live_region_at(m.len()))
        else {
            return;
        };
        let mut head = [0u8; 64];
        if read_exact_at(&f, &mut head, region).is_err() {
            return;
        }
        let Some(lens) = pumasi_guest::parse_live_head(&head) else {
            return;
        };
        for (i, len) in lens.into_iter().enumerate() {
            if len <= self.next[i] {
                continue;
            }
            let mut data = vec![0u8; (len - self.next[i]) as usize];
            let at = pumasi_guest::live_data_at(region, i) + self.next[i];
            if read_exact_at(&f, &mut data, at).is_err() {
                continue;
            }
            self.next[i] = len;
            self.live.push(i == 1, &data);
        }
    }

    fn feed(&mut self, new: &[u8]) {
        self.partial.extend_from_slice(new);
        let mut start = 0;
        while let Some(end) = self.partial[start..].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&self.partial[start..start + end]).into_owned();
            start += end + 1;
            let Some((stream, offset, data)) = pumasi_guest::parse_live_frame(&line) else {
                continue;
            };
            let i = (stream - 1) as usize;
            if self.broken[i] {
                continue;
            }
            if offset != self.next[i] {
                debug!(
                    stream,
                    offset,
                    expected = self.next[i],
                    "live microVM output skipped a line; the rest comes with the result"
                );
                self.broken[i] = true;
                continue;
            }
            self.next[i] += data.len() as u64;
            self.live.push(i == 1, &data);
        }
        self.partial.drain(..start);
        // A console line is never this long: whatever it is, drop it.
        if self.partial.len() > 64 * 1024 {
            self.partial.clear();
        }
    }
}

/// Reads `buf.len()` bytes at `at`.
fn read_exact_at(f: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(f, buf, at)
    }
    #[cfg(windows)]
    {
        let mut n = 0;
        while n < buf.len() {
            match std::os::windows::fs::FileExt::seek_read(f, &mut buf[n..], at + n as u64)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                k => n += k,
            }
        }
        Ok(())
    }
}

/// Whether the serial log says the guest is done, looking at what was
/// written since `*seen` (bytes already read). Everything new is read, so
/// a guest that boots again right away (and buries the line) is caught.
fn guest_said_done(serial: &Path, seen: &mut u64) -> bool {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(serial) else {
        return false;
    };
    // A little overlap, for a line split across two reads.
    let from = seen.saturating_sub(64);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return false;
    }
    let mut new = Vec::new();
    let _ = f.read_to_end(&mut new);
    *seen = from + new.len() as u64;
    let new = String::from_utf8_lossy(&new);
    GUEST_DONE.iter().any(|l| new.contains(l))
}

impl MicrovmExecutor {
    /// Checks that a VMM and the guest kernel and init are
    /// available. `label` keeps this agent's scratch space apart.
    pub async fn detect(config: &MicrovmConfig, label: &str) -> Result<Self> {
        std::fs::create_dir_all(&config.dir)
            .with_context(|| format!("create {}", config.dir.display()))?;
        // Task files live about 100 characters below the VM directory, and
        // QEMU on Windows is not long-path aware (260 characters).
        if cfg!(windows) && config.dir.as_os_str().len() > 140 {
            warn!(
                "the VM directory path is long ({} characters); QEMU may fail to open disks under it. Use a shorter --vm-dir",
                config.dir.as_os_str().len()
            );
        }
        // An upgrade can pin a new macOS guest kernel; fetch it here so
        // agents need no second `pumasi vm setup`.
        match setup::refresh_vz_kernel(&config.dir).await {
            Ok(Some(k)) => info!("replaced the guest kernel with the pinned one: {k}"),
            Ok(None) => {}
            Err(e) => {
                warn!("could not replace an older guest kernel (run `pumasi vm setup`): {e:#}")
            }
        }
        let assets = Assets::find(&config.dir);
        let kernel = assets.kernel.clone().with_context(|| {
            format!(
                "no guest kernel at {}; run `pumasi vm setup`",
                config.dir.join(KERNEL_FILE).display()
            )
        })?;
        let guest = assets.guest.clone().with_context(|| {
            format!(
                "no guest init ({GUEST_FILE}) in {} or next to this binary; run `pumasi vm setup --guest <path>`",
                config.dir.display()
            )
        })?;
        let vmm = assets.pick(config.backend, &config.dir)?;
        let init = guest.read()?;
        ensure!(
            init.starts_with(b"\x7fELF"),
            "{guest} is not a Linux binary"
        );
        let cpio = vmm::initramfs(&init);
        let initrd = config.dir.join(format!(
            "initrd-{}.cpio",
            &blake3::hash(&cpio).to_hex()[..16]
        ));
        if !initrd.exists() {
            // Unique per executor: several can start at once in a process.
            let tmp = initrd.with_extension(format!(
                "tmp{}-{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::write(&tmp, &cpio)?;
            std::fs::rename(&tmp, &initrd)?;
        }
        let images = config.dir.join("images");
        std::fs::create_dir_all(images.join("refs"))?;
        let run_dir = config.dir.join("run").join(label);
        pool::kill_stale(&run_dir);
        if run_dir.exists() {
            let _ = std::fs::remove_dir_all(&run_dir);
        }
        std::fs::create_dir_all(&run_dir)?;
        // Firecracker's network cards need TAP devices (root); QEMU's and
        // vz's talk to the gateway, so network tasks on Firecracker nodes
        // use QEMU when it is there.
        let net_vmm = match vmm.backend {
            // Without QEMU, Firecracker itself where the agent may make
            // TAP devices (root on Linux, 1.18).
            Backend::Firecracker => assets
                .qemu
                .clone()
                .map(|bin| Vmm {
                    backend: Backend::Qemu,
                    bin,
                    accelerated: assets.kvm,
                    tsc_khz: None,
                })
                .or_else(|| firecracker_tap(&vmm)),
            // QEMU's is set below, after the WHPX probe may change it.
            Backend::Qemu => None,
            Backend::Vz => Some(vmm.clone()),
        };
        let gpu = GpuAssets::find(&config.dir, &assets);
        let tee = tee::TeeAssets::detect(
            &config.confidential,
            &config.dir,
            assets.qemu.is_some(),
            assets.kvm,
        );
        if let Some(why) = &tee.unavailable {
            warn!("confidential VMs unavailable: {why}");
        }
        let tee_vmm = assets.qemu.clone().filter(|_| assets.kvm).map(|bin| Vmm {
            backend: Backend::Qemu,
            bin,
            accelerated: true,
            tsc_khz: None,
        });
        let mut exec = Self {
            vmm,
            net_vmm,
            gpu,
            kernel,
            initrd,
            images,
            run_dir,
            registry: Registry::new()?,
            pull_lock: Default::default(),
            tee,
            tee_vmm,
            pool: WarmPool::new(config.warm.clone(), pool::machine_mem_mib()),
            snaps: None,
        };
        // WHPX is not equally good everywhere: nested under Hyper-V (cloud
        // Windows machines, CI runners) QEMU's virtio disks can break under
        // it. One tiny VM tells, and the slow software emulation still works.
        let accel_override = std::env::var("PUMASI_QEMU_ACCEL").ok();
        if exec.vmm.backend == Backend::Qemu
            && accel_override
                .as_deref()
                .is_some_and(|a| a.starts_with("tcg"))
        {
            // Software emulation asked for: the guest gets the settings
            // that go with it (fixed TSC rate, emulated timers).
            exec.vmm.accelerated = false;
            exec.vmm.tsc_khz = None;
        }
        let whpx = cfg!(windows) && exec.vmm.backend == Backend::Qemu && exec.vmm.accelerated;
        if whpx && accel_override.is_none() {
            let start = Instant::now();
            match exec.probe().await {
                Ok(()) => debug!(
                    ms = start.elapsed().as_millis() as u64,
                    "WHPX probe VM passed"
                ),
                Err(e) => {
                    warn!(
                        "microVMs do not work under WHPX on this machine, so they run in software emulation (slow); set PUMASI_QEMU_ACCEL=whpx to use WHPX anyway. The probe VM failed: {e:#}"
                    );
                    exec.vmm.accelerated = false;
                    exec.vmm.tsc_khz = None;
                }
            }
        }
        if exec.vmm.backend == Backend::Qemu {
            exec.net_vmm = Some(exec.vmm.clone());
        }
        if exec.pool.config.max > 0 {
            pool::spawn_tidier(&exec.pool);
            // Snapshots for first tasks (1.24): Firecracker on Linux, and
            // QEMU there without KVM. With KVM, QEMU boots its guest as
            // fast as it loads a saved one (CI measured 253 ms against
            // 255), so a snapshot would only take disk.
            let worth_it = match exec.vmm.backend {
                Backend::Firecracker => true,
                Backend::Qemu => !exec.vmm.accelerated,
                _ => false,
            };
            if cfg!(target_os = "linux") && worth_it && exec.pool.config.snapshots {
                let sizes = snap::DiskSizes {
                    scratch: ext4::rounded_size(
                        SCRATCH_BYTES + MAX_STORE_OUTPUT_BYTES + POOL_INPUT_BYTES,
                    ),
                    control: ControlLayout::DATA_AT + POOL_INPUT_BYTES,
                    output: pool_output_bytes().max(OUTPUT_DISK_BYTES).div_ceil(4096) * 4096,
                };
                exec.snaps = snap::Snapshots::open(
                    &config.dir,
                    &exec.kernel,
                    &exec.initrd,
                    &exec.vmm.bin,
                    sizes,
                );
            }
        }
        let vmm = &exec.vmm;
        info!(
            warm = exec.pool.config.max,
            backend = %vmm.backend,
            vmm = %vmm.bin.display(),
            accelerated = vmm.accelerated,
            network = exec.net_vmm.is_some(),
            gpu_passthrough = exec.gpu.is_some(),
            snapshots = exec.snaps.is_some(),
            "microvm executor enabled"
        );
        if !vmm.accelerated && !whpx && accel_override.is_none() {
            warn!(
                "no hardware virtualization (KVM, HVF or WHPX): microVMs run in software emulation and will be slow"
            );
        }
        Ok(exec)
    }

    /// Boots a small VM that copies a few MiB from one disk to another, and
    /// checks the copy. `Err` says how it went wrong.
    pub async fn probe(&self) -> Result<()> {
        let scratch = TempDir::new_in(&self.run_dir, "probe")?;
        let dir = scratch.path().to_path_buf();
        let mut data = vec![0u8; PROBE_BYTES];
        blake3::Hasher::new()
            .update(b"pumasi probe")
            .finalize_xof()
            .fill(&mut data);
        let input = dir.join("input.tar");
        let output = dir.join("output.img");
        let file = FileEntry {
            path: "probe.bin".into(),
            data,
        };
        write_input_disk(
            &input,
            &RunSpec::default(),
            b"",
            &[],
            std::slice::from_ref(&file),
            &[],
            &[],
        )?;
        make_output_disk(&output, OUTPUT_DISK_BYTES)?;
        let vm = VmSpec {
            kernel: self.kernel.clone(),
            initrd: self.initrd.clone(),
            mode: "probe",
            disks: vec![
                Disk {
                    path: input,
                    read_only: true,
                },
                Disk {
                    path: output.clone(),
                    read_only: false,
                },
            ],
            vcpus: 1,
            mem_mib: MIN_VM_MIB,
            net: None,
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = match self
            .boot(&vm, &dir, Some(deadline), &AtomicBool::new(false))
            .await?
        {
            VmEnd::Exited(status) => status,
            _ => bail!(
                "no answer within {} s; console:\n{}",
                PROBE_TIMEOUT.as_secs(),
                console_tail(&dir)
            ),
        };
        let out = read_output_disk(&output, None)?.with_context(|| {
            format!(
                "no result ({} {status}); console:\n{}",
                self.vmm.backend,
                console_tail(&dir)
            )
        })?;
        match out.result.outcome {
            GuestOutcome::Exited(0) => {}
            GuestOutcome::Failed(msg) => bail!("{msg}"),
            other => bail!("unexpected result {other:?}"),
        }
        ensure!(
            out.files.len() == 1 && out.files[0] == file,
            "the copy came back different"
        );
        // QEMU tries the accelerators in order: WHPX it cannot use (on Arm,
        // Windows builds before 24H2's final hypervisor API) leaves the VM
        // in TCG, which works but is no reason to call it accelerated.
        let vmm_log = std::fs::read_to_string(dir.join("console.log")).unwrap_or_default();
        if let Some(line) = fell_back_to_tcg(&vmm_log) {
            bail!("QEMU could not use the hypervisor: {line}");
        }
        Ok(())
    }

    pub fn backend(&self) -> Backend {
        self.vmm.backend
    }

    /// Whether microVMs here can have a network device (`network = true`).
    pub fn network_capable(&self) -> bool {
        self.net_vmm.is_some()
    }

    /// Whether every warm guest gets a network card (1.24): when the main
    /// VMM gives VMs one itself, so a guest serves tasks with and without
    /// a network alike. Firecracker's cards are TAP devices, made only
    /// for the network tasks' guests (and its snapshots have none).
    fn cards_always(&self) -> bool {
        self.net_vmm
            .as_ref()
            .is_some_and(|n| n.backend == self.vmm.backend && n.backend != Backend::Firecracker)
    }

    /// Whether GPUs can be passed through to microVMs here.
    pub fn gpu_passthrough(&self) -> bool {
        self.gpu.is_some()
    }

    /// The TEEs confidential tasks can run in here (protocol 14).
    pub fn tee_report(&self) -> pumasi_proto::confidential::TeeReport {
        self.tee.report()
    }

    /// Runs one task to completion.
    pub async fn run(
        &self,
        task: TaskRef,
        spec: &DockerSpec,
        input: &TaskInput,
        shared_files: &[FileEntry],
        limits: &Limits,
        cancel: Arc<AtomicBool>,
    ) -> RunResult {
        self.run_io(
            task,
            spec,
            input,
            shared_files,
            limits,
            cancel,
            &TaskIo::default(),
        )
        .await
    }

    /// Whether an image (by manifest digest) is built and cached here.
    pub fn has_image(&self, digest: &str) -> bool {
        self.load_image(digest).is_some()
    }

    /// [`Self::run`] with mounted files, outputs that may go to the file
    /// store and private images from it.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_io(
        &self,
        task: TaskRef,
        spec: &DockerSpec,
        input: &TaskInput,
        shared_files: &[FileEntry],
        limits: &Limits,
        cancel: Arc<AtomicBool>,
        io: &TaskIo,
    ) -> RunResult {
        let start = Instant::now();
        match self
            .run_inner(task, spec, input, shared_files, limits, &cancel, io)
            .await
        {
            Ok(r) => r,
            Err(e) => RunResult {
                outcome: if cancel.load(Ordering::Relaxed) {
                    Outcome::Cancelled
                } else {
                    Outcome::Error(format!("{e:#}"))
                },
                stdout: vec![],
                stderr: vec![],
                files: vec![],
                fuel_used: 0,
                // The pull is not the task's run.
                wall_ms: (start.elapsed().as_millis() as u64).saturating_sub(io.pull.ms()),
                peak_memory_bytes: None,
                out_dir: None,
                usage: Default::default(),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        &self,
        task: TaskRef,
        spec: &DockerSpec,
        input: &TaskInput,
        shared_files: &[FileEntry],
        limits: &Limits,
        cancel: &AtomicBool,
        io: &TaskIo,
    ) -> Result<RunResult> {
        if let Some(c) = &io.confidential {
            return self.run_confidential(task, c, limits, cancel, io).await;
        }
        ensure!(spec.gpus.is_none(), "ask for GPUs with a GPU request");
        let gpu = if io.gpus.is_empty() {
            None
        } else {
            let assets = self.gpu.as_ref().context(
                "GPU passthrough is not set up here (QEMU with KVM and `pumasi vm setup --gpu-bundle`)",
            )?;
            let mut pci = Vec::new();
            for g in &io.gpus {
                crate::gpu::vfio::ready(&g.pci).map_err(|why| {
                    anyhow::anyhow!("GPU {} cannot be passed through: {why}", g.pci)
                })?;
                for d in crate::gpu::vfio::passthrough_set(&g.pci) {
                    if !pci.contains(&d) {
                        pci.push(d);
                    }
                }
            }
            Some((assets, pci))
        };
        let net_vmm = if spec.network {
            Some(self.net_vmm.as_ref().context(
                    "microVMs on this machine cannot have a network card (Firecracker needs QEMU next to it, or an agent run as root to make TAP devices)",
                )?)
        } else {
            None
        };
        let pull_start = Instant::now();
        let had_image = match &io.image {
            Some(img) => self.load_image(&img.digest).is_some(),
            None => self.cached(&spec.image).is_some(),
        };
        let image = match &io.image {
            Some(img) => self.ensure_local_image(img, cancel).await,
            None => self.ensure_image(&spec.image, cancel).await,
        };
        // An image the node already had took no time worth showing.
        if !had_image {
            io.pull.set(pull_start);
        }
        let image = image?;
        let mut run_spec = run_spec(&image.config, spec, input);
        run_spec.live = io.live.is_some();
        // A serial console is too slow for more than a little output; vz
        // guests have a virtio console, and their disk images may be
        // cached away from the file.
        run_spec.live_disk = run_spec.live && self.vmm.backend != Backend::Vz;
        if io.keeps_output() {
            run_spec.output_limit = MAX_STORE_OUTPUT_BYTES;
            run_spec.output_files = 1_000_000;
        }
        let staged = match &io.staged {
            Some(d) => pumasi_proto::job::dir_files(d)?,
            None => Vec::new(),
        };
        // A checkpointing run gets its last checkpoint at /checkpoint, and a
        // control disk to be told to stop through (1.14).
        let checkpoint = match &io.checkpoint {
            Some(c) => {
                run_spec.checkpoint_limit = MAX_STORE_OUTPUT_BYTES;
                pumasi_proto::job::dir_files(&c.dir)?
            }
            None => Vec::new(),
        };
        let vcpus = vcpus(limits.cpu_millis).min(MAX_VCPUS);
        let mem_mib = (limits.memory_bytes.div_ceil(1 << 20) + VM_OVERHEAD_MIB).max(MIN_VM_MIB);
        let key = PoolKey {
            digest: image.digest.clone(),
            vcpus,
            mem_mib,
            net: net_vmm.is_some() || self.cards_always(),
        };
        // Warm guests have no GPU, and their disks hold a bounded input.
        // Since 1.24 they may have a network card.
        let input_bytes = input_estimate(&run_spec, input, shared_files, &staged, &checkpoint);
        let warm_fits = gpu.is_none() && input_bytes <= POOL_INPUT_BYTES;
        let warm = if warm_fits && self.pool.enabled() {
            let mut w = self.pool.take_or_wait(&key, pool::READY_TIMEOUT).await;
            // None warm: a guest from a snapshot is still quicker than a
            // boot (1.24).
            if w.is_none() {
                w = self.restore_now(&key, &image.rootfs).await;
            }
            // The next task of this image finds a guest booted.
            self.refill(key.clone(), image.rootfs.clone());
            w
        } else {
            None
        };
        let mut launched = None;
        if let Some(w) = warm {
            let digest = w.key.digest.clone();
            match self
                .hand_over(
                    w,
                    &run_spec,
                    input,
                    shared_files,
                    &staged,
                    &checkpoint,
                    cancel,
                    spec.network.then(|| io.net.clone().unwrap_or_default()),
                )
                .await
            {
                Ok(l) => {
                    debug!(task = %task, %digest, "the task went to a warm microVM");
                    launched = Some(l);
                }
                Err(HandOver::Failed(e)) => {
                    warn!(task = %task, "a warm microVM did not take the task, booting one: {e:#}")
                }
                Err(HandOver::Broken(why)) => self.pool.break_with(why),
            }
        }
        let launched = match launched {
            Some(l) => l,
            None => {
                self.launch_cold(
                    task,
                    &image,
                    &run_spec,
                    input,
                    shared_files,
                    &staged,
                    &checkpoint,
                    (vcpus, mem_mib),
                    io,
                    gpu.as_ref().map(|(a, p)| (*a, p.clone())),
                    net_vmm,
                )
                .await?
            }
        };
        let Launched {
            vmm,
            running,
            dir: scratch,
            output: output_disk,
            control,
            start: run_start,
            warm,
            gateway,
            #[cfg(target_os = "linux")]
            tap,
            _sock,
        } = launched;
        let dir = scratch.path().to_path_buf();
        let deadline = run_start + Duration::from_millis(limits.timeout_ms);
        debug!(task = %task, image = %spec.image, network = spec.network, warm, "microvm running");
        let stop = match (&io.checkpoint, &control) {
            (Some(c), Some(control)) => Some(StopCtl {
                signal: &c.stop,
                control,
            }),
            _ => None,
        };
        // What the VMM process uses stands for what the guest used (1.21).
        let sampler = running.child.id().map(crate::usage::Sampler::process);
        if let Some(s) = &sampler {
            s.feed(&io.cpu_feed);
        }
        let end = self
            .wait_vm(
                &vmm,
                running,
                &dir,
                Some(deadline),
                cancel,
                io.live.as_ref(),
                run_spec.live_disk.then_some(output_disk.as_path()),
                stop,
            )
            .await;
        if let Some(gw) = gateway.filter(|g| g.is_open()) {
            io.net_usage.set(gw.usage());
        }
        #[cfg(target_os = "linux")]
        drop(tap);
        let usage = match sampler {
            Some(s) => s.finish().await,
            None => Default::default(),
        };
        let end = end?;
        // Billed time starts at boot (or when a warm guest got the task):
        // pulling an image is not the job's run.
        let wall_ms = run_start.elapsed().as_millis() as u64;
        let outcome_for = |o: Outcome| RunResult {
            outcome: o,
            stdout: vec![],
            stderr: vec![],
            files: vec![],
            fuel_used: 0,
            wall_ms,
            peak_memory_bytes: None,
            out_dir: None,
            usage,
        };
        if !matches!(end, VmEnd::Exited(_)) {
            debug!(task = %task, console = %console_tail(&dir), "microvm stopped by the host");
        }
        let stopped = io
            .checkpoint
            .as_ref()
            .filter(|c| c.stop.delivered())
            .map(|c| c.dir.clone());
        let status = match end {
            VmEnd::Timeout => return Ok(outcome_for(Outcome::Timeout)),
            VmEnd::Cancelled if stopped.is_some() => bail!(
                "the microVM did not write its checkpoint within {} s of its grace period; console:\n{}",
                AFTER_GRACE.as_secs(),
                console_tail(&dir)
            ),
            VmEnd::Cancelled => return Ok(outcome_for(Outcome::Cancelled)),
            VmEnd::Exited(status) => status,
        };
        let kept = if io.keeps_output() && stopped.is_none() {
            Some(Arc::new(io.out_dir("out")?))
        } else {
            None
        };
        let out = {
            let (output_disk, kept_dir) = (
                output_disk.clone(),
                kept.as_ref().map(|d| d.path().to_path_buf()),
            );
            let stopped = stopped.clone();
            tokio::task::spawn_blocking(move || {
                read_output_disk_with(&output_disk, kept_dir.as_deref(), stopped.as_deref())
            })
            .await??
        };
        let Some(out) = out else {
            bail!(
                "the microVM stopped without a result ({} {status}); console:\n{}",
                vmm.backend,
                console_tail(&dir)
            );
        };
        let mut stderr = out.stderr;
        note_dropped(&mut stderr, &out.result);
        let outcome = outcome_of(&out.result.outcome, limits.memory_bytes);
        Ok(RunResult {
            outcome,
            stdout: out.stdout,
            stderr,
            files: out.files,
            fuel_used: 0,
            wall_ms,
            peak_memory_bytes: None,
            out_dir: kept,
            usage,
        })
    }

    /// Boots a VM for one task: its writable layer, input, output and (for
    /// a checkpointing run) control disks, a network gateway when the job
    /// asks for one, its GPUs.
    #[allow(clippy::too_many_arguments)]
    async fn launch_cold(
        &self,
        task: TaskRef,
        image: &ImageEntry,
        run_spec: &RunSpec,
        input: &TaskInput,
        shared_files: &[FileEntry],
        staged: &[(String, PathBuf, u64)],
        checkpoint: &[(String, PathBuf, u64)],
        (vcpus, mem_mib): (u32, u64),
        io: &TaskIo,
        gpu: Option<(&GpuAssets, Vec<String>)>,
        net_vmm: Option<&Vmm>,
    ) -> Result<Launched> {
        // The timeout covers the run itself, not the image pull.
        let run_start = Instant::now();
        let scratch = TempDir::new_in(&self.run_dir, &format!("{}-{}", task.job, task.index))?;
        let dir = scratch.path().to_path_buf();
        let mut run_spec = run_spec.clone();
        let gateway = match net_vmm {
            Some(_) => {
                let gw = net::Gateway::start(io.net.clone().unwrap_or_default()).await?;
                run_spec.network = Some(gw.guest_net());
                Some(gw)
            }
            None => None,
        };
        // Firecracker's card is a TAP device joined to the gateway.
        #[cfg(target_os = "linux")]
        let tap = match (net_vmm, &gateway) {
            (Some(v), Some(gw)) if v.backend == Backend::Firecracker => {
                let t = tap::Tap::create().context("make a TAP device for the VM's network")?;
                t.bridge(gw.addr)?;
                Some(t)
            }
            _ => None,
        };
        // The scratch disk holds the input files, the checkpoint and what
        // the task writes (its output too); the file is sparse.
        let scratch_bytes = SCRATCH_BYTES
            + staged.iter().map(|(_, _, n)| n).sum::<u64>()
            + checkpoint.iter().map(|(_, _, n)| n).sum::<u64>()
            + if io.keeps_output() {
                run_spec.files_limit()
            } else {
                0
            };
        let with_control = io.checkpoint.is_some();
        let disks = {
            let dir = dir.clone();
            let input = input.clone();
            let shared = shared_files.to_vec();
            let run_spec = run_spec.clone();
            let staged = staged.to_vec();
            let checkpoint = checkpoint.to_vec();
            tokio::task::spawn_blocking(move || -> Result<(Vec<PathBuf>, Option<PathBuf>)> {
                let scratch = dir.join("scratch.ext4");
                ext4::mkfs(&scratch, scratch_bytes, SCRATCH_LABEL)?;
                let input_disk = dir.join("input.tar");
                write_input_disk(
                    &input_disk,
                    &run_spec,
                    &input.stdin,
                    &shared,
                    &input.files,
                    &staged,
                    &checkpoint,
                )?;
                let output = dir.join("output.img");
                make_output_disk(&output, run_spec.output_disk_bytes())?;
                let control = if with_control {
                    let c = dir.join("control.img");
                    make_control_disk(&c, 0, 0)?;
                    Some(c)
                } else {
                    None
                };
                Ok((vec![scratch, input_disk, output], control))
            })
            .await??
        };
        let (disks, control) = disks;
        let output_disk = disks[2].clone();
        let mut vm = VmSpec {
            kernel: self.kernel.clone(),
            initrd: self.initrd.clone(),
            mode: "run",
            disks: vec![
                Disk {
                    path: image.rootfs.clone(),
                    read_only: true,
                },
                Disk {
                    path: disks[0].clone(),
                    read_only: false,
                },
                Disk {
                    path: disks[1].clone(),
                    read_only: true,
                },
                Disk {
                    path: output_disk.clone(),
                    read_only: false,
                },
            ],
            vcpus,
            mem_mib,
            net: gateway.as_ref().map(|g| g.addr),
            #[cfg(target_os = "linux")]
            tap: tap.as_ref().map(|t| t.name.clone()),
            #[cfg(not(target_os = "linux"))]
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        if let Some(c) = &control {
            vm.disks.push(Disk {
                path: c.clone(),
                read_only: false,
            });
        }
        if let Some((assets, pci)) = &gpu {
            vm.kernel = assets.kernel.clone();
            vm.disks.push(Disk {
                path: assets.drivers.clone(),
                read_only: true,
            });
            vm.pci = pci.clone();
            vm.mem_mib += GPU_VM_OVERHEAD_MIB;
        }
        let vmm = match &gpu {
            Some((assets, _)) => assets.vmm.clone(),
            None => net_vmm.unwrap_or(&self.vmm).clone(),
        };
        debug!(task = %task, "booting microvm");
        let running = spawn_vm(&vmm, &vm, &dir)?;
        Ok(Launched {
            vmm,
            running,
            dir: scratch,
            output: output_disk,
            control,
            start: run_start,
            warm: false,
            gateway,
            #[cfg(target_os = "linux")]
            tap,
            _sock: None,
        })
    }

    /// Boots a warm guest for `key` in the background, when the pool has
    /// room for it.
    fn refill(&self, key: PoolKey, rootfs: PathBuf) {
        if !self.pool.may_boot(&key) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let vm = match me.boot_warm(&key, &rootfs).await {
                Ok(vm) => vm,
                Err(e) => {
                    warn!(digest = %key.digest, "could not boot a warm microVM: {e:#}");
                    me.pool.boot_failed(&key);
                    return;
                }
            };
            debug!(digest = %key.digest, vcpus = key.vcpus, mem_mib = key.mem_mib, "warm microVM booting");
            match me.settle(vm, true).await {
                Ok(vm) => me.pool.booted(vm),
                Err(e) => {
                    warn!(digest = %key.digest, "a warm microVM did not get ready: {e:#}");
                    me.pool.boot_failed(&key);
                }
            }
        });
    }

    /// A guest restored from a snapshot for a task right now, when there
    /// is a snapshot for its size (1.24).
    async fn restore_now(&self, key: &PoolKey, rootfs: &Path) -> Option<WarmVm> {
        let vmm = if key.net {
            self.net_vmm.as_ref()?
        } else {
            &self.vmm
        };
        let sk = self.snap_key(key, vmm)?;
        self.snaps.as_ref()?.ready(&sk)?;
        let start = Instant::now();
        let vm = match self.boot_warm(key, rootfs).await {
            Ok(vm) if vm.restored => vm,
            // It booted after all: no quicker than booting for the task.
            Ok(_) => return None,
            Err(e) => {
                debug!("no guest from a snapshot: {e:#}");
                return None;
            }
        };
        match self.settle(vm, false).await {
            Ok(vm) => {
                debug!(
                    ms = start.elapsed().as_millis() as u64,
                    "a microVM restored from a snapshot for the task"
                );
                Some(vm)
            }
            Err(e) => {
                if let Some(snaps) = &self.snaps {
                    snaps.discard(&sk);
                    snaps.break_with(format!("a restored snapshot did not get ready: {e:#}"));
                }
                None
            }
        }
    }

    /// Waits for a warm guest to be ready, then (with `balloon`) lets its
    /// balloon take back all but [`pool::IDLE_MIB`] of its memory, unless
    /// a task is already waiting for it (1.24).
    async fn settle(&self, mut vm: WarmVm, balloon: bool) -> Result<WarmVm> {
        let console = console_path(&vm.vmm, vm.dir.path());
        let mut seen = 0u64;
        loop {
            if pool::console_has(&console, pumasi_guest::POOL_READY_LINE, &mut seen) {
                break;
            }
            if !matches!(vm.running.child.try_wait(), Ok(None)) {
                bail!(
                    "it stopped before it was ready; console:\n{}",
                    console_tail(vm.dir.path())
                );
            }
            if vm.spawned.elapsed() > pool::READY_TIMEOUT {
                bail!(
                    "not ready within {} s; console:\n{}",
                    pool::READY_TIMEOUT.as_secs(),
                    console_tail(vm.dir.path())
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if let Some(ctl) = &vm.ctl
            && balloon
            && vm.key.mem_mib > pool::IDLE_MIB + 32
            && !self.pool.awaited(&vm.key)
        {
            match ctl.set_guest_memory(pool::IDLE_MIB, vm.key.mem_mib).await {
                Ok(()) => vm.ballooned = true,
                Err(e) => debug!("the warm microVM's balloon did not inflate: {e:#}"),
            }
        }
        Ok(vm)
    }

    /// Starts a guest in pool mode: the image, an empty writable layer, an
    /// output disk and the control disk the task will come on, all sized
    /// for the largest task. Restored from a snapshot where there is one
    /// for its size (1.24); otherwise booted, and a snapshot made for the
    /// next time.
    async fn boot_warm(&self, key: &PoolKey, rootfs: &Path) -> Result<WarmVm> {
        // A card on a gateway that stays closed until the task (1.24).
        let vmm = if key.net {
            self.net_vmm
                .clone()
                .context("no VMM here gives microVMs a network card")?
        } else {
            self.vmm.clone()
        };
        let snap_key = self.snap_key(key, &vmm);
        let saved = match (&snap_key, &self.snaps) {
            (Some(sk), Some(snaps)) => {
                let fits = {
                    let rootfs = rootfs.to_path_buf();
                    tokio::task::spawn_blocking(move || snap::fit_image(&rootfs))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                };
                match fits {
                    Ok(true) => snaps.ready(sk),
                    Ok(false) => None,
                    Err(e) => {
                        debug!("the image does not fit a snapshot: {e:#}");
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some(saved) = saved {
            match self.spawn_warm(key, rootfs, &vmm, Some(&saved)).await {
                Ok(vm) => return Ok(vm),
                Err(e) => {
                    if let Some(snaps) = &self.snaps {
                        snaps.discard(&saved.key);
                        snaps.break_with(format!("a snapshot did not restore: {e:#}"));
                    }
                }
            }
        } else if let Some(sk) = snap_key {
            self.make_snapshot(sk, vmm.clone());
        }
        self.spawn_warm(key, rootfs, &vmm, None).await
    }

    /// The snapshot a warm guest of `key` on `vmm` can come from: Linux
    /// with Firecracker or QEMU; Firecracker's network cards are TAP
    /// devices a snapshot cannot take along.
    fn snap_key(&self, key: &PoolKey, vmm: &Vmm) -> Option<snap::SnapKey> {
        let snaps = self.snaps.as_ref()?;
        if snaps.broken()
            || vmm.backend == Backend::Vz
            || (vmm.backend == Backend::Firecracker && key.net)
        {
            return None;
        }
        Some(snap::SnapKey {
            backend: vmm.backend,
            vcpus: key.vcpus,
            mem_mib: key.mem_mib,
            net: key.net,
        })
    }

    /// Boots a guest in snap mode with the placeholder disks and saves it,
    /// in the background, unless that snapshot is made or being made.
    fn make_snapshot(&self, sk: snap::SnapKey, vmm: Vmm) {
        let Some(snaps) = self.snaps.clone() else {
            return;
        };
        if !snaps.start(&sk) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            match me.save_snapshot(&snaps, &sk, &vmm).await {
                Ok(()) => {
                    debug!(snapshot = ?sk, "microVM snapshot ready");
                    snaps.made(&sk);
                }
                Err(e) => snaps.failed(&sk, &format!("{e:#}")),
            }
        });
    }

    async fn save_snapshot(
        &self,
        snaps: &snap::Snapshots,
        sk: &snap::SnapKey,
        vmm: &Vmm,
    ) -> Result<()> {
        let p = snaps.placeholders()?;
        let work = snaps.work_dir(sk)?;
        let run = TempDir::new_in(&self.run_dir, "snap")?;
        let gateway = match sk.net {
            true => Some(net::Gateway::start_closed().await?),
            false => None,
        };
        let sock = ctl::sock_path(run.path(), "snap");
        let _sock = ctl::SockFile(sock.clone());
        let disk = |path: &Path, read_only: bool| Disk {
            path: path.to_path_buf(),
            read_only,
        };
        let vm = VmSpec {
            kernel: self.kernel.clone(),
            initrd: self.initrd.clone(),
            mode: "snap",
            disks: vec![
                disk(&p.image, true),
                disk(&p.scratch, false),
                disk(&p.control, false),
                disk(&p.output, false),
            ],
            vcpus: sk.vcpus,
            mem_mib: sk.mem_mib,
            net: gateway.as_ref().map(|g| g.addr),
            tap: None,
            pci: vec![],
            tee: None,
            ctl: Some(sock.clone()),
            restore: None,
        };
        let mut running = spawn_vm(vmm, &vm, run.path())?;
        let saved = snap::save(
            vmm.backend,
            &sock,
            &console_path(vmm, run.path()),
            &work,
            &mut running.child,
        )
        .await;
        let _ = running.child.kill().await;
        if let Err(e) = saved {
            let _ = std::fs::remove_dir_all(&work);
            return Err(e.context(format!("console:\n{}", console_tail(run.path()))));
        }
        snaps.keep(sk, &work)
    }

    /// Starts one warm guest, from `saved` or by booting.
    async fn spawn_warm(
        &self,
        key: &PoolKey,
        rootfs: &Path,
        vmm: &Vmm,
        saved: Option<&snap::Saved>,
    ) -> Result<WarmVm> {
        let dir = TempDir::new_in(&self.run_dir, "warm")?;
        let path = dir.path().to_path_buf();
        let idle = self.pool.config.idle.as_secs() + 60;
        let restoring = saved.is_some();
        let (scratch, output, control) = tokio::task::spawn_blocking(move || -> Result<_> {
            let scratch = path.join("scratch.ext4");
            ext4::mkfs(
                &scratch,
                SCRATCH_BYTES + MAX_STORE_OUTPUT_BYTES + POOL_INPUT_BYTES,
                SCRATCH_LABEL,
            )?;
            let output = path.join("output.img");
            make_output_disk(&output, pool_output_bytes())?;
            let control = path.join("control.img");
            make_control_disk(&control, idle, POOL_INPUT_BYTES)?;
            // A restored guest wakes up to this (1.24).
            if restoring {
                write_at(&control, ControlLayout::WAKE_AT, &snap::wake())?;
            }
            Ok((scratch, output, control))
        })
        .await??;
        let gateway = match key.net {
            true => Some(net::Gateway::start_closed().await?),
            false => None,
        };
        #[cfg(target_os = "linux")]
        let tap = match (&gateway, vmm.backend) {
            (Some(gw), Backend::Firecracker) => {
                let t = tap::Tap::create().context("make a TAP device for the VM's network")?;
                t.bridge(gw.addr)?;
                Some(t)
            }
            _ => None,
        };
        // A monitor for its balloon (1.24); vz reads a file instead.
        let sock =
            (cfg!(unix) && vmm.backend != Backend::Vz).then(|| ctl::sock_path(dir.path(), "ctl"));
        let ctl = (cfg!(unix))
            .then(|| ctl::VmCtl::new(vmm.backend, dir.path(), sock.clone().unwrap_or_default()));
        let vm = VmSpec {
            kernel: self.kernel.clone(),
            initrd: self.initrd.clone(),
            // A restored guest's command line is the saved one's.
            mode: if restoring { "snap" } else { "pool" },
            disks: vec![
                Disk {
                    path: rootfs.to_path_buf(),
                    read_only: true,
                },
                Disk {
                    path: scratch.clone(),
                    read_only: false,
                },
                Disk {
                    path: control.clone(),
                    read_only: false,
                },
                Disk {
                    path: output.clone(),
                    read_only: false,
                },
            ],
            vcpus: key.vcpus,
            mem_mib: key.mem_mib,
            net: gateway.as_ref().map(|g| g.addr),
            #[cfg(target_os = "linux")]
            tap: tap.as_ref().map(|t| t.name.clone()),
            #[cfg(not(target_os = "linux"))]
            tap: None,
            pci: vec![],
            tee: None,
            ctl: ctl.as_ref().map(|_| sock.clone().unwrap_or_default()),
            restore: saved.map(|s| s.state.clone()),
        };
        let mut running = spawn_vm(vmm, &vm, dir.path())?;
        if let Some(pid) = running.child.id() {
            let _ = std::fs::write(dir.path().join(pool::PID_FILE), pid.to_string());
        }
        let sock = sock.map(ctl::SockFile);
        if let Some(saved) = saved {
            let api = sock.as_ref().context("no control socket")?;
            let disks: Vec<&Path> = vm.disks.iter().map(|d| d.path.as_path()).collect();
            let loaded = match vmm.backend {
                Backend::Firecracker => snap::load_firecracker(&api.0, saved, &disks).await,
                _ => snap::resume_qemu(&api.0).await,
            };
            if let Err(e) = loaded {
                let _ = running.child.kill().await;
                return Err(e.context(format!("console:\n{}", console_tail(dir.path()))));
            }
        }
        Ok(WarmVm {
            key: key.clone(),
            vmm: vmm.clone(),
            running,
            dir,
            control,
            output,
            spawned: Instant::now(),
            ctl,
            ballooned: false,
            restored: restoring,
            sock,
            gateway,
            #[cfg(target_os = "linux")]
            tap,
        })
    }

    /// Gives a task to a warm guest: waits for it to be ready, writes the
    /// input onto its control disk, and waits for the guest to say it got
    /// it.
    #[allow(clippy::too_many_arguments)]
    async fn hand_over(
        &self,
        mut w: WarmVm,
        run_spec: &RunSpec,
        input: &TaskInput,
        shared_files: &[FileEntry],
        staged: &[(String, PathBuf, u64)],
        checkpoint: &[(String, PathBuf, u64)],
        cancel: &AtomicBool,
        net: Option<pumasi_proto::vmnet::NetSpec>,
    ) -> std::result::Result<Launched, HandOver> {
        let console = console_path(&w.vmm, w.dir.path());
        // A network task opens the guest's gateway with its allow list,
        // and the guest brings its card up from the task's spec (1.24).
        let mut run_spec = run_spec.clone();
        if let Some(net) = net {
            let gw = w.gateway.as_ref().ok_or_else(|| {
                HandOver::Failed(anyhow::anyhow!("the warm microVM has no network card"))
            })?;
            gw.open(net);
            run_spec.network = Some(gw.guest_net());
        }
        let run_spec = &run_spec;
        // The task gets all of the guest's memory back (1.24).
        if w.ballooned
            && let Some(ctl) = &w.ctl
        {
            if let Err(e) = ctl.set_guest_memory(w.key.mem_mib, w.key.mem_mib).await {
                return Err(HandOver::Failed(
                    e.context("give the guest its memory back"),
                ));
            }
            w.ballooned = false;
        }
        let mut seen = 0u64;
        loop {
            if pool::console_has(&console, pumasi_guest::POOL_READY_LINE, &mut seen) {
                break;
            }
            if !matches!(w.running.child.try_wait(), Ok(None)) {
                return Err(HandOver::Failed(anyhow::anyhow!(
                    "it stopped before it was ready; console:\n{}",
                    console_tail(w.dir.path())
                )));
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(HandOver::Failed(anyhow::anyhow!("the task was cancelled")));
            }
            if w.spawned.elapsed() > pool::READY_TIMEOUT {
                return Err(HandOver::Failed(anyhow::anyhow!(
                    "not ready within {} s; console:\n{}",
                    pool::READY_TIMEOUT.as_secs(),
                    console_tail(w.dir.path())
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let run_start = Instant::now();
        {
            let control = w.control.clone();
            let (run_spec, input, shared) =
                (run_spec.clone(), input.clone(), shared_files.to_vec());
            let (staged, checkpoint) = (staged.to_vec(), checkpoint.to_vec());
            tokio::task::spawn_blocking(move || {
                write_task(
                    &control,
                    &run_spec,
                    &input.stdin,
                    &shared,
                    &input.files,
                    &staged,
                    &checkpoint,
                )
            })
            .await
            .map_err(|e| HandOver::Failed(e.into()))?
            .map_err(HandOver::Failed)?;
        }
        let taken = Instant::now();
        loop {
            if pool::console_has(&console, pumasi_guest::POOL_TASK_LINE, &mut seen) {
                break;
            }
            if !matches!(w.running.child.try_wait(), Ok(None)) {
                return Err(HandOver::Failed(anyhow::anyhow!(
                    "it stopped while taking the task; console:\n{}",
                    console_tail(w.dir.path())
                )));
            }
            if taken.elapsed() > pool::TAKE_TIMEOUT {
                // The guest is up but never saw what the host wrote: this
                // backend does not pass a disk's new contents on.
                return Err(HandOver::Broken(format!(
                    "a {} guest did not see the task written to its control disk within {} s",
                    w.vmm.backend,
                    pool::TAKE_TIMEOUT.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(Launched {
            vmm: w.vmm,
            running: w.running,
            dir: w.dir,
            output: w.output,
            control: Some(w.control),
            start: run_start,
            warm: true,
            gateway: w.gateway,
            #[cfg(target_os = "linux")]
            tap: w.tap,
            _sock: w.sock,
        })
    }

    /// How many guests are warm now, and how many are booting.
    pub fn warm_counts(&self) -> (usize, usize) {
        self.pool.counts()
    }

    /// Runs a confidential task (phase 16): a VM in the TEE the cluster
    /// placed it for, booting the sealed image and input. Its guest attests
    /// over the attest disk; the evidence goes to the cluster and the keys,
    /// sealed to the guest, come back the same way. What comes out is
    /// sealed too, and goes to the cluster as `output.sealed`.
    async fn run_confidential(
        &self,
        task: TaskRef,
        c: &ConfidentialIo,
        limits: &Limits,
        cancel: &AtomicBool,
        io: &TaskIo,
    ) -> Result<RunResult> {
        use pumasi_guest::seal::{
            ATTEST_DISK_BYTES, AttestReply, AttestRequest, EVIDENCE_AT, Evidence, REPLY_AT,
        };
        use pumasi_proto::confidential::{SEALED_OUTPUT_FILE, TeeKind};
        let t = &c.task;
        let (vmm, kernel, tee_vm) = match t.tee {
            TeeKind::Test => {
                ensure!(self.tee.test, "this node does not offer the test TEE");
                (&self.vmm, self.kernel.clone(), None)
            }
            TeeKind::SevSnp | TeeKind::Tdx => {
                let boot = match t.tee {
                    TeeKind::SevSnp => &self.tee.snp,
                    _ => &self.tee.tdx,
                };
                let boot = boot
                    .as_ref()
                    .with_context(|| format!("{} VMs are not available here", t.tee))?;
                let vmm = self
                    .tee_vmm
                    .as_ref()
                    .context("confidential VMs need QEMU with KVM")?;
                let vm = TeeVm {
                    kind: t.tee,
                    firmware: boot.firmware.clone(),
                    cbitpos: tee::cbitpos(),
                };
                (vmm, boot.kernel.clone(), Some(vm))
            }
        };
        let run_start = Instant::now();
        let scratch = TempDir::new_in(&self.run_dir, &format!("{}-{}-c", task.job, task.index))?;
        let dir = scratch.path().to_path_buf();
        let attest = dir.join("attest.img");
        let output = dir.join("output.img");
        {
            let (attest, output) = (attest.clone(), output.clone());
            let (image, input) = (c.image.clone(), c.input.clone());
            let req = AttestRequest {
                tee: t.tee,
                nonce: t.nonce,
            }
            .encode();
            let out_bytes = t.output_bytes;
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut f = create_sparse(&attest, ATTEST_DISK_BYTES)?;
                f.write_all(&req)?;
                make_output_disk(&output, out_bytes)?;
                pad_to_sector(&image)?;
                pad_to_sector(&input)?;
                Ok(())
            })
            .await??;
        }
        let disk = |path: &Path, read_only: bool| Disk {
            path: path.to_path_buf(),
            read_only,
        };
        let vm = VmSpec {
            kernel,
            initrd: self.initrd.clone(),
            mode: "sealed",
            disks: vec![
                disk(&c.image, true),
                disk(&c.input, true),
                disk(&attest, false),
                disk(&output, false),
            ],
            vcpus: vcpus(limits.cpu_millis).min(MAX_VCPUS),
            mem_mib: (limits.memory_bytes.div_ceil(1 << 20) + VM_OVERHEAD_MIB + t.extra_mib)
                .max(MIN_VM_MIB),
            net: None,
            tap: None,
            pci: vec![],
            tee: tee_vm,
            ctl: None,
            restore: None,
        };
        // Passes the guest's evidence on, and the answer back.
        let watcher = {
            let (attest, keys) = (attest.clone(), c.keys.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let a = attest.clone();
                    let Ok(Ok(b)) = tokio::task::spawn_blocking(move || {
                        read_at(&a, EVIDENCE_AT, (REPLY_AT - EVIDENCE_AT) as usize)
                    })
                    .await
                    else {
                        continue;
                    };
                    let reply = match Evidence::unframe(&b) {
                        None => continue,
                        Some(Err(e)) => AttestReply::Refused(format!("bad evidence: {e}")),
                        Some(Ok(ev)) => match keys.ask(ev).await {
                            Ok(w) => AttestReply::Keys(w),
                            Err(why) => AttestReply::Refused(why),
                        },
                    };
                    let a = attest.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || write_at(&a, REPLY_AT, &reply.frame()))
                            .await;
                    return;
                }
            })
        };
        let deadline = run_start + Duration::from_millis(limits.timeout_ms);
        debug!(task = %task, tee = %t.tee, "booting confidential microvm");
        let end = self
            .boot_on(vmm, &vm, &dir, Some(deadline), cancel, None)
            .await;
        watcher.abort();
        let end = end?;
        let wall_ms = run_start.elapsed().as_millis() as u64;
        let result = |outcome: Outcome| RunResult {
            outcome,
            stdout: vec![],
            stderr: vec![],
            files: vec![],
            fuel_used: 0,
            wall_ms,
            peak_memory_bytes: None,
            out_dir: None,
            usage: Default::default(),
        };
        let status = match end {
            VmEnd::Timeout => return Ok(result(Outcome::Timeout)),
            VmEnd::Cancelled => return Ok(result(Outcome::Cancelled)),
            VmEnd::Exited(status) => status,
        };
        // Sealed: kept as it is for the cluster. Not sealed: the guest
        // failed before it had keys, and says why in the clear.
        let kept = io.out_dir("sealed")?;
        let sealed = {
            let (output, target) = (output.clone(), kept.path().join(SEALED_OUTPUT_FILE));
            tokio::task::spawn_blocking(move || copy_sealed_output(&output, &target)).await??
        };
        if sealed {
            return Ok(RunResult {
                out_dir: Some(Arc::new(kept)),
                ..result(Outcome::Exited(0))
            });
        }
        let out = {
            let output = output.clone();
            tokio::task::spawn_blocking(move || read_output_disk(&output, None)).await??
        };
        let Some(out) = out else {
            bail!(
                "the confidential microVM stopped without a result ({} {status}); console:\n{}",
                vmm.backend,
                console_tail(&dir)
            );
        };
        let outcome = match outcome_of(&out.result.outcome, limits.memory_bytes) {
            o @ Outcome::Error(_) => o,
            other => Outcome::Error(format!("the guest returned {other} without sealing it")),
        };
        Ok(RunResult {
            stderr: out.stderr,
            ..result(outcome)
        })
    }

    /// Boots `vm` and waits for it to power off, killing it at `deadline`
    /// or on cancellation.
    async fn boot(
        &self,
        vm: &VmSpec,
        dir: &Path,
        deadline: Option<Instant>,
        cancel: &AtomicBool,
    ) -> Result<VmEnd> {
        self.boot_on(&self.vmm, vm, dir, deadline, cancel, None)
            .await
    }

    /// Boots `vm` with `vmm`. With `live`, follows the guest console for
    /// the task's output ([`LiveTail`]).
    async fn boot_on(
        &self,
        vmm: &Vmm,
        vm: &VmSpec,
        dir: &Path,
        deadline: Option<Instant>,
        cancel: &AtomicBool,
        live: Option<&LiveOutput>,
    ) -> Result<VmEnd> {
        let running = spawn_vm(vmm, vm, dir)?;
        self.wait_vm(vmm, running, dir, deadline, cancel, live, None, None)
            .await
    }

    /// Waits for a started VM to power off, killing it at `deadline` or on
    /// cancellation. With `stop`, passes a stop request on to the guest
    /// and kills the VM if it does not end within the grace period and
    /// [`AFTER_GRACE`].
    #[allow(clippy::too_many_arguments)]
    async fn wait_vm(
        &self,
        vmm: &Vmm,
        running: RunningVm,
        dir: &Path,
        deadline: Option<Instant>,
        cancel: &AtomicBool,
        live: Option<&LiveOutput>,
        live_disk: Option<&Path>,
        stop: Option<StopCtl<'_>>,
    ) -> Result<VmEnd> {
        let RunningVm { mut child, _job } = running;
        // When QEMU writes the console to a file (Windows), watch it: under
        // WHPX a guest reset can leave QEMU stuck instead of exiting. The
        // vz helper writes the console to its stdout; should a guest reboot
        // not stop the VM, the same watch ends it.
        let watch_serial =
            matches!(vmm.backend, Backend::Vz) || (vmm.backend == Backend::Qemu && cfg!(windows));
        let serial = console_path(vmm, dir);
        let mut done_since: Option<Instant> = None;
        let mut ticks = 0u32;
        let mut serial_seen = 0u64;
        let mut tail = live.map(|l| {
            LiveTail::new(console_path(vmm, dir), l.clone())
                .with_disk(live_disk.map(Path::to_path_buf))
        });
        // A checkpointing run told to stop: when its grace period ends, and
        // when the host gives up on it.
        let mut grace_end: Option<Instant> = None;
        let mut kill_end: Option<Instant> = None;
        loop {
            tokio::select! {
                status = child.wait() => {
                    let status = status?;
                    if !status.success() {
                        debug!(%status, "vmm exited");
                    }
                    return Ok(VmEnd::Exited(status.to_string()));
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    ticks += 1;
                    if let Some(t) = tail.as_mut().filter(|_| ticks.is_multiple_of(4)) {
                        t.poll();
                    }
                    if watch_serial && done_since.is_none() && ticks.is_multiple_of(10) && guest_said_done(&serial, &mut serial_seen) {
                        done_since = Some(Instant::now());
                    }
                    if let Some(s) = &stop {
                        if grace_end.is_none()
                            && let Some(grace) = s.signal.requested()
                        {
                            debug!(?grace, "asking the microVM's task to stop");
                            s.signal.deliver();
                            grace_end = Some(Instant::now() + grace);
                            if let Err(e) = write_at(s.control, ControlLayout::STOP_AT, &StopRequest::Term.block()) {
                                warn!("could not ask the microVM to stop: {e:#}");
                            }
                        }
                        if kill_end.is_none() && grace_end.is_some_and(|g| Instant::now() >= g) {
                            kill_end = Some(Instant::now() + AFTER_GRACE);
                            let _ = write_at(s.control, ControlLayout::STOP_AT, &StopRequest::Kill.block());
                        }
                    }
                    let end = if cancel.load(Ordering::Relaxed) || kill_end.is_some_and(|k| Instant::now() >= k) {
                        Some(VmEnd::Cancelled)
                    } else if grace_end.is_none() && deadline.is_some_and(|d| Instant::now() >= d) {
                        Some(VmEnd::Timeout)
                    } else if done_since.is_some_and(|t| t.elapsed() >= AFTER_GUEST_DONE) {
                        warn!("the guest restarted but the VMM did not exit; stopping it");
                        Some(VmEnd::Exited("stopped by the host after the guest restarted".into()))
                    } else {
                        None
                    };
                    if let Some(end) = end {
                        let _ = child.kill().await;
                        return Ok(end);
                    }
                }
            }
        }
    }

    /// The cached image for `reference`, pulling and building it if needed.
    async fn ensure_image(&self, reference: &str, cancel: &AtomicBool) -> Result<ImageEntry> {
        if let Some(e) = self.cached(reference) {
            return Ok(e);
        }
        let _pull = self.pull_lock.lock().await;
        if let Some(e) = self.cached(reference) {
            return Ok(e);
        }
        let resolved = self.registry.resolve(reference).await?;
        if let Some(e) = self.load_image(&resolved.digest) {
            self.save_ref(reference, &resolved.digest)?;
            return Ok(e);
        }
        info!(image = %reference, digest = %resolved.digest, layers = resolved.layers.len(), "pulling image");
        let work = TempDir::new_in(&self.run_dir, "pull")?;
        let mut blobs = Vec::new();
        for (i, layer) in resolved.layers.iter().enumerate() {
            let path = work.path().join(format!("layer-{i:03}"));
            self.registry
                .download(&resolved.image, layer, &path, cancel)
                .await
                .with_context(|| format!("pull {reference}"))?;
            blobs.push(path);
        }
        let compressed: u64 = resolved.layers.iter().map(|l| l.size).sum();
        self.build_image(
            reference,
            &resolved.digest,
            &resolved.config,
            blobs,
            compressed,
            work,
            cancel,
        )
        .await
    }

    /// A private image taken from the file store: built from its layers
    /// once, then cached by digest like a pulled one.
    async fn ensure_local_image(
        &self,
        img: &LocalImage,
        cancel: &AtomicBool,
    ) -> Result<ImageEntry> {
        if let Some(e) = self.load_image(&img.digest) {
            return Ok(e);
        }
        let _pull = self.pull_lock.lock().await;
        if let Some(e) = self.load_image(&img.digest) {
            return Ok(e);
        }
        let manifest: ImageManifest = serde_json::from_slice(
            &std::fs::read(img.dir.join(IMAGE_MANIFEST)).context("read the image manifest")?,
        )
        .context("bad image manifest")?;
        ensure!(
            manifest.digest == img.digest,
            "image manifest does not match"
        );
        let work = TempDir::new_in(&self.run_dir, "pull")?;
        let mut blobs = Vec::new();
        for i in 0..manifest.layers.len() {
            let path = work.path().join(image_layer_name(i));
            std::fs::rename(img.dir.join(image_layer_name(i)), &path)
                .or_else(|_| std::fs::copy(img.dir.join(image_layer_name(i)), &path).map(|_| ()))
                .context("take a layer of the private image")?;
            blobs.push(path);
        }
        let compressed: u64 = manifest.layers.iter().map(|l| l.size).sum();
        self.build_image(
            &manifest.reference,
            &manifest.digest,
            &manifest.config,
            blobs,
            compressed,
            work,
            cancel,
        )
        .await
    }

    /// Unpacks downloaded layers into a root filesystem in a build VM and
    /// caches it.
    #[allow(clippy::too_many_arguments)]
    async fn build_image(
        &self,
        reference: &str,
        digest: &str,
        config: &ContainerConfig,
        blobs: Vec<PathBuf>,
        compressed: u64,
        work: TempDir,
        cancel: &AtomicBool,
    ) -> Result<ImageEntry> {
        info!(image = %reference, "unpacking image in a build VM");
        // Layers expand a few times when unpacked; the file is sparse.
        let size = (compressed * 6 + (1 << 30)).max(2 << 30);
        let base = work.path().join("rootfs.ext4");
        let layers_disk = work.path().join("layers.tar");
        let output = work.path().join("output.img");
        {
            let (base, layers_disk, output) = (base.clone(), layers_disk.clone(), output.clone());
            tokio::task::spawn_blocking(move || -> Result<()> {
                ext4::mkfs(&base, size, BASE_LABEL)?;
                write_layers_disk(&layers_disk, &blobs)?;
                for b in &blobs {
                    let _ = std::fs::remove_file(b);
                }
                make_output_disk(&output, OUTPUT_DISK_BYTES)
            })
            .await??;
        }
        let vm = VmSpec {
            kernel: self.kernel.clone(),
            initrd: self.initrd.clone(),
            mode: "build",
            disks: vec![
                Disk {
                    path: base.clone(),
                    read_only: false,
                },
                Disk {
                    path: layers_disk.clone(),
                    read_only: true,
                },
                Disk {
                    path: output.clone(),
                    read_only: false,
                },
            ],
            vcpus: 1,
            mem_mib: BUILD_VM_MIB,
            net: None,
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        let deadline = Instant::now() + BUILD_TIMEOUT;
        let status = match self.boot(&vm, work.path(), Some(deadline), cancel).await? {
            VmEnd::Exited(status) => status,
            VmEnd::Timeout => bail!("unpacking {reference} took longer than 30 minutes"),
            VmEnd::Cancelled => bail!("cancelled while unpacking {reference}"),
        };
        let result = read_output_disk(&output, None)?.map(|o| o.result);
        match result.map(|r| r.outcome) {
            Some(GuestOutcome::Exited(0)) => {}
            Some(GuestOutcome::Failed(msg)) => bail!("unpack {reference}: {msg}"),
            other => bail!(
                "unpack {reference}: the build VM ended without success ({other:?}, {} {status}); console:\n{}",
                self.vmm.backend,
                console_tail(work.path())
            ),
        }
        let _ = std::fs::remove_file(&layers_disk);
        let dest = self.image_dir(digest);
        let entry = ImageEntry {
            digest: digest.to_string(),
            config: config.clone(),
            rootfs: dest.join("rootfs.ext4"),
        };
        let staged = work.path().join("image");
        std::fs::create_dir_all(&staged)?;
        std::fs::rename(&base, staged.join("rootfs.ext4"))?;
        std::fs::write(staged.join("image.json"), serde_json::to_vec(&entry)?)?;
        if let Err(e) = std::fs::rename(&staged, &dest) {
            // Another agent sharing this directory finished first.
            if self.load_image(digest).is_none() {
                return Err(e).context("store image");
            }
        }
        self.save_ref(reference, digest)?;
        info!(image = %reference, "image ready");
        self.load_image(digest)
            .context("image vanished after building it")
    }

    fn image_dir(&self, digest: &str) -> PathBuf {
        self.images.join(digest.replace(':', "-"))
    }

    fn ref_path(&self, reference: &str) -> PathBuf {
        self.images
            .join("refs")
            .join(&blake3::hash(reference.trim().as_bytes()).to_hex()[..32])
    }

    fn save_ref(&self, reference: &str, digest: &str) -> Result<()> {
        std::fs::write(self.ref_path(reference), digest)?;
        Ok(())
    }

    /// The image a reference was last resolved to, like `docker run` uses a
    /// local image without pulling again.
    fn cached(&self, reference: &str) -> Option<ImageEntry> {
        let digest = std::fs::read_to_string(self.ref_path(reference)).ok()?;
        self.load_image(digest.trim())
    }

    fn load_image(&self, digest: &str) -> Option<ImageEntry> {
        let dir = self.image_dir(digest);
        let mut e: ImageEntry =
            serde_json::from_slice(&std::fs::read(dir.join("image.json")).ok()?).ok()?;
        e.rootfs = dir.join("rootfs.ext4");
        e.rootfs.is_file().then_some(e)
    }
}

#[cfg(test)]
fn tar_entry<W: Write>(b: &mut tar::Builder<W>, name: &str, data: &[u8]) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, name, data)?;
    Ok(())
}

/// Pads a disk image to whole 4 KiB blocks.
pub(crate) fn pad_to_sector(path: &Path) -> Result<()> {
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    let len = f.metadata()?.len();
    let padded = len.div_ceil(4096).max(1) * 4096;
    if padded != len {
        f.set_len(padded)?;
    }
    Ok(())
}

fn write_layers_disk(path: &Path, blobs: &[PathBuf]) -> Result<()> {
    let f = std::fs::File::create(path)?;
    write_layers_tar(std::io::BufWriter::with_capacity(1 << 20, f), blobs)?.flush()?;
    pad_to_sector(path)
}

fn write_input_disk(
    path: &Path,
    spec: &RunSpec,
    stdin: &[u8],
    shared: &[FileEntry],
    own: &[FileEntry],
    staged: &[(String, PathBuf, u64)],
    checkpoint: &[(String, PathBuf, u64)],
) -> Result<()> {
    let f = std::fs::File::create(path)?;
    write_input_tar_with(
        std::io::BufWriter::with_capacity(1 << 20, f),
        spec,
        stdin,
        shared,
        own,
        staged,
        checkpoint,
    )?
    .flush()?;
    pad_to_sector(path)
}

/// Starts the VMM for `vm`, its console going to `console.log` in `dir`.
fn spawn_vm(vmm: &Vmm, vm: &VmSpec, dir: &Path) -> Result<RunningVm> {
    let console = std::fs::File::create(dir.join("console.log"))?;
    let mut cmd = vmm.command(vm, dir)?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(console.try_clone()?)
        .stderr(console)
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .with_context(|| format!("start {}", vmm.bin.display()))?;
    // Windows: the VMM dies with its job, so not even a crashed agent
    // leaves VMs running.
    let job = crate::platform::ProcessJob::new()
        .and_then(|job| job.assign(&child).map(|()| job))
        .map_err(|e| warn!("could not put the VMM in a job object: {e}"))
        .ok();
    Ok(RunningVm { child, _job: job })
}

/// Where the guest's console lines land: QEMU on Windows writes the serial
/// port to a file of its own, every other VMM to its output.
fn console_path(vmm: &Vmm, dir: &Path) -> PathBuf {
    match vmm.backend {
        Backend::Qemu if cfg!(windows) => dir.join(vmm::SERIAL_LOG),
        _ => dir.join("console.log"),
    }
}

/// About how large a task's input tar is.
fn input_estimate(
    spec: &RunSpec,
    input: &TaskInput,
    shared: &[FileEntry],
    staged: &[(String, PathBuf, u64)],
    checkpoint: &[(String, PathBuf, u64)],
) -> u64 {
    let header = 1024u64;
    let files = shared
        .iter()
        .chain(&input.files)
        .map(|f| f.data.len() as u64 + header)
        .sum::<u64>();
    let disk = staged
        .iter()
        .chain(checkpoint)
        .map(|(_, _, n)| n + header)
        .sum::<u64>();
    let spec = serde_json::to_vec(spec).map_or(0, |v| v.len() as u64);
    (1 << 20) + spec + input.stdin.len() as u64 + files + disk
}

/// A control disk: its first block (with a warm guest's idle limit), an
/// empty stop block and task header, and room for an input of
/// `input_bytes` (sparse).
fn make_control_disk(path: &Path, idle_secs: u64, input_bytes: u64) -> Result<()> {
    let mut f = create_sparse(path, ControlLayout::DATA_AT + input_bytes)?;
    f.write_all(&pumasi_guest::control_head(idle_secs))?;
    Ok(())
}

/// What a warm guest's output disk is sized for: the largest output and
/// checkpoint a task may leave.
fn pool_output_bytes() -> u64 {
    RunSpec {
        output_limit: MAX_STORE_OUTPUT_BYTES,
        output_files: 1_000_000,
        checkpoint_limit: MAX_STORE_OUTPUT_BYTES,
        live: true,
        live_disk: true,
        ..Default::default()
    }
    .output_disk_bytes()
}

/// Writes a task's input tar onto a warm guest's control disk, then the
/// header that tells the guest it is there.
fn write_task(
    control: &Path,
    spec: &RunSpec,
    stdin: &[u8],
    shared: &[FileEntry],
    own: &[FileEntry],
    staged: &[(String, PathBuf, u64)],
    checkpoint: &[(String, PathBuf, u64)],
) -> Result<()> {
    use sha2::Digest;
    use std::io::{Seek, SeekFrom};
    /// Counts and hashes what goes through.
    struct Hashing<W> {
        inner: W,
        hasher: sha2::Sha256,
        len: u64,
    }
    impl<W: Write> Write for Hashing<W> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let n = self.inner.write(b)?;
            self.hasher.update(&b[..n]);
            self.len += n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(control)
        .with_context(|| format!("open {}", control.display()))?;
    let room = f.metadata()?.len().saturating_sub(ControlLayout::DATA_AT);
    f.seek(SeekFrom::Start(ControlLayout::DATA_AT))?;
    let w = Hashing {
        inner: std::io::BufWriter::with_capacity(1 << 20, f),
        hasher: sha2::Sha256::new(),
        len: 0,
    };
    let mut w = write_input_tar_with(w, spec, stdin, shared, own, staged, checkpoint)?;
    w.flush()?;
    ensure!(
        w.len <= room,
        "the task's input ({} bytes) does not fit a warm microVM's control disk",
        w.len
    );
    let hash: [u8; 32] = w.hasher.finalize().into();
    let f = w.inner.into_inner().map_err(|e| e.into_error())?;
    f.sync_data()?;
    drop(f);
    write_at(
        control,
        ControlLayout::TASK_AT,
        &pumasi_guest::task_header(w.len, &hash),
    )?;
    Ok(())
}

pub(crate) fn make_output_disk(path: &Path, size: u64) -> Result<()> {
    let mut f = create_sparse(path, size.max(OUTPUT_DISK_BYTES).div_ceil(4096) * 4096)?;
    f.write_all(OUTPUT_MARK)?;
    Ok(())
}

/// Parses the output disk. `None` if the guest never wrote it.
fn read_output_disk(path: &Path, kept: Option<&Path>) -> Result<Option<GuestOutput>> {
    read_output_disk_with(path, kept, None)
}

/// [`read_output_disk`] that replaces `checkpoint`'s contents with the
/// checkpoint the guest left, if it wrote a result.
fn read_output_disk_with(
    path: &Path,
    kept: Option<&Path>,
    checkpoint: Option<&Path>,
) -> Result<Option<GuestOutput>> {
    let mut f = std::fs::File::open(path)?;
    let mut head = vec![0u8; OUTPUT_MARK.len()];
    f.read_exact(&mut head)?;
    if head == OUTPUT_MARK {
        return Ok(None);
    }
    if let Some(dir) = checkpoint {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir)?;
    }
    let f = std::fs::File::open(path)?;
    parse_output_with(BufReader::new(f), kept, checkpoint)
        .context("read output disk")
        .map(Some)
}

/// Copies a sealed output from the output disk to `target`. `false` when
/// the disk holds no sealed output.
fn copy_sealed_output(disk: &Path, target: &Path) -> Result<bool> {
    use pumasi_guest::seal::{HEADER, Kind, sealed_kind, sealed_len};
    let mut f = std::fs::File::open(disk)?;
    let mut head = vec![0u8; HEADER];
    f.read_exact(&mut head)?;
    if sealed_kind(&head) != Some(Kind::Output) {
        return Ok(false);
    }
    let plain = u64::from_le_bytes(head[16..24].try_into().expect("8 bytes"));
    let disk_len = f.metadata()?.len();
    let len = sealed_len(plain).min(disk_len);
    let f = std::fs::File::open(disk)?;
    let mut out = std::fs::File::create(target)?;
    std::io::copy(&mut f.take(len), &mut out)?;
    Ok(true)
}

fn read_at(path: &Path, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(at))?;
    let mut b = Vec::with_capacity(len);
    f.take(len as u64).read_to_end(&mut b)?;
    Ok(b)
}

fn write_at(path: &Path, at: u64, data: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(at))?;
    f.write_all(data)?;
    f.sync_all()
}

/// Creates `path` as a sparse file of `len` bytes (zeros that take no
/// space until written; NTFS needs to be asked for that).
pub(crate) fn create_sparse(path: &Path, len: u64) -> Result<std::fs::File> {
    let f = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    if let Err(e) = crate::platform::set_sparse(&f) {
        warn!(
            "{} is not sparse and takes its full size: {e}",
            path.display()
        );
    }
    f.set_len(len)
        .with_context(|| format!("size {} to {len} bytes", path.display()))?;
    Ok(f)
}

/// The line where QEMU said it fell back to TCG, with the reason before it.
fn fell_back_to_tcg(vmm_log: &str) -> Option<String> {
    let lines: Vec<&str> = vmm_log.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|l| l.contains("falling back to tcg"))?;
    Some(
        lines[at.saturating_sub(1)..=at]
            .iter()
            .filter(|l| !l.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn console_tail(dir: &Path) -> String {
    // The VMM's own output, then the guest console when QEMU writes that
    // to a file (Windows).
    let mut text = std::fs::read(dir.join("console.log")).unwrap_or_default();
    if let Ok(serial) = std::fs::read(dir.join(vmm::SERIAL_LOG)) {
        text.extend_from_slice(&serial);
    }
    // Debugging aid: PUMASI_VM_CONSOLE_TAIL=65536 keeps more of it.
    let keep = std::env::var("PUMASI_VM_CONSOLE_TAIL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(CONSOLE_TAIL);
    let start = text.len().saturating_sub(keep);
    String::from_utf8_lossy(&text[start..]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qemu_falling_back_to_tcg() {
        let log = "qemu-system-aarch64: -accel whpx: WHPX: No accelerator found, hr=80070057\nqemu-system-aarch64: falling back to tcg\n";
        assert_eq!(
            fell_back_to_tcg(log).as_deref(),
            Some(
                "qemu-system-aarch64: -accel whpx: WHPX: No accelerator found, hr=80070057 qemu-system-aarch64: falling back to tcg"
            )
        );
        assert_eq!(fell_back_to_tcg("Linux version 6.1\n"), None);
    }
    use pumasi_guest::{
        DISK_ROLE_ENTRY, GuestResult, RESULT_ENTRY, SPEC_ENTRY, STDIN_ENTRY, STDOUT_ENTRY,
    };

    /// Needs a VM directory set up with `pumasi vm setup`.
    #[tokio::test]
    async fn probe_vm_copies_its_input() {
        let Some(dir) = std::env::var_os("PUMASI_TEST_VM_DIR") else {
            eprintln!("skipping: PUMASI_TEST_VM_DIR is not set");
            return;
        };
        let config = MicrovmConfig {
            dir: dir.into(),
            ..Default::default()
        };
        let exec = MicrovmExecutor::detect(&config, "probe-test")
            .await
            .unwrap();
        exec.probe().await.unwrap();
    }

    /// An executor on the VM directory in `PUMASI_TEST_VM_DIR` (and the
    /// backend in `PUMASI_TEST_VM_BACKEND`), with the test image pulled.
    async fn test_exec(label: &str) -> Option<(MicrovmExecutor, ImageEntry)> {
        let Some(dir) = std::env::var_os("PUMASI_TEST_VM_DIR") else {
            eprintln!("skipping: PUMASI_TEST_VM_DIR is not set");
            return None;
        };
        let config = MicrovmConfig {
            dir: dir.into(),
            backend: std::env::var("PUMASI_TEST_VM_BACKEND")
                .ok()
                .map(|b| b.parse().unwrap()),
            ..Default::default()
        };
        let exec = MicrovmExecutor::detect(&config, label).await.unwrap();
        let image = std::env::var("PUMASI_TEST_VM_IMAGE").unwrap_or_else(|_| "busybox:1.36".into());
        let image = exec
            .ensure_image(&image, &AtomicBool::new(false))
            .await
            .unwrap();
        Some((exec, image))
    }

    /// The release gate's balloon (1.24): an idle warm guest gives all but
    /// [`pool::IDLE_MIB`] of its memory back. Needs a VM directory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vm_an_idle_warm_guest_gives_its_memory_back() {
        let Some((exec, image)) = test_exec("balloon").await else {
            return;
        };
        let key = PoolKey {
            digest: image.digest.clone(),
            vcpus: 1,
            mem_mib: 512,
            net: false,
        };
        let vm = exec.boot_warm(&key, &image.rootfs).await.unwrap();
        let vm = exec.settle(vm, true).await.unwrap();
        let ctl = vm.ctl.clone().expect("a control channel");
        assert!(vm.ballooned, "the balloon was asked to inflate");
        let mut held = None;
        for _ in 0..300 {
            held = ctl.balloon_mib(key.mem_mib).await.unwrap();
            if held.is_none_or(|h| h + pool::IDLE_MIB + 16 >= key.mem_mib) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eprintln!("the balloon holds {held:?} MiB of {}", key.mem_mib);
        if let Some(h) = held {
            assert!(
                h + pool::IDLE_MIB + 16 >= key.mem_mib,
                "the balloon holds {h} MiB of {}",
                key.mem_mib
            );
        }
        // And gives it all back for a task.
        ctl.set_guest_memory(key.mem_mib, key.mem_mib)
            .await
            .unwrap();
        for _ in 0..300 {
            if ctl
                .balloon_mib(key.mem_mib)
                .await
                .unwrap()
                .is_none_or(|h| h < 16)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the balloon did not deflate");
    }

    /// The release gate's snapshot (1.24): a guest restored from a
    /// snapshot is ready well before a booted one, and a task's first run
    /// on it sees the host's time, not the time it was saved at. Needs a
    /// VM directory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vm_a_snapshot_restores_faster_than_a_boot() {
        let Some((exec, image)) = test_exec("snap").await else {
            return;
        };
        let Some(snaps) = exec.snaps.clone() else {
            eprintln!("skipping: no snapshots here (vz, or QEMU with KVM)");
            return;
        };
        // A 128 MiB task's size, so the run below finds the snapshot.
        let key = PoolKey {
            digest: image.digest.clone(),
            vcpus: 1,
            mem_mib: 128 + VM_OVERHEAD_MIB,
            net: exec.cards_always(),
        };
        let vmm = if key.net {
            exec.net_vmm.clone().unwrap()
        } else {
            exec.vmm.clone()
        };
        let sk = exec.snap_key(&key, &vmm).expect("a snapshot key");
        snaps.discard(&sk);

        let t = Instant::now();
        let cold = exec
            .spawn_warm(&key, &image.rootfs, &vmm, None)
            .await
            .unwrap();
        let cold = exec.settle(cold, false).await.unwrap();
        let cold_ms = t.elapsed().as_millis();
        drop(cold);

        assert!(snaps.start(&sk));
        exec.save_snapshot(&snaps, &sk, &vmm).await.unwrap();
        snaps.made(&sk);
        let saved = snaps.ready(&sk).expect("the snapshot is kept");
        assert!(snap::fit_image(&image.rootfs).unwrap());
        // Saved before the restore, by more than the test's slack.
        tokio::time::sleep(Duration::from_secs(3)).await;

        let t = Instant::now();
        let vm = exec
            .spawn_warm(&key, &image.rootfs, &vmm, Some(&saved))
            .await
            .unwrap();
        let vm = exec.settle(vm, false).await.unwrap();
        let restored_ms = t.elapsed().as_millis();
        eprintln!("ready after a boot: {cold_ms} ms; from the snapshot: {restored_ms} ms");
        assert!(vm.restored);
        assert!(
            restored_ms < cold_ms,
            "a restore ({restored_ms} ms) should beat a boot ({cold_ms} ms)"
        );
        drop(vm);

        // A task, which finds no warm guest and gets one from the
        // snapshot: its clock is the host's.
        let spec = DockerSpec {
            image: std::env::var("PUMASI_TEST_VM_IMAGE").unwrap_or_else(|_| "busybox:1.36".into()),
            command: vec!["sh".into(), "-c".into(), "date +%s".into()],
            ..Default::default()
        };
        let limits = Limits {
            memory_bytes: 128 << 20,
            timeout_ms: 120_000,
            cpu_millis: Some(1000),
            ..Default::default()
        };
        let task = TaskRef {
            job: pumasi_proto::job::JobId(1),
            index: 0,
            attempt: 0,
            check: false,
        };
        let r = exec
            .run(
                task,
                &spec,
                &TaskInput::default(),
                &[],
                &limits,
                Arc::default(),
            )
            .await;
        // The outcome only: a run's result is not for logs.
        assert_eq!(r.outcome, Outcome::Exited(0));
        let guest: u64 = String::from_utf8_lossy(&r.stdout).trim().parse().unwrap();
        let host = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(host.abs_diff(guest) <= 2, "guest {guest}, host {host}");
    }

    #[test]
    fn limits_match_the_guest() {
        use pumasi_proto::job::{MAX_OUTPUT_BYTES, MAX_OUTPUT_FILES_BYTES};
        assert_eq!(pumasi_guest::MAX_STREAM_BYTES as usize, MAX_OUTPUT_BYTES);
        assert_eq!(
            pumasi_guest::MAX_OUTPUT_FILES_BYTES as usize,
            MAX_OUTPUT_FILES_BYTES
        );
    }

    #[test]
    fn run_spec_follows_docker_semantics() {
        let config = ContainerConfig {
            env: Some(vec!["PATH=/opt/bin:/usr/bin".into(), "A=image".into()]),
            entrypoint: Some(vec!["/entry".into()]),
            cmd: Some(vec!["default".into()]),
            working_dir: Some("/app".into()),
            user: Some("app".into()),
        };
        let spec = DockerSpec {
            image: "x".into(),
            ..Default::default()
        };
        let input = TaskInput {
            env: [("A".to_string(), "job".to_string())].into(),
            ..Default::default()
        };
        let s = run_spec(&config, &spec, &input);
        assert_eq!(s.argv, vec!["/entry", "default"]);
        assert!(s.env.contains(&"A=job".to_string()));
        assert!(!s.env.contains(&"A=image".to_string()));
        assert!(s.env.contains(&"PATH=/opt/bin:/usr/bin".to_string()));
        assert_eq!(s.workdir, "/input");
        assert_eq!(s.user, "app");
        let spec = DockerSpec {
            command: vec!["python".into()],
            ..spec
        };
        let input = TaskInput {
            args: vec!["main.py".into()],
            ..Default::default()
        };
        assert_eq!(
            run_spec(&config, &spec, &input).argv,
            vec!["/entry", "python", "main.py"]
        );
    }

    #[test]
    fn output_disk_roundtrip() {
        let dir = TempDir::new("microvm-test").unwrap();
        let path = dir.path().join("out.img");
        make_output_disk(&path, OUTPUT_DISK_BYTES).unwrap();
        assert!(
            read_output_disk(&path, None).unwrap().is_none(),
            "empty disk"
        );
        // Write what a guest would, including entries the host must ignore.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut b = tar::Builder::new(f);
        tar_entry(&mut b, STDOUT_ENTRY, b"hello\n").unwrap();
        tar_entry(&mut b, "output/b.txt", b"b").unwrap();
        tar_entry(&mut b, "output/a/x.txt", b"x").unwrap();
        // A hostile guest can write names tar's builder would refuse.
        let mut h = tar::Header::new_old();
        h.as_old_mut().name[..16].copy_from_slice(b"output/../escape");
        h.set_size(2);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        h.set_cksum();
        b.append(&h, &b"no"[..]).unwrap();
        let result = GuestResult {
            outcome: GuestOutcome::Exited(3),
            stdout_dropped: 0,
            stderr_dropped: 5,
            files_dropped: 0,
        };
        tar_entry(&mut b, RESULT_ENTRY, &serde_json::to_vec(&result).unwrap()).unwrap();
        b.into_inner().unwrap();
        let out = read_output_disk(&path, None).unwrap().unwrap();
        assert_eq!(out.result, result);
        assert_eq!(out.stdout, b"hello\n");
        let paths: Vec<&str> = out.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a/x.txt", "b.txt"]);
    }

    #[test]
    fn live_output_follows_the_console() {
        use pumasi_guest::live_frame;
        let live = LiveOutput::default();
        let mut t = LiveTail::new(PathBuf::new(), live.clone());
        let console = format!(
            "[    0.5] some kernel line\r\npumasi-guest: starting\r\n{}{}",
            live_frame(1, 0, b"hel").replace('\n', "\r\n"),
            live_frame(2, 0, b"oops\n"),
        );
        let second = live_frame(1, 3, b"lo\n");
        // A line split across two reads.
        let (a, b) = second.split_at(10);
        t.feed(console.as_bytes());
        t.feed(a.as_bytes());
        assert_eq!(live.take(), (b"hel".to_vec(), b"oops\n".to_vec()));
        t.feed(b.as_bytes());
        assert_eq!(live.take(), (b"lo\n".to_vec(), vec![]));
        // A lost line: stdout stops being live, stderr goes on.
        t.feed(live_frame(1, 100, b"later").as_bytes());
        t.feed(live_frame(1, 6, b"x").as_bytes());
        t.feed(live_frame(2, 5, b"more").as_bytes());
        assert_eq!(live.take(), (vec![], b"more".to_vec()));
    }

    #[test]
    fn live_output_follows_the_output_disk() {
        use pumasi_guest::{live_data_at, live_head, live_region_at};
        let dir = TempDir::new("microvm-test").unwrap();
        let path = dir.path().join("out.img");
        let spec = RunSpec {
            live: true,
            live_disk: true,
            ..Default::default()
        };
        make_output_disk(&path, spec.output_disk_bytes()).unwrap();
        let region = live_region_at(std::fs::metadata(&path).unwrap().len()).unwrap();
        let live = LiveOutput::default();
        let mut t = LiveTail::new(dir.path().join("no-console"), live.clone())
            .with_disk(Some(path.clone()));
        // No header yet: nothing.
        t.poll();
        assert_eq!(live.take(), (vec![], vec![]));
        let out: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        write_at(&path, live_data_at(region, 0), &out).unwrap();
        write_at(&path, live_data_at(region, 1), b"err").unwrap();
        // Data the header does not count yet is not read.
        write_at(&path, region, &live_head(3000, 2)).unwrap();
        t.poll();
        assert_eq!(live.take(), (out[..3000].to_vec(), b"er".to_vec()));
        write_at(&path, region, &live_head(5000, 3)).unwrap();
        t.poll();
        assert_eq!(live.take(), (out[3000..].to_vec(), b"r".to_vec()));
        t.poll();
        assert_eq!(live.take(), (vec![], vec![]));
        // The result at the start of the disk still reads.
        assert!(read_output_disk(&path, None).unwrap().is_none());
    }

    #[test]
    fn input_disk_has_role_spec_and_files() {
        let dir = TempDir::new("microvm-test").unwrap();
        let path = dir.path().join("in.tar");
        let spec = RunSpec {
            argv: vec!["true".into()],
            ..Default::default()
        };
        let shared = vec![FileEntry {
            path: "a.txt".into(),
            data: b"shared".to_vec(),
        }];
        write_input_disk(&path, &spec, b"in", &shared, &[], &[], &[]).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len() % 4096, 0);
        let mut ar = tar::Archive::new(std::fs::File::open(&path).unwrap());
        let names: Vec<String> = ar
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![DISK_ROLE_ENTRY, SPEC_ENTRY, STDIN_ENTRY, "input/a.txt"]
        );
        let bad = vec![FileEntry {
            path: "../x".into(),
            data: vec![],
        }];
        assert!(write_input_disk(&path, &spec, b"", &bad, &[], &[], &[]).is_err());
    }
}
