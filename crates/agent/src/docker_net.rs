//! Allow lists, caps and billed egress for Docker tasks (1.27).
//!
//! Docker's own networks are all or nothing: a bridge reaches everything
//! the host reaches, private addresses included. A Docker task whose job
//! has an allow list or a cap gets the microVMs' gateway instead
//! ([`crate::microvm::net`]), so the same policy, the same counting and
//! the same receipts apply.
//!
//! The agent does not touch the host's network to do it, which is what
//! lets it work the same with the Pumasi WSL distro's Docker on Windows
//! (phase 27), where the agent is a Windows process and the containers
//! live in a Linux VM it cannot enter: everything goes through the Docker
//! CLI. For each such task:
//!
//! 1. A helper container starts first, without a network of its own
//!    (`--network none`), with nothing but `CAP_NET_ADMIN` and
//!    `/dev/net/tun`. Its entrypoint is the microVM guest init in its relay
//!    mode ([`pumasi_guest::RELAY_COMMAND`]): it makes a TAP device `eth0`
//!    in the container's namespace, gives it the guest's address and route,
//!    points `/etc/resolv.conf` at the gateway and says so.
//! 2. The agent starts a gateway for the task's allow list and cap and
//!    joins it to the helper's standard input and output (`docker run -i`,
//!    with logging off so frames are not written anywhere), which carry
//!    the device's frames in QEMU's stream framing.
//! 3. The task's container joins the helper's namespace
//!    (`--network container:HELPER`). It gets no capability to change the
//!    device, and whatever it sends reaches only the gateway.
//! 4. When the run ends the helper is removed, and what the gateway
//!    counted goes on the receipt, signed by the node.
//!
//! The helper's image is made once from the guest init built into the
//! agent (`docker import` of a one-file tar), named after the binary's
//! hash, so it always matches the agent and needs no registry.
//!
//! Docker Desktop and rootless Docker keep refusing allow lists: Docker
//! Desktop's VM is not one Pumasi manages, and a rootless daemon's
//! containers may not get the TUN device. The agent checks with a probe
//! container at start and tells the control plane, which sends these
//! tasks only to nodes where it worked.

use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use pumasi_proto::vmnet::{NetSpec, NetUsage};
use sha2::Digest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};
use tracing::{debug, info};

use crate::microvm::{GuestSource, net::Gateway};

/// Where the guest init sits in the helper image.
const RELAY_PATH: &str = "/pumasi-net";
/// Repository of the helper images (tagged with the binary's hash).
const IMAGE_REPO: &str = "pumasi-net";
/// How long the helper has to bring the device up.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const CLI_TIMEOUT: Duration = Duration::from_secs(120);
/// The helper's memory: it holds two frame buffers.
const HELPER_MEMORY: &str = "64m";

/// The helper's image tag for this guest binary.
pub fn image_tag(guest: &[u8]) -> String {
    let hash = sha2::Sha256::digest(guest);
    let hex: String = hash[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("{IMAGE_REPO}:{hex}")
}

/// A one-file tar holding the guest init, for `docker import`.
fn image_tar(guest: &[u8]) -> Result<Vec<u8>> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(guest.len() as u64);
    h.set_mode(0o755);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, RELAY_PATH.trim_start_matches('/'), guest)?;
    // `/etc/resolv.conf` and `/etc/hosts` are files Docker mounts over.
    let mut d = tar::Header::new_gnu();
    d.set_size(0);
    d.set_mode(0o755);
    d.set_mtime(0);
    d.set_entry_type(tar::EntryType::Directory);
    b.append_data(&mut d, "etc/", std::io::empty())?;
    Ok(b.into_inner()?)
}

/// What the daemon says about itself that decides whether Pumasi owns its
/// containers' network setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonInfo {
    pub os: String,
    pub arch: String,
    pub rootless: bool,
}

