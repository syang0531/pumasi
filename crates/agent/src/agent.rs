//! Agent runtime: keeps a connection to the control plane, runs assigned
//! tasks on the executor, and reports results.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, protocol::Router};
use pumasi_proto::{
    AGENT_ALPN, BLOBS_ALPN, ModuleHash, POWER_MINOR, PROBE_ALPN, PROTOCOL_MINOR, PROTOCOL_VERSION,
    SETTINGS_MINOR, Secret,
    job::{Executor, FileEntry, MAX_OUTPUT_FILES_BYTES, dir_files, read_files},
    monitor::METRICS_EVERY_SECS,
    msg::{
        AgentHello, Availability, FromAgent, HelloReply, HelloTail, NodeInfo, ReportTail, Role,
        TaskAssignment, TaskRef, TaskReport, TaskTiming, ToAgent, WelcomeTail,
    },
    net::{NetMode, bind_endpoint_with, dialable_addr, load_or_create_key},
    perf::SignedPerf,
    receipt::{SignedUsage, Usage, output_digest},
    store::{OutputMode, StoredOutput},
    ticket::JoinTicket,
    ui::{NodeSettings, SettingsReport},
    wire::{read_msg, read_msg_tail, write_msg_tail},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

use crate::{
    availability::AvailabilityConfig,
    bench::{self, BenchConfig, CpuKernel},
    docker::DockerExecutor,
    executor::{LiveOutput, LocalImage, RunResult, StopSignal, TaskIo, WasmExecutor},
    metrics::Sampler,
    microvm::{MicrovmConfig, MicrovmExecutor},
    store::{DEFAULT_CACHE_BYTES, InUse, NodeStore},
    tempdir::TempDir,
    upgrade::{AgentExit, Startup, TRIAL_TIMEOUT, UpgradeConfig, Upgrader},
};

const MEMBERSHIP_FILE: &str = "membership.json";
const KEY_FILE: &str = "secret.key";
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How often a running task's new output goes to the cluster.
const LIVE_OUTPUT_EVERY: Duration = Duration::from_millis(200);
/// How long checkpointing runs get to stop when the machine goes to sleep.
const SLEEP_STOP_BUDGET: Duration = Duration::from_secs(10);
/// How often the agent checks that Docker still answers (or answers
/// again): Docker Desktop starts after sign-in and can be quit.
const DOCKER_RECHECK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub data_dir: PathBuf,
    pub name: String,
    /// Concurrent tasks. Defaults to the CPUs offered, and fewer on a
    /// machine with little memory (one per GiB beyond the first two).
    pub slots: Option<u32>,
    /// Offer only this share of the CPUs (1 to 100): the node reports that
    /// many CPUs, so image jobs needing more go elsewhere, and slots and
    /// Docker containers without a CPU limit follow it.
    pub max_cpu_percent: Option<u32>,
    /// When the node takes new tasks (power, idle, hours). `None`: always.
    pub availability: Option<AvailabilityConfig>,
    pub net: NetMode,
    /// Relay servers in public mode (empty: n0's public relays). The CLI
    /// fills in the cluster's own relays from its ticket.
    pub relays: Vec<pumasi_proto::net::RelayUrl>,
    pub bind: Option<SocketAddr>,
    /// Docker CLI to use for docker jobs (`docker` or `podman`). `None`
    /// means this node runs WASM tasks only.
    pub docker: Option<String>,
    /// Run image jobs in microVMs. `None` means no microvm jobs here.
    pub microvm: Option<MicrovmConfig>,
    /// Where the microVM guest init is looked for when microVMs are off
    /// (release builds carry it): Docker tasks with an allow list relay
    /// their frames with it (1.27). `None`: next to the binary.
    pub vm_dir: Option<PathBuf>,
    /// Let the cluster replace this agent's binary. `None`: never.
    pub upgrade: Option<UpgradeConfig>,
    /// Benchmark this machine (at start when the saved profile is stale,
    /// then every `interval` while idle). `None`: never; the node is then
    /// billed at the reference score.
    pub bench: Option<BenchConfig>,
    /// Test hook: tamper with every successful result before reporting it,
    /// like a provider that skips the work. Never set this in real use.
    #[doc(hidden)]
    pub corrupt_results: bool,
    /// Size of the file store cache (datasets and private images this
    /// node fetched). `None`: [`DEFAULT_CACHE_BYTES`].
    pub store_cache_bytes: Option<u64>,
    /// Offer this machine's GPUs to GPU jobs.
    pub gpus: bool,
    /// Test hook: report these GPUs instead of detecting any. Docker gets
    /// no device options for them (their vendor is `Other`), only
    /// `PUMASI_GPUS`. Never set this in real use.
    #[doc(hidden)]
    pub fake_gpus: Option<Vec<pumasi_proto::gpu::GpuInfo>>,
    /// Offer this machine's WebGPU adapters to wasm jobs that ask for a
    /// GPU (phase 14, experimental). `None`: none.
    pub webgpu: Option<crate::webgpu::Options>,
    /// Whether Docker GPU tasks here can draw (OpenGL, EGL, Vulkan).
    /// `None`: as the last `pumasi gpu check --docker-run` found (saved in
    /// `data_dir`).
    pub gpu_graphics: Option<bool>,
    /// Give Docker GPU tasks that ask for `graphics` the WSL 2 driver
    /// libraries (`/usr/lib/wsl`, read-only), which Docker Desktop leaves
    /// out of GPU containers. `None`: on Windows hosts.
    pub docker_wsl_libs: Option<bool>,
    /// Start NVIDIA's MPS server so parts of NVIDIA GPUs get a memory
    /// limit (1.16), where the machine allows it (Linux, root, Volta or
    /// newer, `nvidia-cuda-mps-control` installed).
    pub gpu_mps: bool,
    /// The machine's sleep (1.5): staying awake while tasks run, saying
    /// so before it sleeps, Wake-on-LAN and `--on-pause`. The default
    /// does none of it.
    pub power: crate::power::PowerOptions,
}

/// The Docker executor as it is now: Docker Desktop may start after the
/// agent and stop while it runs.
#[derive(Clone, Default)]
struct DockerNow {
    exec: Option<DockerExecutor>,
    /// Why Docker cannot run tasks now (with `--allow-docker`).
    reason: Option<String>,
    /// Its GPU tasks can draw.
    gpu_graphics: bool,
}

impl DockerNow {
    fn same(&self, other: &DockerNow) -> bool {
        self.exec.is_some() == other.exec.is_some()
            && self.reason == other.reason
            && self.gpu_graphics == other.gpu_graphics
            && self.net() == other.net()
    }

    /// Whether Docker tasks can have allow lists now, or why not (1.27).
    fn net(&self) -> Result<(), String> {
        match &self.exec {
            Some(d) => d.net_status(),
            None => Err(self
                .reason
                .clone()
                .unwrap_or_else(|| "Docker is not usable".into())),
        }
    }
}

/// The microVM guest init, which relays Docker tasks' frames (1.27).
fn guest_of(dir: Option<&std::path::Path>) -> Option<crate::microvm::GuestSource> {
    let dir = dir.map(PathBuf::from).unwrap_or_default();
    crate::microvm::Assets::find(&dir).guest
}

/// The first line of why Docker is not usable, for the cluster's status.
fn docker_reason(e: &anyhow::Error) -> String {
    let top = e.to_string();
    let short = top.split(" (`").next().unwrap_or(&top);
    short.chars().take(200).collect()
}

/// Whether Docker GPU tasks can draw now.
fn graphics_now(
    forced: Option<bool>,
    data_dir: &std::path::Path,
    docker_up: bool,
    devices: &Option<pumasi_proto::gpu::SignedDevices>,
) -> bool {
    docker_up
        && devices
            .as_ref()
            .is_some_and(|d| d.profile.gpus.iter().any(|g| g.docker))
        && forced.unwrap_or_else(|| {
            crate::gpu::docker_check::DockerGpuCheck::load(data_dir).is_some_and(|c| c.graphics)
        })
}

/// What the agent remembers about the cluster it joined.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Membership {
    /// The cluster's key (the id releases and receipts are checked
    /// against) with the address it was joined at.
    pub cluster: EndpointAddr,
    pub cluster_name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub account: String,
    /// The control plane replicas, when the cluster has them (phase 13).
    #[serde(default)]
    pub replicas: Vec<EndpointAddr>,
}

type FileCache = Arc<Mutex<HashMap<ModuleHash, Arc<Vec<FileEntry>>>>>;
/// The timings that follow each run's report, by run, until it is written.
type ReportTails = Arc<Mutex<HashMap<TaskRef, ReportTail>>>;

pub struct Agent {
    endpoint: Endpoint,
    /// Signs usage receipts. The same key as the endpoint identity.
    key: SecretKey,
    executor: WasmExecutor,
    /// Docker as it is now, kept current by a background check.
    docker: watch::Receiver<DockerNow>,
    microvm: Option<MicrovmExecutor>,
    /// Shared job files by content hash.
    files: FileCache,
    config: AgentConfig,
    info: NodeInfo,
    upgrader: Option<Arc<Upgrader>>,
    /// Upgrades run one at a time, also across sessions: a download that
    /// outlives its connection finishes installing before another starts.
    upgrade_lock: Arc<tokio::sync::Mutex<()>>,
    /// The version of a binary installed but not yet running. Set by the
    /// upgrade task, so the process restarts into it even when the session
    /// that asked for it has ended meanwhile.
    installed: watch::Sender<Option<String>>,
    /// What the availability policy says now, kept current by a
    /// background check.
    available: watch::Receiver<Availability>,
    /// The CPU benchmark kernel, also used to answer challenges.
    kernel: CpuKernel,
    /// The latest signed performance profile.
    perf: Arc<Mutex<Option<SignedPerf>>>,
    /// Wakes the benchmark loop to measure again now.
    rebench: Arc<Notify>,
    /// The file store cache, which other nodes may fetch from.
    node_store: NodeStore,
    /// GPUs and microVM networking, signed; sent after the welcome and
    /// again when Docker starts reaching the GPUs.
    devices: watch::Receiver<Option<pumasi_proto::gpu::SignedDevices>>,
    /// WebGPU adapters wasm tasks may use, and their signed profile.
    webgpu: Option<Arc<crate::webgpu::WebGpu>>,
    webgpu_profile: pumasi_proto::webgpu::SignedWebGpu,
    /// What the offered adapters have beyond the profile (1.10).
    webgpu_extra: pumasi_proto::webgpu::SignedWebGpuExtra,
    /// The adapters GPU challenges run on over WebGPU (1.10): the offered
    /// ones, or those found to measure GPUs without CUDA.
    hashing: Option<Arc<crate::webgpu::WebGpu>>,
    /// GPUs (by index) measured, and so checked, over WebGPU.
    webgpu_checked: HashSet<u32>,
    /// The MPS daemon parts of NVIDIA GPUs run under (1.16), and what the
    /// cluster is told about it.
    mps: Option<Arc<crate::gpu::mps::Mps>>,
    gpu_sharing: pumasi_proto::gpu::GpuSharing,
    /// Samples the machine for the cluster's monitoring.
    sampler: Arc<Mutex<Sampler>>,
    /// Confidential runs waiting for the cluster's answer about their
    /// keys (phase 16).
    key_waiters: crate::executor::KeyWaiters,
    /// Checkpointing runs, and how each is asked to stop (1.9).
    stops: Arc<Mutex<HashMap<TaskRef, Arc<StopSignal>>>>,
    /// What goes after each run's report in its frame (1.4): the writer
    /// takes it when it writes the report.
    report_tails: ReportTails,
    /// What runs draw (1.22).
    energy: crate::energy::Meter,
    /// What runs do on their GPUs (1.25).
    gpu_meter: crate::gpu::per_task::GpuMeter,
    /// What the GPUs' health watcher found, for the control plane (1.25).
    gpu_events: crate::gpu::health::GpuEvents,
    _gpu_watch: Option<crate::gpu::health::Watcher>,
    /// The machine's sleep and wake (1.5).
    power: Arc<crate::power::Power>,
    /// Where new settings from the dashboard go (1.7); `None` for an
    /// agent started by hand.
    settings_hook: Option<SettingsHook>,
    /// New settings are written: what they are, until the agent restarts
    /// with them once idle (it takes no new tasks meanwhile).
    restarting: watch::Sender<Option<NodeSettings>>,
    _router: Router,
}

