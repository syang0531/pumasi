//! What each run did on its GPUs, and the GPUs' health (1.25).
//!
//! - **GPU use per run.** The agent reads per-process figures (NVML for
//!   NVIDIA, DRM fdinfo for AMD and Intel on Linux, the `GPU Engine` and
//!   `GPU Process Memory` counters on Windows) for the processes of each
//!   run, or, for a run that holds a GPU alone where no per-process figure
//!   exists, the whole GPU's. The run's [`RunGpu`] goes in the report's
//!   tail ([`crate::msg::ReportTail::gpu`]); [`over_share`] points out a
//!   run on part of a GPU that used more than its part.
//! - **GPU health.** The agent watches NVIDIA GPUs for Xid errors, ECC
//!   errors, throttling and PCIe replays and sends each as a
//!   [`GpuEvent`] ([`crate::msg::FromAgent::GpuHealth`], minor 14). The
//!   control plane logs them, and a GPU with [`CORDON_AFTER`] hardware
//!   errors within [`CORDON_WINDOW_SECS`] is cordoned: no new runs go to
//!   it until an admin clears it.

use serde::{Deserialize, Serialize};

use crate::attempt::format_cpu;
use crate::gpu::GPU_SHARE_WHOLE;
use crate::store::format_size;

// ---------------------------------------------------------------------------
// GPU use per run
// ---------------------------------------------------------------------------

/// How a run's GPU figures were read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuMeasure {
    /// The run's own processes (NVML, fdinfo, Windows counters).
    #[default]
    Process,
    /// The whole GPU, which the run held alone (no per-process figures:
    /// Docker Desktop, the WSL distro, macOS); memory is what the GPU used
    /// beyond what it used when the run started.
    Device,
}

/// What one run did on one GPU.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuRunUse {
    /// The GPU's index on its node (a WebGPU adapter's slot for wasm runs).
    pub index: u32,
    pub name: String,
    /// GPU time: how long the GPU was busy with the run.
    pub busy_ms: Option<u64>,
    /// The most GPU memory the run held at once.
    pub peak_memory_bytes: Option<u64>,
    /// The GPU's memory (0: unknown).
    pub memory_bytes: u64,
    /// The part of the GPU the run was given, in hundredths
    /// ([`GPU_SHARE_WHOLE`] for the whole GPU).
    pub share: u32,
    pub measure: GpuMeasure,
}

/// What one run did on its GPUs, as its node measured it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunGpu {
    pub gpus: Vec<GpuRunUse>,
}

impl RunGpu {
    pub fn is_empty(&self) -> bool {
        self.gpus
            .iter()
            .all(|g| g.busy_ms.is_none() && g.peak_memory_bytes.is_none())
    }

    /// GPU time over every GPU, where measured.
    pub fn busy_ms(&self) -> Option<u64> {
        self.gpus
            .iter()
            .filter_map(|g| g.busy_ms)
            .reduce(|a, b| a.saturating_add(b))
    }

    /// The most memory the run held on any one GPU.
    pub fn peak_memory_bytes(&self) -> Option<u64> {
        self.gpus.iter().filter_map(|g| g.peak_memory_bytes).max()
    }

