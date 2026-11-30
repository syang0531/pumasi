//! Virtual machine monitors the microVM executor can drive, and the pieces
//! every boot needs (initramfs, kernel command line).

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, bail};
use serde::Serialize;

/// Which VMM boots the VMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// Firecracker (Linux with KVM). The default where it is installed.
    Firecracker,
    /// QEMU's `microvm` machine (x86_64) or `virt` machine (aarch64), with
    /// KVM or HVF when available and software emulation otherwise.
    Qemu,
    /// Apple's Virtualization.framework (macOS 11+), run in the signed
    /// helper. The default on macOS.
    Vz,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Backend::Firecracker => "firecracker",
            Backend::Qemu => "qemu",
            Backend::Vz => "vz",
        })
    }
}

impl FromStr for Backend {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "firecracker" => Ok(Backend::Firecracker),
            "qemu" => Ok(Backend::Qemu),
            "vz" => Ok(Backend::Vz),
            _ => bail!("unknown VM backend {s:?} (expected firecracker, qemu or vz)"),
        }
    }
}

/// One virtio block device.
#[derive(Debug, Clone)]
pub struct Disk {
    pub path: PathBuf,
    pub read_only: bool,
}

/// Everything needed to boot one VM.
#[derive(Debug, Clone)]
pub struct VmSpec {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    /// `build` or `run`, passed to the guest as `pumasi.mode`.
    pub mode: &'static str,
    pub disks: Vec<Disk>,
    pub vcpus: u32,
    pub mem_mib: u64,
    /// A network card whose frames go to this gateway (QEMU and vz; see
    /// [`super::net`]).
    pub net: Option<std::net::SocketAddr>,
    /// Firecracker: the TAP device the card uses, which the agent joined
    /// to the gateway at `net` (1.18, see [`super::tap`]).
    pub tap: Option<String>,
    /// PCI devices bound to `vfio-pci` to pass through (QEMU on Linux
    /// only). The VM then gets a PCI machine (q35) instead of `microvm`.
    pub pci: Vec<String>,
    /// Start it as a confidential VM (QEMU with KVM on Linux only): its
    /// memory encrypted, the kernel, initramfs and command line measured
    /// by the firmware (phase 16).
    pub tee: Option<TeeVm>,
    /// A control socket at this path (QEMU's QMP, Firecracker's API) and a
    /// balloon device the agent can shrink the guest with (1.24). vz takes
    /// its balloon target from a file in the VM directory instead.
    pub ctl: Option<PathBuf>,
    /// Start from a saved VM instead of booting (1.24): QEMU loads this
    /// state file (`-incoming`); Firecracker starts with only its API
    /// socket, and the agent loads the snapshot through it.
    pub restore: Option<PathBuf>,
}

/// A SEV-SNP or TDX guest's firmware and settings.
#[derive(Debug, Clone)]
pub struct TeeVm {
    pub kind: pumasi_guest::seal::TeeKind,
    /// OVMF built for it (AMD SEV's `AmdSev` build, or TDX's).
    pub firmware: PathBuf,
    /// SEV-SNP: the C-bit position (51 on Milan, Genoa and Turin).
    pub cbitpos: u32,
}

#[derive(Debug, Clone)]
pub struct Vmm {
    pub backend: Backend,
    pub bin: PathBuf,
    /// QEMU only: the host has KVM, HVF or WHPX for it.
    pub accelerated: bool,
    /// The host's TSC rate, passed to accelerated guests that have no
    /// paravirtual clock (WHPX), so they need not calibrate it.
    pub tsc_khz: Option<u64>,
}

/// The machine QEMU runs on: what its command line depends on. Tests build
/// the command lines of other hosts with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub x86: bool,
    pub windows: bool,
    pub macos: bool,
}

impl Host {
    pub const fn current() -> Self {
        Self {
            x86: cfg!(target_arch = "x86_64"),
            windows: cfg!(windows),
            macos: cfg!(target_os = "macos"),
        }
    }
}

