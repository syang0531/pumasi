//! Samples this machine for the cluster's monitoring (phase 11): CPU,
//! memory, the disk under the data directory, network counters, the
//! hottest temperature sensor and each GPU's use, memory, temperature and
//! power. Since 1.6 every GPU vendor reports its use
//! ([`crate::gpu::usage`]), and Windows its temperatures (on a thread of
//! its own: ACPI thermal zones, and the hardware monitors' sensors when
//! they run, [`crate::win_temps`]).

use std::path::{Path, PathBuf};

use pumasi_proto::{
    gpu::{GpuInfo, GpuVendor},
    monitor::{GpuMetrics, NodeMetrics, NodeMetricsExtra},
};
use sysinfo::{Components, Disks, Networks, System};

/// Keeps what sysinfo needs between samples (CPU use is measured between
/// two refreshes).
pub struct Sampler {
    data_dir: PathBuf,
    system: System,
    disks: Disks,
    networks: Networks,
    /// None on Windows: sysinfo reads sensors there through WMI (COM),
    /// which crashes when the sampler moves between threads; [`wmi_temps`]
    /// reads them on a thread of its own instead.
    components: Option<Components>,
    #[cfg(windows)]
    wmi: wmi_temps::Temps,
    gpus: Vec<GpuInfo>,
    nvml: Option<crate::gpu::nvml::Sampler>,
    /// The GPUs NVML does not cover (1.6).
    usage: crate::gpu::usage::GpuUsage,
    /// The SMC, IOReport and the HID sensors by name (Macs, 1.14).
    mac: crate::sensors::Reader,
    /// GPU hwmon and RAPL (Linux, 1.15).
    linux: crate::gpu::hwmon::Sensors,
    /// Fans on Linux (1.24); Macs' come with [`Self::mac`].
    linux_fans: crate::sensors::hwmon_fans::Reader,
    /// The fans the last sample found.
    fans: Vec<pumasi_proto::monitor::Fan>,
    samples: u64,
    /// DRM clients for the per-process figures (1.25).
    #[cfg(target_os = "linux")]
    fdinfo: crate::gpu::per_task::Fdinfo,
}

impl Sampler {
    /// `gpus`: the machine's GPUs, as its device profile lists them.
    pub fn new(data_dir: &Path, gpus: Vec<GpuInfo>) -> Self {
        let mut system = System::new();
        system.refresh_cpu_usage();
        let nvml = gpus
            .iter()
            .any(|g| g.vendor == GpuVendor::Nvidia && g.driver != "vfio-pci")
            .then(crate::gpu::nvml::Sampler::open)
            .flatten();
        Self {
            data_dir: data_dir.to_path_buf(),
            system,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            components: (!cfg!(windows)).then(Components::new_with_refreshed_list),
            #[cfg(windows)]
            wmi: wmi_temps::Temps::start(),
            usage: crate::gpu::usage::GpuUsage::new(&gpus),
            gpus,
            nvml,
            mac: crate::sensors::Reader::new(),
            linux: crate::gpu::hwmon::Sensors::default(),
            linux_fans: Default::default(),
            fans: Vec::new(),
            samples: 0,
            #[cfg(target_os = "linux")]
            fdinfo: Default::default(),
        }
    }

