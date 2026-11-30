//! The WASM executor: runs one task inside a fresh Wasmtime store.
//!
//! Every task gets:
//! - no network, and no filesystem except two directories: `/input`
//!   (read-only, the job's files) and `/output` (collected afterwards),
//! - only the args, env and stdin from the job spec,
//! - a memory cap (store limiter), a fuel cap (instruction metering) and a
//!   wall-clock cap (epoch interruption),
//! - NaN canonicalization, so float results are bit-identical across CPUs.
//! - optionally a deterministic mode (virtual clock, seeded random numbers)
//!   so any honest node produces the same result and a re-run on another
//!   node can check it.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use pumasi_proto::{
    ModuleHash,
    job::{
        FileEntry, INPUT_DIR, Limits, MAX_OUTPUT_BYTES, MAX_OUTPUT_FILES_BYTES, OUTPUT_DIR,
        TaskInput, read_files, write_files,
    },
    msg::Outcome,
    store::OutputMode,
};

use crate::tempdir::TempDir;
use rand010::SeedableRng;
use wasmtime::{
    Config, Engine, Linker, Module, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, Trap,
    component::{Component, ResourceTable},
};
use wasmtime_wasi::{
    FsPerms, HostMonotonicClock, HostWallClock, I32Exit, WasiCtx, WasiCtxBuilder, WasiCtxView,
    WasiView,
    p1::{self, WasiP1Ctx},
    p2::pipe::{MemoryInputPipe, MemoryOutputPipe},
};

/// Granularity of the wall-clock limit.
const EPOCH_TICK: Duration = Duration::from_millis(10);
/// Compiled modules kept in memory.
const MODULE_CACHE_CAP: usize = 256;

/// What a finished run produced.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub outcome: Outcome,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub files: Vec<FileEntry>,
    pub fuel_used: u64,
    pub wall_ms: u64,
    /// Highest linear memory reached (WASM only).
    pub peak_memory_bytes: Option<u64>,
    /// What the run used, as far as this machine could tell (1.21).
    pub usage: pumasi_proto::attempt::RunUse,
    /// The output files, left on disk when the task's output may go to the
    /// file store ([`TaskIo::output`] other than inline); `files` is then
    /// empty.
    pub out_dir: Option<Arc<TempDir>>,
}

/// What a task gets beyond its inline files (protocol 8).
#[derive(Debug, Clone, Default)]
pub struct TaskIo {
    /// Files from the store, already placed in a directory, for `/input`
    /// (the job's inline files are added to it).
    pub staged: Option<PathBuf>,
    /// Where `/output` goes.
    pub output: OutputMode,
    /// Where to keep output files on disk (the file store's disk).
    pub scratch: Option<PathBuf>,
    /// A private image taken from the file store.
    pub image: Option<LocalImage>,
    /// The GPUs the cluster gave this task.
    pub gpus: Vec<pumasi_proto::gpu::GpuInfo>,
    /// A part of an NVIDIA GPU that runs under MPS (1.16), on Docker.
    pub mps: Option<crate::gpu::mps::MpsPart>,
    /// Where the task's output goes while it runs (phase 11).
    pub live: Option<LiveOutput>,
    /// The WebGPU adapter of a wasm task that asked for a GPU (phase 14).
    pub webgpu: Option<crate::webgpu::WebGpuTask>,
    /// NVIDIA driver capabilities beyond compute and utility (phase 15).
    pub gpu_capabilities: Vec<pumasi_proto::job::GpuCapability>,
    /// Where the image's digest goes once it is known (phase 15).
    pub image_report: Option<ImageReport>,
    /// A confidential task's sealed image and input, and the way to the
    /// key broker (phase 16).
    pub confidential: Option<ConfidentialIo>,
    /// How long getting the image ready took, which the executor writes
    /// for the task's timings (1.4).
    pub pull: PullTime,
    /// A checkpointing run's `/checkpoint` and how it is asked to stop
    /// (1.9).
    pub checkpoint: Option<CheckpointIo>,
    /// A microVM network's allow list and cap (1.18).
    pub net: Option<pumasi_proto::vmnet::NetSpec>,
    /// What the task's network carried, which the executor writes when the
    /// run ends (1.18).
    pub net_usage: NetCount,
    /// Where the run's CPU time can be read while it runs, for its share
    /// of the CPU's energy (1.22): the container's or VMM's usage sampler
    /// attaches to it.
    pub cpu_feed: crate::energy::CpuFeed,
    /// Where the run's processes can be found, for what it does on its
    /// GPUs (1.25): the container's usage sampler gives its cgroup.
    pub gpu_pids: crate::gpu::per_task::GpuPids,
}

/// What a microVM task's network carried, written by the executor.
#[derive(Debug, Clone, Default)]
pub struct NetCount(Arc<Mutex<pumasi_proto::vmnet::NetUsage>>);

impl NetCount {
    pub fn set(&self, usage: pumasi_proto::vmnet::NetUsage) {
        *self.0.lock().unwrap() = usage;
    }

    pub fn get(&self) -> pumasi_proto::vmnet::NetUsage {
        *self.0.lock().unwrap()
    }
}

/// A checkpointing run's `/checkpoint`: a directory on this machine that
/// holds the task's last checkpoint when the run starts and what the run
/// saved when it stops.
#[derive(Debug, Clone)]
pub struct CheckpointIo {
    pub dir: PathBuf,
    pub stop: Arc<StopSignal>,
    /// Checkpoints asked for while the run goes on (1.21).
    pub periodic: Option<PeriodicCheckpoint>,
}

/// How often to ask a running task for a checkpoint, and where to hand
/// each one (a directory holding what its `/checkpoint` held).
#[derive(Debug, Clone)]
pub struct PeriodicCheckpoint {
    pub every: Duration,
    /// How long the task has to save it and delete the request file.
    pub ack_within: Duration,
    /// Where to make the directories handed over.
    pub scratch: PathBuf,
    pub sink: tokio::sync::mpsc::UnboundedSender<TempDir>,
}

/// Where a periodic checkpoint is: waiting for its time, or asked for.
#[derive(Debug)]
pub(crate) struct PeriodicState {
    every: Duration,
    ack_within: Duration,
    next: Instant,
    asked: Option<Instant>,
    polled: Instant,
}

/// What to do about a periodic checkpoint now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PeriodicStep {
    Wait,
    /// Put the request file in `/checkpoint`.
    Ask,
    /// See whether the task deleted the request file.
    Poll,
}

impl PeriodicState {
    pub(crate) fn new(p: &PeriodicCheckpoint) -> Self {
        let now = Instant::now();
        Self {
            every: p.every,
            ack_within: p.ack_within,
            next: now + p.every,
            asked: None,
            polled: now,
        }
    }

    pub(crate) fn step(&mut self, now: Instant) -> PeriodicStep {
        match self.asked {
            None if now >= self.next => PeriodicStep::Ask,
            None => PeriodicStep::Wait,
            Some(at) if now >= at + self.ack_within => {
                // The task did not answer in time: no checkpoint this
                // round; the request stays for the next.
                tracing::debug!("the task did not save a checkpoint when asked");
                self.done(now);
                PeriodicStep::Wait
            }
            Some(_) if now >= self.polled + Duration::from_millis(500) => {
                self.polled = now;
                PeriodicStep::Poll
            }
            Some(_) => PeriodicStep::Wait,
        }
    }