    /// `gpu 12.4s  gpu memory 3.1 GiB`, or with several GPUs
    /// `gpu0 12.4s 3.1 GiB, gpu1 ...`.
    pub fn describe(&self) -> String {
        let one = |g: &GpuRunUse| {
            let mut parts = Vec::new();
            if let Some(ms) = g.busy_ms {
                parts.push(format_cpu(ms));
            }
            if let Some(b) = g.peak_memory_bytes {
                parts.push(format_size(b));
            }
            if g.measure == GpuMeasure::Device {
                parts.push("(whole GPU)".into());
            }
            parts.join(" ")
        };
        match self.gpus.as_slice() {
            [] => String::new(),
            [g] => {
                let mut parts = Vec::new();
                if let Some(ms) = g.busy_ms {
                    parts.push(format!("gpu {}", format_cpu(ms)));
                }
                if let Some(b) = g.peak_memory_bytes {
                    parts.push(format!("gpu memory {}", format_size(b)));
                }
                if g.measure == GpuMeasure::Device && !parts.is_empty() {
                    parts.push("(whole GPU)".into());
                }
                parts.join("  ")
            }
            many => many
                .iter()
                .map(|g| format!("gpu{} {}", g.index, one(g)))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// Adds another run's figures, GPU by GPU (by index and name).
    pub fn add(&mut self, other: &RunGpu) {
        for o in &other.gpus {
            match self
                .gpus
                .iter_mut()
                .find(|g| g.index == o.index && g.name == o.name)
            {
                Some(g) => {
                    if let Some(b) = o.busy_ms {
                        g.busy_ms = Some(g.busy_ms.unwrap_or(0).saturating_add(b));
                    }
                    if let Some(m) = o.peak_memory_bytes {
                        g.peak_memory_bytes = Some(g.peak_memory_bytes.unwrap_or(0).max(m));
                    }
                }
                None => self.gpus.push(o.clone()),
            }
        }
    }
}

/// A run on part of a GPU that used more than its part: more of the GPU's
/// memory than its share of it, or the GPU busier than its share (by more
/// than a tenth of the GPU, over at least 10 s). Parts share memory on
/// trust outside MPS, so this is how an admin finds the task that took
/// more.
pub fn over_share(r: &RunGpu, wall_ms: u64) -> Vec<String> {
    let mut out = Vec::new();
    for g in &r.gpus {
        if g.share == 0 || g.share >= GPU_SHARE_WHOLE {
            continue;
        }
        let part = crate::gpu::format_share(g.share);
        if let Some(peak) = g.peak_memory_bytes
            && g.memory_bytes > 0
        {
            let allowed = g.memory_bytes / GPU_SHARE_WHOLE as u64 * g.share as u64;
            if peak > allowed {
                out.push(format!(
                    "used {} of GPU {}'s memory, over its {part} part ({})",
                    format_size(peak),
                    g.index,
                    format_size(allowed)
                ));
            }
        }
        if let Some(busy) = g.busy_ms
            && wall_ms >= 10_000
        {
            let percent = busy.saturating_mul(100) / wall_ms.max(1);
            if percent > g.share as u64 + 10 {
                out.push(format!(
                    "kept GPU {} {percent}% busy, over its {part} part",
                    g.index
                ));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// GPU health
// ---------------------------------------------------------------------------

/// Hardware errors on one GPU within [`CORDON_WINDOW_SECS`] that cordon it.
pub const CORDON_AFTER: u32 = 3;
/// See [`CORDON_AFTER`].
pub const CORDON_WINDOW_SECS: u64 = 24 * 3600;

/// NVML's clock event (throttle) reasons that mean something is wrong:
/// the hardware slowing down, thermal slowdowns and the power brake. A
/// power cap and an idle GPU are normal.
pub const THROTTLE_HW_SLOWDOWN: u64 = 0x8;
pub const THROTTLE_SW_THERMAL: u64 = 0x20;
pub const THROTTLE_HW_THERMAL: u64 = 0x40;
pub const THROTTLE_HW_POWER_BRAKE: u64 = 0x80;
pub const NOTABLE_THROTTLE: u64 =
    THROTTLE_HW_SLOWDOWN | THROTTLE_SW_THERMAL | THROTTLE_HW_THERMAL | THROTTLE_HW_POWER_BRAKE;

/// What happened on a GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuEventKind {
    /// An Xid error from the NVIDIA driver, by its number.
    Xid(u64),
    /// ECC errors since the last event (the volatile counters' growth).
    Ecc { uncorrected: u64, corrected: u64 },
    /// The notable clock event reasons ([`NOTABLE_THROTTLE`]) now active,
    /// sent when they change (0: they ended).
    Throttle(u64),
    /// PCIe replays since the last event.
    PcieReplays(u64),
    /// The driver says the GPU is lost (it fell off the bus).
    Lost,
}

/// One event on one of a node's GPUs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuEvent {
    /// The GPU's index on its node.
    pub gpu: u32,
    pub kind: GpuEventKind,
    pub unix: u64,
}

/// Whether an Xid error says the hardware (or its firmware) is at fault
/// rather than the program that ran: memory errors, the GPU falling off
/// the bus, NVLink and GSP failures. Faults a program causes (13, 31, 43,
/// 45, 69) do not count.
pub fn xid_is_hardware(code: u64) -> bool {
    matches!(
        code,
        48 | 61 | 62 | 63 | 64 | 74 | 79 | 92 | 94 | 95 | 119 | 120 | 121 | 140
    )
}

/// What an Xid number means, in a few words (NVIDIA's Xid catalog).
pub fn xid_meaning(code: u64) -> &'static str {
    match code {
        13 => "graphics engine exception",
        31 => "GPU memory page fault",
        32 => "invalid or corrupted push buffer stream",
        43 => "GPU stopped processing",
        45 => "preemptive cleanup",
        48 => "double-bit ECC error",
        61 => "internal micro-controller breakpoint",
        62 => "internal micro-controller halt",
        63 => "ECC page retirement or row remapping",
        64 => "ECC page retirement or row remapping failure",
        69 => "graphics engine class error",
        74 => "NVLink error",
        79 => "GPU has fallen off the bus",
        92 => "high single-bit ECC error rate",
        94 => "contained ECC error",
        95 => "uncontained ECC error",
        119 => "GSP RPC timeout",
        120 => "GSP error",
        121 => "C2C link error",
        140 => "unrecovered ECC error",
        _ => "driver error",
    }
}

/// The names of NVML clock event reasons in `mask`.
pub fn throttle_names(mask: u64) -> Vec<&'static str> {
    [
        (THROTTLE_HW_SLOWDOWN, "hardware slowdown"),
        (THROTTLE_SW_THERMAL, "thermal slowdown"),
        (THROTTLE_HW_THERMAL, "hardware thermal slowdown"),
        (THROTTLE_HW_POWER_BRAKE, "power brake"),
    ]
    .into_iter()
    .filter(|(bit, _)| mask & bit != 0)
    .map(|(_, n)| n)
    .collect()
}

impl GpuEventKind {
    /// Hardware errors that count toward cordoning the GPU.
    pub fn hardware_errors(&self) -> u32 {
        match self {
            GpuEventKind::Xid(code) => xid_is_hardware(*code) as u32,
            GpuEventKind::Ecc { uncorrected, .. } => (*uncorrected).min(CORDON_AFTER as u64) as u32,
            GpuEventKind::Lost => CORDON_AFTER,
            GpuEventKind::Throttle(_) | GpuEventKind::PcieReplays(_) => 0,
        }
    }

    /// The event's key for messages ([`crate::text`]) and its arguments
    /// after the node and GPU.
    pub fn text(&self) -> (&'static str, Vec<String>) {
        match self {
            GpuEventKind::Xid(code) => {
                ("gpu.xid", vec![code.to_string(), xid_meaning(*code).into()])
            }
            GpuEventKind::Ecc {
                uncorrected,
                corrected,
            } => (
                "gpu.ecc",
                vec![uncorrected.to_string(), corrected.to_string()],
            ),
            GpuEventKind::Throttle(0) => ("gpu.throttle_ended", vec![]),
            GpuEventKind::Throttle(mask) => {
                ("gpu.throttle", vec![throttle_names(*mask).join(", ")])
            }
            GpuEventKind::PcieReplays(n) => ("gpu.pcie", vec![n.to_string()]),
            GpuEventKind::Lost => ("gpu.lost", vec![]),
        }
    }

    /// `Xid 79 (GPU has fallen off the bus)`.
    pub fn describe(&self) -> String {
        match self {
            GpuEventKind::Xid(code) => format!("Xid {code} ({})", xid_meaning(*code)),
            GpuEventKind::Ecc {
                uncorrected,
                corrected,
            } => format!("ECC errors: {uncorrected} uncorrected, {corrected} corrected"),
            GpuEventKind::Throttle(0) => "throttling ended".into(),
            GpuEventKind::Throttle(mask) => {
                format!("throttled: {}", throttle_names(*mask).join(", "))
            }
            GpuEventKind::PcieReplays(n) => format!("{n} PCIe replays"),
            GpuEventKind::Lost => "the GPU is lost (fell off the bus)".into(),
        }
    }
}

/// A cordoned GPU: no new runs go to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuCordonView {
    pub node: String,
    pub node_name: String,
    pub gpu: u32,
    pub gpu_name: String,
    /// Why: the errors that cordoned it, or the admin's word.
    pub reason: String,
    /// `auto`, or the admin who cordoned it.
    pub by: String,
    pub since_unix: u64,
}

/// An event as `pumasi gpu health` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuEventView {
    pub node: String,
    pub node_name: String,
    pub event: GpuEvent,
}