    /// Each process's figures on each GPU, by index (1.25): NVML for
    /// NVIDIA and DRM fdinfo for the others on Linux, the performance
    /// counters of the last sample on Windows.
    pub fn gpu_processes(&mut self) -> std::collections::HashMap<u32, crate::gpu::per_task::Procs> {
        let mut out = self.usage.processes();
        if cfg!(windows) {
            return out;
        }
        if let Some(n) = self.nvml.as_mut() {
            for (pci, procs) in n.processes() {
                if let Some(g) = self
                    .gpus
                    .iter()
                    .find(|g| g.vendor == GpuVendor::Nvidia && g.pci == pci)
                {
                    out.insert(g.index, procs);
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let wanted: std::collections::HashSet<String> = self
                .gpus
                .iter()
                .filter(|g| {
                    g.vendor != GpuVendor::Nvidia && g.driver != "vfio-pci" && !g.pci.is_empty()
                })
                .map(|g| g.pci.clone())
                .collect();
            for (pci, procs) in self.fdinfo.read(&wanted) {
                if let Some(g) = self.gpus.iter().find(|g| g.pci == pci) {
                    out.insert(g.index, procs);
                }
            }
        }
        out
    }

    /// The fans the last [`Self::sample`] found (1.24).
    pub fn fans(&self) -> &[pumasi_proto::monitor::Fan] {
        &self.fans
    }

    /// One sample, and what goes beyond [`NodeMetrics`] (1.15).
    pub fn sample(&mut self, running: u32) -> (NodeMetrics, NodeMetricsExtra) {
        self.samples += 1;
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        // Disks come and go rarely; list them again now and then.
        if self.samples.is_multiple_of(60) {
            self.disks.refresh(true);
            self.networks.refresh(true);
            if let Some(c) = &mut self.components {
                c.refresh(true);
            }
        } else {
            self.disks.refresh(false);
            self.networks.refresh(false);
            if let Some(c) = &mut self.components {
                c.refresh(false);
            }
        }
        let (disk_used, disk_total) = disk_of(&self.disks, &self.data_dir);
        let (mut net_rx, mut net_tx) = (0u64, 0u64);
        for (name, data) in self.networks.iter() {
            if is_loopback(name) {
                continue;
            }
            net_rx = net_rx.saturating_add(data.total_received());
            net_tx = net_tx.saturating_add(data.total_transmitted());
        }
        let temp_c = self
            .components
            .iter()
            .flat_map(|c| c.iter())
            .filter_map(|c| c.temperature())
            // Sensors that are not there read 0 or nonsense.
            .filter(|t| t.is_finite() && *t > 1.0 && *t < 150.0)
            .fold(None, |a: Option<f32>, t| Some(a.map_or(t, |a| a.max(t))));
        #[cfg(windows)]
        let temp_c = temp_c.or_else(|| self.wmi.hottest());
        // Macs: the CPU die and the GPUs from the SMC or IOReport (1.14).
        let mac = if cfg!(target_os = "macos") {
            let named: Vec<(String, f32)> = self
                .components
                .iter()
                .flat_map(|c| c.iter())
                .filter_map(|c| Some((c.label().to_string(), c.temperature()?)))
                .collect();
            self.mac.read(named.iter().map(|(n, t)| (n.as_str(), *t)))
        } else {
            crate::sensors::MacSensors::default()
        };
        let temp_c = match (temp_c, mac.cpu_temp) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let mut gpus = self.gpu_metrics();
        fill_mac_gpus(
            &mut gpus,
            |i| self.gpus.iter().find(|g| g.index == i).map(|g| g.vendor),
            &mac,
        );
        // Linux: hwmon for the GPUs nothing else measured, RAPL for the
        // CPU package and an Intel GPU inside it (1.15).
        let mut cpu_power = mac.cpu_power;
        if cfg!(target_os = "linux") {
            let now = std::time::Instant::now();
            let rapl = self.linux.rapl(now);
            cpu_power = cpu_power.or(rapl.package_w);
            let package_temp = self
                .components
                .iter()
                .flat_map(|c| c.iter())
                .filter(|c| c.label().contains("Package id"))
                .filter_map(|c| c.temperature())
                .filter(|t| t.is_finite() && *t > 1.0 && *t < 150.0)
                .fold(None, |a: Option<f32>, t| Some(a.map_or(t, |a| a.max(t))));
            fill_linux_gpus(
                &mut gpus,
                &self.gpus,
                &mut self.linux,
                now,
                package_temp,
                rapl.uncore_w,
            );
        }
        // Fans (1.24): the SMC on Macs, hwmon on Linux; Windows has no
        // reading that works without a vendor's tool.
        self.fans = if cfg!(target_os = "macos") {
            mac.fans.clone()
        } else if cfg!(target_os = "linux") {
            self.linux_fans.read()
        } else {
            Vec::new()
        };
        let load1 = if cfg!(windows) {
            0.0
        } else {
            System::load_average().one as f32
        };
        let memory_total = self.system.total_memory();
        let memory_used = memory_total.saturating_sub(self.system.available_memory());
        let cpu = self.system.global_cpu_usage();
        let extra = NodeMetricsExtra {
            cpu_power_w: cpu_power,
        };
        let m = NodeMetrics {
            cpu_percent: if cpu.is_finite() {
                cpu.clamp(0.0, 100.0)
            } else {
                0.0
            },
            load1,
            memory_used,
            memory_total,
            disk_used,
            disk_total,
            net_rx,
            net_tx,
            temp_c,
            gpus,
            running,
        };
        (m, extra)
    }

    fn gpu_metrics(&mut self) -> Vec<GpuMetrics> {
        let nvidia = self.nvml.as_mut().map(|n| n.sample()).unwrap_or_default();
        let mut out = Vec::new();
        let mut rest = Vec::new();
        for g in &self.gpus {
            if g.driver == "vfio-pci" {
                // Given to microVMs: the host does not drive it.
                continue;
            }
            let m = match g.vendor {
                GpuVendor::Nvidia if self.nvml.is_some() => nvidia
                    .iter()
                    .find(|(pci, _)| *pci == g.pci)
                    .map(|(_, m)| GpuMetrics {
                        index: g.index,
                        ..m.clone()
                    }),
                GpuVendor::Amd if cfg!(target_os = "linux") => amd_sysfs(g),
                _ => None,
            };
            match m {
                Some(m) => out.push(m),
                None => rest.push(g),
            }
        }
        out.extend(self.usage.sample(&rest));
        out.sort_by_key(|m| m.index);
        out
    }
}

/// Temperatures on Windows (1.6; [`crate::win_temps`] since 1.17). COM
/// objects must stay on the thread that made them, so one thread owns the
/// sources and reads them every 10 seconds; the sampler takes the latest
/// reading.
#[cfg(windows)]
mod wmi_temps {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use tracing::debug;

    #[derive(Clone)]
    pub struct Temps(Arc<Mutex<Option<(Instant, f32)>>>);

    impl Temps {
        pub fn start() -> Self {
            let t = Temps(Arc::new(Mutex::new(None)));
            let latest = t.0.clone();
            let spawned = std::thread::Builder::new()
                .name("pumasi-wmi".into())
                .spawn(move || {
                    let mut sources = crate::win_temps::Sources::open();
                    loop {
                        let hottest = crate::win_temps::hottest(&sources.read());
                        *latest.lock().unwrap() = hottest.map(|t| (Instant::now(), t));
                        if Arc::strong_count(&latest) == 1 {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(10));
                    }
                });
            if let Err(e) = spawned {
                debug!("no WMI thread: {e}");
            }
            t
        }

        /// The hottest sensor read in the last minute.
        pub fn hottest(&self) -> Option<f32> {
            self.0
                .lock()
                .unwrap()
                .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))
                .map(|(_, t)| t)
        }
    }
}

