//! What each run did on its GPUs (1.25): GPU time and the most GPU memory
//! it held, for the job view and the report's tail
//! ([`pumasi_proto::msg::ReportTail::gpu`]).
//!
//! Every metrics sample (5 s) reads per-process figures where the platform
//! has them, and the runs' processes ([`GpuPids`]) pick out theirs:
//!
//! - NVIDIA on Linux: NVML's running compute and graphics processes (the
//!   memory each holds) and its per-process SM use.
//! - AMD and Intel on Linux: DRM fdinfo, each client's engine time and
//!   resident memory, by the process that holds the file.
//! - Windows (every vendor): the `GPU Engine` counters
//!   (`pid_N_luid_..._eng_M_engtype_3D`) and `GPU Process Memory`.
//!
//! A Docker run's processes are its cgroup's (`cgroup.procs`, which the
//! usage sampler finds); a WebGPU run's, its worker process. A run that
//! holds a GPU alone and whose processes no per-process source showed
//! (Docker Desktop and the WSL distro, whose containers the host cannot
//! see; macOS, which has no per-process figures) is given the whole GPU's
//! figures instead ([`GpuMeasure::Device`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pumasi_proto::{
    gpu::GPU_SHARE_WHOLE,
    gpuwatch::{GpuMeasure, GpuRunUse, RunGpu},
    monitor::GpuMetrics,
    msg::TaskRef,
};

/// The longest interval between two samples that is still counted.
pub const MAX_GAP: Duration = Duration::from_secs(30);

/// Where a running run's processes can be found.
#[derive(Debug, Clone, Default)]
pub struct GpuPids(Arc<Mutex<PidsInner>>);

#[derive(Debug, Default)]
struct PidsInner {
    /// A container's cgroup directory (the one holding `cgroup.procs`).
    cgroup: Option<PathBuf>,
    pids: Vec<u32>,
}

impl GpuPids {
    /// The run's container lives in this cgroup.
    pub fn set_cgroup(&self, dir: PathBuf) {
        self.0.lock().unwrap().cgroup = Some(dir);
    }

    /// A process of the run (a WebGPU worker).
    pub fn add(&self, pid: u32) {
        let mut inner = self.0.lock().unwrap();
        if !inner.pids.contains(&pid) {
            inner.pids.push(pid);
        }
    }

    /// The run's processes now.
    pub fn pids(&self) -> HashSet<u32> {
        let inner = self.0.lock().unwrap();
        let mut out: HashSet<u32> = inner.pids.iter().copied().collect();
        if let Some(dir) = &inner.cgroup
            && let Ok(text) = std::fs::read_to_string(dir.join("cgroup.procs"))
        {
            out.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
        }
        out
    }
}

/// What one process did on one GPU over the last interval.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProcUse {
    /// The part of the interval the GPU was busy with it, 0 to 1.
    pub busy: Option<f64>,
    /// GPU memory it holds now.
    pub memory_bytes: Option<u64>,
}

/// Each process's figures on one GPU, by pid.
pub type Procs = HashMap<u32, ProcUse>;

// ---------------------------------------------------------------------------
// NVML
// ---------------------------------------------------------------------------

/// `nvmlProcessInfo_v2_t` (`_v2` and `_v3` calls): pid, used memory, GPU
/// and compute instance.
pub const NVML_PROCESS_INFO_V2: usize = 24;
/// `nvmlProcessInfo_v1_t` (the first calls): pid, used memory.
pub const NVML_PROCESS_INFO_V1: usize = 16;
/// `nvmlProcessUtilizationSample_t`.
pub const NVML_UTIL_SAMPLE: usize = 32;
/// `NVML_VALUE_NOT_AVAILABLE`: Windows (WDDM) does not give the memory.
const NVML_NOT_AVAILABLE: u64 = u64::MAX;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The pid and memory of each `nvmlProcessInfo` in `buf`, `stride` bytes
/// apart.
pub fn parse_nvml_processes(buf: &[u8], count: usize, stride: usize) -> Vec<(u32, Option<u64>)> {
    (0..count)
        .filter_map(|i| {
            let at = i * stride;
            let pid = u32_at(buf, at)?;
            let mem = u64_at(buf, at + 8)?;
            Some((pid, (mem != NVML_NOT_AVAILABLE).then_some(mem)))
        })
        .collect()
}