    pub(crate) fn asked(&mut self, now: Instant) {
        self.asked = Some(now);
        self.polled = now;
    }

    /// This round is over (saved, given up or failed).
    pub(crate) fn done(&mut self, now: Instant) {
        self.asked = None;
        self.next = now + self.every;
    }
}

/// One round of a periodic checkpoint for a run whose `/checkpoint` is a
/// directory on this machine (WASM): ask, wait for the task to answer,
/// copy what it saved. Runs until `finished` is set.
pub async fn host_dir_checkpoints(dir: PathBuf, p: PeriodicCheckpoint, finished: Arc<AtomicBool>) {
    let request = dir.join(pumasi_proto::attempt::CHECKPOINT_REQUEST_FILE);
    let mut state = PeriodicState::new(&p);
    while !finished.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = Instant::now();
        match state.step(now) {
            PeriodicStep::Wait => {}
            PeriodicStep::Ask => {
                if let Err(e) =
                    std::fs::write(&request, b"save a checkpoint, then delete this file\n")
                {
                    tracing::warn!("could not ask for a checkpoint: {e}");
                    state.done(now);
                } else {
                    state.asked(now);
                }
            }
            PeriodicStep::Poll if !request.exists() => {
                if finished.load(Ordering::Relaxed) {
                    break;
                }
                let copied = TempDir::new_in(&p.scratch, "checkpoint-copy")
                    .and_then(|t| copy_tree(&dir, t.path()).map(|()| t));
                match copied {
                    Ok(t) => {
                        let _ = p.sink.send(t);
                    }
                    Err(e) => tracing::warn!("could not copy a checkpoint: {e:#}"),
                }
                state.done(Instant::now());
            }
            PeriodicStep::Poll => {}
        }
    }
}

/// Copies the files under `from` into `to`, leaving out the request file.
pub(crate) fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    for (rel, path, _) in pumasi_proto::job::dir_files(from)? {
        if rel == pumasi_proto::attempt::CHECKPOINT_REQUEST_FILE {
            continue;
        }
        let dst = to.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&path, &dst)?;
    }
    Ok(())
}

/// How the agent asks a checkpointing run to stop: the executor sends the
/// run a stop signal and kills it after the grace period (Docker), or
/// stops it at once (WASM, whose cancel flag the agent sets too).
#[derive(Debug, Default)]
pub struct StopSignal {
    /// The run stops at once (WASM).
    immediate: bool,
    requested: AtomicBool,
    delivered: AtomicBool,
    grace_ms: std::sync::atomic::AtomicU64,
}

impl StopSignal {
    pub fn new(immediate: bool) -> Self {
        Self {
            immediate,
            ..Default::default()
        }
    }

    pub fn immediate(&self) -> bool {
        self.immediate
    }

    pub fn request(&self, grace_ms: u64) {
        self.grace_ms.store(grace_ms, Ordering::Relaxed);
        self.requested.store(true, Ordering::Relaxed);
    }

    /// The grace period, once a stop is asked for.
    pub fn requested(&self) -> Option<Duration> {
        self.requested
            .load(Ordering::Relaxed)
            .then(|| Duration::from_millis(self.grace_ms.load(Ordering::Relaxed)))
    }

    /// The run was told to stop while it ran: its result does not count,
    /// its checkpoint does.
    pub fn deliver(&self) {
        self.delivered.store(true, Ordering::Relaxed);
    }

    pub fn delivered(&self) -> bool {
        self.delivered.load(Ordering::Relaxed)
    }
}

/// The time one run spent getting its image ready: pulling it, building a
/// microVM's disk from it, or loading a private one. Stays 0 when the node
/// already had the image.
#[derive(Debug, Clone, Default)]
pub struct PullTime(Arc<std::sync::atomic::AtomicU64>);

impl PullTime {
    pub fn set(&self, since: std::time::Instant) {
        self.0.store(
            since.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What a confidential task runs from: everything sealed.
#[derive(Debug, Clone)]
pub struct ConfidentialIo {
    pub task: pumasi_proto::confidential::ConfidentialTask,
    /// The sealed layers tar and the sealed input tar, as files.
    pub image: PathBuf,
    pub input: PathBuf,
    pub keys: KeyLink,
}

/// Replies to key requests the agent sent, by run.
pub type KeyWaiters = Arc<
    Mutex<
        std::collections::HashMap<
            pumasi_proto::msg::TaskRef,
            tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
        >,
    >,
>;

/// Passes a guest's evidence to the control plane and its answer back.
#[derive(Debug, Clone)]
pub struct KeyLink {
    pub task: pumasi_proto::msg::TaskRef,
    pub tx: tokio::sync::mpsc::UnboundedSender<pumasi_proto::msg::FromAgent>,
    pub waiters: KeyWaiters,
}

impl KeyLink {
    /// The wrapped keys, or why the control plane refused them.
    pub async fn ask(
        &self,
        evidence: pumasi_proto::confidential::Evidence,
    ) -> Result<Vec<u8>, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.waiters.lock().unwrap().insert(self.task, tx);
        let sent = self.tx.send(pumasi_proto::msg::FromAgent::Attest {
            task: self.task,
            evidence: Box::new(evidence),
        });
        if sent.is_err() {
            self.waiters.lock().unwrap().remove(&self.task);
            return Err("the connection to the cluster is gone".into());
        }
        rx.await
            .map_err(|_| "the connection to the cluster is gone".to_string())?
    }
}

/// Sends the image a task runs, by digest, to the cluster.
#[derive(Debug, Clone)]
pub struct ImageReport {
    pub task: pumasi_proto::msg::TaskRef,
    pub tx: tokio::sync::mpsc::UnboundedSender<pumasi_proto::msg::FromAgent>,
}

impl ImageReport {
    pub fn send(&self, image: &str, digest: String) {
        let _ = self.tx.send(pumasi_proto::msg::FromAgent::Image {
            task: self.task,
            image: image.to_string(),
            digest,
        });
    }
}

/// What a running task printed that the agent has not sent on yet. The
/// WASM executor hands over its output pipes; the Docker executor pushes
/// what it reads. Either way no more than [`MAX_OUTPUT_BYTES`] per stream
/// is passed on, as much as the final report keeps.
#[derive(Clone, Default)]
pub struct LiveOutput(Arc<Mutex<LiveState>>);

#[derive(Default)]
struct LiveState {
    pipes: Option<(MemoryOutputPipe, MemoryOutputPipe)>,
    /// Bytes of each stream taken so far.
    taken: [usize; 2],
    pending: [Vec<u8>; 2],
}

impl std::fmt::Debug for LiveOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveOutput")
    }
}

impl LiveOutput {
    /// Adds output read from the task (`stderr` or stdout).
    pub fn push(&self, stderr: bool, bytes: &[u8]) {
        let mut s = self.0.lock().unwrap();
        let i = stderr as usize;
        let room = MAX_OUTPUT_BYTES.saturating_sub(s.taken[i] + s.pending[i].len());
        let take = &bytes[..bytes.len().min(room)];
        s.pending[i].extend_from_slice(take);
    }