/// QEMU's hardware accelerator on this host.
pub fn qemu_accel(host: Host) -> &'static str {
    if host.macos {
        "hvf"
    } else if host.windows && host.x86 {
        // The in-kernel (Hyper-V) local APIC trips up Linux guests on some
        // Windows builds; QEMU's own interrupt controllers always work.
        "whpx,kernel-irqchip=off"
    } else if host.windows {
        // Arm (QEMU 11+): the interrupt controller is Hyper-V's GICv3
        // (`whpx-arm-gicv3`); QEMU has no other one for WHPX.
        "whpx"
    } else {
        "kvm"
    }
}

/// Where QEMU writes the guest console when it cannot use its stdout.
pub const SERIAL_LOG: &str = "serial.log";

impl Vmm {
    /// The VMM command for `spec`. Writes any config file into `dir`.
    pub fn command(&self, spec: &VmSpec, dir: &Path) -> Result<tokio::process::Command> {
        if self.backend != Backend::Qemu && (!spec.pci.is_empty() || spec.tee.is_some()) {
            bail!("{} cannot give a VM GPUs or a TEE; QEMU can", self.backend);
        }
        // Firecracker's cards need TAP devices; QEMU's and vz's reach the
        // gateway without them.
        if self.backend == Backend::Firecracker && spec.net.is_some() && spec.tap.is_none() {
            bail!(
                "Firecracker cannot give a VM a network card here (it needs a TAP device, which takes root); QEMU can"
            );
        }
        match self.backend {
            Backend::Firecracker => self.firecracker(spec, dir),
            Backend::Qemu => Ok(self.qemu(spec, dir, Host::current())),
            Backend::Vz => self.vz(spec, dir),
        }
    }