/// Pid, timestamp (µs) and SM use (percent) of each
/// `nvmlProcessUtilizationSample_t` in `buf`.
pub fn parse_nvml_samples(buf: &[u8], count: usize) -> Vec<(u32, u64, u32)> {
    (0..count)
        .filter_map(|i| {
            let at = i * NVML_UTIL_SAMPLE;
            Some((
                u32_at(buf, at)?,
                u64_at(buf, at + 8)?,
                u32_at(buf, at + 16)?,
            ))
        })
        .collect()
}

/// One GPU's processes from NVML's lists: memory from the running
/// processes (a process both computing and drawing is listed twice, with
/// the same memory), SM use from the samples (their mean, per process).
pub fn nvml_procs(running: &[(u32, Option<u64>)], samples: &[(u32, u64, u32)]) -> Procs {
    let mut out = Procs::new();
    for (pid, mem) in running {
        let e = out.entry(*pid).or_default();
        if let Some(m) = mem {
            e.memory_bytes = Some(e.memory_bytes.unwrap_or(0).max(*m));
        }
    }
    let mut sums: HashMap<u32, (u64, u64)> = HashMap::new();
    for (pid, _, sm) in samples {
        let s = sums.entry(*pid).or_default();
        s.0 += u64::from((*sm).min(100));
        s.1 += 1;
    }
    for (pid, (sum, n)) in sums {
        out.entry(pid).or_default().busy = Some(sum as f64 / n as f64 / 100.0);
    }
    // Listed processes without a sample did not use the SMs.
    for p in out.values_mut() {
        p.busy.get_or_insert(0.0);
    }
    out
}

// ---------------------------------------------------------------------------
// DRM fdinfo (Linux)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub use fdinfo::Fdinfo;

#[cfg(target_os = "linux")]
mod fdinfo {
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

    use super::{MAX_GAP, Procs};
    use crate::gpu::usage::drm::{Totals, parse_fdinfo, utilization};

    /// Each DRM client's counters, by (PCI address, client id).
    type Clients = HashMap<(String, String), Totals>;

    /// The clients' counters at the last read.
    #[derive(Default)]
    pub struct Fdinfo {
        last: Option<(Instant, Clients)>,
    }

    impl Fdinfo {
        /// Each process's figures on the GPUs in `wanted` (PCI
        /// addresses), since the last read.
        pub fn read(&mut self, wanted: &HashSet<String>) -> HashMap<String, Procs> {
            if wanted.is_empty() {
                return HashMap::new();
            }
            let mut files = Vec::new();
            let Ok(procs) = std::fs::read_dir("/proc") else {
                return HashMap::new();
            };
            for p in procs.flatten() {
                let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let Ok(fds) = std::fs::read_dir(p.path().join("fdinfo")) else {
                    continue;
                };
                for fd in fds.flatten() {
                    if let Ok(text) = std::fs::read_to_string(fd.path())
                        && text.contains("drm-driver:")
                    {
                        files.push((pid, text));
                    }
                }
            }
            let now = Instant::now();
            let prev = self.last.take();
            let wall = prev
                .as_ref()
                .map(|(t, _)| now.duration_since(*t))
                .filter(|d| *d <= MAX_GAP)
                .map(|d| d.as_nanos() as u64);
            let empty = HashMap::new();
            let prev_clients = prev.as_ref().map_or(&empty, |(_, c)| c);
            let (out, clients) = fdinfo_procs(&files, wanted, prev_clients, wall);
            self.last = Some((now, clients));
            out
        }
    }