impl DaemonInfo {
    /// Parses `docker info --format '{{.OperatingSystem}}|{{.Architecture}}|{{json .SecurityOptions}}'`.
    pub fn parse(answer: &str) -> Self {
        let mut it = answer.trim().splitn(3, '|');
        let os = it.next().unwrap_or_default().trim().to_string();
        let arch = it.next().unwrap_or_default().trim().to_string();
        let security = it.next().unwrap_or_default();
        DaemonInfo {
            os,
            arch,
            rootless: security.contains("name=rootless"),
        }
    }

    /// Why allow lists cannot work with this daemon, if they cannot.
    pub fn refusal(&self, bin: &str) -> Option<String> {
        let lower = self.os.to_ascii_lowercase();
        if bin.to_ascii_lowercase().contains("podman") {
            Some("allow lists need Docker, not Podman".into())
        } else if lower.contains("docker desktop") {
            Some(if cfg!(windows) {
                "Docker Desktop's network is all or nothing; `pumasi docker setup` gives Docker allow lists".into()
            } else {
                "Docker Desktop's network is all or nothing; use the Docker engine for allow lists"
                    .into()
            })
        } else if self.rootless {
            Some("rootless Docker cannot give containers a TAP device; allow lists need the rootful engine".into())
        } else {
            None
        }
    }

    /// Whether the daemon runs this CPU's binaries (the guest init is the
    /// agent's own CPU's).
    pub fn same_arch(&self) -> bool {
        let want = std::env::consts::ARCH;
        let have = match self.arch.as_str() {
            "amd64" => "x86_64",
            "arm64" => "aarch64",
            a => a,
        };
        have.is_empty() || have == want
    }
}

/// Docker networks with allow lists on this node: the helper image, ready.
#[derive(Debug, Clone)]
pub struct DockerNet {
    bin: String,
    image: String,
    label: String,
}