/// Writes settings into an agent's options file.
pub type SettingsWriter = Arc<dyn Fn(&NodeSettings) -> Result<()> + Send + Sync>;

/// Lets the dashboard change an agent's availability settings (1.7): the
/// agent's service options file and how to write settings into it. The
/// CLI sets it for an agent run by `pumasi service run`.
#[derive(Clone)]
pub struct SettingsHook {
    pub file: PathBuf,
    /// Merges the settings into the file's options (called on a blocking
    /// thread).
    pub write: SettingsWriter,
}

impl std::fmt::Debug for SettingsHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsHook")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// Why a session ended.
enum SessionEnd {
    /// The control plane refused us; retrying will not help.
    Rejected(String),
    /// The connection dropped after a successful handshake.
    Lost(anyhow::Error),
    /// Could not connect or handshake.
    Failed(anyhow::Error),
    /// A control plane replica that is not the leader: try `leader` (when
    /// it knows) or another replica.
    NotLeader(Option<EndpointAddr>),
    /// Installed a new binary; the process must restart.
    Upgraded(String),
    /// The machine is going to sleep; the control plane was told.
    Slept,
    /// New settings are written and no task runs: restart with them.
    Reconfigured,
}

/// How an upgrade that did not install ended.
enum UpgradeEnd {
    /// Refused or broken: recorded, and reported to the cluster.
    Failed(String),
    /// The connection it downloaded over dropped.
    Interrupted,
}

/// Adds control plane replicas a replica told us about to the addresses
/// tried (fresh addresses replace old ones of the same replica).
fn merge_replicas(candidates: &Arc<Mutex<Vec<EndpointAddr>>>, replicas: &[EndpointAddr]) {
    let mut c = candidates.lock().unwrap();
    for r in replicas {
        match c.iter_mut().find(|a| a.id == r.id) {
            Some(a) => {
                if !r.addrs.is_empty() {
                    *a = r.clone();
                }
            }
            None => c.push(r.clone()),
        }
    }
}

impl Agent {
    pub async fn new(config: AgentConfig) -> Result<Self> {
        let key = load_or_create_key(&config.data_dir.join(KEY_FILE))?;
        let endpoint = bind_endpoint_with(
            key.clone(),
            config.net,
            &config.relays,
            vec![BLOBS_ALPN.to_vec(), PROBE_ALPN.to_vec()],
            config.bind,
        )
        .await?;
        let node_store = NodeStore::open(
            &config.data_dir.join("store"),
            config.store_cache_bytes.unwrap_or(DEFAULT_CACHE_BYTES),
            endpoint.clone(),
        )
        .await?;
        let router = Router::builder(endpoint.clone())
            .accept(BLOBS_ALPN, node_store.protocol())
            .accept(PROBE_ALPN, crate::probe::ProbeServer::default())
            .spawn();
        let executor = WasmExecutor::new()?;
        let mut info = node_info(&config);
        let cpu_cap = config.max_cpu_percent.is_some().then_some(info.cpus);
        let docker_label = endpoint.id().fmt_short().to_string();
        let wsl_libs = config
            .docker_wsl_libs
            .unwrap_or_else(crate::gpu::docker_check::wsl_libs_auto);
        // Docker that is not usable yet (Docker Desktop starts after
        // sign-in) is checked again in the background.
        let guest_dir = config
            .microvm
            .as_ref()
            .map(|m| m.dir.clone())
            .or_else(|| config.vm_dir.clone());
        let mut docker_now = match &config.docker {
            Some(bin) => match DockerExecutor::detect(bin, &docker_label).await {
                Ok(d) => DockerNow {
                    exec: Some(
                        d.with_cpu_cap(cpu_cap)
                            .with_wsl_libs(wsl_libs)
                            .with_network(guest_of(guest_dir.as_deref()))
                            .await,
                    ),
                    ..Default::default()
                },
                Err(e) => {
                    warn!(
                        "--allow-docker was given but Docker is not usable now; docker jobs come once it is (checked every {} s): {e:#}",
                        DOCKER_RECHECK.as_secs()
                    );
                    DockerNow {
                        reason: Some(docker_reason(&e)),
                        ..Default::default()
                    }
                }
            },
            None => DockerNow::default(),
        };
        let docker = docker_now.exec.clone();
        let microvm =
            match &config.microvm {
                Some(vm) => {
                    let label = endpoint.id().fmt_short().to_string();
                    Some(MicrovmExecutor::detect(vm, &label).await.context(
                        "--allow-microvm was given but microVMs cannot run on this machine",
                    )?)
                }
                None => None,
            };
        let upgrader = match &config.upgrade {
            Some(u) => match Upgrader::new(u.clone(), &config.data_dir) {
                Ok(up) => Some(Arc::new(up)),
                Err(e) => {
                    warn!("cluster upgrades are off for this agent: {e:#}");
                    None
                }
            },
            None => None,
        };
        let available = match &config.availability {
            Some(a) if a.policy.is_active() => {
                let now = a.check().await;
                log_availability(&now);
                let (tx, rx) = watch::channel(now);
                let a = a.clone();
                tokio::spawn(async move {
                    while !tx.is_closed() {
                        tokio::time::sleep(a.interval).await;
                        let now = a.check().await;
                        if *tx.borrow() != now {
                            log_availability(&now);
                            if tx.send(now).is_err() {
                                break;
                            }
                        }
                    }
                });
                rx
            }
            _ => watch::channel(Availability::Available).1,
        };
        let kernel = CpuKernel::new()?;
        let perf = match &config.bench {
            Some(b) => {
                let (b, dir, k, key, cpus) = (
                    b.clone(),
                    config.data_dir.clone(),
                    kernel.clone(),
                    key.clone(),
                    info.cpus,
                );
                match tokio::task::spawn_blocking(move || {
                    bench::profile(&b, &dir, &k, &key, cpus, false)
                })
                .await?
                {
                    Ok(p) => Some(p),
                    Err(e) => {
                        warn!("benchmark failed: {e:#}");
                        None
                    }
                }
            }
            None => None,
        };
        let devices = {
            let env = crate::gpu::GpuEnv {
                docker_nvidia: match &docker {
                    Some(d) if config.gpus => crate::gpu::docker_nvidia(d.bin()).await,
                    _ => false,
                },
                docker_amd: config.gpus && docker.is_some() && cfg!(target_os = "linux"),
                vfio: config.gpus && microvm.as_ref().is_some_and(|m| m.gpu_passthrough()),
                bench: config.gpus && config.bench.is_some(),
            };
            let fake = config.fake_gpus.clone();
            let detect = config.gpus || fake.is_some();
            let (gpus, notes) = if let Some(f) = fake {
                (f, Vec::new())
            } else if detect {
                tokio::task::spawn_blocking(move || {
                    let mut notes = Vec::new();
                    let g = crate::gpu::detect(&env, &mut notes);
                    (g, notes)
                })
                .await?
            } else {
                (Vec::new(), Vec::new())
            };
            // WebGPU adapters (1.10: also how GPUs without CUDA are
            // measured and checked), before the device profile is signed.
            let offer = config.webgpu.clone();
            let measure =
                config.gpus && config.bench.is_some() && gpus.iter().any(needs_webgpu_measure);
            let node = *key.public().as_bytes();
            let (gpus, wg, notes, checked) = if offer.is_some() || measure {
                let opts = offer.clone().unwrap_or(crate::webgpu::Options {
                    software: false,
                    bench: true,
                    worker: crate::webgpu::Worker::Thread,
                });
                let opts = crate::webgpu::Options {
                    bench: opts.bench || measure,
                    ..opts
                };
                tokio::task::spawn_blocking(move || {
                    let mut gpus = gpus;
                    let mut notes = notes;
                    let mut checked = HashSet::new();
                    let mut wnotes = Vec::new();
                    let w = crate::webgpu::WebGpu::detect(opts, &gpus, &mut wnotes);
                    if measure {
                        for g in gpus.iter_mut().filter(|g| needs_webgpu_measure(g)) {
                            if let Some((gflops, bw, hash)) = w.measured_gpu(g.index) {
                                info!(gpu = %g.name, gflops, mem_bw = bw, hash_rate = hash, "GPU benchmark (WebGPU)");
                                if gflops > 0 {
                                    g.fp32_gflops = gflops;
                                    g.measured = true;
                                }
                                g.mem_bw_gb_s = bw;
                                g.hash_rate = hash;
                                if hash > 0 {
                                    checked.insert(g.index);
                                }
                            }
                        }
                    }
                    if offer.is_none() {
                        notes.extend(wnotes.iter().cloned());
                    }
                    (gpus, Some((w, wnotes)), notes, checked)
                })
                .await?
            } else {
                (gpus, None, notes, HashSet::new())
            };
            for g in &gpus {
                info!(
                    gpu = g.index,
                    name = %g.describe(),
                    docker = g.docker,
                    microvm = g.vfio,
                    "GPU found"
                );
            }
            let network = microvm.as_ref().is_some_and(|m| m.network_capable());
            let profile = crate::gpu::profile(node, gpus, network, notes);
            (
                Some(pumasi_proto::gpu::SignedDevices::sign(profile, &key)),
                wg,
                checked,
            )
        };
        // The GPUs measured over WebGPU rather than CUDA: their checks go
        // over WebGPU too.
        let (devices, measured, webgpu_checked) = devices;
        let node = *key.public().as_bytes();
        let (webgpu, hashing, webgpu_profile, webgpu_extra) = match (measured, &config.webgpu) {
            (Some((gpu, notes)), offer) => {
                let gpu = Arc::new(gpu);
                let offered = offer.is_some() && !gpu.is_empty();
                if offer.is_some() && gpu.is_empty() {
                    warn!("no WebGPU adapter can run compute shaders here: {notes:?}");
                }
                let (profile, extra) = if offered {
                    (gpu.profile(node, notes), gpu.extra(node))
                } else {
                    (
                        crate::webgpu::profile(node, Vec::new(), Vec::new()),
                        pumasi_proto::webgpu::WebGpuExtra {
                            node,
                            measured_unix: 0,
                            adapters: Vec::new(),
                        },
                    )
                };
                (
                    offered.then(|| gpu.clone()),
                    Some(gpu),
                    pumasi_proto::webgpu::SignedWebGpu::sign(profile, &key),
                    pumasi_proto::webgpu::SignedWebGpuExtra::sign(extra, &key),
                )
            }
            (None, _) => (
                None,
                None,
                pumasi_proto::webgpu::SignedWebGpu::sign(
                    crate::webgpu::profile(node, Vec::new(), Vec::new()),
                    &key,
                ),
                pumasi_proto::webgpu::SignedWebGpuExtra::sign(
                    pumasi_proto::webgpu::WebGpuExtra {
                        node,
                        measured_unix: 0,
                        adapters: Vec::new(),
                    },
                    &key,
                ),
            ),
        };
        // Memory limits for parts of NVIDIA GPUs (1.16).
        let (mps, gpu_sharing) = {
            // Parts of GPUs run only on Docker, so without it there is
            // nothing to limit.
            let gpus = match &devices {
                Some(d) if config.gpus && config.fake_gpus.is_none() && docker.is_some() => {
                    d.profile.gpus.clone()
                }
                _ => Vec::new(),
            };
            let enabled = config.gpu_mps;
            let dir = config.data_dir.clone();
            tokio::task::spawn_blocking(move || crate::gpu::mps::Mps::start(enabled, &gpus, &dir))
                .await?
        };
        if docker.is_some() {
            info.executors.push(Executor::Docker);
        }
        if microvm.is_some() {
            info.executors.push(Executor::Microvm);
        }
        docker_now.gpu_graphics = graphics_now(
            config.gpu_graphics,
            &config.data_dir,
            docker.is_some(),
            &devices,
        );
        let (docker_tx, docker_rx) = watch::channel(docker_now);
        let (devices_tx, devices_rx) = watch::channel(devices.clone());
        if let Some(bin) = config.docker.clone() {
            let ctx = DockerWatch {
                bin,
                label: docker_label,
                cpu_cap,
                wsl_libs,
                gpus: config.gpus && config.fake_gpus.is_none(),
                forced: config.gpu_graphics,
                data_dir: config.data_dir.clone(),
                key: key.clone(),
                network: microvm.as_ref().is_some_and(|m| m.network_capable()),
                guest_dir,
            };
            tokio::spawn(ctx.run(docker_tx, devices_tx));
        }
        let sampler = {
            let dir = config.data_dir.clone();
            // Only GPUs the cluster may use are watched (NVML stays closed
            // with --no-gpus).
            let gpus = match &devices {
                Some(d) if config.gpus => d.profile.gpus.clone(),
                _ => Vec::new(),
            };
            tokio::task::spawn_blocking(move || Sampler::new(&dir, gpus)).await?
        };
        // The NVIDIA GPUs' health (1.25).
        let gpu_events = crate::gpu::health::GpuEvents::default();
        let gpu_watch = {
            let nvidia: Vec<(String, u32)> = match &devices {
                Some(d) if config.gpus && config.fake_gpus.is_none() => d
                    .profile
                    .gpus
                    .iter()
                    .filter(|g| {
                        g.vendor == pumasi_proto::gpu::GpuVendor::Nvidia
                            && g.driver != "vfio-pci"
                            && !g.pci.is_empty()
                    })
                    .map(|g| (g.pci.clone(), g.index))
                    .collect(),
                _ => Vec::new(),
            };
            let events = gpu_events.clone();
            tokio::task::spawn_blocking(move || crate::gpu::health::Watcher::start(nvidia, events))
                .await?
        };
        let power = crate::power::Power::new(config.power.clone());
        Ok(Self {
            power,
            endpoint,
            key,
            executor,
            docker: docker_rx,
            microvm,
            files: Default::default(),
            config,
            info,
            upgrader,
            upgrade_lock: Default::default(),
            installed: watch::channel(None).0,
            available,
            kernel,
            perf: Arc::new(Mutex::new(perf)),
            rebench: Arc::new(Notify::new()),
            node_store,
            devices: devices_rx,
            webgpu,
            hashing,
            webgpu_checked,
            webgpu_profile,
            webgpu_extra,
            mps: mps.map(Arc::new),
            gpu_sharing,
            sampler: Arc::new(Mutex::new(sampler)),
            key_waiters: Default::default(),
            stops: Default::default(),
            report_tails: Default::default(),
            energy: Default::default(),
            gpu_meter: Default::default(),
            gpu_events,
            _gpu_watch: gpu_watch,
            settings_hook: None,
            restarting: watch::channel(None).0,
            _router: router,
        })
    }