    fn attach_pipes(&self, stdout: MemoryOutputPipe, stderr: MemoryOutputPipe) {
        self.0.lock().unwrap().pipes = Some((stdout, stderr));
    }

    /// What came since the last call: (stdout, stderr).
    pub fn take(&self) -> (Vec<u8>, Vec<u8>) {
        let mut s = self.0.lock().unwrap();
        if let Some((out, err)) = s.pipes.clone() {
            for (i, pipe) in [out, err].iter().enumerate() {
                let all = pipe.contents();
                if all.len() > s.taken[i] {
                    let new = all[s.taken[i]..].to_vec();
                    s.pending[i].extend_from_slice(&new);
                }
                s.taken[i] = all.len().max(s.taken[i]);
            }
            let out = std::mem::take(&mut s.pending[0]);
            let err = std::mem::take(&mut s.pending[1]);
            return (out, err);
        }
        let out = std::mem::take(&mut s.pending[0]);
        let err = std::mem::take(&mut s.pending[1]);
        s.taken[0] += out.len();
        s.taken[1] += err.len();
        (out, err)
    }
}

impl TaskIo {
    /// Whether output files stay on disk instead of going in the report.
    pub fn keeps_output(&self) -> bool {
        self.output != OutputMode::Inline
    }

    /// A directory for output files kept on disk.
    pub fn out_dir(&self, tag: &str) -> Result<TempDir> {
        match &self.scratch {
            Some(base) => TempDir::new_in(base, tag),
            None => TempDir::new(tag),
        }
    }
}

/// An image exported from the file store: `image.json`, `config.json` and
/// the layers (`layer-000`, ...) in `dir`.
#[derive(Debug, Clone)]
pub struct LocalImage {
    pub digest: String,
    pub dir: PathBuf,
}

struct StoreState {
    wasi: Wasi,
    limits: PeakLimiter,
    gpu: crate::webgpu::GpuState,
}

/// The WASI a store's program sees: preview 1 for core modules, preview 2
/// for components (1.16). A store runs one program, so it holds one.
enum Wasi {
    P1(Box<WasiP1Ctx>),
    P2(Box<WasiCtx>, ResourceTable),
}

impl StoreState {
    fn p1(&mut self) -> &mut WasiP1Ctx {
        match &mut self.wasi {
            Wasi::P1(c) => c,
            Wasi::P2(..) => unreachable!("a component's store has no preview 1 context"),
        }
    }
}

impl WasiView for StoreState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        match &mut self.wasi {
            Wasi::P2(ctx, table) => WasiCtxView { ctx, table },
            Wasi::P1(_) => unreachable!("a core module's store has no preview 2 context"),
        }
    }
}

/// A compiled program: a core module (WASI preview 1) or a component
/// (WASI preview 2, 1.16).
#[derive(Clone)]
enum Program {
    Module(Module),
    Component(Component),
}

/// Whether `bytes` are a component rather than a core module: both start
/// with `\0asm`, and the component model's layer field (bytes 6 and 7)
/// is 1 where a core module has 0.
pub fn is_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[..4] == b"\0asm" && bytes[6..8] == [1, 0]
}

/// Enforces the store limits and remembers the largest memory granted.
struct PeakLimiter {
    inner: StoreLimits,
    peak: usize,
}

impl ResourceLimiter for PeakLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let ok = self.inner.memory_growing(current, desired, maximum)?;
        if ok {
            self.peak = self.peak.max(desired);
        }
        Ok(ok)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

/// Start of the virtual wall clock in deterministic mode (2000-01-01 UTC).
const VIRTUAL_EPOCH: Duration = Duration::from_secs(946_684_800);
/// How far the virtual clocks move on every read.
const VIRTUAL_TICK: Duration = Duration::from_millis(1);

/// A clock that advances by a fixed step each time it is read, so a task
/// sees the same times on every machine and a "wait until N seconds have
/// passed" loop still ends.
#[derive(Clone, Default)]
struct VirtualClock(Arc<std::sync::atomic::AtomicU64>);

impl VirtualClock {
    fn tick(&self) -> Duration {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        VIRTUAL_TICK * n as u32
    }
}

impl HostWallClock for VirtualClock {
    fn resolution(&self) -> Duration {
        VIRTUAL_TICK
    }
    fn now(&self) -> Duration {
        VIRTUAL_EPOCH + self.tick()
    }
}

impl HostMonotonicClock for VirtualClock {
    fn resolution(&self) -> u64 {
        VIRTUAL_TICK.as_nanos() as u64
    }
    fn now(&self) -> u64 {
        self.tick().as_nanos() as u64
    }
}

/// Derives an independent 32-byte seed for one purpose from a task seed.
fn derive_seed(seed: &[u8; 32], purpose: &str) -> [u8; 32] {
    blake3::keyed_hash(seed, purpose.as_bytes()).into()
}

/// Shared, thread-safe executor. Cheap to clone.
#[derive(Clone)]
pub struct WasmExecutor {
    engine: Engine,
    linker: Arc<Linker<StoreState>>,
    /// The preview 2 imports components get (1.16).
    component_linker: Arc<wasmtime::component::Linker<StoreState>>,
    modules: Arc<Mutex<HashMap<ModuleHash, Program>>>,
    _ticker: Arc<Ticker>,
}

/// Stops the epoch thread when the last executor clone is dropped.
struct Ticker(Arc<AtomicBool>);

impl Drop for Ticker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl WasmExecutor {
    pub fn new() -> Result<Self> {
        let mut config = Config::new();
        config.consume_fuel(true);
        config.epoch_interruption(true);
        config.cranelift_nan_canonicalization(true);
        let engine = Engine::new(&config)?;

        let mut linker = Linker::new(&engine);
        p1::add_to_linker_sync(&mut linker, StoreState::p1)?;
        crate::webgpu::add_to_linker(&mut linker, |s: &mut StoreState| &mut s.gpu)?;
        let mut component_linker = wasmtime::component::Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut component_linker)?;