    /// Each process's figures from the DRM files it holds (pid, fdinfo
    /// text), against the clients' counters `wall` nanoseconds before
    /// (`None`: no earlier read to measure from, so memory only). A client
    /// not seen before opened its file since, so all its engine time is
    /// new. A client shared by several processes counts for the first.
    pub fn fdinfo_procs(
        files: &[(u32, String)],
        wanted: &HashSet<String>,
        prev: &Clients,
        wall: Option<u64>,
    ) -> (HashMap<String, Procs>, Clients) {
        let mut out: HashMap<String, Procs> = HashMap::new();
        let mut clients = Clients::new();
        for (pid, text) in files {
            let Some((pdev, client, t)) = parse_fdinfo(text) else {
                continue;
            };
            if !wanted.contains(&pdev) {
                continue;
            }
            let key = (pdev.clone(), client);
            if clients.contains_key(&key) {
                continue;
            }
            let busy = wall.and_then(|wall| {
                let before = match prev.get(&key) {
                    Some(p) => p.clone(),
                    None => Totals {
                        engine_ns: t.engine_ns.keys().map(|k| (k.clone(), 0)).collect(),
                        capacity: t.capacity.clone(),
                        cycles: t.cycles.keys().map(|k| (k.clone(), (0, 0))).collect(),
                        resident: 0,
                    },
                };
                utilization(&before, &t, wall).map(|u| f64::from(u) / 100.0)
            });
            let p = out.entry(pdev).or_default().entry(*pid).or_default();
            if let Some(b) = busy {
                p.busy = Some((p.busy.unwrap_or(0.0) + b).min(1.0));
            }
            if t.resident > 0 {
                p.memory_bytes = Some(p.memory_bytes.unwrap_or(0) + t.resident);
            }
            clients.insert(key, t);
        }
        (out, clients)
    }
}

// ---------------------------------------------------------------------------
// Windows performance counters
// ---------------------------------------------------------------------------

/// The pid and `luid_0xHIGH_0xLOW` of a counter instance named
/// `pid_1234_luid_0x00000000_0x0000D1B2_phys_0[_eng_0_engtype_3D]`.
pub fn pdh_instance(name: &str) -> Option<(u32, String)> {
    let n = name.to_ascii_lowercase();
    let rest = n.strip_prefix("pid_")?;
    let (pid, rest) = rest.split_once('_')?;
    let pid: u32 = pid.parse().ok()?;
    let rest = rest.strip_prefix("luid_")?;
    let mut parts = rest.splitn(3, '_');
    let (high, low) = (parts.next()?, parts.next()?);
    Some((pid, format!("luid_{high}_{low}")))
}