    /// Where GPU health events wait for the control plane (1.25). Tests
    /// push events here as a stand-in for a failing GPU.
    #[doc(hidden)]
    pub fn gpu_events(&self) -> crate::gpu::health::GpuEvents {
        self.gpu_events.clone()
    }

    /// Lets the dashboard change this agent's settings through `hook`
    /// (1.7).
    pub fn with_settings_hook(mut self, hook: SettingsHook) -> Self {
        self.settings_hook = Some(hook);
        self
    }

    /// The availability settings this agent runs with, as options.
    pub fn settings(&self) -> NodeSettings {
        let policy = self.config.availability.as_ref().map(|a| &a.policy);
        NodeSettings {
            slots: self.config.slots,
            max_cpu_percent: self.config.max_cpu_percent,
            only_on_ac: policy.is_some_and(|p| p.only_on_ac),
            idle_minutes: policy
                .and_then(|p| p.idle_for)
                .map(|d| d.as_secs().div_ceil(60)),
            hours: policy
                .map(|p| crate::availability::hours_text(&p.hours))
                .unwrap_or_default(),
        }
    }

    fn settings_report(&self) -> SettingsReport {
        let restarting = self.restarting.borrow().clone();
        SettingsReport {
            settings: restarting.clone().unwrap_or_else(|| self.settings()),
            file: self
                .settings_hook
                .as_ref()
                .map(|h| h.file.display().to_string()),
            restarting: restarting.is_some(),
        }
    }

    /// Applies settings from the dashboard: writes them to the options
    /// file and restarts once idle. Answers with the report and why
    /// nothing changed, if it did not.
    async fn change_settings(&self, new: NodeSettings) -> (SettingsReport, Option<String>) {
        let Some(hook) = self.settings_hook.clone() else {
            return (
                self.settings_report(),
                Some(
                    "this agent was started by hand with its options on the command line, so it cannot keep new ones"
                        .into(),
                ),
            );
        };
        if let Err(e) = new.validate() {
            return (self.settings_report(), Some(format!("{e:#}")));
        }
        let pending = self.restarting.borrow().clone();
        if pending.is_none() && new == self.settings() {
            return (self.settings_report(), None);
        }
        let s = new.clone();
        let written = tokio::task::spawn_blocking(move || (hook.write)(&s))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
            .and_then(|r| r);
        match written {
            Ok(()) => {
                info!(settings = %new.describe(), "new settings written; restarting with them once idle");
                self.restarting.send_replace(Some(new));
                (self.settings_report(), None)
            }
            Err(e) => (self.settings_report(), Some(format!("{e:#}"))),
        }
    }

    /// The signed device profile (GPUs, microVM networking).
    pub fn devices(&self) -> Option<pumasi_proto::gpu::SignedDevices> {
        self.devices.borrow().clone()
    }

    /// The executors this node runs now, and why the others it was
    /// allowed cannot.
    pub fn executors_now(&self) -> pumasi_proto::msg::ExecutorReport {
        report_of(&self.docker.borrow(), self.microvm.is_some())
    }

    /// The signed WebGPU profile (empty when the node offers none).
    pub fn webgpu(&self) -> &pumasi_proto::webgpu::SignedWebGpu {
        &self.webgpu_profile
    }