        let stop = Arc::new(AtomicBool::new(false));
        // The epoch ticker drives every store's wall-clock deadline.
        {
            let engine = engine.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("pumasi-epoch".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(EPOCH_TICK);
                        engine.increment_epoch();
                    }
                })?;
        }

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            component_linker: Arc::new(component_linker),
            modules: Default::default(),
            _ticker: Arc::new(Ticker(stop)),
        })
    }

    /// True if the module is already compiled and cached.
    pub fn has_module(&self, hash: &ModuleHash) -> bool {
        self.modules.lock().unwrap().contains_key(hash)
    }

    /// Compiles and caches a module. Verifies the hash first.
    pub fn load_module(&self, hash: ModuleHash, bytes: &[u8]) -> Result<()> {
        anyhow::ensure!(
            pumasi_proto::module_hash(bytes) == hash,
            "module hash mismatch"
        );
        if self.has_module(&hash) {
            return Ok(());
        }
        let module = if is_component(bytes) {
            Component::new(&self.engine, bytes)
                .map(Program::Component)
                .map_err(|e| anyhow::anyhow!("invalid component: {e}"))?
        } else {
            Module::new(&self.engine, bytes)
                .map(Program::Module)
                .map_err(|e| anyhow::anyhow!("invalid module: {e}"))?
        };
        let mut cache = self.modules.lock().unwrap();
        if cache.len() >= MODULE_CACHE_CAP {
            // Simple bound; eviction order does not matter much here.
            if let Some(k) = cache.keys().next().copied() {
                cache.remove(&k);
            }
        }
        cache.insert(hash, module);
        Ok(())
    }

    /// Runs a cached module to completion. Blocking: call from a blocking
    /// thread. `seed` turns on deterministic mode. `cancel` can be set from
    /// another thread to abort.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        hash: &ModuleHash,
        program: &str,
        input: &TaskInput,
        shared_files: &[FileEntry],
        limits: &Limits,
        seed: Option<[u8; 32]>,
        cancel: Arc<AtomicBool>,
    ) -> RunResult {
        self.run_io(
            hash,
            program,
            input,
            shared_files,
            limits,
            seed,
            cancel,
            &TaskIo::default(),
        )
    }

    /// [`Self::run`] with mounted files and outputs that may go to the file
    /// store.
    #[allow(clippy::too_many_arguments)]
    pub fn run_io(
        &self,
        hash: &ModuleHash,
        program: &str,
        input: &TaskInput,
        shared_files: &[FileEntry],
        limits: &Limits,
        seed: Option<[u8; 32]>,
        cancel: Arc<AtomicBool>,
        io: &TaskIo,
    ) -> RunResult {
        let start = Instant::now();
        let module = self.modules.lock().unwrap().get(hash).cloned();
        let Some(module) = module else {
            return RunResult::error("module not loaded", start);
        };

        // Scratch space: /input holds the job's files, /output is collected.
        let scratch = match TempDir::new("wasm") {
            Ok(d) => d,
            Err(e) => return RunResult::error(&format!("{e:#}"), start),
        };
        let in_dir = match &io.staged {
            Some(d) => d.clone(),
            None => scratch.path().join("input"),
        };
        let kept_out = if io.keeps_output() {
            match io.out_dir("out") {
                Ok(d) => Some(Arc::new(d)),
                Err(e) => return RunResult::error(&format!("{e:#}"), start),
            }
        } else {
            None
        };
        let out_dir = match &kept_out {
            Some(d) => d.path().to_path_buf(),
            None => scratch.path().join("output"),
        };
        let prepared = std::fs::create_dir_all(&in_dir)
            .and_then(|_| std::fs::create_dir_all(&out_dir))
            .map_err(anyhow::Error::from)
            .and_then(|_| write_files(&in_dir, shared_files))
            .and_then(|_| write_files(&in_dir, &input.files));
        if let Err(e) = prepared {
            return RunResult::error(&format!("prepare input files: {e:#}"), start);
        }

        let stdout = MemoryOutputPipe::new(MAX_OUTPUT_BYTES);
        let stderr = MemoryOutputPipe::new(MAX_OUTPUT_BYTES);
        if let Some(live) = &io.live {
            live.attach_pipes(stdout.clone(), stderr.clone());
        }
        let mut args = vec![program.to_string()];
        args.extend(input.args.iter().cloned());
        let env: Vec<(String, String)> = input
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let mut builder = WasiCtxBuilder::new();
        builder
            .args(&args)
            .envs(&env)
            .stdin(MemoryInputPipe::new(input.stdin.clone()))
            .stdout(stdout.clone())
            .stderr(stderr.clone());
        if let Some(seed) = &seed {
            let clock = VirtualClock::default();
            builder
                .wall_clock(clock.clone())
                .monotonic_clock(clock)
                .secure_random(rand010::rngs::StdRng::from_seed(derive_seed(
                    seed, "secure",
                )))
                .insecure_random(rand010::rngs::StdRng::from_seed(derive_seed(
                    seed, "insecure",
                )))
                .insecure_random_seed(u128::from_le_bytes(
                    derive_seed(seed, "insecure-seed")[..16]
                        .try_into()
                        .expect("16 bytes"),
                ));
        }
        let preopened = builder
            .preopened_dir(&in_dir, INPUT_DIR, FsPerms::ReadOnly)
            .and_then(|b| b.preopened_dir(&out_dir, OUTPUT_DIR, FsPerms::ReadWrite))
            .and_then(|b| match &io.checkpoint {
                Some(c) => b.preopened_dir(
                    &c.dir,
                    pumasi_proto::sched::CHECKPOINT_DIR,
                    FsPerms::ReadWrite,
                ),
                None => Ok(b),
            })
            .map(|_| ());
        if let Err(e) = preopened {
            return RunResult::error(&format!("preopen directories: {e}"), start);
        }
        let component = matches!(module, Program::Component(_));
        if component && io.webgpu.is_some() {
            return RunResult::error(
                "components have no GPU yet: build a core module (wasm32-wasip1) for WebGPU, until Wasmtime runs wasi:webgpu",
                start,
            );
        }
        let wasi = if component {
            Wasi::P2(Box::new(builder.build()), ResourceTable::new())
        } else {
            Wasi::P1(Box::new(builder.build_p1()))
        };

        let memory = usize::try_from(limits.memory_bytes).unwrap_or(usize::MAX);
        let store_limits = StoreLimitsBuilder::new()
            .memory_size(memory)
            .instances(4)
            .trap_on_grow_failure(true)
            .build();
        // Every epoch tick, check for cancellation and the wall-clock deadline.
        let deadline = Instant::now() + Duration::from_millis(limits.timeout_ms);
        let mut store = Store::new(
            &self.engine,
            StoreState {
                wasi,
                limits: PeakLimiter {
                    inner: store_limits,
                    peak: 0,
                },
                gpu: crate::webgpu::GpuState::new(
                    io.webgpu.clone(),
                    deadline,
                    cancel.clone(),
                    limits.memory_bytes,
                ),
            },
        );
        store.limiter(|s| &mut s.limits);

        let fuel_budget = limits.fuel.unwrap_or(u64::MAX);
        if let Err(e) = store.set_fuel(fuel_budget) {
            return RunResult::error(&format!("set fuel: {e}"), start);
        }
        store.epoch_deadline_callback(move |_| {
            if cancel.load(Ordering::Relaxed) {
                return Err(wasmtime::Error::msg(CANCELLED));
            }
            if Instant::now() >= deadline {
                return Err(Trap::Interrupt.into());
            }
            Ok(wasmtime::UpdateDeadline::Continue(1))
        });
        store.set_epoch_deadline(1);

        let cpu_before = crate::usage::thread_cpu_ms();
        let result = (|| -> wasmtime::Result<()> {
            match &module {
                Program::Module(module) => {
                    let instance = self.linker.instantiate(&mut store, module)?;
                    let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
                    start.call(&mut store, ())
                }
                Program::Component(component) => {
                    let command = wasmtime_wasi::p2::bindings::sync::Command::instantiate(
                        &mut store,
                        component,
                        &self.component_linker,
                    )?;
                    // `wasi:cli/run` returns an error without a code: the
                    // program failed, as exit status 1 says elsewhere.
                    match command.wasi_cli_run().call_run(&mut store)? {
                        Ok(()) => Ok(()),
                        Err(()) => Err(I32Exit(1).into()),
                    }
                }
            }
        })();

        let cpu_after = crate::usage::thread_cpu_ms();
        let fuel_used = fuel_budget.saturating_sub(store.get_fuel().unwrap_or(0));
        let peak = store.data().limits.peak as u64;
        let gpu_note = store.data().gpu.summary();
        drop(store);

        let outcome = match result {
            Ok(()) => Outcome::Exited(0),
            Err(e) => classify(e),
        };
        let mut stderr = stderr.contents().to_vec();
        if let Some(note) = gpu_note {
            stderr.extend_from_slice(format!("\n[pumasi] {note}\n").as_bytes());
        }
        let files = match kept_out {
            Some(_) => Vec::new(),
            None => collect_output(&out_dir, &mut stderr),
        };
        RunResult {
            outcome,
            stdout: stdout.contents().to_vec(),
            stderr,
            files,
            fuel_used,
            wall_ms: start.elapsed().as_millis() as u64,
            peak_memory_bytes: Some(peak),
            usage: pumasi_proto::attempt::RunUse {
                cpu_ms: cpu_before.zip(cpu_after).map(|(a, b)| b.saturating_sub(a)),
                peak_memory_bytes: Some(peak),
                ..Default::default()
            },
            out_dir: kept_out,
        }
    }
}