/// Each process's figures by adapter (`luid_...`), from the `GPU Engine`
/// utilization (percent, per engine: a process's busiest engine) and the
/// `GPU Process Memory` usage (bytes, per process and adapter; `memory`
/// gives the counter that matters for each adapter: dedicated memory for
/// a discrete GPU, shared for an integrated one).
pub fn pdh_procs<'a>(
    engines: &[(String, f64)],
    memory: impl Fn(&str) -> &'a [(String, f64)],
    luids: &[String],
) -> HashMap<String, Procs> {
    let mut by_engine: HashMap<(String, u32, String), f64> = HashMap::new();
    for (name, v) in engines {
        let Some((pid, luid)) = pdh_instance(name) else {
            continue;
        };
        let n = name.to_ascii_lowercase();
        let engine = n
            .find("_eng_")
            .map(|e| n[e..].split("_engtype").next().unwrap_or("").to_string())
            .unwrap_or_default();
        *by_engine.entry((luid, pid, engine)).or_default() += v;
    }
    let mut out: HashMap<String, Procs> = HashMap::new();
    for ((luid, pid, _), v) in by_engine {
        let p = out.entry(luid).or_default().entry(pid).or_default();
        let b = (v / 100.0).clamp(0.0, 1.0);
        p.busy = Some(p.busy.map_or(b, |x| x.max(b)));
    }
    for luid in luids {
        for (name, v) in memory(luid) {
            let Some((pid, l)) = pdh_instance(name) else {
                continue;
            };
            if l != *luid || *v <= 0.0 {
                continue;
            }
            let p = out.entry(l).or_default().entry(pid).or_default();
            p.memory_bytes = Some(p.memory_bytes.unwrap_or(0) + *v as u64);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The meter
// ---------------------------------------------------------------------------

/// A GPU a run holds.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldGpu {
    pub index: u32,
    pub name: String,
    /// Its memory (0: unknown).
    pub memory_bytes: u64,
}

#[derive(Debug, Default)]
struct Slot {
    gpu: Option<HeldGpu>,
    /// From the run's processes.
    proc_busy_s: f64,
    proc_busy_seen: bool,
    proc_peak: Option<u64>,
    /// The run's processes showed up on this GPU.
    proc_seen: bool,
    /// From the whole GPU.
    dev_busy_s: f64,
    dev_busy_seen: bool,
    dev_peak: Option<u64>,
    /// What the GPU used when the run started.
    baseline: Option<u64>,
    /// Another run held the GPU at some point.
    shared: bool,
}

struct Run {
    started: Instant,
    slots: Vec<Slot>,
    pids: GpuPids,
    share: u32,
}

#[derive(Default)]
struct Inner {
    runs: HashMap<TaskRef, Run>,
    last: Option<Instant>,
    /// Each GPU's memory in use at the last sample, by index.
    last_memory: HashMap<u32, u64>,
}

/// Adds up what each run did on its GPUs. Cheap to clone; shared by the
/// metrics loop and the runs.
#[derive(Clone, Default)]
pub struct GpuMeter(Arc<Mutex<Inner>>);

impl GpuMeter {
    /// A run started on these GPUs. `share`: its part of them, in
    /// hundredths (MPS), when not whole.
    pub fn start(&self, task: TaskRef, gpus: Vec<HeldGpu>, pids: GpuPids, share: Option<u32>) {
        if gpus.is_empty() {
            return;
        }
        let mut inner = self.0.lock().unwrap();
        let slots = gpus
            .into_iter()
            .map(|g| Slot {
                baseline: inner.last_memory.get(&g.index).copied(),
                gpu: Some(g),
                ..Default::default()
            })
            .collect();
        inner.runs.insert(
            task,
            Run {
                started: Instant::now(),
                slots,
                pids,
                share: share.unwrap_or(GPU_SHARE_WHOLE).min(GPU_SHARE_WHOLE),
            },
        );
    }

    /// Whether any run holds a GPU (the per-process figures are read only
    /// then).
    pub fn active(&self) -> bool {
        !self.0.lock().unwrap().runs.is_empty()
    }

    /// A sample taken at `at`: each GPU's figures, and each process's by
    /// GPU index.
    pub fn sample(&self, at: Instant, device: &[GpuMetrics], procs: &HashMap<u32, Procs>) {
        let mut inner = self.0.lock().unwrap();
        let prev = inner.last.replace(at);
        inner.last_memory = device
            .iter()
            .map(|g| (g.index, g.mem_used_mib << 20))
            .collect();
        let mut holders: HashMap<u32, u32> = HashMap::new();
        for r in inner.runs.values() {
            for s in &r.slots {
                if let Some(g) = &s.gpu {
                    *holders.entry(g.index).or_default() += 1;
                }
            }
        }
        let Inner { runs, .. } = &mut *inner;
        for r in runs.values_mut() {
            // The part of the interval the run was there for.
            let secs = prev
                .map(|p| at.saturating_duration_since(p.max(r.started)))
                .filter(|d| *d <= MAX_GAP)
                .map(|d| d.as_secs_f64());
            let pids = r.pids.pids();
            for s in r.slots.iter_mut() {
                let Some(g) = &s.gpu else { continue };
                if holders.get(&g.index).copied().unwrap_or(0) > 1 {
                    s.shared = true;
                }
                if let Some(list) = procs.get(&g.index) {
                    let mine: Vec<&ProcUse> = list
                        .iter()
                        .filter(|(pid, _)| pids.contains(pid))
                        .map(|(_, p)| p)
                        .collect();
                    if !mine.is_empty() {
                        s.proc_seen = true;
                    }
                    let mem: Option<u64> = mine
                        .iter()
                        .filter_map(|p| p.memory_bytes)
                        .reduce(|a, b| a + b);
                    if let Some(m) = mem {
                        s.proc_peak = Some(s.proc_peak.unwrap_or(0).max(m));
                    }
                    let busy: Option<f64> = mine.iter().filter_map(|p| p.busy).reduce(|a, b| a + b);
                    if let Some(secs) = secs {
                        // Seen, but idle this interval: no figure is a 0.
                        let b = busy.unwrap_or(0.0).min(1.0);
                        if busy.is_some() || s.proc_seen {
                            s.proc_busy_s += b * secs;
                            s.proc_busy_seen = true;
                        }
                    }
                }
                if let Some(d) = device.iter().find(|d| d.index == g.index) {
                    let used = d.mem_used_mib << 20;
                    let mine = used.saturating_sub(s.baseline.unwrap_or(0));
                    s.dev_peak = Some(s.dev_peak.unwrap_or(0).max(mine));
                    if let Some(secs) = secs {
                        s.dev_busy_s += f64::from(d.util_percent.clamp(0.0, 100.0)) / 100.0 * secs;
                        s.dev_busy_seen = true;
                    }
                }
            }
        }
    }

    /// A run ended: what it did on its GPUs. `None` when nothing was
    /// measured.
    pub fn finish(&self, task: TaskRef) -> Option<RunGpu> {
        let r = self.0.lock().unwrap().runs.remove(&task)?;
        let gpus: Vec<GpuRunUse> = r
            .slots
            .into_iter()
            .filter_map(|s| {
                let g = s.gpu?;
                let ms = |secs: f64| Some((secs * 1000.0).round() as u64);
                let (busy_ms, peak, measure) = if s.proc_seen {
                    (
                        s.proc_busy_seen.then(|| ms(s.proc_busy_s)).flatten(),
                        s.proc_peak,
                        GpuMeasure::Process,
                    )
                } else if !s.shared && (s.dev_busy_seen || s.dev_peak.is_some()) {
                    (
                        s.dev_busy_seen.then(|| ms(s.dev_busy_s)).flatten(),
                        s.dev_peak,
                        GpuMeasure::Device,
                    )
                } else {
                    return None;
                };
                Some(GpuRunUse {
                    index: g.index,
                    name: g.name,
                    busy_ms,
                    peak_memory_bytes: peak,
                    memory_bytes: g.memory_bytes,
                    share: r.share,
                    measure,
                })
            })
            .collect();
        let out = RunGpu { gpus };
        (!out.is_empty()).then_some(out)
    }

    /// A run that did not start.
    pub fn forget(&self, task: TaskRef) {
        self.0.lock().unwrap().runs.remove(&task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumasi_proto::job::JobId;

    fn task(i: u32) -> TaskRef {
        TaskRef {
            job: JobId(7),
            index: i,
            attempt: 0,
            check: false,
        }
    }

    /// Bytes as NVML 550 on Linux filled them for an RTX 3080 running two
    /// CUDA processes (pids 41233 and 41260): `nvmlProcessInfo_v2_t` from
    /// `nvmlDeviceGetComputeRunningProcesses_v3`, then one
    /// `nvmlProcessUtilizationSample_t` per process.
    #[test]
    fn recorded_nvml_processes() {
        let mut infos = Vec::new();
        for (pid, mem) in [(41233u32, 3_221_225_472u64), (41260, 524_288_000)] {
            infos.extend(pid.to_ne_bytes());
            infos.extend([0u8; 4]);
            infos.extend(mem.to_ne_bytes());
            infos.extend(u32::MAX.to_ne_bytes()); // no GPU instance
            infos.extend(u32::MAX.to_ne_bytes());
        }
        assert_eq!(infos.len(), 2 * NVML_PROCESS_INFO_V2);
        let running = parse_nvml_processes(&infos, 2, NVML_PROCESS_INFO_V2);
        assert_eq!(
            running,
            vec![(41233, Some(3_221_225_472)), (41260, Some(524_288_000))]
        );
        let mut samples = Vec::new();
        for (pid, ts, sm) in [
            (41233u32, 1_732_950_000_123_456u64, 87u32),
            (41260, 1_732_950_000_120_001, 6),
        ] {
            samples.extend(pid.to_ne_bytes());
            samples.extend([0u8; 4]);
            samples.extend(ts.to_ne_bytes());
            for v in [sm, 40, 0, 0] {
                samples.extend(v.to_ne_bytes());
            }
        }
        let samples = parse_nvml_samples(&samples, 2);
        assert_eq!(samples[0], (41233, 1_732_950_000_123_456, 87));
        let procs = nvml_procs(&running, &samples);
        assert_eq!(procs[&41233].memory_bytes, Some(3_221_225_472));
        assert!((procs[&41233].busy.unwrap() - 0.87).abs() < 1e-9);
        assert!((procs[&41260].busy.unwrap() - 0.06).abs() < 1e-9);
        // Windows (WDDM) gives no memory per process; the first calls'
        // smaller layout.
        let mut v1 = Vec::new();
        v1.extend(7u32.to_ne_bytes());
        v1.extend([0u8; 4]);
        v1.extend(u64::MAX.to_ne_bytes());
        assert_eq!(
            parse_nvml_processes(&v1, 1, NVML_PROCESS_INFO_V1),
            vec![(7, None)]
        );
        // A process listed without a sample was idle.
        let idle = nvml_procs(&[(9, Some(1 << 20))], &[]);
        assert_eq!(idle[&9].busy, Some(0.0));
    }

    /// `/proc/PID/fdinfo` of an amdgpu client (RX 6800, Linux 6.8) and an
    /// i915 one, read twice five seconds apart.
    #[cfg(target_os = "linux")]
    #[test]
    fn recorded_fdinfo_processes() {
        let amd = |gfx: u64, vram_kib: u64| {
            format!(
                "pos:\t0\nflags:\t02100002\nmnt_id:\t26\nino:\t1123\ndrm-driver:\tamdgpu\n\
                 drm-client-id:\t71\ndrm-pdev:\t0000:03:00.0\npasid:\t32790\n\
                 drm-memory-vram:\t{vram_kib} KiB\ndrm-memory-gtt:\t2048 KiB\n\
                 drm-resident-vram:\t{vram_kib} KiB\ndrm-resident-gtt:\t2048 KiB\n\
                 drm-engine-gfx:\t{gfx} ns\ndrm-engine-compute:\t0 ns\n"
            )
        };
        let intel = |rcs: u64| {
            format!(
                "drm-driver:\ti915\ndrm-pdev:\t0000:00:02.0\ndrm-client-id:\t12\n\
                 drm-engine-render:\t{rcs} ns\ndrm-engine-capacity-video:\t2\n\
                 drm-resident-system0:\t65536 KiB\n"
            )
        };
        let wanted: HashSet<String> = ["0000:03:00.0", "0000:00:02.0"]
            .into_iter()
            .map(String::from)
            .collect();
        let first = vec![
            (5100u32, amd(1_000_000_000, 1_048_576)),
            // The same client in a child process counts once.
            (5101, amd(1_000_000_000, 1_048_576)),
            (6200, intel(0)),
        ];
        let (procs, clients) = fdinfo::fdinfo_procs(&first, &wanted, &HashMap::new(), None);
        assert_eq!(
            procs["0000:03:00.0"][&5100].memory_bytes,
            Some((1 << 30) + (2 << 20))
        );
        assert_eq!(procs["0000:03:00.0"][&5100].busy, None);
        assert!(!procs["0000:03:00.0"].contains_key(&5101));
        let second = vec![
            (5100u32, amd(4_000_000_000, 2_097_152)),
            (6200, intel(500_000_000)),
        ];
        let (procs, _) = fdinfo::fdinfo_procs(&second, &wanted, &clients, Some(5_000_000_000));
        // 3 s of 5 on the gfx engine; 0.5 s on the render engine.
        assert!((procs["0000:03:00.0"][&5100].busy.unwrap() - 0.6).abs() < 1e-6);
        assert!((procs["0000:00:02.0"][&6200].busy.unwrap() - 0.1).abs() < 1e-6);
        // A client that opened its file since the last read: all its time
        // is new.
        let third = vec![(
            7000u32,
            amd(1_000_000_000, 1024).replace("\t71\n", "\t72\n"),
        )];
        let (procs, _) = fdinfo::fdinfo_procs(&third, &wanted, &clients, Some(5_000_000_000));
        assert!((procs["0000:03:00.0"][&7000].busy.unwrap() - 0.2).abs() < 1e-6);
    }

    /// Counter instances as Windows 11 lists them for an RTX 3080 (a
    /// discrete GPU) with a CUDA process (pid 8812) and the desktop.
    #[test]
    fn recorded_windows_counters() {
        let nv = "luid_0x00000000_0x0000d1b2";
        let engines = vec![
            (
                format!("pid_8812_{nv}_phys_0_eng_1_engtype_Compute_0"),
                71.5,
            ),
            (format!("pid_8812_{nv}_phys_0_eng_0_engtype_3D"), 2.0),
            (format!("pid_8812_{nv}_phys_0_eng_2_engtype_Copy"), 10.0),
            (format!("pid_1420_{nv}_phys_0_eng_0_engtype_3D"), 3.25),
            ("_Total".to_string(), 90.0),
        ];
        let dedicated = vec![
            (format!("pid_8812_{nv}_phys_0"), 2_684_354_560.0),
            (format!("pid_1420_{nv}_phys_0"), 268_435_456.0),
            (
                "pid_8812_luid_0x00000000_0x0000abcd_phys_0".to_string(),
                1.0,
            ),
        ];
        let procs = pdh_procs(&engines, |_| dedicated.as_slice(), &[nv.to_string()]);
        let p = procs[nv][&8812];
        assert!((p.busy.unwrap() - 0.715).abs() < 1e-9);
        assert_eq!(p.memory_bytes, Some(2_684_354_560));
        assert_eq!(procs[nv][&1420].memory_bytes, Some(268_435_456));
        assert!(!procs.contains_key("luid_0x00000000_0x0000abcd"));
        assert_eq!(
            pdh_instance("PID_12_LUID_0x00000000_0x0000D1B2_PHYS_0"),
            Some((12, nv.to_string()))
        );
    }

    fn metrics(index: u32, util: f32, mem_mib: u64) -> GpuMetrics {
        GpuMetrics {
            index,
            util_percent: util,
            mem_used_mib: mem_mib,
            mem_total_mib: 10240,
            temp_c: None,
            power_w: None,
        }
    }

    fn gpu(index: u32) -> HeldGpu {
        HeldGpu {
            index,
            name: "NVIDIA GeForce RTX 3080".into(),
            memory_bytes: 10 << 30,
        }
    }

    #[test]
    fn a_run_gets_its_processes_figures() {
        let m = GpuMeter::default();
        let t0 = Instant::now();
        m.sample(t0, &[metrics(0, 0.0, 500)], &HashMap::new());
        let pids = GpuPids::default();
        pids.add(100);
        m.start(task(1), vec![gpu(0)], pids, Some(50));
        assert!(m.active());
        let procs = |busy: f64, mem: u64| {
            HashMap::from([(
                0u32,
                Procs::from([
                    (
                        100,
                        ProcUse {
                            busy: Some(busy),
                            memory_bytes: Some(mem),
                        },
                    ),
                    (
                        999,
                        ProcUse {
                            busy: Some(0.3),
                            memory_bytes: Some(1 << 30),
                        },
                    ),
                ]),
            )])
        };
        let later = Instant::now() + Duration::from_secs(5);
        m.sample(later, &[metrics(0, 90.0, 4000)], &procs(0.5, 2 << 30));
        m.sample(
            later + Duration::from_secs(5),
            &[metrics(0, 90.0, 4000)],
            &procs(1.0, 3 << 30),
        );
        let r = m.finish(task(1)).unwrap();
        let g = &r.gpus[0];
        assert_eq!(g.measure, GpuMeasure::Process);
        assert_eq!(g.peak_memory_bytes, Some(3 << 30));
        // 2.5 s and 5 s (the first interval began before the run did).
        let busy = g.busy_ms.unwrap();
        assert!((7400..=7600).contains(&busy), "{busy}");
        assert_eq!(g.share, 50);
        assert!(!m.active());
    }

    #[test]
    fn a_run_alone_without_per_process_figures_gets_the_gpus() {
        let m = GpuMeter::default();
        let t0 = Instant::now();
        m.sample(t0, &[metrics(0, 1.0, 700)], &HashMap::new());
        m.start(task(1), vec![gpu(0)], GpuPids::default(), None);
        let t1 = Instant::now() + Duration::from_secs(5);
        m.sample(t1, &[metrics(0, 100.0, 2748)], &HashMap::new());
        let r = m.finish(task(1)).unwrap();
        let g = &r.gpus[0];
        assert_eq!(g.measure, GpuMeasure::Device);
        assert_eq!(g.peak_memory_bytes, Some(2048 << 20));
        assert_eq!(g.share, GPU_SHARE_WHOLE);
        assert!(g.busy_ms.unwrap() >= 4900);

        // Two runs on one GPU, neither seen: nothing to say.
        m.start(task(2), vec![gpu(0)], GpuPids::default(), Some(50));
        m.start(task(3), vec![gpu(0)], GpuPids::default(), Some(50));
        m.sample(
            t1 + Duration::from_secs(5),
            &[metrics(0, 100.0, 4000)],
            &HashMap::new(),
        );
        assert_eq!(m.finish(task(2)), None);
        m.forget(task(3));
        assert!(!m.active());
    }
}