    /// The latest signed performance profile, if the machine was measured.
    pub fn perf(&self) -> Option<SignedPerf> {
        self.perf.lock().unwrap().clone()
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn info(&self) -> &NodeInfo {
        &self.info
    }

    /// Loads the saved membership, if this agent has joined a cluster before.
    pub fn membership(&self) -> Result<Option<Membership>> {
        let path = self.config.data_dir.join(MEMBERSHIP_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)?;
        Ok(Some(
            serde_json::from_str(&text).context("corrupt membership file")?,
        ))
    }

    fn save_membership(&self, m: &Membership) -> Result<()> {
        let path = self.config.data_dir.join(MEMBERSHIP_FILE);
        std::fs::create_dir_all(&self.config.data_dir)?;
        std::fs::write(&path, serde_json::to_vec_pretty(m)?)?;
        Ok(())
    }

    /// Joins with a ticket, then serves the cluster until a fatal error or
    /// an upgrade.
    pub async fn join(self, ticket: JoinTicket) -> Result<AgentExit> {
        self.serve_replicated(ticket.cluster, ticket.replicas, Some(ticket.secret))
            .await
    }

    /// Reconnects to the cluster this agent joined before.
    pub async fn resume(self) -> Result<AgentExit> {
        let Some(m) = self.membership()? else {
            bail!("this agent has not joined a cluster yet; run `pumasi agent join <TICKET>`");
        };
        self.serve_replicated(m.cluster, m.replicas, None).await
    }

    /// Serves the cluster, reconnecting with backoff when the connection
    /// drops. Returns an error if the control plane rejects us, and
    /// [`AgentExit`] when the process must restart to run a new (or the
    /// previous) binary.
    pub async fn serve(
        self,
        cluster: EndpointAddr,
        join_secret: Option<Secret>,
    ) -> Result<AgentExit> {
        self.serve_replicated(cluster, Vec::new(), join_secret)
            .await
    }

    /// [`Self::serve`] for a cluster with control plane replicas: tries
    /// them in turn and follows the one that answers to the leader.
    pub async fn serve_replicated(
        self,
        cluster: EndpointAddr,
        replicas: Vec<EndpointAddr>,
        join_secret: Option<Secret>,
    ) -> Result<AgentExit> {
        let exit = self.serve_inner(cluster, replicas, join_secret).await;
        // Let go of the file store so a restarted agent can open it.
        self.node_store.shutdown().await;
        exit
    }

    async fn serve_inner(
        &self,
        cluster: EndpointAddr,
        replicas: Vec<EndpointAddr>,
        mut join_secret: Option<Secret>,
    ) -> Result<AgentExit> {
        let candidates = Arc::new(Mutex::new(pumasi_proto::ticket::candidates(
            &cluster, &replicas,
        )));
        // Where to connect next: a leader a replica named, or the next
        // candidate in turn.
        let mut hint: Option<EndpointAddr> = None;
        let mut next = 0usize;
        let mut failed_in_row = 0usize;
        // On trial: running a freshly installed binary not yet welcomed.
        let mut trial: Option<Instant> = None;
        if let Some(up) = &self.upgrader {
            match up.startup()? {
                Startup::Normal => {}
                Startup::Trial => trial = Some(Instant::now()),
                Startup::RolledBack(reason) => return Ok(AgentExit::RolledBack { reason }),
            }
        }
        let rollback = |reason: String| -> Result<AgentExit> {
            let up = self
                .upgrader
                .as_ref()
                .expect("on trial only with an upgrader");
            up.rollback(&reason)?;
            Ok(AgentExit::RolledBack { reason })
        };
        let mut backoff = Duration::from_millis(500);
        let mut installed = self.installed.subscribe();
        loop {
            let version = installed.borrow_and_update().clone();
            if let Some(version) = version {
                return Ok(AgentExit::Upgraded { version });
            }
            if self.restarting.borrow().is_some() {
                return Ok(AgentExit::Reconfigured);
            }
            let (target, count) = {
                let c = candidates.lock().unwrap();
                let t = hint.take().unwrap_or_else(|| c[next % c.len()].clone());
                (t, c.len())
            };
            match self
                .session(&cluster, &target, count, &candidates, &mut join_secret)
                .await
            {
                SessionEnd::NotLeader(leader) => {
                    debug!(replica = %target.id.fmt_short(), "not the leader");
                    match leader {
                        Some(l) if l.id != target.id => {
                            hint = Some(l);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                        _ => next += 1,
                    }
                    failed_in_row += 1;
                    if failed_in_row < count {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    failed_in_row = 0;
                }
                SessionEnd::Rejected(reason) => {
                    if trial.is_some() {
                        return rollback(format!("cluster rejected the new binary: {reason}"));
                    }
                    bail!("cluster rejected this node: {reason}")
                }
                SessionEnd::Upgraded(version) => return Ok(AgentExit::Upgraded { version }),
                SessionEnd::Reconfigured => return Ok(AgentExit::Reconfigured),
                SessionEnd::Slept => {
                    trial = None;
                    info!("asleep; reconnecting when the machine wakes");
                    // The process stops with the machine. Should the sleep
                    // be called off without a notice, go back anyway.
                    self.power.wait_awake(Duration::from_secs(20)).await;
                    backoff = Duration::from_millis(500);
                    failed_in_row = 0;
                    hint = Some(target);
                    continue;
                }
                SessionEnd::Lost(e) => {
                    // The handshake succeeded, so the trial (if any) is over.
                    trial = None;
                    warn!("lost connection to cluster: {e:#}");
                    backoff = Duration::from_millis(500);
                    failed_in_row = 0;
                    // The same replica first: it may just have restarted.
                    hint = Some(target);
                }
                SessionEnd::Failed(e) => {
                    warn!("could not reach cluster: {e:#}");
                    next += 1;
                    failed_in_row += 1;
                    if failed_in_row < count {
                        // Try the other replicas before backing off.
                        continue;
                    }
                    failed_in_row = 0;
                    if let Some(since) = trial
                        && since.elapsed() > TRIAL_TIMEOUT
                    {
                        return rollback(format!(
                            "the new binary could not reach the cluster for {} s: {e:#}",
                            TRIAL_TIMEOUT.as_secs()
                        ));
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                // A binary installed while we were disconnected.
                _ = installed.changed() => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    async fn session(
        &self,
        cluster: &EndpointAddr,
        target: &EndpointAddr,
        replicas: usize,
        candidates: &Arc<Mutex<Vec<EndpointAddr>>>,
        join_secret: &mut Option<Secret>,
    ) -> SessionEnd {
        let connect = self.endpoint.connect(target.clone(), AGENT_ALPN);
        let conn = if replicas > 1 {
            // Others to try: do not wait long on a replica that is down.
            match tokio::time::timeout(Duration::from_secs(10), connect).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => return SessionEnd::Failed(e.into()),
                Err(_) => {
                    return SessionEnd::Failed(anyhow::anyhow!(
                        "timed out connecting to {}",
                        target.id.fmt_short()
                    ));
                }
            }
        } else {
            match connect.await {
                Ok(c) => c,
                Err(e) => return SessionEnd::Failed(e.into()),
            }
        };
        let (mut send, mut recv) = match conn.open_bi().await {
            Ok(s) => s,
            Err(e) => return SessionEnd::Failed(e.into()),
        };
        let mut available = self.available.clone();
        let mut node = self.info.clone();
        node.executors = self.executors_now().executors;
        let hello = AgentHello {
            protocol_version: PROTOCOL_VERSION,
            join_secret: *join_secret,
            node,
            upgrade: self.upgrader.as_ref().map(|u| u.hello()),
            availability: effective(&available.borrow_and_update(), &self.restarting.borrow()),
        };
        // A control plane older than 1.5 ignores what follows the hello.
        let hello_tail = HelloTail {
            minor: PROTOCOL_MINOR,
        };
        if let Err(e) = write_msg_tail(&mut send, &hello, Some(&hello_tail)).await {
            return SessionEnd::Failed(e);
        }
        let mut cp_minor = 0;
        let (cluster_name, heartbeat_ms, role, account) =
            match read_msg_tail::<_, HelloReply, WelcomeTail>(&mut recv)
                .await
                .map(|m| {
                    m.map(|(reply, tail)| {
                        cp_minor = tail.map_or(0, |t| t.minor);
                        reply
                    })
                }) {
                Ok(Some(HelloReply::Welcome {
                    cluster_name,
                    heartbeat_ms,
                    role,
                    account,
                })) => (cluster_name, heartbeat_ms, role, account),
                Ok(Some(HelloReply::Rejected { reason })) => return SessionEnd::Rejected(reason),
                Ok(Some(HelloReply::NotLeader { leader, replicas })) => {
                    merge_replicas(candidates, &replicas);
                    return SessionEnd::NotLeader(leader);
                }
                Ok(None) => {
                    return SessionEnd::Failed(anyhow::anyhow!("cluster closed the stream"));
                }
                Err(e) => return SessionEnd::Failed(e),
            };
        info!(cluster = %cluster_name, node = %self.id().fmt_short(), slots = self.info.slots, %role, %account, "joined cluster");
        if let Some(up) = &self.upgrader {
            up.commit();
        }
        if role == Role::Provider && self.docker.borrow().exec.is_some() {
            info!("docker jobs run here only if the cluster's invite allowed them");
        }
        if join_secret.take().is_some() {
            let m = Membership {
                cluster: cluster.clone(),
                cluster_name: cluster_name.clone(),
                role,
                account: account.clone(),
                replicas: candidates.lock().unwrap().clone(),
            };
            if let Err(e) = self.save_membership(&m) {
                warn!("could not save membership: {e:#}");
            }
        }

        let running: Arc<Mutex<HashMap<TaskRef, Arc<AtomicBool>>>> = Default::default();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<FromAgent>();
        // Other nodes fetch cached collections from this address.
        let addr = dialable_addr(&self.endpoint, self.config.net).await;
        self.node_store.attach(out_tx.clone(), Some(addr));

        // Writer: the only task that touches the send stream.
        let tails = self.report_tails.clone();
        let writer = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                // A report carries its timings after it in the frame. A
                // control plane older than 1.4 ignores them.
                let tail = match &msg {
                    FromAgent::Report { report, .. } => tails.lock().unwrap().remove(&report.task),
                    _ => None,
                };
                if let Err(e) = write_msg_tail(&mut send, &msg, tail.as_ref()).await {
                    debug!("write failed: {e:#}");
                    break;
                }
            }
        });

        // Heartbeats.
        let heartbeat = {
            let out_tx = out_tx.clone();
            let running = running.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(heartbeat_ms.max(100)));
                loop {
                    tick.tick().await;
                    let tasks: Vec<TaskRef> = running.lock().unwrap().keys().copied().collect();
                    if out_tx
                        .send(FromAgent::Heartbeat { running: tasks })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };

        // Metrics every few seconds.
        let metrics = {
            let out_tx = out_tx.clone();
            let running = running.clone();
            let sampler = self.sampler.clone();
            let meter = self.energy.clone();
            let gpu_meter = self.gpu_meter.clone();
            let gpu_events = self.gpu_events.clone();
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as f64;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(METRICS_EVERY_SECS));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let n = running.lock().unwrap().len() as u32;
                    let sampler = sampler.clone();
                    let gpu_meter = gpu_meter.clone();
                    let Ok((m, extra, fans)) = tokio::task::spawn_blocking(move || {
                        let mut s = sampler.lock().unwrap();
                        let (m, extra) = s.sample(n);
                        // What each run did on its GPUs (1.25): the
                        // per-process figures only while runs hold GPUs.
                        if gpu_meter.active() {
                            let procs = s.gpu_processes();
                            gpu_meter.sample(Instant::now(), &m.gpus, &procs);
                        } else {
                            gpu_meter.sample(Instant::now(), &m.gpus, &Default::default());
                        }
                        (m, extra, s.fans().to_vec())
                    })
                    .await
                    else {
                        continue;
                    };
                    // Each run's share of what the machine drew (1.22).
                    meter.sample(
                        Instant::now(),
                        crate::energy::PowerSample {
                            cpu_w: extra.cpu_power_w.map(f64::from),
                            gpu_w: m
                                .gpus
                                .iter()
                                .filter_map(|g| Some((g.index, f64::from(g.power_w?))))
                                .collect(),
                            busy_cores: Some(f64::from(m.cpu_percent) / 100.0 * cpus),
                        },
                    );
                    if out_tx.send(FromAgent::Metrics(Box::new(m))).is_err() {
                        break;
                    }
                    // What the GPUs' health watcher found, for a 1.25
                    // control plane (an older one would not know it; the
                    // queue keeps the newest).
                    if cp_minor >= pumasi_proto::GPU_HEALTH_MINOR {
                        let events = gpu_events.take();
                        if !events.is_empty() && out_tx.send(FromAgent::GpuHealth(events)).is_err()
                        {
                            break;
                        }
                    }
                    // The fans, for a 1.24 control plane (before the extra,
                    // which ends the sample there).
                    if cp_minor >= pumasi_proto::FAN_MINOR
                        && out_tx.send(FromAgent::Fans(fans)).is_err()
                    {
                        break;
                    }
                    // What goes beyond the metrics, for a 1.15 control
                    // plane (right after, so it joins this sample).
                    if cp_minor >= pumasi_proto::METRICS_EXTRA_MINOR
                        && out_tx
                            .send(FromAgent::MetricsExtra(Box::new(extra)))
                            .is_err()
                    {
                        break;
                    }
                }
            })
        };

        // The profile, then a new one whenever the machine is measured again:
        // when the profile goes stale or the cluster asks, once no task runs.
        if let Some(p) = self.perf() {
            let _ = out_tx.send(FromAgent::Perf(Box::new(p)));
        }
        let mut devices = self.devices.clone();
        let known = devices.borrow_and_update().clone();
        if let Some(d) = known {
            let _ = out_tx.send(FromAgent::Devices(Box::new(d)));
        }
        // The control plane is never older than its agents, so it knows this.
        let _ = out_tx.send(FromAgent::WebGpu(Box::new(self.webgpu_profile.clone())));
        if cp_minor >= pumasi_proto::GPU_SHARING_MINOR
            && self.gpu_sharing != pumasi_proto::gpu::GpuSharing::default()
        {
            let _ = out_tx.send(FromAgent::GpuSharing(Box::new(self.gpu_sharing.clone())));
        }
        if cp_minor >= pumasi_proto::GPU_MINOR {
            let extra = if cp_minor >= pumasi_proto::GPU_HEALTH_MINOR {
                self.webgpu_extra.clone()
            } else {
                // A control plane before 1.25 knows only the first
                // features.
                let mut e = self.webgpu_extra.extra.clone();
                for a in &mut e.adapters {
                    a.features.retain(|f| f.before_1_25());
                }
                pumasi_proto::webgpu::SignedWebGpuExtra::sign(e, &self.key)
            };
            let _ = out_tx.send(FromAgent::WebGpuExtra(Box::new(extra)));
        }
        let mut docker = self.docker.clone();
        let microvm_on = self.microvm.is_some();
        // Docker networks with allow lists (1.27), for a control plane
        // that knows.
        let docker_net = (self.config.docker.is_some()
            && cp_minor >= pumasi_proto::DOCKER_NET_MINOR)
            .then_some(());
        {
            let now = docker.borrow_and_update();
            let _ = out_tx.send(FromAgent::Executors(Box::new(report_of(&now, microvm_on))));
            if docker_net.is_some() {
                let _ = out_tx.send(FromAgent::DockerNet(now.net()));
            }
        }
        // The TEEs confidential tasks can run in here (none without
        // microVMs).
        let tee = self
            .microvm
            .as_ref()
            .map(|vm| vm.tee_report())
            .unwrap_or_default();
        let _ = out_tx.send(FromAgent::Tee(Box::new(tee)));
        // How the machine sleeps and wakes, for a control plane that
        // knows (1.5).
        let knows_power = cp_minor >= POWER_MINOR;
        if knows_power {
            let power = self.power.clone();
            let out_tx = out_tx.clone();
            tokio::spawn(async move {
                if let Ok(report) = tokio::task::spawn_blocking(move || power.report()).await {
                    let _ = out_tx.send(FromAgent::Power(Box::new(report)));
                }
            });
        }
        let mut asleep = self.power.asleep();
        // A sleep announced before this session came up is over or under
        // way: only a new one ends the session.
        asleep.borrow_and_update();
        self.power.session(true);
        let mut slept = false;
        // Docker coming and going, and the GPUs it reaches.
        let docker_changes = {
            let out_tx = out_tx.clone();
            tokio::spawn(async move {
                loop {
                    let msg = tokio::select! {
                        r = docker.changed() => {
                            if r.is_err() {
                                break;
                            }
                            let now = docker.borrow_and_update().clone();
                            if out_tx
                                .send(FromAgent::Executors(Box::new(report_of(&now, microvm_on))))
                                .is_err()
                            {
                                break;
                            }
                            match docker_net {
                                Some(()) => FromAgent::DockerNet(now.net()),
                                None => continue,
                            }
                        }
                        r = devices.changed() => {
                            if r.is_err() {
                                break;
                            }
                            let changed = devices.borrow_and_update().clone();
                            match changed {
                                Some(d) => FromAgent::Devices(Box::new(d)),
                                None => continue,
                            }
                        }
                    };
                    if out_tx.send(msg).is_err() {
                        break;
                    }
                }
            })
        };
        let _docker_changes = AbortOnDrop(docker_changes);
        let benchmarks = self.config.bench.clone().map(|config| {
            let out_tx = out_tx.clone();
            let running = running.clone();
            let perf = self.perf.clone();
            let rebench = self.rebench.clone();
            let (dir, kernel, key, cpus) = (
                self.config.data_dir.clone(),
                self.kernel.clone(),
                self.key.clone(),
                self.info.cpus,
            );
            tokio::spawn(async move {
                loop {
                    let age = perf
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|p| now_unix().saturating_sub(p.profile.measured_unix))
                        .unwrap_or(u64::MAX);
                    let wait = config.interval.saturating_sub(Duration::from_secs(age));
                    tokio::select! {
                        _ = tokio::time::sleep(wait.max(Duration::from_secs(60))) => {}
                        _ = rebench.notified() => {}
                    }
                    while !running.lock().unwrap().is_empty() {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    let (c, d, k, key) = (config.clone(), dir.clone(), kernel.clone(), key.clone());
                    let res = tokio::task::spawn_blocking(move || {
                        bench::profile(&c, &d, &k, &key, cpus, true)
                    })
                    .await;
                    match res {
                        Ok(Ok(p)) => {
                            *perf.lock().unwrap() = Some(p.clone());
                            if out_tx.send(FromAgent::Perf(Box::new(p))).is_err() {
                                break;
                            }
                        }
                        Ok(Err(e)) => warn!("benchmark failed: {e:#}"),
                        Err(e) => warn!("benchmark panicked: {e}"),
                    }
                }
            })
        });

        // Availability changes, as they happen (the hello carried the
        // state at connect time).
        // A settings change waiting to restart pauses the node (1.7).
        let availability = {
            let out_tx = out_tx.clone();
            let mut restarting = self.restarting.subscribe();
            let mut last = effective(&available.borrow(), &restarting.borrow_and_update());
            tokio::spawn(async move {
                // Without an availability policy nothing ever sends on
                // `available`.
                let mut policy = true;
                loop {
                    tokio::select! {
                        r = available.changed(), if policy => {
                            if r.is_err() {
                                policy = false;
                                continue;
                            }
                        }
                        r = restarting.changed() => {
                            if r.is_err() {
                                break;
                            }
                        }
                    }
                    let now = effective(
                        &available.borrow_and_update(),
                        &restarting.borrow_and_update(),
                    );
                    if now == last {
                        continue;
                    }
                    last = now.clone();
                    if out_tx.send(FromAgent::Availability(now)).is_err() {
                        break;
                    }
                }
            })
        };
        // The settings, for a control plane that edits them (1.7).
        let knows_settings = cp_minor >= SETTINGS_MINOR;
        if knows_settings {
            let _ = out_tx.send(FromAgent::Settings {
                report: Box::new(self.settings_report()),
                error: None,
            });
        }
        let mut restart_check = tokio::time::interval(Duration::from_millis(500));

        // An upgrade in progress reports a failure here; a success shows
        // in `installed`.
        let (up_tx, mut up_rx) = mpsc::unbounded_channel::<([u8; 32], UpgradeEnd)>();
        let mut upgrading = false;
        let mut installed = self.installed.subscribe();
        // Look once at what is there already: an upgrade may have finished
        // since the reconnect loop checked.
        installed.mark_changed();

        // Reader: handle assignments and cancellations.
        let end = loop {
            let msg = tokio::select! {
                m = read_msg::<_, ToAgent>(&mut recv) => m,
                Ok(()) = asleep.changed() => {
                    if !*asleep.borrow_and_update() {
                        continue;
                    }
                    // Checkpointing runs stop first (briefly) and send
                    // their checkpoints, so they go on elsewhere.
                    self.stop_for_sleep(&running).await;
                    // Say goodbye: the control plane moves our runs at
                    // once and closes the connection, which is how we
                    // know it heard. The OS waits a moment for this.
                    if knows_power && out_tx.send(FromAgent::Sleeping).is_ok() {
                        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                    }
                    slept = true;
                    break anyhow::anyhow!("the machine is going to sleep");
                }
                Ok(()) = installed.changed() => {
                    let Some(version) = installed.borrow_and_update().clone() else {
                        continue;
                    };
                    self.power.session(false);
                    heartbeat.abort();
                    metrics.abort();
                    availability.abort();
                    if let Some(b) = &benchmarks {
                        b.abort();
                    }
                    writer.abort();
                    conn.close(0u32.into(), b"upgrading");
                    return SessionEnd::Upgraded(version);
                }
                _ = restart_check.tick(), if self.restarting.borrow().is_some() => {
                    if !running.lock().unwrap().is_empty() {
                        continue;
                    }
                    // The settings answer goes out first.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    self.power.session(false);
                    heartbeat.abort();
                    metrics.abort();
                    availability.abort();
                    if let Some(b) = &benchmarks {
                        b.abort();
                    }
                    writer.abort();
                    conn.close(0u32.into(), b"restarting with new settings");
                    return SessionEnd::Reconfigured;
                }
                Some((sha, end)) = up_rx.recv() => {
                    upgrading = false;
                    if let UpgradeEnd::Failed(reason) = end {
                        let _ = out_tx.send(FromAgent::UpgradeFailed { sha256: sha, reason });
                    }
                    continue;
                }
            };
            match msg {
                Ok(Some(ToAgent::Upgrade(release))) => {
                    let sha = release.file().sha256;
                    let refuse = match &self.upgrader {
                        None => Some("this agent cannot replace its own binary".to_string()),
                        Some(up) if !up.accepts(role) => Some(
                            "upgrades are off on this node (start the agent with --auto-upgrade to accept them)"
                                .to_string(),
                        ),
                        Some(_)
                            if pumasi_proto::release::is_older(
                                &release.file().version,
                                pumasi_proto::version(),
                            ) =>
                        {
                            Some(format!(
                                "release {} is older than this agent ({}); refusing to downgrade",
                                release.file().version,
                                pumasi_proto::version()
                            ))
                        }
                        Some(up) => up
                            .failed_before(&sha)
                            .map(|r| format!("failed before on this node: {r}")),
                    };
                    if let Some(reason) = refuse {
                        let _ = out_tx.send(FromAgent::UpgradeFailed {
                            sha256: sha,
                            reason,
                        });
                        continue;
                    }
                    if upgrading {
                        continue;
                    }
                    upgrading = true;
                    let up = self.upgrader.clone().expect("checked above");
                    let conn = conn.clone();
                    let running = running.clone();
                    let up_tx = up_tx.clone();
                    let lock = self.upgrade_lock.clone();
                    let installed = self.installed.clone();
                    let cluster_key = *cluster.id.as_bytes();
                    info!(version = %release.file().version, "cluster offered an agent upgrade");
                    tokio::spawn(async move {
                        // An upgrade from an earlier session may still be
                        // installing; if it succeeds the process restarts
                        // before this one starts.
                        let _one_at_a_time = lock.lock().await;
                        if installed.borrow().is_some() {
                            return;
                        }
                        let end = match up.fetch(&conn, *release, &cluster_key, role).await {
                            // The connection went away mid-download: the
                            // cluster offers the release again on the
                            // next session, so this is no failure of it.
                            Err(e) if conn.close_reason().is_some() => {
                                debug!("upgrade download interrupted: {e:#}");
                                UpgradeEnd::Interrupted
                            }
                            Err(e) => UpgradeEnd::Failed(format!("{e:#}")),
                            Ok(staged) => {
                                // Tasks placed before the offer finish first.
                                while !running.lock().unwrap().is_empty() {
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                }
                                match up.install(staged).await {
                                    Ok(version) => {
                                        // Seen by the session, or by the
                                        // reconnect loop if it has ended.
                                        installed.send_replace(Some(version));
                                        return;
                                    }
                                    Err(e) => UpgradeEnd::Failed(format!("{e:#}")),
                                }
                            }
                        };
                        if let UpgradeEnd::Failed(reason) = &end {
                            warn!("upgrade failed: {reason}");
                            up.record_failure(&sha, reason);
                        }
                        let _ = up_tx.send((sha, end));
                    });
                }
                Ok(Some(ToAgent::Settings(new))) => {
                    let (report, error) = self.change_settings(*new).await;
                    if let Some(e) = &error {
                        warn!("settings from the cluster not applied: {e}");
                    }
                    if knows_settings {
                        let _ = out_tx.send(FromAgent::Settings {
                            report: Box::new(report),
                            error,
                        });
                    }
                }
                Ok(Some(ToAgent::Assign(mut a))) => {
                    // Cache shared files and compile modules here, in message
                    // order, so later assignments that only carry hashes
                    // find them.
                    if let (Some(hash), Some(files)) = (a.files_hash, a.files.take()) {
                        self.files.lock().unwrap().insert(hash, Arc::new(files));
                    }
                    let load_error = match (a.module.take(), a.module_hash) {
                        (Some(bytes), Some(hash)) => {
                            let executor = self.executor.clone();
                            tokio::task::spawn_blocking(move || executor.load_module(hash, &bytes))
                                .await
                                .map_err(anyhow::Error::from)
                                .and_then(|r| r)
                                .err()
                        }
                        _ => None,
                    };
                    match load_error {
                        None => self.start_task(*a, target, cluster, &running, &out_tx),
                        Some(e) => {
                            let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                                a.task,
                                format!("{e:#}"),
                            ))));
                        }
                    }
                }
                Ok(Some(ToAgent::Benchmark(ch))) => {
                    // As fast as possible: the cluster times the answer.
                    let kernel = self.kernel.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let res =
                            tokio::task::spawn_blocking(move || kernel.run(ch.seed, ch.iters))
                                .await;
                        match res {
                            Ok(Ok((result, _))) => {
                                let _ = out_tx.send(FromAgent::BenchResult {
                                    nonce: ch.nonce,
                                    result,
                                });
                            }
                            Ok(Err(e)) => warn!("benchmark check failed: {e:#}"),
                            Err(e) => warn!("benchmark check panicked: {e}"),
                        }
                    });
                }
                Ok(Some(ToAgent::DiskChallenge(ch))) => {
                    // As fast as possible: the cluster times each step.
                    let dir = self
                        .config
                        .bench
                        .as_ref()
                        .map(|b| b.dir.clone())
                        .unwrap_or_else(|| self.config.data_dir.clone());
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let at = dir.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            crate::bench::disk_challenge(&at, &ch)
                        })
                        .await;
                        let last = matches!(ch.step, pumasi_proto::verify::DiskStep::Random { .. });
                        let failed = !matches!(res, Ok(Ok(_)));
                        let result = match res {
                            Ok(Ok(a)) => Ok(a),
                            Ok(Err(e)) => Err(format!("{e:#}")),
                            Err(e) => Err(format!("disk check panicked: {e}")),
                        };
                        let _ = out_tx.send(FromAgent::ChallengeResult {
                            nonce: ch.nonce,
                            result,
                        });
                        // After the answer, so the cluster does not time it.
                        if last || failed {
                            let _ = tokio::task::spawn_blocking(move || {
                                crate::bench::remove_disk_challenge(&dir)
                            })
                            .await;
                        }
                    });
                }
                Ok(Some(ToAgent::MemoryChallenge(ch))) => {
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            crate::bench::memory_challenge(&ch)
                        })
                        .await;
                        let result = match res {
                            Ok(Ok(a)) => Ok(a),
                            Ok(Err(e)) => Err(format!("{e:#}")),
                            Err(e) => Err(format!("memory check panicked: {e}")),
                        };
                        let _ = out_tx.send(FromAgent::ChallengeResult {
                            nonce: ch.nonce,
                            result,
                        });
                    });
                }
                Ok(Some(ToAgent::GpuChallenge(ch))) => {
                    let gpu = self
                        .devices
                        .borrow()
                        .as_ref()
                        .and_then(|d| d.profile.gpus.iter().find(|g| g.index == ch.device))
                        .cloned();
                    // A WebGPU adapter's slot, or a GPU measured over
                    // WebGPU (1.10); else CUDA.
                    let over_webgpu = (ch.device >= pumasi_proto::webgpu::WEBGPU_SLOT_BASE
                        || self.webgpu_checked.contains(&ch.device))
                    .then(|| self.hashing.clone())
                    .flatten();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let solutions = if let Some(w) = over_webgpu {
                            tokio::task::spawn_blocking(move || w.solve(ch.device, &ch))
                                .await
                                .unwrap_or_default()
                        } else if let Some(g) = gpu {
                            tokio::task::spawn_blocking(move || crate::gpu::solve_on(&g, &ch))
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let _ = out_tx.send(FromAgent::GpuResult {
                            nonce: ch.nonce,
                            solutions,
                        });
                    });
                }
                Ok(Some(ToAgent::Rebenchmark)) => {
                    if self.config.bench.is_some() {
                        info!("the cluster asked for a new benchmark");
                        self.rebench.notify_one();
                    }
                }
                Ok(Some(ToAgent::Replicas(list))) => {
                    merge_replicas(candidates, &list);
                    // What it keeps follows the cluster (1.28): replicas
                    // that left are dropped, moved ones have their new
                    // address.
                    if let Ok(Some(mut m)) = self.membership()
                        && m.replicas != list
                    {
                        m.replicas = list;
                        if let Err(e) = self.save_membership(&m) {
                            warn!("could not save the control plane replicas: {e:#}");
                        }
                    }
                }
                Ok(Some(ToAgent::Cache(policy))) => {
                    let store = self.node_store.clone();
                    tokio::spawn(async move { store.set_policy(*policy).await });
                }
                Ok(Some(ToAgent::CacheDatasets(groups))) => {
                    let store = self.node_store.clone();
                    tokio::spawn(async move { store.set_dataset_caps(groups).await });
                }
                Ok(Some(ToAgent::Hold { roots, sources })) => {
                    // In order: the lock in `hold` is taken before this
                    // returns to the next message.
                    let store = self.node_store.clone();
                    let cluster = cluster.clone();
                    let (go, ready) = tokio::sync::oneshot::channel::<()>();
                    tokio::spawn(async move {
                        let held = store.hold_guard().await;
                        let _ = go.send(());
                        store.hold(held, roots, sources, cluster).await
                    });
                    let _ = ready.await;
                }
                Ok(Some(ToAgent::Scrub)) => {
                    let store = self.node_store.clone();
                    tokio::spawn(async move { store.scrub().await });
                }
                Ok(Some(ToAgent::Stop { task, grace_ms })) => {
                    self.stop_run(task, grace_ms, &running);
                }
                Ok(Some(ToAgent::Cancel(task))) => {
                    if let Some(flag) = running.lock().unwrap().get(&task) {
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Ok(Some(ToAgent::Wake { macs })) => {
                    // Another node of the cluster sleeps on our LAN.
                    match self.power.wake_sender() {
                        Some(sender) => {
                            tokio::task::spawn_blocking(move || {
                                let (sent, errors) =
                                    pumasi_proto::power::wake_all(sender.as_ref(), &macs);
                                info!(
                                    packets = sent,
                                    "sent Wake-on-LAN magic packets for the cluster"
                                );
                                for e in errors {
                                    warn!("magic packet: {e}");
                                }
                            });
                        }
                        None => debug!("asked to send a magic packet, but this agent sends none"),
                    }
                }
                Ok(Some(ToAgent::Probe { node, addr, bytes })) => {
                    // The control plane asks one probe at a time.
                    let endpoint = self.endpoint.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let r = crate::probe::probe(&endpoint, node, addr, bytes).await;
                        debug!(to = %r.node, rtt_us = ?r.rtt_us, bps = ?r.bps(), error = ?r.error, "network probe");
                        let _ = out_tx.send(FromAgent::Probe(Box::new(r)));
                    });
                }
                Ok(Some(ToAgent::Keys { task, reply })) => {
                    let waiter = self.key_waiters.lock().unwrap().remove(&task);
                    if let Some(w) = waiter {
                        let _ = w.send(reply);
                    }
                }
                Ok(None) => break anyhow::anyhow!("cluster closed the stream"),
                Err(e) => break e,
            }
        };

        // Stop everything from this session; the control plane reschedules.
        for flag in running.lock().unwrap().values() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        heartbeat.abort();
        metrics.abort();
        availability.abort();
        if let Some(b) = &benchmarks {
            b.abort();
        }
        writer.abort();
        conn.close(0u32.into(), b"bye");
        // The OS may go on (to sleep), whether or not anyone heard us.
        self.power.session(false);
        if slept {
            return SessionEnd::Slept;
        }
        SessionEnd::Lost(end)
    }

    /// `cluster_addr` is the control plane replica serving us (the file
    /// store), `cluster_key` the cluster's key (for receipts).
    fn start_task(
        &self,
        a: TaskAssignment,
        cluster_addr: &EndpointAddr,
        cluster_key: &EndpointAddr,
        running: &Arc<Mutex<HashMap<TaskRef, Arc<AtomicBool>>>>,
        out_tx: &mpsc::UnboundedSender<FromAgent>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        running.lock().unwrap().insert(a.task, cancel.clone());
        let stop = a.checkpoint.as_ref().map(|_| {
            let s = Arc::new(StopSignal::new(a.executor == Executor::Wasm));
            self.stops.lock().unwrap().insert(a.task, s.clone());
            s
        });
        let stops = self.stops.clone();
        // The machine stays awake until this run is reported.
        let awake = self.power.task();
        let executor = self.executor.clone();
        let docker = self.docker.borrow().exec.clone();
        let microvm = self.microvm.clone();
        let shared: Arc<Vec<FileEntry>> = match a.files_hash {
            Some(h) => match self.files.lock().unwrap().get(&h) {
                Some(f) => f.clone(),
                None => {
                    running.lock().unwrap().remove(&a.task);
                    let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                        a.task,
                        "job input files not received".into(),
                    ))));
                    return;
                }
            },
            None => Arc::new(Vec::new()),
        };
        let running = running.clone();
        let out_tx = out_tx.clone();
        let key = self.key.clone();
        let corrupt = self.config.corrupt_results;
        // A wasm task's GPUs are WebGPU adapters, named by their slots
        // (several since 1.16).
        let mut webgpu = None;
        let gpus: Vec<pumasi_proto::gpu::GpuInfo> = if a.executor == Executor::Wasm {
            if !a.gpus.is_empty() {
                webgpu = self.webgpu.as_ref().and_then(|g| {
                    let adapters: Option<Vec<u32>> =
                        a.gpus.iter().map(|slot| g.by_slot(*slot)).collect();
                    adapters.map(|adapters| crate::webgpu::WebGpuTask {
                        gpu: g.clone(),
                        adapters,
                        pids: Default::default(),
                    })
                });
                if webgpu.is_none() {
                    running.lock().unwrap().remove(&a.task);
                    let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                        a.task,
                        format!("this node has no WebGPU adapter {:?}", a.gpus),
                    ))));
                    return;
                }
            }
            Vec::new()
        } else {
            self.devices
                .borrow()
                .as_ref()
                .map(|d| {
                    d.profile
                        .gpus
                        .iter()
                        .filter(|g| a.gpus.contains(&g.index))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        if a.executor != Executor::Wasm && gpus.len() != a.gpus.len() {
            running.lock().unwrap().remove(&a.task);
            let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                a.task,
                format!("this node has no GPU {:?}", a.gpus),
            ))));
            return;
        }
        // A part of an NVIDIA GPU runs under MPS where the node has it
        // (1.16): its memory and threads are limited to its part.
        let mps_part = match (&self.mps, gpus.as_slice()) {
            (Some(mps), [g]) if self.gpu_sharing.limited(g.index) => {
                crate::gpu::mps::share_of(&a.input.env).map(|share| mps.part(g, share))
            }
            _ => None,
        };
        let node_store = self.node_store.clone();
        let cluster_addr = cluster_addr.clone();
        let cluster = *cluster_key.id.as_bytes();
        let key_link = crate::executor::KeyLink {
            task: a.task,
            tx: out_tx.clone(),
            waiters: self.key_waiters.clone(),
        };
        let tails = self.report_tails.clone();
        let meter = self.energy.clone();
        // What it does on its GPUs (1.25): a wasm run's adapters that are
        // the machine's GPUs, a Docker run's GPUs.
        let gpu_meter = self.gpu_meter.clone();
        let held: Vec<crate::gpu::per_task::HeldGpu> = self
            .devices
            .borrow()
            .as_ref()
            .map(|d| {
                d.profile
                    .gpus
                    .iter()
                    .filter(|g| a.gpus.contains(&g.index) && g.driver != "vfio-pci")
                    .map(|g| crate::gpu::per_task::HeldGpu {
                        index: g.index,
                        name: g.name.clone(),
                        memory_bytes: g.vram_mib << 20,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let gpu_share = (!held.is_empty())
            .then(|| crate::gpu::mps::share_of(&a.input.env))
            .flatten();
        let gpu_pids = crate::gpu::per_task::GpuPids::default();
        if let Some(w) = webgpu.as_mut() {
            w.pids = gpu_pids.clone();
        }
        debug!(task = %a.task, executor = %a.executor, "starting task");
        tokio::spawn(async move {
            let _awake = awake;
            let task = a.task;
            let mut timing = TaskTiming::default();
            // Mounted datasets and a private image come from the file store
            // first; the run's timeout starts after.
            let fetch_start = Instant::now();
            let prepared = prepare_io(
                &node_store,
                &a,
                &cluster_addr,
                &docker,
                &microvm,
                &cancel,
                key_link,
                stop.clone(),
            )
            .await;
            let (mut io, _held, _dirs) = match prepared {
                Ok(p) => p,
                Err(_) if stop.as_ref().is_some_and(|s| s.requested().is_some()) => {
                    // Asked to stop before it started: it goes on elsewhere
                    // from the checkpoint it had.
                    running.lock().unwrap().remove(&task);
                    stops.lock().unwrap().remove(&task);
                    let _ = out_tx.send(FromAgent::Stopped {
                        task,
                        checkpoint: None,
                        error: None,
                    });
                    return;
                }
                Err(e) => {
                    running.lock().unwrap().remove(&task);
                    stops.lock().unwrap().remove(&task);
                    let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                        task,
                        format!("{e:#}"),
                    ))));
                    return;
                }
            };
            // Only a task that mounts something waits for the store.
            if io.staged.is_some() || io.image.is_some() || io.confidential.is_some() {
                timing.fetch_ms = fetch_start.elapsed().as_millis() as u64;
            }
            let pull = io.pull.clone();
            let net_count = io.net_usage.clone();
            io.gpus = gpus;
            io.gpu_pids = gpu_pids.clone();
            io.mps = mps_part;
            io.webgpu = webgpu;
            io.gpu_capabilities = a.gpu_capabilities.clone();
            io.image_report = Some(crate::executor::ImageReport {
                task,
                tx: out_tx.clone(),
            });
            // What the task prints goes to the cluster as it comes (not for
            // check runs: only the task's own run is shown; and a
            // confidential task's output never leaves its VM in the clear).
            let streamer = (!task.check && a.confidential.is_none()).then(|| {
                let live = LiveOutput::default();
                // Stops with the run, however it ends.
                io.live = Some(live.clone());
                let out_tx = out_tx.clone();
                AbortOnDrop(tokio::spawn(async move {
                    let mut tick = tokio::time::interval(LIVE_OUTPUT_EVERY);
                    loop {
                        tick.tick().await;
                        let (stdout, stderr) = live.take();
                        if stdout.is_empty() && stderr.is_empty() {
                            continue;
                        }
                        if out_tx
                            .send(FromAgent::Logs {
                                task,
                                stdout,
                                stderr,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }))
            });
            // A periodic checkpoint (1.21) goes to the file store as soon as
            // the task has saved it, and the control plane keeps the latest.
            let periodic_done = Arc::new(AtomicBool::new(false));
            let _periodic = match (a.checkpoint_every_ms, io.checkpoint.as_mut()) {
                (Some(ms), Some(c)) if !task.check => {
                    let (tx, mut rx) = mpsc::unbounded_channel::<TempDir>();
                    let p = crate::executor::PeriodicCheckpoint {
                        every: Duration::from_millis(ms),
                        ack_within: Duration::from_millis(
                            a.checkpoint.as_ref().map_or(30_000, |c| c.grace_ms),
                        ),
                        scratch: node_store.scratch_root(),
                        sink: tx,
                    };
                    if a.executor == Executor::Wasm {
                        tokio::spawn(crate::executor::host_dir_checkpoints(
                            c.dir.clone(),
                            p.clone(),
                            periodic_done.clone(),
                        ));
                    }
                    c.periodic = Some(p);
                    let node_store = node_store.clone();
                    let cluster_addr = cluster_addr.clone();
                    let out_tx = out_tx.clone();
                    Some(AbortOnDrop(tokio::spawn(async move {
                        while let Some(dir) = rx.recv().await {
                            match node_store.push_output(dir.path(), &cluster_addr).await {
                                Ok(s) => {
                                    info!(task = %task, files = s.files, bytes = s.size, "periodic checkpoint saved");
                                    if out_tx
                                        .send(FromAgent::Checkpointed {
                                            task,
                                            checkpoint: s,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    warn!(task = %task, "periodic checkpoint not saved: {e:#}")
                                }
                            }
                        }
                    })))
                }
                _ => None,
            };
            // Its share of the machine's power from here (1.22). A WASM
            // run's CPU time is read only when it ends: it counts as one
            // busy core meanwhile.
            meter.start(
                task,
                io.gpus.iter().map(|g| g.index).collect(),
                (a.executor != Executor::Wasm).then(|| io.cpu_feed.clone()),
            );
            gpu_meter.start(task, held, gpu_pids, gpu_share);
            let result: Result<RunResult> = match a.executor {
                Executor::Wasm => {
                    let Some(hash) = a.module_hash else {
                        meter.forget(task);
                        gpu_meter.forget(task);
                        let _ = out_tx.send(FromAgent::Done(Box::new(error_report(
                            task,
                            "no module".into(),
                        ))));
                        return;
                    };
                    let a = a.clone();
                    let io = io.clone();
                    tokio::task::spawn_blocking(move || {
                        executor.run_io(
                            &hash, &a.program, &a.input, &shared, &a.limits, a.seed, cancel, &io,
                        )
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("executor panicked: {e}"))
                }
                Executor::Docker => match (docker, a.docker.as_ref()) {
                    (Some(d), Some(spec)) => Ok(d
                        .run_io(task, spec, &a.input, &shared, &a.limits, cancel, &io)
                        .await),
                    (None, _) => Err(anyhow::anyhow!("docker is not enabled on this node")),
                    (_, None) => Err(anyhow::anyhow!("docker task without an image")),
                },
                Executor::Microvm => match (microvm, a.docker.as_ref()) {
                    (Some(vm), Some(spec)) => Ok(vm
                        .run_io(task, spec, &a.input, &shared, &a.limits, cancel, &io)
                        .await),
                    (None, _) => Err(anyhow::anyhow!("microVMs are not enabled on this node")),
                    (_, None) => Err(anyhow::anyhow!("microvm task without an image")),
                },
                // The control plane settles an image job on one of the two
                // before it places a run.
                Executor::Image => Err(anyhow::anyhow!(
                    "an image task must be sent as docker or microvm"
                )),
            };
            drop(streamer);
            let energy = meter.finish(task);
            let gpu_use = gpu_meter.finish(task);
            periodic_done.store(true, std::sync::atomic::Ordering::Relaxed);
            // What the run used (1.21), for the job's runs and the hint.
            let mut run_use = result.as_ref().map(|r| r.usage).unwrap_or_default();
            if let Ok(r) = result.as_ref()
                && run_use.peak_memory_bytes.is_none()
            {
                run_use.peak_memory_bytes = r.peak_memory_bytes;
            }
            if a.executor == Executor::Microvm {
                let used = net_count.get();
                run_use.net_rx_bytes = Some(used.rx_bytes);
                run_use.net_tx_bytes = Some(used.tx_bytes);
            }
            // A run told to stop sends its checkpoint instead of a result.
            if let Some(c) = io.checkpoint.as_ref().filter(|c| c.stop.delivered()) {
                let (checkpoint, error) = match result {
                    Err(e) => (None, Some(format!("{e:#}"))),
                    Ok(_) => match pumasi_proto::job::dir_files(&c.dir) {
                        Ok(f) if f.is_empty() => (None, None),
                        Ok(_) => match node_store.push_output(&c.dir, &cluster_addr).await {
                            Ok(s) => {
                                info!(task = %task, files = s.files, bytes = s.size, "checkpoint saved to the file store");
                                (Some(s), None)
                            }
                            Err(e) => (None, Some(format!("{e:#}"))),
                        },
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                };
                running.lock().unwrap().remove(&task);
                stops.lock().unwrap().remove(&task);
                let _ = out_tx.send(FromAgent::Stopped {
                    task,
                    checkpoint,
                    error,
                });
                return;
            }
            stops.lock().unwrap().remove(&task);
            // Output files kept on disk go in the report when they fit, or
            // to the file store.
            timing.pull_ms = pull.ms();
            let upload_start = Instant::now();
            let result = match result {
                Ok(r) => finish_output(r, a.output, &node_store, &cluster_addr).await,
                Err(e) => Err(e),
            };
            // Output that went in the report was not uploaded.
            if matches!(&result, Ok((_, Some(_)))) {
                timing.upload_ms = upload_start.elapsed().as_millis() as u64;
            }
            running.lock().unwrap().remove(&task);
            let mut stored: Option<StoredOutput> = None;
            let report = match result {
                Ok((mut r, s)) => {
                    stored = s;
                    if corrupt && r.outcome.is_success() {
                        r.stdout = b"made up".to_vec();
                    }
                    // Nothing ran, so there is nothing to bill.
                    let usage =
                        (!matches!(r.outcome, pumasi_proto::msg::Outcome::Error(_))).then(|| {
                            let usage = Usage {
                                cluster,
                                node: *key.public().as_bytes(),
                                task,
                                executor: a.executor,
                                outcome: r.outcome.clone(),
                                fuel_used: r.fuel_used,
                                wall_ms: r.wall_ms,
                                memory_limit_bytes: a.limits.memory_bytes,
                                peak_memory_bytes: r.peak_memory_bytes,
                                cpu_millis: a.limits.cpu_millis,
                                result_digest: output_digest(
                                    &r.outcome,
                                    &r.stdout,
                                    &r.files,
                                    stored.as_ref(),
                                ),
                                finished_unix: now_unix(),
                            };
                            SignedUsage::sign(usage, &key)
                        });
                    TaskReport {
                        task,
                        outcome: r.outcome,
                        stdout: r.stdout,
                        stderr: r.stderr,
                        files: r.files,
                        fuel_used: r.fuel_used,
                        wall_ms: r.wall_ms,
                        usage,
                    }
                }
                Err(e) => error_report(task, format!("{e:#}")),
            };
            debug!(task = %task, outcome = %report.outcome, "task finished");
            // What the network carried, signed like the usage (1.18).
            let used = net_count.get();
            let net = (!used.is_empty() && report.usage.is_some())
                .then(|| pumasi_proto::receipt::SignedNet::sign(&cluster, &task, used, &key));
            tails.lock().unwrap().insert(
                task,
                ReportTail {
                    timing,
                    net,
                    usage: (!run_use.is_empty()).then_some(run_use),
                    energy,
                    gpu: gpu_use,
                },
            );
            let sent = out_tx.send(FromAgent::Report {
                report: Box::new(report),
                stored,
            });
            if sent.is_err() {
                // The session ended, so nothing will write it.
                tails.lock().unwrap().remove(&task);
            }
        });
    }
}

impl Agent {
    /// Asks a checkpointing run to stop within `grace_ms`; any other run
    /// is cancelled.
    fn stop_run(
        &self,
        task: TaskRef,
        grace_ms: u64,
        running: &Arc<Mutex<HashMap<TaskRef, Arc<AtomicBool>>>>,
    ) {
        let stop = self.stops.lock().unwrap().get(&task).cloned();
        let cancel = running.lock().unwrap().get(&task).cloned();
        match (stop, cancel) {
            (Some(s), Some(c)) => {
                info!(task = %task, grace_ms, "the cluster asked a run to stop and save its checkpoint");
                s.request(grace_ms);
                // A WASM run cannot catch a signal: it stops at once with
                // what it saved so far.
                if s.immediate() {
                    s.deliver();
                    c.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            (None, Some(c)) => c.store(true, std::sync::atomic::Ordering::Relaxed),
            _ => {}
        }
    }

    /// Before the machine sleeps: checkpointing runs are asked to stop,
    /// with at most [`SLEEP_STOP_BUDGET`] for all of them.
    async fn stop_for_sleep(&self, running: &Arc<Mutex<HashMap<TaskRef, Arc<AtomicBool>>>>) {
        let tasks: Vec<TaskRef> = self.stops.lock().unwrap().keys().copied().collect();
        if tasks.is_empty() {
            return;
        }
        info!(
            runs = tasks.len(),
            "stopping checkpointing runs before sleep"
        );
        for t in &tasks {
            self.stop_run(*t, SLEEP_STOP_BUDGET.as_millis() as u64, running);
        }
        let until = Instant::now() + SLEEP_STOP_BUDGET + Duration::from_secs(5);
        while Instant::now() < until && !self.stops.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Fetches what a task mounts (and its private image) from the file store
/// and places it for the executor. Returns the executor's view, the
/// collections held in the cache while the task runs, and the scratch
/// directories to remove afterwards.
#[allow(clippy::too_many_arguments)]
async fn prepare_io(
    store: &NodeStore,
    a: &TaskAssignment,
    cluster: &EndpointAddr,
    docker: &Option<DockerExecutor>,
    microvm: &Option<MicrovmExecutor>,
    cancel: &AtomicBool,
    keys: crate::executor::KeyLink,
    stop: Option<Arc<StopSignal>>,
) -> Result<(TaskIo, Vec<InUse>, Vec<TempDir>)> {
    let mut held = Vec::new();
    let mut dirs = Vec::new();
    let scratch = store.scratch("io")?;
    let mut io = TaskIo {
        output: a.output,
        scratch: Some(scratch.path().to_path_buf()),
        net: a.net.clone(),
        ..Default::default()
    };
    dirs.push(scratch);
    if !a.mounts.is_empty() {
        let mut mounts = Vec::new();
        for m in &a.mounts {
            let used = store
                .ensure(m.root, &m.label, &a.peers, cluster, cancel)
                .await?;
            store.charge(m.root, &a.account);
            mounts.push((m.clone(), used));
        }
        let dir = store.scratch("input")?;
        let bytes = store.stage(&mounts, dir.path()).await?;
        debug!(task = %a.task, bytes, "placed mounted files");
        io.staged = Some(dir.path().to_path_buf());
        dirs.push(dir);
        held.extend(mounts.into_iter().map(|(_, u)| u));
    }
    if let Some(img) = &a.image {
        let loaded = match a.executor {
            Executor::Docker => match docker {
                Some(d) => d.has_local_image(&img.digest).await,
                None => false,
            },
            Executor::Microvm => microvm.as_ref().is_some_and(|vm| vm.has_image(&img.digest)),
            Executor::Wasm | Executor::Image => true,
        };
        let dir = store.scratch("image")?;
        if !loaded {
            let label = format!("image {}", img.reference);
            let used = store
                .ensure(img.root, &label, &a.peers, cluster, cancel)
                .await?;
            store.charge(img.root, &a.account);
            store.export_all(&used, dir.path()).await?;
            held.push(used);
        }
        io.image = Some(LocalImage {
            digest: img.digest.clone(),
            dir: dir.path().to_path_buf(),
        });
        dirs.push(dir);
    }
    if let (Some(c), Some(stop)) = (&a.checkpoint, stop) {
        // `/checkpoint`: the task's last checkpoint, or empty.
        let dir = store.scratch("checkpoint")?;
        if let Some(m) = &c.restore {
            let used = store
                .ensure(m.root, &m.label, &a.peers, cluster, cancel)
                .await?;
            let bytes = store.export_all(&used, dir.path()).await?;
            info!(task = %a.task, bytes, "restored the task's checkpoint");
            held.push(used);
        }
        io.checkpoint = Some(crate::executor::CheckpointIo {
            dir: dir.path().to_path_buf(),
            stop,
            periodic: Default::default(),
        });
        dirs.push(dir);
    }
    if let Some(c) = &a.confidential {
        // The sealed image and input, as files for the VM's disks.
        use pumasi_proto::confidential::{SEALED_IMAGE_FILE, SEALED_INPUT_FILE};
        let dir = store.scratch("sealed")?;
        for (root, name, label) in [
            (c.image.root, SEALED_IMAGE_FILE, "sealed image"),
            (c.input.root, SEALED_INPUT_FILE, "sealed input"),
        ] {
            let used = store.ensure(root, label, &a.peers, cluster, cancel).await?;
            store.export_one(&used, name, dir.path()).await?;
            held.push(used);
        }
        io.confidential = Some(crate::executor::ConfidentialIo {
            task: c.clone(),
            image: dir.path().join(SEALED_IMAGE_FILE),
            input: dir.path().join(SEALED_INPUT_FILE),
            keys,
        });
        dirs.push(dir);
    }
    Ok((io, held, dirs))
}

/// Decides where a run's output files go: in the report when they fit
/// (and the job allows it), else to the file store.
async fn finish_output(
    mut r: RunResult,
    mode: OutputMode,
    store: &NodeStore,
    cluster: &EndpointAddr,
) -> Result<(RunResult, Option<StoredOutput>)> {
    let Some(dir) = r.out_dir.take() else {
        return Ok((r, None));
    };
    let files = dir_files(dir.path())?;
    if files.is_empty() {
        return Ok((r, None));
    }
    let total: u64 = files.iter().map(|(_, _, n)| n).sum();
    if mode == OutputMode::Auto && total <= MAX_OUTPUT_FILES_BYTES as u64 {
        let (files, _) = read_files(dir.path(), MAX_OUTPUT_FILES_BYTES)?;
        r.files = files;
        return Ok((r, None));
    }
    let stored = store.push_output(dir.path(), cluster).await?;
    info!(
        files = stored.files,
        bytes = stored.size,
        "output files uploaded to the file store"
    );
    Ok((r, Some(stored)))
}

/// Aborts a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn error_report(task: TaskRef, msg: String) -> TaskReport {
    TaskReport {
        task,
        outcome: pumasi_proto::msg::Outcome::Error(msg),
        stdout: vec![],
        stderr: vec![],
        files: vec![],
        fuel_used: 0,
        wall_ms: 0,
        usage: None,
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What the node tells the control plane: paused while new settings
/// wait for the restart, else what its policy says.
fn effective(policy: &Availability, restarting: &Option<NodeSettings>) -> Availability {
    match restarting {
        Some(_) => Availability::Paused {
            reason: "restarting with new settings once its tasks end".into(),
        },
        None => policy.clone(),
    }
}

fn log_availability(a: &Availability) {
    match a.paused_reason() {
        Some(reason) => info!(%reason, "paused: taking no new tasks"),
        None => info!("available: taking tasks"),
    }
}

/// CPUs a node offers: all of them, or `percent` of them (at least one).
pub fn offered_cpus(cores: u32, percent: Option<u32>) -> u32 {
    match percent {
        Some(p) => (cores * p.min(100) / 100).max(1),
        None => cores,
    }
}

/// Default slots: one per offered CPU, but no more than one per GiB of
/// memory beyond the first two (kept for the OS), so a 4 GiB laptop runs
/// two tasks at once whatever its core count.
pub fn default_slots(cpus: u32, memory_bytes: u64) -> u32 {
    const GIB: u64 = 1 << 30;
    let by_memory = (memory_bytes.saturating_sub(2 * GIB) / GIB).max(1);
    cpus.min(by_memory.min(u32::MAX as u64) as u32).max(1)
}

/// What the agent tells the cluster about its executors.
fn report_of(docker: &DockerNow, microvm: bool) -> pumasi_proto::msg::ExecutorReport {
    let mut executors = vec![Executor::Wasm];
    let mut unavailable = Vec::new();
    match (&docker.exec, &docker.reason) {
        (Some(_), _) => executors.push(Executor::Docker),
        (None, Some(why)) => unavailable.push((Executor::Docker, why.clone())),
        (None, None) => {}
    }
    if microvm {
        executors.push(Executor::Microvm);
    }
    pumasi_proto::msg::ExecutorReport {
        executors,
        unavailable,
        gpu_graphics: docker.gpu_graphics,
    }
}

/// Checks Docker every [`DOCKER_RECHECK`]: notices it stopping, and
/// starts using it when it answers again (marking the GPUs it reaches).
struct DockerWatch {
    bin: String,
    label: String,
    cpu_cap: Option<u32>,
    wsl_libs: bool,
    /// Detect again which GPUs Docker reaches (not with test GPUs).
    gpus: bool,
    forced: Option<bool>,
    data_dir: PathBuf,
    key: SecretKey,
    network: bool,
    /// Where the guest init is, for Docker networks (1.27).
    guest_dir: Option<PathBuf>,
}

impl DockerWatch {
    async fn run(
        self,
        docker: watch::Sender<DockerNow>,
        devices: watch::Sender<Option<pumasi_proto::gpu::SignedDevices>>,
    ) {
        loop {
            tokio::time::sleep(DOCKER_RECHECK).await;
            if docker.is_closed() {
                break;
            }
            let cur = docker.borrow().clone();
            let mut next = cur.clone();
            match &cur.exec {
                Some(d) => {
                    if let Err(e) = d.alive().await {
                        warn!("Docker stopped answering; no docker jobs until it is back: {e:#}");
                        next.exec = None;
                        next.reason = Some(docker_reason(&e));
                    }
                }
                None => match DockerExecutor::detect(&self.bin, &self.label).await {
                    Ok(d) => {
                        info!("Docker is usable now; docker jobs come here");
                        if self.gpus {
                            self.mark_gpus(d.bin(), &devices).await;
                        }
                        next.exec = Some(
                            d.with_cpu_cap(self.cpu_cap)
                                .with_wsl_libs(self.wsl_libs)
                                .with_network(guest_of(self.guest_dir.as_deref()))
                                .await,
                        );
                        next.reason = None;
                    }
                    Err(e) => next.reason = Some(docker_reason(&e)),
                },
            }
            next.gpu_graphics = graphics_now(
                self.forced,
                &self.data_dir,
                next.exec.is_some(),
                &devices.borrow(),
            );
            if !next.same(&cur) {
                docker.send_replace(next);
            }
        }
    }

    /// Marks the GPUs Docker reaches now, and signs the profile again if
    /// that changed.
    async fn mark_gpus(
        &self,
        bin: &str,
        devices: &watch::Sender<Option<pumasi_proto::gpu::SignedDevices>>,
    ) {
        let Some(cur) = devices.borrow().clone() else {
            return;
        };
        let env = crate::gpu::GpuEnv {
            docker_nvidia: crate::gpu::docker_nvidia(bin).await,
            docker_amd: cfg!(target_os = "linux"),
            ..Default::default()
        };
        let mut gpus = cur.profile.gpus.clone();
        crate::gpu::mark_docker(&mut gpus, &env);
        if gpus == cur.profile.gpus {
            return;
        }
        let profile = crate::gpu::profile(
            *self.key.public().as_bytes(),
            gpus,
            self.network,
            cur.profile.notes.clone(),
        );
        devices.send_replace(Some(pumasi_proto::gpu::SignedDevices::sign(
            profile, &self.key,
        )));
    }
}

/// A GPU the CUDA benchmark did not measure, which WebGPU can (1.10):
/// AMD, Intel and Apple GPUs, and NVIDIA ones without CUDA (old Macs).
/// GPUs bound to `vfio-pci` have no driver here to measure them with.
fn needs_webgpu_measure(g: &pumasi_proto::gpu::GpuInfo) -> bool {
    !g.measured && g.driver != "vfio-pci" && !g.mig()
}

fn node_info(config: &AgentConfig) -> NodeInfo {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let cpus = offered_cpus(cores, config.max_cpu_percent);
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let memory_bytes = sys.total_memory();
    NodeInfo {
        name: config.name.clone(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpus,
        memory_bytes,
        slots: config
            .slots
            .unwrap_or_else(|| default_slots(cpus, memory_bytes))
            .max(1),
        agent_version: pumasi_proto::version().to_string(),
        executors: vec![Executor::Wasm],
    }
}

/// A reasonable default node name: the hostname, or "node".
pub fn default_node_name() -> String {
    sysinfo::System::host_name().unwrap_or_else(|| "node".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_cap_and_low_memory_slots() {
        const GIB: u64 = 1 << 30;
        assert_eq!(offered_cpus(8, None), 8);
        assert_eq!(offered_cpus(8, Some(50)), 4);
        assert_eq!(offered_cpus(4, Some(10)), 1);
        assert_eq!(offered_cpus(4, Some(300)), 4);
        // A 2013 MacBook Air: 4 threads, 4 GiB.
        assert_eq!(default_slots(4, 4 * GIB), 2);
        assert_eq!(default_slots(4, 8 * GIB), 4);
        assert_eq!(default_slots(16, 16 * GIB), 14);
        assert_eq!(default_slots(8, 2 * GIB), 1);
        assert_eq!(default_slots(2, 64 * GIB), 2);
    }
}