fn is_loopback(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "lo" || n.starts_with("lo0") || n.contains("loopback")
}

/// Used and total bytes of the disk holding `dir`: the one with the
/// longest mount point that is a prefix of it.
fn disk_of(disks: &Disks, dir: &Path) -> (u64, u64) {
    let dir = dir
        .canonicalize()
        .map(|d| pumasi_proto::without_verbatim(&d))
        .unwrap_or_else(|_| dir.to_path_buf());
    disks
        .iter()
        .filter(|d| dir.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| {
            (
                d.total_space().saturating_sub(d.available_space()),
                d.total_space(),
            )
        })
        .unwrap_or((0, 0))
}

/// An AMD GPU's use from the amdgpu driver's sysfs files.
fn amd_sysfs(g: &GpuInfo) -> Option<GpuMetrics> {
    if g.pci.is_empty() {
        return None;
    }
    let dev = Path::new("/sys/bus/pci/devices").join(&g.pci);
    let num = |p: &Path| -> Option<u64> { std::fs::read_to_string(p).ok()?.trim().parse().ok() };
    let util = num(&dev.join("gpu_busy_percent"))?;
    let hwmon = std::fs::read_dir(dev.join("hwmon"))
        .ok()
        .and_then(|mut d| d.next())
        .and_then(|e| e.ok())
        .map(|e| e.path());
    let temp_c = hwmon
        .as_ref()
        .and_then(|h| num(&h.join("temp1_input")))
        .map(|m| m as f32 / 1000.0);
    let power_w = hwmon
        .as_ref()
        .and_then(|h| num(&h.join("power1_average")).or_else(|| num(&h.join("power1_input"))))
        .map(|u| u as f32 / 1_000_000.0);
    Some(GpuMetrics {
        index: g.index,
        util_percent: util as f32,
        mem_used_mib: num(&dev.join("mem_info_vram_used")).unwrap_or(0) >> 20,
        mem_total_mib: num(&dev.join("mem_info_vram_total")).unwrap_or(g.vram_mib << 20) >> 20,
        temp_c,
        power_w,
    })
}