pub(crate) const CANCELLED: &str = "pumasi: task cancelled";

/// Reads `/output` back, noting on stderr if the size cap cut it short.
pub(crate) fn collect_output(out_dir: &std::path::Path, stderr: &mut Vec<u8>) -> Vec<FileEntry> {
    match read_files(out_dir, MAX_OUTPUT_FILES_BYTES) {
        Ok((files, truncated)) => {
            if truncated {
                stderr.extend_from_slice(
                    format!(
                        "\n[pumasi] output files exceeded {} MiB; some were dropped\n",
                        MAX_OUTPUT_FILES_BYTES / 1024 / 1024
                    )
                    .as_bytes(),
                );
            }
            files
        }
        Err(e) => {
            stderr.extend_from_slice(
                format!("\n[pumasi] could not read output files: {e:#}\n").as_bytes(),
            );
            Vec::new()
        }
    }
}

fn classify(e: wasmtime::Error) -> Outcome {
    if let Some(exit) = e.downcast_ref::<I32Exit>() {
        return Outcome::Exited(exit.0);
    }
    if let Some(trap) = e.downcast_ref::<Trap>() {
        return match trap {
            Trap::OutOfFuel => Outcome::OutOfFuel,
            Trap::Interrupt => Outcome::Timeout,
            other => Outcome::Trap(other.to_string()),
        };
    }
    let msg = format!("{e:#}");
    if msg.contains(CANCELLED) {
        return Outcome::Cancelled;
    }
    if msg.contains("_start")
        || msg.contains("unknown import")
        || msg.contains("incompatible import")
        // A component that needs what the sandbox does not give, or that
        // is not a command (1.16).
        || msg.contains("matching implementation was not found")
        || msg.contains("wasi:cli/run")
    {
        return Outcome::Error(msg);
    }
    Outcome::Trap(msg)
}