    /// The signed helper with a JSON config: `pumasi-vz __vz-run vz.json`.
    fn vz(&self, spec: &VmSpec, dir: &Path) -> Result<tokio::process::Command> {
        let config = super::vz::VzConfig {
            kernel: spec.kernel.clone(),
            initrd: spec.initrd.clone(),
            // The console is virtio (hvc0). Virtualization.framework boots a
            // rebooting guest again: the guest powers off instead.
            cmdline: cmdline(
                &[
                    "console=hvc0",
                    "panic=1",
                    &format!(
                        "{}={}",
                        pumasi_guest::EXIT_PARAM,
                        pumasi_guest::EXIT_POWER_OFF
                    ),
                ],
                spec.mode,
            ),
            disks: spec
                .disks
                .iter()
                .map(|d| (d.path.clone(), d.read_only))
                .collect(),
            cpus: spec.vcpus,
            mem_mib: spec.mem_mib,
            net: spec.net,
            balloon: spec
                .ctl
                .is_some()
                .then(|| dir.join(super::vz::BALLOON_FILE)),
        };
        if spec.restore.is_some() {
            bail!("vz cannot restore a saved VM before macOS 14");
        }
        let path = dir.join("vz.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&config)?)
            .with_context(|| format!("write {}", path.display()))?;
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.arg(super::vz::RUN_ARG).arg(&path);
        Ok(cmd)
    }

    fn firecracker(&self, spec: &VmSpec, dir: &Path) -> Result<tokio::process::Command> {
        #[derive(Serialize)]
        struct BootSource {
            kernel_image_path: PathBuf,
            initrd_path: PathBuf,
            boot_args: String,
        }
        #[derive(Serialize)]
        struct Drive {
            drive_id: String,
            path_on_host: PathBuf,
            is_root_device: bool,
            is_read_only: bool,
        }
        #[derive(Serialize)]
        struct Machine {
            vcpu_count: u32,
            mem_size_mib: u64,
            smt: bool,
        }
        #[derive(Serialize)]
        struct NetIface {
            iface_id: String,
            guest_mac: String,
            host_dev_name: String,
        }
        #[derive(Serialize)]
        struct Balloon {
            amount_mib: u64,
            deflate_on_oom: bool,
            stats_polling_interval_s: u32,
        }
        #[derive(Serialize)]
        struct Config {
            #[serde(rename = "boot-source")]
            boot_source: BootSource,
            drives: Vec<Drive>,
            #[serde(rename = "machine-config")]
            machine: Machine,
            #[serde(rename = "network-interfaces", skip_serializing_if = "Vec::is_empty")]
            net: Vec<NetIface>,
            #[serde(skip_serializing_if = "Option::is_none")]
            balloon: Option<Balloon>,
        }
        // A restored snapshot gets its devices from the snapshot: only
        // the API socket, through which the agent loads it.
        if spec.restore.is_some() {
            let sock = spec
                .ctl
                .as_ref()
                .context("restoring a Firecracker snapshot needs its API socket")?;
            let _ = std::fs::remove_file(sock);
            let mut cmd = tokio::process::Command::new(&self.bin);
            cmd.arg("--api-sock").arg(sock).args(["--level", "Warning"]);
            return Ok(cmd);
        }
        let mut args = vec!["console=ttyS0", "reboot=k", "panic=1"];
        if cfg!(target_arch = "x86_64") {
            args.extend(["pci=off", "i8042.noaux", "i8042.nomux", "i8042.dumbkbd"]);
        }
        let config = Config {
            boot_source: BootSource {
                kernel_image_path: spec.kernel.clone(),
                initrd_path: spec.initrd.clone(),
                boot_args: cmdline(&args, spec.mode),
            },
            drives: spec
                .disks
                .iter()
                .enumerate()
                .map(|(i, d)| Drive {
                    drive_id: format!("d{i}"),
                    path_on_host: d.path.clone(),
                    is_root_device: false,
                    is_read_only: d.read_only,
                })
                .collect(),
            machine: Machine {
                vcpu_count: spec.vcpus,
                mem_size_mib: spec.mem_mib,
                smt: false,
            },
            net: spec
                .tap
                .iter()
                .map(|t| NetIface {
                    iface_id: "eth0".into(),
                    guest_mac: super::net::GUEST_MAC.into(),
                    host_dev_name: t.clone(),
                })
                .collect(),
            // The balloon's statistics say how much it holds.
            balloon: spec.ctl.as_ref().map(|_| Balloon {
                amount_mib: 0,
                deflate_on_oom: true,
                stats_polling_interval_s: 1,
            }),
        };
        let path = dir.join("firecracker.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&config)?)
            .with_context(|| format!("write {}", path.display()))?;
        let mut cmd = tokio::process::Command::new(&self.bin);
        match &spec.ctl {
            Some(sock) => {
                let _ = std::fs::remove_file(sock);
                cmd.arg("--api-sock").arg(sock);
            }
            None => {
                cmd.arg("--no-api");
            }
        }
        cmd.arg("--config-file")
            .arg(&path)
            .args(["--level", "Warning"]);
        Ok(cmd)
    }

    fn qemu(&self, spec: &VmSpec, dir: &Path, host: Host) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.bin);
        let x86 = host.x86;
        // Passed-through GPUs need a PCI bus; the other devices then sit on
        // it too.
        let pci = !spec.pci.is_empty() || spec.tee.is_some();
        let transport = if pci { "pci" } else { "device" };
        if let Some(t) = &spec.tee {
            tee_machine(&mut cmd, t, spec.mem_mib);
        } else if pci {
            cmd.args(["-M", if x86 { "q35" } else { "virt" }]);
        } else if x86 && host.macos && self.accelerated {
            // HVF: no kvm-clock and no fixed TSC rate on the command line,
            // so the guest calibrates its TSC against the PIT.
            cmd.args(["-M", "microvm"]);
        } else if x86 {
            // The 8259 is never programmed by this kernel (no legacy PIC in
            // its ACPI tables), so a PIT tick that gets through arrives as
            // vector 0: a divide error that panics the boot, or kills
            // whatever runs then. Whether it gets through depends on timing,
            // which made TCG and WHPX boots fail on some machines only, as
            // with KVM's in-kernel one. The local APIC timer, with kvm-clock
            // or the fixed TSC rate below, is all the guest needs.
            cmd.args(["-M", "microvm,pic=off,pit=off"]);
        } else if host.windows {
            // WHPX on Arm has only Hyper-V's GICv3; TCG, the fallback,
            // emulates one too.
            cmd.args(["-M", "virt,gic-version=3"]);
        } else {
            cmd.args(["-M", "virt"]);
        }
        // Escape hatches for trying other settings on a new machine, e.g.
        // PUMASI_QEMU_ACCEL=tcg or PUMASI_QEMU_ACCEL=whpx.
        let accel = std::env::var("PUMASI_QEMU_ACCEL").ok();
        let whpx = host.windows
            && match &accel {
                Some(a) => a.starts_with("whpx"),
                None => self.accelerated,
            };
        match &accel {
            Some(a) => {
                cmd.args(["-accel", a]);
            }
            None => {
                if self.accelerated {
                    cmd.args(["-accel", qemu_accel(host)]);
                }
                cmd.args(["-accel", "tcg"]);
            }
        }
        // WHPX takes CPUID leaf 1 from QEMU's CPU model, and `max` there is
        // TCG's feature list; Nehalem is the x86-64-v2 baseline every
        // machine with WHPX has.
        let cpu = std::env::var("PUMASI_QEMU_CPU").unwrap_or_else(|_| {
            match spec.tee.as_ref().map(|t| t.kind) {
                // SEV-SNP guests take the host's CPUID as the firmware
                // checks it; TDX's module filters it.
                Some(_) => "host",
                None if whpx && x86 => "Nehalem",
                // Arm: `max` is the host's CPU under WHPX, as under KVM
                // and HVF, and still works when QEMU falls back to TCG.
                None => "max",
            }
            .into()
        });
        cmd.args(["-cpu", &cpu])
            .args(["-m", &spec.mem_mib.to_string()])
            .args(["-smp", &spec.vcpus.to_string()])
            .args(["-nodefaults", "-no-user-config", "-no-reboot"])
            .args(["-display", "none"]);
        // QEMU's stdio console polls the console's input handle, which a
        // service or a redirected NUL stdin does not have: on Windows the
        // console goes to a file.
        let serial_log = format!("{}", dir.join(SERIAL_LOG).display());
        let console = if x86 {
            if host.windows {
                cmd.arg("-serial").arg(format!("file:{serial_log}"));
            } else {
                cmd.args(["-serial", "stdio"]);
            }
            "console=ttyS0"
        } else {
            // The pinned Arm kernels have no PL011 driver (the `virt`
            // machine's UART), but a virtio console, as under
            // Virtualization.framework.
            let chardev = if host.windows {
                format!("file,id=con0,path={}", serial_log.replace(',', ",,"))
            } else {
                "stdio,id=con0".to_string()
            };
            cmd.arg("-chardev")
                .arg(chardev)
                .arg("-device")
                .arg(format!("virtio-serial-{transport}"))
                .arg("-device")
                .arg("virtconsole,chardev=con0");
            "console=hvc0"
        };
        cmd.arg("-kernel")
            .arg(&spec.kernel)
            .arg("-initrd")
            .arg(&spec.initrd);
        // The guest ends the VM by rebooting, which `-no-reboot` turns into
        // QEMU exiting. A triple fault (`reboot=t`) does that everywhere but
        // under WHPX, which reports it as an unrecoverable exception and
        // leaves QEMU hanging; the microvm machine's ACPI reset register
        // (`reboot=a`) is a clean reset request there.
        let reboot = if whpx && x86 { "reboot=a" } else { "reboot=t" };
        let mut args = vec![console.to_string(), reboot.into(), "panic=1".into()];
        if x86 && (!self.accelerated || whpx) {
            // Without KVM there is no kvm-clock, and calibrating the TSC
            // against the emulated timers sometimes hangs the boot. Under
            // WHPX the guest reads the host's TSC, whose rate we measured.
            let khz = self.tsc_khz.filter(|_| whpx).unwrap_or(2_000_000);
            args.push(format!("tsc_early_khz={khz}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cmd.arg("-append").arg(cmdline(&args, spec.mode));
        for (i, d) in spec.disks.iter().enumerate() {
            // QEMU wants commas in file names doubled.
            let file = d.path.display().to_string().replace(',', ",,");
            let ro = if d.read_only { "on" } else { "off" };
            // A confidential guest's devices reach only shared memory,
            // through the IOMMU (bounce buffers).
            let iommu = if spec.tee.is_some() {
                ",disable-legacy=on,iommu_platform=on"
            } else {
                ""
            };
            cmd.arg("-drive")
                .arg(format!(
                    "id=d{i},file={file},format=raw,if=none,readonly={ro}"
                ))
                .arg("-device")
                .arg(format!("virtio-blk-{transport},drive=d{i}{iommu}"));
        }
        if let Some(gw) = spec.net {
            cmd.arg("-netdev")
                .arg(format!("socket,id=n0,connect={gw}"))
                .arg("-device")
                .arg(format!(
                    "virtio-net-{transport},netdev=n0,mac={}",
                    super::net::GUEST_MAC
                ));
        }
        for addr in &spec.pci {
            cmd.arg("-device").arg(format!("vfio-pci,host={addr}"));
        }
        // The monitor and a balloon (1.24), and a saved VM to start from.
        if let Some(sock) = &spec.ctl {
            let sock = sock.display().to_string().replace(',', ",,");
            cmd.arg("-qmp")
                .arg(format!("unix:{sock},server=on,wait=off"))
                .arg("-device")
                .arg(format!("virtio-balloon-{transport},deflate-on-oom=on"));
        }
        if let Some(state) = &spec.restore {
            cmd.arg("-incoming").arg(format!(
                "file:{}",
                state.display().to_string().replace(',', ",,")
            ));
        }
        // More QEMU arguments, for trying settings on a new machine.
        if let Ok(extra) = std::env::var("PUMASI_QEMU_ARGS") {
            cmd.args(extra.split_whitespace());
        }
        cmd
    }
}

/// The machine of a confidential VM: q35 with its memory in a memfd the
/// TEE encrypts, and the firmware that measures the kernel, initramfs and
/// command line (`kernel-hashes`) before it boots them.
fn tee_machine(cmd: &mut tokio::process::Command, t: &TeeVm, mem_mib: u64) {
    use pumasi_guest::seal::TeeKind;
    let mem = format!("memory-backend-memfd,id=ram0,size={mem_mib}M,share=true,prealloc=false");
    match t.kind {
        TeeKind::SevSnp => {
            cmd.args([
                "-M",
                "q35,confidential-guest-support=sev0,memory-backend=ram0,vmport=off",
            ])
            .args(["-object", &mem])
            .arg("-object")
            .arg(format!(
                "sev-snp-guest,id=sev0,cbitpos={},reduced-phys-bits=1,kernel-hashes=on",
                t.cbitpos
            ));
        }
        TeeKind::Tdx | TeeKind::Test => {
            // TDX quotes come from the host's quote generation service
            // (QGS on vsock port 4050).
            cmd.args([
                "-M",
                "q35,kernel-irqchip=split,confidential-guest-support=tdx0,hpet=off",
            ])
            .args([
                "-object",
                r#"{"qom-type":"tdx-guest","id":"tdx0","quote-generation-socket":{"type":"vsock","cid":"2","port":"4050"}}"#,
            ]);
        }
    }
    cmd.arg("-bios").arg(&t.firmware);
}

fn cmdline(base: &[&str], mode: &str) -> String {
    let mut parts: Vec<String> = base.iter().map(|s| s.to_string()).collect();
    parts.extend(
        ["quiet", "loglevel=3", "random.trust_cpu=on", "rdinit=/init"]
            .iter()
            .map(|s| s.to_string()),
    );
    parts.push(format!("{}={mode}", pumasi_guest::MODE_PARAM));
    // Debugging aid, e.g. PUMASI_VM_KERNEL_ARGS="loglevel=7".
    if let Ok(extra) = std::env::var("PUMASI_VM_KERNEL_ARGS") {
        parts.extend(extra.split_whitespace().map(String::from));
    }
    parts.join(" ")
}

/// Looks for a program in `dir`, then on `PATH`, then in `extra` dirs.
pub fn find_program(name: &str, dir: Option<&Path>, extra: &[&str]) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let name = name.as_str();
    let exe = |p: PathBuf| p.is_file().then_some(p);
    if let Some(found) = dir.and_then(|d| exe(d.join(name))) {
        return Some(found);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(extra.iter().map(PathBuf::from))
        .find_map(|d| exe(d.join(name)))
}

/// QEMU's system emulator for this machine's architecture.
pub fn qemu_name() -> String {
    format!("qemu-system-{}", std::env::consts::ARCH)
}

/// True when this process may open `/dev/kvm`.
pub fn kvm_usable() -> bool {
    cfg!(target_os = "linux")
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
}

/// A newc cpio archive holding the guest init as `/init`, the directories
/// it mounts onto, and `/dev/console` (so the kernel gives init a console).
pub fn initramfs(init: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ino = 1;
    let mut add = |name: &str, mode: u32, rdev: (u32, u32), data: &[u8]| {
        let header = format!(
            "070701{ino:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            0,
            0,
            1,
            0,
            data.len(),
            0,
            0,
            rdev.0,
            rdev.1,
            name.len() + 1,
            0
        );
        ino += 1;
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    };
    for dir in ["dev", "proc", "sys", "newroot", "lower", "scratch"] {
        add(dir, 0o040755, (0, 0), &[]);
    }
    add("dev/console", 0o020600, (5, 1), &[]);
    add("init", 0o100755, (0, 0), init);
    add("TRAILER!!!", 0, (0, 0), &[]);
    // QEMU's microvm machine loads the initramfs at the top of memory,
    // page aligned below `RAM - size`, which is also where its ACPI tables
    // go: with some sizes the archive's last page covers them, the kernel
    // finds no ACPI and so no virtio disks. A whole number of pages keeps
    // the last page free. The kernel skips the zeros after the trailer.
    out.resize(out.len().next_multiple_of(4096), 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initramfs_layout() {
        let cpio = initramfs(b"\x7fELF-fake");
        assert!(cpio.starts_with(b"070701"));
        assert_eq!(cpio.len() % 4096, 0);
        let text = String::from_utf8_lossy(&cpio);
        for name in ["dev/console", "init", "newroot", "TRAILER!!!"] {
            assert!(text.contains(name), "{name} missing");
        }
    }

    #[test]
    fn qemu_command_line() {
        let vmm = Vmm {
            backend: Backend::Qemu,
            bin: "qemu".into(),
            accelerated: false,
            tsc_khz: None,
        };
        let spec = VmSpec {
            kernel: "/k".into(),
            initrd: "/i".into(),
            mode: "run",
            disks: vec![Disk {
                path: "/a,b.img".into(),
                read_only: true,
            }],
            vcpus: 2,
            mem_mib: 300,
            net: None,
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        let args = |spec: &VmSpec| -> String {
            let cmd = vmm.command(spec, Path::new("/tmp")).unwrap();
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let joined = args(&spec);
        assert!(joined.contains("-no-reboot"));
        assert!(joined.contains("file=/a,,b.img,format=raw,if=none,readonly=on"));
        assert!(joined.contains("virtio-blk-device,drive=d0"));
        assert!(joined.contains("pumasi.mode=run"));
        assert!(joined.contains("-smp 2"));
        assert!(!joined.contains("-accel kvm"));
        assert!(!joined.contains("-netdev"), "no network by default");
        if cfg!(target_arch = "x86_64") {
            // No legacy timer whose ticks would arrive as vector 0.
            assert!(joined.contains("-M microvm,pic=off,pit=off"), "{joined}");
        }

        let net = VmSpec {
            net: Some("127.0.0.1:4567".parse().unwrap()),
            tap: None,
            ..spec.clone()
        };
        let joined = args(&net);
        assert!(joined.contains("-netdev socket,id=n0,connect=127.0.0.1:4567"));
        assert!(joined.contains("virtio-net-device,netdev=n0,mac=52:54:00:12:34:56"));

        let gpu = VmSpec {
            pci: vec!["0000:01:00.0".into()],
            ..spec.clone()
        };
        let joined = args(&gpu);
        assert!(joined.contains("vfio-pci,host=0000:01:00.0"));
        assert!(joined.contains("virtio-blk-pci,drive=d0"), "{joined}");
        if cfg!(target_arch = "x86_64") {
            assert!(joined.contains("-M q35"));
        }

        let fc = Vmm {
            backend: Backend::Firecracker,
            ..vmm.clone()
        };
        assert!(fc.command(&net, Path::new("/tmp")).is_err());

        // A warm guest's monitor and balloon, and a restore (1.24).
        let warm = VmSpec {
            ctl: Some("/s/q.sock".into()),
            restore: Some("/snap/state".into()),
            ..spec.clone()
        };
        let joined = args(&warm);
        assert!(
            joined.contains("-qmp unix:/s/q.sock,server=on,wait=off"),
            "{joined}"
        );
        assert!(joined.contains("-device virtio-balloon-device,deflate-on-oom=on"));
        assert!(joined.ends_with("-incoming file:/snap/state"), "{joined}");
        assert!(!args(&spec).contains("-qmp"));

        // Firecracker: the API socket instead of `--no-api`, a balloon in
        // the config, and only the socket for a restore.
        let dir = crate::tempdir::TempDir::new("fc-cmd").unwrap();
        let fc_args = |s: &VmSpec| -> Vec<String> {
            fc.command(s, dir.path())
                .unwrap()
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let warm = VmSpec {
            ctl: Some(dir.path().join("fc.sock")),
            ..spec.clone()
        };
        let a = fc_args(&warm);
        assert_eq!(a[0], "--api-sock");
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("firecracker.json")).unwrap())
                .unwrap();
        assert_eq!(config["balloon"]["deflate_on_oom"], true);
        assert_eq!(fc_args(&spec)[0], "--no-api");
        let restore = VmSpec {
            restore: Some("/snap/vmstate".into()),
            ..warm
        };
        let a = fc_args(&restore);
        assert_eq!(a.len(), 4, "{a:?}");
        assert!(!a.contains(&"--config-file".to_string()));
    }

    #[test]
    fn qemu_on_windows_arm() {
        let vmm = Vmm {
            backend: Backend::Qemu,
            bin: "qemu".into(),
            accelerated: true,
            tsc_khz: None,
        };
        let spec = VmSpec {
            kernel: "/k".into(),
            initrd: "/i".into(),
            mode: "run",
            disks: vec![Disk {
                path: "/a.img".into(),
                read_only: true,
            }],
            vcpus: 2,
            mem_mib: 300,
            net: Some("127.0.0.1:4567".parse().unwrap()),
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        let line = |host: Host| -> String {
            vmm.qemu(&spec, Path::new("/run/a,b"), host)
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let arm = Host {
            x86: false,
            windows: true,
            macos: false,
        };
        let joined = line(arm);
        assert!(joined.contains("-M virt,gic-version=3"), "{joined}");
        // WHPX first, then TCG should QEMU not manage WHPX here.
        assert!(joined.contains("-accel whpx -accel tcg"), "{joined}");
        assert!(!joined.contains("kernel-irqchip"), "{joined}");
        assert!(joined.contains("-cpu max"), "{joined}");
        assert!(!joined.contains("Nehalem"), "{joined}");
        // A virtio console into the file the agent watches.
        let log = Path::new("/run/a,b").join(SERIAL_LOG).display().to_string();
        assert!(
            joined.contains(&format!(
                "-chardev file,id=con0,path={}",
                log.replace(',', ",,")
            )),
            "{joined}"
        );
        assert!(joined.contains("-device virtio-serial-device -device virtconsole,chardev=con0"));
        assert!(joined.contains("console=hvc0"), "{joined}");
        assert!(!joined.contains("tsc_early_khz"), "{joined}");
        assert!(!joined.contains("reboot=a"), "{joined}");
        assert!(!joined.contains(" -serial "), "{joined}");
        assert!(joined.contains("virtio-blk-device,drive=d0"));
        assert!(joined.contains("virtio-net-device,netdev=n0"));

        // Windows on x86 is as it was.
        let x86 = Host {
            x86: true,
            windows: true,
            macos: false,
        };
        let joined = line(x86);
        assert!(joined.contains("-M microvm,pic=off,pit=off"), "{joined}");
        assert!(joined.contains("-accel whpx,kernel-irqchip=off -accel tcg"));
        assert!(joined.contains("-cpu Nehalem"), "{joined}");
        assert!(joined.contains("console=ttyS0"));
        assert!(joined.contains("reboot=a"));
        assert!(joined.contains("-serial file:"));

        // Linux on Arm: KVM, and the virtio console on stdio.
        let linux_arm = Host {
            x86: false,
            windows: false,
            macos: false,
        };
        let joined = line(linux_arm);
        assert!(joined.contains("-M virt -accel kvm -accel tcg"), "{joined}");
        assert!(joined.contains("-chardev stdio,id=con0"), "{joined}");
        assert!(joined.contains("console=hvc0"));
    }

    #[test]
    fn vz_command_writes_its_config() {
        let dir = crate::tempdir::TempDir::new("vz").unwrap();
        let vmm = Vmm {
            backend: Backend::Vz,
            bin: "/vm/pumasi-vz".into(),
            accelerated: true,
            tsc_khz: None,
        };
        let spec = VmSpec {
            kernel: "/k".into(),
            initrd: "/i".into(),
            mode: "run",
            disks: vec![Disk {
                path: "/a.img".into(),
                read_only: true,
            }],
            vcpus: 2,
            mem_mib: 300,
            net: None,
            tap: None,
            pci: vec![],
            tee: None,
            ctl: None,
            restore: None,
        };
        let cmd = vmm.command(&spec, dir.path()).unwrap();
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "__vz-run");
        let config: super::super::vz::VzConfig =
            serde_json::from_slice(&std::fs::read(&args[1]).unwrap()).unwrap();
        assert!(config.cmdline.contains("console=hvc0"));
        assert!(config.cmdline.contains("pumasi.mode=run"));
        assert!(config.cmdline.contains("pumasi.exit=poweroff"));
        assert_eq!(config.disks, vec![("/a.img".into(), true)]);
        assert_eq!(config.net, None);
        assert_eq!("vz".parse::<Backend>().unwrap(), Backend::Vz);

        // With a network card: the helper gets the gateway's address.
        let gw: std::net::SocketAddr = "127.0.0.1:4567".parse().unwrap();
        let net = VmSpec {
            net: Some(gw),
            tap: None,
            ..spec.clone()
        };
        let cmd = vmm.command(&net, dir.path()).unwrap();
        let path = cmd.as_std().get_args().nth(1).unwrap().to_owned();
        let config: super::super::vz::VzConfig =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(config.net, Some(gw));
        // GPUs still need QEMU.
        let gpu = VmSpec {
            pci: vec!["0000:01:00.0".into()],
            ..spec
        };
        assert!(vmm.command(&gpu, dir.path()).is_err());
    }
}