/// Gives Linux GPUs the temperature and power hwmon reads where nothing
/// else did (1.15): their own hwmon, or for an Intel GPU without one (in
/// the CPU package) the package's temperature and the `uncore` power.
fn fill_linux_gpus(
    metrics: &mut [GpuMetrics],
    gpus: &[GpuInfo],
    sensors: &mut crate::gpu::hwmon::Sensors,
    now: std::time::Instant,
    package_temp: Option<f32>,
    uncore_w: Option<f32>,
) {
    for m in metrics.iter_mut() {
        if m.temp_c.is_some() && m.power_w.is_some() {
            continue;
        }
        let Some(g) = gpus.iter().find(|g| g.index == m.index) else {
            continue;
        };
        let (temp, power) = if sensors.has_hwmon(&g.pci) {
            let r = sensors.gpu(&g.pci, now);
            (r.temp_c, r.power_w)
        } else if g.vendor == GpuVendor::Intel {
            (package_temp, uncore_w)
        } else {
            (None, None)
        };
        m.temp_c = m.temp_c.or(temp);
        m.power_w = m.power_w.or(power);
    }
}

/// Gives a Mac's GPUs the temperature and power its sensors read, where
/// nothing else did: an Intel GPU the integrated readings, any other GPU
/// (AMD or NVIDIA in an Intel Mac, Apple's own) the discrete ones.
fn fill_mac_gpus(
    metrics: &mut [GpuMetrics],
    vendor_of: impl Fn(u32) -> Option<GpuVendor>,
    mac: &crate::sensors::MacSensors,
) {
    for m in metrics.iter_mut() {
        let Some(vendor) = vendor_of(m.index) else {
            continue;
        };
        let (temp, power) = match vendor {
            GpuVendor::Intel => (mac.igpu_temp, mac.igpu_power),
            _ => (mac.gpu_temp, mac.gpu_power),
        };
        m.temp_c = m.temp_c.or(temp);
        m.power_w = m.power_w.or(power);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_gpus_get_their_sensors() {
        let vendor_of = |i| match i {
            0 => Some(GpuVendor::Intel),
            1 => Some(GpuVendor::Amd),
            _ => None,
        };
        let mut m = vec![
            GpuMetrics {
                index: 0,
                ..Default::default()
            },
            GpuMetrics {
                index: 1,
                temp_c: Some(70.0),
                ..Default::default()
            },
        ];
        let mac = crate::sensors::MacSensors {
            igpu_temp: Some(50.0),
            igpu_power: Some(1.5),
            gpu_temp: Some(61.0),
            gpu_power: Some(21.0),
            ..Default::default()
        };
        fill_mac_gpus(&mut m, vendor_of, &mac);
        assert_eq!((m[0].temp_c, m[0].power_w), (Some(50.0), Some(1.5)));
        // What the GPU's own statistics said stays.
        assert_eq!((m[1].temp_c, m[1].power_w), (Some(70.0), Some(21.0)));
    }

    #[test]
    fn samples_this_machine() {
        let dir = std::env::temp_dir();
        let mut s = Sampler::new(&dir, Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(250));
        let (m, _extra) = s.sample(3);
        assert!(m.memory_total > 0);
        assert!(m.memory_used <= m.memory_total);
        assert!(m.disk_total > 0, "the temp directory's disk is found");
        assert!(m.disk_used <= m.disk_total);
        assert!((0.0..=100.0).contains(&m.cpu_percent));
        assert_eq!(m.running, 3);
        assert!(m.gpus.is_empty());
    }

    #[test]
    fn loopback_names() {
        assert!(is_loopback("lo"));
        assert!(is_loopback("lo0"));
        assert!(is_loopback("Loopback Pseudo-Interface 1"));
        assert!(!is_loopback("eth0"));
        assert!(!is_loopback("en0"));
    }
}