/// What `pumasi gpu health` shows ([`crate::msg::AdminOp::GpuHealth`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuHealthView {
    pub cordons: Vec<GpuCordonView>,
    /// The latest events, newest first.
    pub events: Vec<GpuEventView>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(share: u32, busy: u64, peak_gib: u64) -> RunGpu {
        RunGpu {
            gpus: vec![GpuRunUse {
                index: 0,
                name: "NVIDIA GeForce RTX 3080".into(),
                busy_ms: Some(busy),
                peak_memory_bytes: Some(peak_gib << 30),
                memory_bytes: 10 << 30,
                share,
                measure: GpuMeasure::Process,
            }],
        }
    }

    #[test]
    fn parts_over_their_share_are_pointed_out() {
        // Half a 10 GiB GPU: 4 GiB and 40% busy is within it.
        assert!(over_share(&part(50, 24_000, 4), 60_000).is_empty());
        // 7 GiB is not, nor is 90% busy.
        let o = over_share(&part(50, 54_000, 7), 60_000);
        assert_eq!(o.len(), 2, "{o:?}");
        assert!(o[0].contains("over its 0.5 part"), "{o:?}");
        assert!(o[1].contains("90% busy"), "{o:?}");
        // A whole GPU is never over.
        assert!(over_share(&part(100, 60_000, 10), 60_000).is_empty());
        // Too short to tell busy from a burst.
        assert_eq!(over_share(&part(50, 5_000, 1), 5_000), Vec::<String>::new());
    }

    #[test]
    fn describing_and_adding_runs() {
        let mut r = part(100, 12_400, 3);
        assert_eq!(r.describe(), "gpu 12.4s  gpu memory 3.0 GiB");
        r.add(&part(100, 1_000, 5));
        assert_eq!(r.busy_ms(), Some(13_400));
        assert_eq!(r.peak_memory_bytes(), Some(5 << 30));
        assert!(RunGpu::default().is_empty());
    }

    #[test]
    fn only_hardware_errors_count() {
        assert_eq!(GpuEventKind::Xid(79).hardware_errors(), 1);
        assert_eq!(GpuEventKind::Xid(13).hardware_errors(), 0);
        assert_eq!(GpuEventKind::Lost.hardware_errors(), CORDON_AFTER);
        assert_eq!(
            GpuEventKind::Ecc {
                uncorrected: 1,
                corrected: 40
            }
            .hardware_errors(),
            1
        );
        assert_eq!(
            GpuEventKind::Throttle(NOTABLE_THROTTLE).hardware_errors(),
            0
        );
        assert_eq!(
            throttle_names(THROTTLE_HW_THERMAL | 0x4),
            vec!["hardware thermal slowdown"]
        );
    }
}