impl DockerNet {
    /// Checks that `bin`'s daemon can give containers the gateway, makes
    /// the helper image if it is missing, and runs it once. The error says
    /// why not, for the cluster's status.
    pub async fn prepare(bin: &str, label: &str, guest: Option<GuestSource>) -> Result<Self> {
        let out = cli(
            bin,
            &[
                "info",
                "--format",
                "{{.OperatingSystem}}|{{.Architecture}}|{{json .SecurityOptions}}",
            ],
            None,
        )
        .await?;
        if !out.status.success() {
            bail!(
                "docker info failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let info = DaemonInfo::parse(&String::from_utf8_lossy(&out.stdout));
        if let Some(why) = info.refusal(bin) {
            bail!("{why}");
        }
        if !info.same_arch() {
            bail!(
                "the Docker daemon runs {} containers and this agent is {}",
                info.arch,
                std::env::consts::ARCH
            );
        }
        let guest = guest
            .context("no microVM guest init (pumasi-guest) to relay frames with; release builds have it built in, or put it in the VM directory")?
            .read()?;
        if !guest.starts_with(b"\x7fELF") {
            bail!("the microVM guest init is not a Linux binary");
        }
        let image = image_tag(&guest);
        let have = cli(
            bin,
            &["image", "inspect", "--format", "{{.Id}}", &image],
            None,
        )
        .await?;
        if !have.status.success() {
            let tar = image_tar(&guest)?;
            let entry = format!(
                "ENTRYPOINT [\"{RELAY_PATH}\", \"{}\"]",
                pumasi_guest::RELAY_COMMAND
            );
            let out = cli(bin, &["import", "--change", &entry, "-", &image], Some(tar)).await?;
            if !out.status.success() {
                bail!(
                    "docker import of the network helper failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            info!(%image, "made the Docker network helper image");
        }
        let net = DockerNet {
            bin: bin.to_string(),
            image,
            label: label.to_string(),
        };
        let mut args = net.helper_args(&format!("pumasi-net-probe-{:08x}", rand_u32()));
        args.push(pumasi_guest::RELAY_PROBE.to_string());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let probe = cli(bin, &refs, None).await?;
        if !probe.status.success() {
            bail!(
                "the network helper could not make a TAP device: {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            );
        }
        info!("Docker tasks here can have allow lists and caps");
        Ok(net)
    }

    /// `docker run` of the helper, before its argument.
    fn helper_args(&self, name: &str) -> Vec<String> {
        [
            "run",
            "--rm",
            "--interactive",
            "--name",
            name,
            "--label",
            "pumasi=1",
            "--label",
            &format!("pumasi.agent={}", self.label),
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "NET_ADMIN",
            "--device",
            "/dev/net/tun",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            HELPER_MEMORY,
            "--pids-limit",
            "16",
            // Frames must not end up in a log file.
            "--log-driver",
            "none",
            &self.image,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    /// Starts the helper and the gateway for a task's container `task`
    /// (the helper is `task-net`). The task's container joins it with
    /// [`TaskNet::network_mode`].
    pub async fn start(&self, task: &str, spec: NetSpec) -> Result<TaskNet> {
        let gateway = Gateway::start(spec).await?;
        let relay = pumasi_guest::RelaySpec {
            net: gateway.guest_net(),
            mac: crate::microvm::net::GUEST_MAC_BYTES,
        };
        let name = format!("{task}-net");
        let mut args = self.helper_args(&name);
        args.push(serde_json::to_string(&relay)?);
        let mut child = crate::wsl_docker::docker_command(&self.bin)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("start the network helper")?;
        let guard = HelperGuard {
            bin: self.bin.clone(),
            name: name.clone(),
        };
        let mut out = child.stdout.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let mut ready = [0u8; 8];
        let up = tokio::time::timeout(READY_TIMEOUT, out.read_exact(&mut ready)).await;
        if !matches!(up, Ok(Ok(_))) || &ready != pumasi_guest::RELAY_READY {
            let _ = child.start_kill();
            let mut why = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), err.read_to_end(&mut why)).await;
            bail!(
                "the task's network did not come up: {}",
                String::from_utf8_lossy(&why).trim()
            );
        }
        let mut stdin = child.stdin.take().expect("piped");
        let stream = tokio::net::TcpStream::connect(gateway.addr)
            .await
            .context("connect to the task's gateway")?;
        let _ = stream.set_nodelay(true);
        let (mut rd, mut wr) = stream.into_split();
        let pump = tokio::spawn(async move {
            let up = tokio::io::copy(&mut out, &mut wr);
            let down = async {
                let r = tokio::io::copy(&mut rd, &mut stdin).await;
                let _ = stdin.shutdown().await;
                r
            };
            let (a, b) = tokio::join!(up, down);
            debug!(?a, ?b, "Docker task network ended");
        });
        // What the helper says later (it exits quietly when the task ends).
        tokio::spawn(async move {
            let mut why = Vec::new();
            let _ = err.read_to_end(&mut why).await;
            if !why.is_empty() {
                debug!("network helper: {}", String::from_utf8_lossy(&why).trim());
            }
        });
        Ok(TaskNet {
            name,
            gateway,
            _child: child,
            _pump: pump,
            _guard: guard,
        })
    }
}

/// A running Docker task's network. Dropping it removes the helper.
pub struct TaskNet {
    name: String,
    gateway: Gateway,
    _child: Child,
    _pump: tokio::task::JoinHandle<()>,
    _guard: HelperGuard,
}

impl TaskNet {
    /// `--network` for the task's container.
    pub fn network_mode(&self) -> String {
        format!("container:{}", self.name)
    }

    /// What the task's network carried.
    pub fn usage(&self) -> NetUsage {
        self.gateway.usage()
    }

    /// Removes the helper and waits for it to go (dropping only starts
    /// that), so it is gone by the time the run's result is reported.
    pub async fn close(mut self) {
        self._pump.abort();
        let bin = std::mem::take(&mut self._guard.bin);
        let mut cmd = crate::wsl_docker::docker_command(&bin);
        cmd.args(["rm", "-f", &self.name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match tokio::time::timeout(Duration::from_secs(60), cmd.status()).await {
            Ok(Ok(s)) if s.success() => {}
            // Not removed: the guard tries again when this is dropped.
            _ => self._guard.bin = bin,
        }
    }
}

impl Drop for TaskNet {
    fn drop(&mut self) {
        self._pump.abort();
    }
}

/// Removes the helper container, however the run ended.
struct HelperGuard {
    bin: String,
    name: String,
}

impl Drop for HelperGuard {
    fn drop(&mut self) {
        if self.bin.is_empty() {
            // Already removed (`TaskNet::close`).
            return;
        }
        let mut cmd = crate::wsl_docker::docker_command(&self.bin);
        cmd.args(["rm", "-f", &self.name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut c) = cmd.spawn() {
            tokio::spawn(async move {
                let _ = c.wait().await;
            });
        }
    }
}

async fn cli(bin: &str, args: &[&str], input: Option<Vec<u8>>) -> Result<std::process::Output> {
    let mut cmd: Command = crate::wsl_docker::docker_command(bin);
    cmd.args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let run = async {
        let mut child = cmd.spawn()?;
        if let Some(data) = input {
            let mut stdin = child.stdin.take().expect("piped");
            tokio::spawn(async move {
                let _ = stdin.write_all(&data).await;
                let _ = stdin.shutdown().await;
            });
        }
        child.wait_with_output().await
    };
    tokio::time::timeout(CLI_TIMEOUT, run)
        .await
        .with_context(|| format!("`{bin} {}` timed out", args.first().unwrap_or(&"")))?
        .with_context(|| format!("could not run `{bin}`"))
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::SystemTime::now()) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemons_that_refuse_allow_lists() {
        let engine = DaemonInfo::parse(
            "Ubuntu 24.04.5 LTS|x86_64|[\"name=apparmor\",\"name=seccomp,profile=builtin\",\"name=cgroupns\"]",
        );
        assert_eq!(engine.refusal("docker"), None);
        assert!(engine.same_arch() || std::env::consts::ARCH != "x86_64");
        assert!(engine.refusal("podman").is_some());
        let desktop =
            DaemonInfo::parse("Docker Desktop|aarch64|[\"name=seccomp,profile=unconfined\"]");
        assert!(
            desktop
                .refusal("docker")
                .unwrap()
                .contains("Docker Desktop")
        );
        let rootless = DaemonInfo::parse(
            "Ubuntu 24.04 LTS|x86_64|[\"name=seccomp,profile=builtin\",\"name=rootless\",\"name=cgroupns\"]",
        );
        assert!(rootless.rootless);
        assert!(rootless.refusal("docker").unwrap().contains("rootless"));
        // The Pumasi WSL distro's engine.
        let wsl = DaemonInfo::parse("Ubuntu 24.04.5 LTS|x86_64|[\"name=seccomp,profile=builtin\"]");
        assert_eq!(wsl.refusal("docker"), None);
        let arm = DaemonInfo::parse("Ubuntu|arm64|[]");
        assert_eq!(arm.same_arch(), std::env::consts::ARCH == "aarch64");
    }

    #[test]
    fn the_helper_image_is_one_file() {
        let tar = image_tar(b"\x7fELFguest").unwrap();
        let mut a = tar::Archive::new(&tar[..]);
        let names: Vec<(String, u32)> = a
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    e.header().mode().unwrap(),
                )
            })
            .collect();
        assert_eq!(names[0], ("pumasi-net".to_string(), 0o755));
        assert_eq!(image_tag(b"a"), image_tag(b"a"));
        assert_ne!(image_tag(b"a"), image_tag(b"b"));
        assert!(image_tag(b"a").starts_with("pumasi-net:"));
    }
}