impl RunResult {
    fn error(msg: &str, start: Instant) -> Self {
        Self {
            outcome: Outcome::Error(msg.to_string()),
            stdout: Vec::new(),
            stderr: Vec::new(),
            files: Vec::new(),
            fuel_used: 0,
            wall_ms: start.elapsed().as_millis() as u64,
            peak_memory_bytes: None,
            out_dir: None,
            usage: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_wat(wat: &str, input: TaskInput, limits: Limits) -> RunResult {
        let bytes = wat::parse_str(wat).unwrap();
        let hash = pumasi_proto::module_hash(&bytes);
        let ex = WasmExecutor::new().unwrap();
        ex.load_module(hash, &bytes).unwrap();
        ex.run(
            &hash,
            "test",
            &input,
            &[],
            &limits,
            None,
            Default::default(),
        )
    }

    /// Writes "hi\n" to stdout via fd_write, then exits with the code in
    /// the first argument count (argc - 1).
    const HELLO: &str = r#"
    (module
      (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 16) "hi\n")
      (func (export "_start")
        (i32.store (i32.const 0) (i32.const 16))
        (i32.store (i32.const 4) (i32.const 3))
        (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
        (drop (call $args (i32.const 100) (i32.const 104)))
        (call $exit (i32.sub (i32.load (i32.const 100)) (i32.const 1)))))
    "#;

    const SPIN: &str = r#"(module (func (export "_start") (loop br 0)))"#;

    #[test]
    fn captures_stdout_and_exit_code() {
        let r = exec_wat(HELLO, TaskInput::default(), Limits::default());
        assert_eq!(r.outcome, Outcome::Exited(0));
        assert_eq!(r.stdout, b"hi\n");
        assert!(r.fuel_used > 0);

        let input = TaskInput {
            args: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        let r = exec_wat(HELLO, input, Limits::default());
        assert_eq!(r.outcome, Outcome::Exited(2));
    }

    #[test]
    fn fuel_limit() {
        let limits = Limits {
            fuel: Some(100_000),
            ..Default::default()
        };
        let r = exec_wat(SPIN, TaskInput::default(), limits);
        assert_eq!(r.outcome, Outcome::OutOfFuel);
        assert_eq!(r.fuel_used, 100_000);
    }

    #[test]
    fn timeout() {
        let limits = Limits {
            timeout_ms: 200,
            ..Default::default()
        };
        let r = exec_wat(SPIN, TaskInput::default(), limits);
        assert_eq!(r.outcome, Outcome::Timeout);
        assert!(
            r.wall_ms >= 150 && r.wall_ms < 5000,
            "wall_ms = {}",
            r.wall_ms
        );
    }

    #[test]
    fn memory_limit() {
        // Asks for 100 pages (6.4 MiB) up front with a 1 MiB cap.
        let wat = r#"(module (memory 100) (func (export "_start")))"#;
        let limits = Limits {
            memory_bytes: 1024 * 1024,
            ..Default::default()
        };
        let r = exec_wat(wat, TaskInput::default(), limits);
        assert!(matches!(r.outcome, Outcome::Trap(_)), "{:?}", r.outcome);
    }

    #[test]
    fn cancel() {
        let bytes = wat::parse_str(SPIN).unwrap();
        let hash = pumasi_proto::module_hash(&bytes);
        let ex = WasmExecutor::new().unwrap();
        ex.load_module(hash, &bytes).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c2.store(true, Ordering::Relaxed);
        });
        let r = ex.run(
            &hash,
            "t",
            &TaskInput::default(),
            &[],
            &Limits::default(),
            None,
            cancel,
        );
        assert_eq!(r.outcome, Outcome::Cancelled);
    }

    /// Reads /input/in.txt and copies it to /output/out.txt. Checks that
    /// no other directory exists, that `..` cannot escape /input, and that
    /// /input is read-only. Exits with a distinct code per failed check.
    const FILES_WAT: &str = r#"
    (module
      (import "wasi_snapshot_preview1" "fd_prestat_get" (func $prestat (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "path_open" (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_read" (func $read (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory (export "memory") 1)
      (data (i32.const 100) "in.txt")
      (data (i32.const 120) "out.txt")
      (data (i32.const 140) "../x")
      (data (i32.const 160) "new.txt")
      (func (export "_start")
        (if (i32.ne (call $prestat (i32.const 5) (i32.const 0)) (i32.const 8)) (then (call $exit (i32.const 10))))
        (if (i32.eqz (call $open (i32.const 3) (i32.const 0) (i32.const 140) (i32.const 4) (i32.const 0) (i64.const 536870911) (i64.const 536870911) (i32.const 0) (i32.const 200)))
          (then (call $exit (i32.const 11))))
        (if (i32.eqz (call $open (i32.const 3) (i32.const 0) (i32.const 160) (i32.const 7) (i32.const 1) (i64.const 536870911) (i64.const 536870911) (i32.const 0) (i32.const 200)))
          (then (call $exit (i32.const 12))))
        (if (call $open (i32.const 3) (i32.const 0) (i32.const 100) (i32.const 6) (i32.const 0) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 200))
          (then (call $exit (i32.const 13))))
        (i32.store (i32.const 300) (i32.const 1000))
        (i32.store (i32.const 304) (i32.const 100))
        (drop (call $read (i32.load (i32.const 200)) (i32.const 300) (i32.const 1) (i32.const 308)))
        (if (call $open (i32.const 4) (i32.const 0) (i32.const 120) (i32.const 7) (i32.const 1) (i64.const 536870911) (i64.const 536870911) (i32.const 0) (i32.const 200))
          (then (call $exit (i32.const 14))))
        (i32.store (i32.const 400) (i32.const 1000))
        (i32.store (i32.const 404) (i32.load (i32.const 308)))
        (drop (call $write (i32.load (i32.const 200)) (i32.const 400) (i32.const 1) (i32.const 408)))
        (call $exit (i32.const 0))))
    "#;

    #[test]
    fn input_and_output_files() {
        let bytes = wat::parse_str(FILES_WAT).unwrap();
        let hash = pumasi_proto::module_hash(&bytes);
        let ex = WasmExecutor::new().unwrap();
        ex.load_module(hash, &bytes).unwrap();
        let shared = vec![FileEntry {
            path: "in.txt".into(),
            data: b"payload".to_vec(),
        }];
        let r = ex.run(
            &hash,
            "t",
            &TaskInput::default(),
            &shared,
            &Limits::default(),
            None,
            Default::default(),
        );
        assert_eq!(
            r.outcome,
            Outcome::Exited(0),
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert_eq!(
            r.files,
            vec![FileEntry {
                path: "out.txt".into(),
                data: b"payload".to_vec()
            }]
        );

        // Without the input file the open fails with a clear exit code.
        let r = ex.run(
            &hash,
            "t",
            &TaskInput::default(),
            &[],
            &Limits::default(),
            None,
            Default::default(),
        );
        assert_eq!(r.outcome, Outcome::Exited(13));
    }

    /// Writes 16 random bytes and the realtime and monotonic clocks
    /// (8 bytes each) to stdout.
    const ENTROPY_WAT: &str = r#"
    (module
      (import "wasi_snapshot_preview1" "random_get" (func $random (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "clock_time_get" (func $now (param i32 i64 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 2)
      (func (export "_start")
        (drop (call $random (i32.const 104) (i32.const 16)))
        (drop (call $now (i32.const 0) (i64.const 1) (i32.const 120)))
        (drop (call $now (i32.const 1) (i64.const 1) (i32.const 128)))
        (i32.store (i32.const 0) (i32.const 104))
        (i32.store (i32.const 4) (i32.const 32))
        (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
    "#;

    /// A component (1.16) that exports `wasi:cli/run` and answers `ok`,
    /// `err`, or spins, as `body` (a core function returning 0 or 1) says.
    fn run_component(body: &str) -> String {
        format!(
            r#"(component
              (core module $m (func (export "run") (result i32) {body}))
              (core instance $i (instantiate $m))
              (func $run (result (result)) (canon lift (core func $i "run")))
              (instance $r (export "run" (func $run)))
              (export "wasi:cli/run@0.2.0" (instance $r)))"#
        )
    }

    #[test]
    fn components_run_with_preview_2() {
        let ok = wat::parse_str(run_component("i32.const 0")).unwrap();
        assert!(is_component(&ok));
        assert!(!is_component(&wat::parse_str(SPIN).unwrap()));
        let r = exec_wat(
            &run_component("i32.const 0"),
            TaskInput::default(),
            Limits::default(),
        );
        assert_eq!(
            r.outcome,
            Outcome::Exited(0),
            "{}",
            String::from_utf8_lossy(&r.stderr)
        );
        let r = exec_wat(
            &run_component("i32.const 1"),
            TaskInput::default(),
            Limits::default(),
        );
        assert_eq!(r.outcome, Outcome::Exited(1));
        // Fuel and the timeout hold for components too.
        let spin = run_component("(loop br 0) i32.const 0");
        let r = exec_wat(
            &spin,
            TaskInput::default(),
            Limits {
                fuel: Some(100_000),
                ..Default::default()
            },
        );
        assert_eq!(r.outcome, Outcome::OutOfFuel);
        let r = exec_wat(
            &spin,
            TaskInput::default(),
            Limits {
                timeout_ms: 200,
                ..Default::default()
            },
        );
        assert_eq!(r.outcome, Outcome::Timeout);
        // A component that is not a command cannot run.
        let r = exec_wat(
            r#"(component (core module $m) (core instance (instantiate $m)))"#,
            TaskInput::default(),
            Limits::default(),
        );
        assert!(matches!(r.outcome, Outcome::Error(_)), "{:?}", r.outcome);
    }

    /// The sample module built for `wasm32-wasip2` (a component) answers
    /// what the `wasm32-wasip1` build does, stdin and files included.
    #[test]
    fn the_sample_component_matches_the_core_module() {
        let core = include_bytes!("../../../examples/montecarlo/montecarlo.wasm");
        let comp = include_bytes!("../../../examples/montecarlo/montecarlo-component.wasm");
        assert!(is_component(comp) && !is_component(core));
        let ex = WasmExecutor::new().unwrap();
        let run = |bytes: &[u8], input: &TaskInput, seed| {
            let hash = pumasi_proto::module_hash(bytes);
            ex.load_module(hash, bytes).unwrap();
            ex.run(
                &hash,
                "montecarlo",
                input,
                &[],
                &Limits::default(),
                seed,
                Default::default(),
            )
        };
        let sample = TaskInput {
            args: vec!["sample".into(), "3".into(), "20000".into()],
            ..Default::default()
        };
        let reduce = TaskInput {
            args: vec!["reduce".into()],
            stdin: b"1 785 1000\n2 786 1000\n".to_vec(),
            ..Default::default()
        };
        for input in [&sample, &reduce] {
            let a = run(core, input, None);
            let b = run(comp, input, Some([7; 32]));
            assert_eq!(a.outcome, Outcome::Exited(0));
            assert_eq!(
                b.outcome,
                Outcome::Exited(0),
                "{}",
                String::from_utf8_lossy(&b.stderr)
            );
            assert_eq!(a.stdout, b.stdout);
            assert!(b.peak_memory_bytes.unwrap() > 0);
        }
    }

    #[test]
    fn deterministic_mode_and_peak_memory() {
        let bytes = wat::parse_str(ENTROPY_WAT).unwrap();
        let hash = pumasi_proto::module_hash(&bytes);
        let ex = WasmExecutor::new().unwrap();
        ex.load_module(hash, &bytes).unwrap();
        let run = |seed: Option<[u8; 32]>| {
            ex.run(
                &hash,
                "t",
                &TaskInput::default(),
                &[],
                &Limits::default(),
                seed,
                Default::default(),
            )
        };
        let a = run(Some([1; 32]));
        let b = run(Some([1; 32]));
        let c = run(Some([2; 32]));
        assert_eq!(a.outcome, Outcome::Exited(0));
        assert_eq!(a.stdout.len(), 32);
        assert_eq!(a.stdout, b.stdout, "same seed, same output");
        assert_eq!(a.fuel_used, b.fuel_used);
        assert_ne!(
            a.stdout[..16],
            c.stdout[..16],
            "seed changes the random bytes"
        );
        let realtime = u64::from_le_bytes(a.stdout[16..24].try_into().unwrap());
        assert!(
            (946_684_800_000_000_000..946_684_900_000_000_000).contains(&realtime),
            "virtual clock starts in 2000: {realtime}"
        );
        let x = run(None);
        let y = run(None);
        assert_ne!(x.stdout[..16], y.stdout[..16], "real randomness by default");
        assert_eq!(a.peak_memory_bytes, Some(2 * 65536));
    }

    /// Runs a WGSL shader that turns `v[i]` into `3 * v[i] + 1` over 256
    /// numbers through the `pumasi_webgpu` imports and checks the result.
    /// Exit codes name the failed step; failures print the host's message
    /// on stderr; success prints the adapter's JSON.
    fn gpu_wat(shader: &str, buffer_bytes: u32) -> String {
        gpu_wat_on(shader, buffer_bytes, 0)
    }

    /// [`gpu_wat`] on the task's GPU number `gpu` (1.16: `select`).
    fn gpu_wat_on(shader: &str, buffer_bytes: u32, gpu: u32) -> String {
        let src = shader.replace('\n', "\\n");
        let len = shader.len();
        format!(
            r#"
    (module
      (import "pumasi_webgpu" "adapter" (func $adapter (param i32 i32) (result i32)))
      (import "pumasi_webgpu" "shader" (func $shader (param i32 i32 i32 i32) (result i32)))
      (import "pumasi_webgpu" "buffer" (func $buffer (param i64) (result i32)))
      (import "pumasi_webgpu" "write" (func $write (param i32 i64 i32 i32) (result i32)))
      (import "pumasi_webgpu" "read" (func $read (param i32 i64 i32 i32) (result i32)))
      (import "pumasi_webgpu" "dispatch" (func $dispatch (param i32 i32 i32 i32 i32 i32) (result i32)))
      (import "pumasi_webgpu" "wait" (func $wait (result i32)))
      (import "pumasi_webgpu" "release" (func $release (param i32) (result i32)))
      (import "pumasi_webgpu" "error" (func $error (param i32 i32) (result i32)))
      (import "pumasi_webgpu" "select" (func $select (param i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory (export "memory") 1)
      (data (i32.const 1024) "{src}")
      (data (i32.const 4000) "main")
      (func $fail (param $code i32)
        (i32.store (i32.const 0) (i32.const 20000))
        (i32.store (i32.const 4) (call $error (i32.const 20000) (i32.const 4000)))
        (drop (call $fd_write (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))
        (call $exit (local.get $code)))
      (func (export "_start")
        (local $sh i32) (local $b i32) (local $i i32) (local $n i32)
        (if (i32.const {gpu})
          (then (if (i32.lt_s (call $select (i32.const {gpu})) (i32.const 0))
            (then (call $fail (i32.const 11))))))
        (local.set $n (call $adapter (i32.const 16000) (i32.const 4000)))
        (if (i32.lt_s (local.get $n) (i32.const 0)) (then (call $fail (i32.const 2))))
        (local.set $sh (call $shader (i32.const 1024) (i32.const {len}) (i32.const 4000) (i32.const 4)))
        (if (i32.lt_s (local.get $sh) (i32.const 0)) (then (call $fail (i32.const 3))))
        (block $done (loop $fill
          (br_if $done (i32.ge_u (local.get $i) (i32.const 256)))
          (i32.store (i32.add (i32.const 8192) (i32.shl (local.get $i) (i32.const 2))) (local.get $i))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $fill)))
        (local.set $b (call $buffer (i64.const {buffer_bytes})))
        (if (i32.lt_s (local.get $b) (i32.const 0)) (then (call $fail (i32.const 4))))
        (if (i32.lt_s (call $write (local.get $b) (i64.const 0) (i32.const 8192) (i32.const 1024)) (i32.const 0))
          (then (call $fail (i32.const 5))))
        (i32.store (i32.const 100) (local.get $b))
        (if (i32.lt_s (call $dispatch (local.get $sh) (i32.const 100) (i32.const 1) (i32.const 4) (i32.const 1) (i32.const 1)) (i32.const 0))
          (then (call $fail (i32.const 6))))
        (if (i32.lt_s (call $wait) (i32.const 0)) (then (call $fail (i32.const 6))))
        (if (i32.lt_s (call $read (local.get $b) (i64.const 0) (i32.const 12288) (i32.const 1024)) (i32.const 0))
          (then (call $fail (i32.const 7))))
        (local.set $i (i32.const 0))
        (block $ok (loop $check
          (br_if $ok (i32.ge_u (local.get $i) (i32.const 256)))
          (if (i32.ne
                (i32.load (i32.add (i32.const 12288) (i32.shl (local.get $i) (i32.const 2))))
                (i32.add (i32.mul (local.get $i) (i32.const 3)) (i32.const 1)))
            (then (call $exit (i32.const 8))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $check)))
        (if (i32.lt_s (call $release (local.get $b)) (i32.const 0)) (then (call $fail (i32.const 9))))
        (if (i32.ge_s (call $read (local.get $b) (i64.const 0) (i32.const 12288) (i32.const 4)) (i32.const 0))
          (then (call $exit (i32.const 10))))
        (i32.store (i32.const 0) (i32.const 16000))
        (i32.store (i32.const 4) (local.get $n))
        (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
    "#
        )
    }

    const TRIPLE_WGSL: &str = "@group(0) @binding(0) var<storage, read_write> v: array<u32>;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x < arrayLength(&v)) { v[id.x] = v[id.x] * 3u + 1u; }
}";

    /// The machine's first WebGPU adapter, software ones included.
    /// `PUMASI_TEST_WEBGPU=require` makes a missing one a failure (CI
    /// installs a software Vulkan driver on Linux).
    fn test_gpu() -> Option<crate::webgpu::WebGpuTask> {
        let mut notes = Vec::new();
        let gpu = crate::webgpu::WebGpu::detect(
            crate::webgpu::Options {
                software: true,
                bench: false,
                worker: crate::webgpu::Worker::test_binary("executor::tests::webgpu_worker_entry"),
            },
            &[],
            &mut notes,
        );
        if gpu.is_empty() {
            assert!(
                std::env::var("PUMASI_TEST_WEBGPU").as_deref() != Ok("require"),
                "no WebGPU adapter: {notes:?}"
            );
            eprintln!("skipped: no WebGPU adapter here ({notes:?})");
            return None;
        }
        eprintln!("WebGPU adapter: {}", gpu.adapters()[0].describe());
        Some(crate::webgpu::WebGpuTask::one(Arc::new(gpu), 0))
    }

    fn run_gpu(wat: &str, gpu: Option<crate::webgpu::WebGpuTask>, limits: Limits) -> RunResult {
        let bytes = wat::parse_str(wat).unwrap();
        let hash = pumasi_proto::module_hash(&bytes);
        let ex = WasmExecutor::new().unwrap();
        ex.load_module(hash, &bytes).unwrap();
        let io = TaskIo {
            webgpu: gpu,
            ..Default::default()
        };
        ex.run_io(
            &hash,
            "t",
            &TaskInput::default(),
            &[],
            &limits,
            None,
            Default::default(),
            &io,
        )
    }

    /// The GPU worker process of the tests below: this test binary, run
    /// with only this test ([`crate::webgpu::Worker::test_binary`]).
    #[test]
    fn webgpu_worker_entry() {
        crate::webgpu::worker::test_entry();
    }

    /// The built-in GPU honeypot (1.25) gives the answer the control plane
    /// worked out, and a module without a GPU exits 2.
    #[test]
    fn the_builtin_webgpu_honeypot_gives_its_answer() {
        let one = pumasi_proto::verify::builtin_webgpu(7);
        let r = run_gpu(&one.wat, None, Limits::default());
        assert_eq!(r.outcome, Outcome::Exited(2));
        let Some(gpu) = test_gpu() else { return };
        for seed in [1u64, 7, 0xdead_beef, u64::MAX] {
            let b = pumasi_proto::verify::builtin_webgpu(seed);
            let r = run_gpu(&b.wat, Some(gpu.clone()), Limits::default());
            assert_eq!(
                r.outcome,
                Outcome::Exited(0),
                "seed {seed}: {}",
                String::from_utf8_lossy(&r.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&r.stdout),
                String::from_utf8_lossy(&b.stdout),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn webgpu_without_a_gpu_fails_politely() {
        let r = run_gpu(&gpu_wat(TRIPLE_WGSL, 1024), None, Limits::default());
        assert_eq!(r.outcome, Outcome::Exited(2));
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.contains("gpus = 1"), "{err}");
    }

    #[test]
    fn webgpu_runs_a_compute_shader() {
        let Some(gpu) = test_gpu() else { return };
        let r = run_gpu(
            &gpu_wat(TRIPLE_WGSL, 1024),
            Some(gpu.clone()),
            Limits::default(),
        );
        assert_eq!(
            r.outcome,
            Outcome::Exited(0),
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
        assert_eq!(info["name"], gpu.info(0).unwrap().name.as_str());
        assert!(info["max_buffer_size"].as_u64().unwrap() >= 1024);

        // WGSL errors come back with the compiler's message.
        let r = run_gpu(
            &gpu_wat("fn main() { nope }", 1024),
            Some(gpu.clone()),
            Limits::default(),
        );
        assert_eq!(r.outcome, Outcome::Exited(3));
        assert!(!r.stderr.is_empty());

        // GPU buffers count against the job's memory limit.
        let limits = Limits {
            memory_bytes: 1 << 20,
            ..Default::default()
        };
        let r = run_gpu(&gpu_wat(TRIPLE_WGSL, 2 << 20), Some(gpu.clone()), limits);
        assert_eq!(r.outcome, Outcome::Exited(4));
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.contains("memory limit"), "{err}");

        // Unaligned sizes are refused before they reach the GPU.
        let r = run_gpu(&gpu_wat(TRIPLE_WGSL, 1023), Some(gpu), Limits::default());
        assert_eq!(r.outcome, Outcome::Exited(4));
    }

    /// Never ends: every value it stores is odd, and it stops only on an
    /// even one another invocation stored (1.10).
    const FOREVER_WGSL: &str = "@group(0) @binding(0) var<storage, read_write> v: array<u32>;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    var x = v[id.x] | 1u;
    loop {
        x = x * 2654435761u;
        v[id.x] = x;
        if (v[(id.x + 1u) % 256u] == 4294967294u) { break; }
    }
}";

    #[test]
    fn webgpu_timeout_stops_a_shader_that_never_ends() {
        let Some(gpu) = test_gpu() else { return };
        // Only on a software rasterizer, which runs in the worker process
        // and stops with it. A hardware or virtual GPU may keep running
        // the killed shader until its driver resets it (Apple's
        // paravirtual GPU on CI runners does), which would stall the other
        // GPU tests here; CI's `webgpu` job and the hand checks cover those.
        if !gpu.gpu.adapters()[0].software() {
            eprintln!("skipped: not a software rasterizer");
            return;
        }
        // Long enough for a slow runner to start the worker and open the
        // device, so the shader is running when the timeout comes.
        let limits = Limits {
            timeout_ms: 10_000,
            ..Default::default()
        };
        let start = Instant::now();
        let r = run_gpu(&gpu_wat(FOREVER_WGSL, 1024), Some(gpu.clone()), limits);
        let took = start.elapsed();
        assert_eq!(
            r.outcome,
            Outcome::Timeout,
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert!(took < Duration::from_secs(30), "took {took:?}");
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.contains("stopped at the task's end"), "{err}");
        assert!(err.contains(": 1 dispatches"), "the shader ran: {err}");
        // The GPU is still good for the next task.
        let r = run_gpu(&gpu_wat(TRIPLE_WGSL, 1024), Some(gpu), Limits::default());
        assert_eq!(
            r.outcome,
            Outcome::Exited(0),
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
    }

    /// A task with two GPUs (1.16) works on the one it selects; the
    /// adapter JSON says which. Both are the same adapter here, opened as
    /// two devices.
    #[test]
    fn webgpu_tasks_can_have_several_gpus() {
        let Some(one) = test_gpu() else { return };
        let two = crate::webgpu::WebGpuTask {
            gpu: one.gpu.clone(),
            adapters: vec![0, 0],
            pids: Default::default(),
        };
        let r = run_gpu(
            &gpu_wat_on(TRIPLE_WGSL, 1024, 1),
            Some(two.clone()),
            Limits::default(),
        );
        assert_eq!(
            r.outcome,
            Outcome::Exited(0),
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
        assert_eq!(info["index"], 1);
        assert_eq!(info["count"], 2);
        // The memory limit is shared out between the two.
        let limits = Limits {
            memory_bytes: 1 << 20,
            ..Default::default()
        };
        let r = run_gpu(
            &gpu_wat_on(TRIPLE_WGSL, 768 << 10, 1),
            Some(two.clone()),
            limits,
        );
        assert_eq!(r.outcome, Outcome::Exited(4));
        // A third GPU does not exist.
        let r = run_gpu(
            &gpu_wat_on(TRIPLE_WGSL, 1024, 2),
            Some(two),
            Limits::default(),
        );
        assert_eq!(r.outcome, Outcome::Exited(11));
        assert!(String::from_utf8_lossy(&r.stderr).contains("2 GPUs"));
        // One GPU: `select(1)` fails the same way.
        let r = run_gpu(
            &gpu_wat_on(TRIPLE_WGSL, 1024, 1),
            Some(one),
            Limits::default(),
        );
        assert_eq!(r.outcome, Outcome::Exited(11));
    }

    #[test]
    fn rejects_bad_hash() {
        let ex = WasmExecutor::new().unwrap();
        assert!(ex.load_module([0; 32], b"\0asm\x01\0\0\0").is_err());
    }
}
