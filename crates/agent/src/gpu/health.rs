//! NVIDIA GPU health (1.25): Xid errors from NVML's event set, and ECC
//! errors, clock event (throttle) reasons and PCIe replays polled every
//! few seconds. What changed goes to the control plane as
//! [`GpuEvent`]s ([`pumasi_proto::msg::FromAgent::GpuHealth`]), which logs
//! them and cordons a GPU that keeps failing.
//!
//! [`Tracker`] turns readings into events and is what the tests drive;
//! [`Watcher`] reads NVML on a thread of its own. Xid events need Linux
//! (NVML has no event sets on Windows); the polled figures work wherever
//! NVML does.

use std::{
    collections::{HashMap, VecDeque},
    ffi::{c_char, c_uint, c_ulonglong, c_void},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use libloading::Library;
use pumasi_proto::gpuwatch::{GpuEvent, GpuEventKind, NOTABLE_THROTTLE};
use tracing::{debug, info};

/// How often ECC counters, throttle reasons and PCIe replays are read.
const POLL: Duration = Duration::from_secs(5);
/// Corrected ECC errors and PCIe replays are reported once this many have
/// added up since the last report: a few now and then are normal.
pub const CORRECTED_STEP: u64 = 100;
pub const REPLAY_STEP: u64 = 100;
/// The same throttle reasons are reported again only after this long.
pub const THROTTLE_QUIET_SECS: u64 = 600;
/// Events kept while the control plane cannot be reached.
const MAX_QUEUED: usize = 256;

/// Events waiting to go to the control plane. Cheap to clone: the watcher
/// pushes, the connection's metrics loop drains.
#[derive(Debug, Clone, Default)]
pub struct GpuEvents(Arc<Mutex<VecDeque<GpuEvent>>>);

impl GpuEvents {
    /// Queues an event (the oldest go when too many wait). Tests use this
    /// as a stand-in for a GPU.
    pub fn push(&self, e: GpuEvent) {
        let mut q = self.0.lock().unwrap();
        if q.len() >= MAX_QUEUED {
            q.pop_front();
        }
        q.push_back(e);
    }

    pub fn take(&self) -> Vec<GpuEvent> {
        self.0.lock().unwrap().drain(..).collect()
    }
}

/// One reading of a GPU's counters; `None` where the GPU has no such
/// counter (ECC on GeForce cards).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reading {
    pub ecc_uncorrected: Option<u64>,
    pub ecc_corrected: Option<u64>,
    pub throttle: Option<u64>,
    pub replays: Option<u64>,
    pub lost: bool,
}

#[derive(Debug, Default)]
struct Seen {
    last: Reading,
    /// Counters at the last report.
    corrected_reported: u64,
    replays_reported: u64,
    /// Notable throttle reasons last reported, and when.
    throttle: u64,
    throttle_at: u64,
    /// Throttle reasons reported since `throttle_at`.
    throttle_seen: u64,
}

/// Turns readings into events: what grew or changed since the last one.
#[derive(Debug, Default)]
pub struct Tracker {
    gpus: HashMap<u32, Seen>,
}

impl Tracker {
    /// GPU `gpu` read `r` at `now` (unix seconds).
    pub fn observe(&mut self, gpu: u32, r: Reading, now: u64) -> Vec<GpuEventKind> {
        let mut out = Vec::new();
        let first = !self.gpus.contains_key(&gpu);
        let s = self.gpus.entry(gpu).or_default();
        if first {
            // Counters from before the agent started are not news.
            s.last = r;
            s.corrected_reported = r.ecc_corrected.unwrap_or(0);
            s.replays_reported = r.replays.unwrap_or(0);
            if r.lost {
                out.push(GpuEventKind::Lost);
            }
            let notable = r.throttle.unwrap_or(0) & NOTABLE_THROTTLE;
            if notable != 0 {
                s.throttle = notable;
                s.throttle_at = now;
                s.throttle_seen = notable;
                out.push(GpuEventKind::Throttle(notable));
            }
            return out;
        }
        if r.lost && !s.last.lost {
            out.push(GpuEventKind::Lost);
        }
        let grew = |now: Option<u64>, then: Option<u64>| match (now, then) {
            (Some(n), Some(t)) => n.saturating_sub(t),
            _ => 0,
        };
        let uncorrected = grew(r.ecc_uncorrected, s.last.ecc_uncorrected);
        let corrected_since = r
            .ecc_corrected
            .map_or(0, |c| c.saturating_sub(s.corrected_reported));
        if uncorrected > 0 || corrected_since >= CORRECTED_STEP {
            out.push(GpuEventKind::Ecc {
                uncorrected,
                corrected: corrected_since,
            });
            s.corrected_reported = r.ecc_corrected.unwrap_or(s.corrected_reported);
        }
        if let Some(t) = r.throttle {
            // A start is told once per quiet time, unless a reason joins;
            // an end is told when its start was.
            let notable = t & NOTABLE_THROTTLE;
            let quiet = now.saturating_sub(s.throttle_at) >= THROTTLE_QUIET_SECS;
            let seen = if quiet { 0 } else { s.throttle_seen };
            let new_reasons = notable & !(s.throttle | seen) != 0;
            if notable != s.throttle && (new_reasons || notable == 0) {
                out.push(GpuEventKind::Throttle(notable));
                s.throttle = notable;
                if notable != 0 {
                    s.throttle_seen = seen | notable;
                    s.throttle_at = now;
                }
            }
        }
        if let Some(n) = r.replays {
            // A counter that went back (the driver reloaded) starts again.
            if n < s.replays_reported {
                s.replays_reported = n;
            }
            let since = n - s.replays_reported;
            if since >= REPLAY_STEP {
                out.push(GpuEventKind::PcieReplays(since));
                s.replays_reported = n;
            }
        }
        s.last = r;
        out
    }
}

type Ret = i32;
type Device = *mut c_void;

const NVML_ERROR_TIMEOUT: Ret = 10;
const NVML_ERROR_GPU_IS_LOST: Ret = 15;
const XID_CRITICAL_ERROR: c_ulonglong = 0x8;
/// `NVML_MEMORY_ERROR_TYPE_CORRECTED`, `..._UNCORRECTED`.
const CORRECTED: c_uint = 0;
const UNCORRECTED: c_uint = 1;
/// `NVML_VOLATILE_ECC`: since the driver loaded.
const VOLATILE: c_uint = 0;

/// `nvmlEventData_t`.
#[repr(C)]
struct EventData {
    device: Device,
    event_type: c_ulonglong,
    event_data: c_ulonglong,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

/// `nvmlPciInfo_t` (v3).
#[repr(C)]
struct PciInfo {
    bus_id_legacy: [c_char; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_subsystem_id: c_uint,
    bus_id: [c_char; 32],
}

/// NVML's health calls, loaded at run time.
struct Api {
    _lib: Library,
    shutdown: unsafe extern "C" fn() -> Ret,
    count: unsafe extern "C" fn(*mut c_uint) -> Ret,
    handle: unsafe extern "C" fn(c_uint, *mut Device) -> Ret,
    pci: unsafe extern "C" fn(Device, *mut PciInfo) -> Ret,
    ecc: Option<unsafe extern "C" fn(Device, c_uint, c_uint, *mut c_ulonglong) -> Ret>,
    throttle: Option<unsafe extern "C" fn(Device, *mut c_ulonglong) -> Ret>,
    replays: Option<unsafe extern "C" fn(Device, *mut c_uint) -> Ret>,
    set_create: Option<unsafe extern "C" fn(*mut *mut c_void) -> Ret>,
    register: Option<unsafe extern "C" fn(Device, c_ulonglong, *mut c_void) -> Ret>,
    supported: Option<unsafe extern "C" fn(Device, *mut c_ulonglong) -> Ret>,
    wait: Option<unsafe extern "C" fn(*mut c_void, *mut EventData, c_uint) -> Ret>,
    set_free: Option<unsafe extern "C" fn(*mut c_void) -> Ret>,
}

// NVML is thread-safe; the pointers are into a library this owns.
unsafe impl Send for Api {}

impl Api {
    fn open() -> Option<Self> {
        let lib = super::nvml::candidates()
            .into_iter()
            .find_map(|name| unsafe { Library::new(&name) }.ok())?;
        // SAFETY: NVML's documented signatures.
        unsafe {
            let init: unsafe extern "C" fn() -> Ret = *lib.get(b"nvmlInit_v2\0").ok()?;
            let opt = |name: &[u8]| lib.get::<unsafe extern "C" fn()>(name).ok().map(|s| *s);
            let api = Self {
                shutdown: *lib.get(b"nvmlShutdown\0").ok()?,
                count: *lib.get(b"nvmlDeviceGetCount_v2\0").ok()?,
                handle: *lib.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?,
                pci: *lib.get(b"nvmlDeviceGetPciInfo_v3\0").ok()?,
                ecc: opt(b"nvmlDeviceGetTotalEccErrors\0").map(|f| std::mem::transmute(f)),
                throttle: opt(b"nvmlDeviceGetCurrentClocksEventReasons\0")
                    .or_else(|| opt(b"nvmlDeviceGetCurrentClocksThrottleReasons\0"))
                    .map(|f| std::mem::transmute(f)),
                replays: opt(b"nvmlDeviceGetPcieReplayCounter\0").map(|f| std::mem::transmute(f)),
                set_create: opt(b"nvmlEventSetCreate\0").map(|f| std::mem::transmute(f)),
                register: opt(b"nvmlDeviceRegisterEvents\0").map(|f| std::mem::transmute(f)),
                supported: opt(b"nvmlDeviceGetSupportedEventTypes\0")
                    .map(|f| std::mem::transmute(f)),
                wait: opt(b"nvmlEventSetWait_v2\0").map(|f| std::mem::transmute(f)),
                set_free: opt(b"nvmlEventSetFree\0").map(|f| std::mem::transmute(f)),
                _lib: lib,
            };
            if init() != 0 {
                return None;
            }
            Some(api)
        }
    }

    /// Each NVIDIA device and its PCI address.
    fn devices(&self) -> Vec<(Device, String)> {
        let mut out = Vec::new();
        // SAFETY: out pointers to our own values.
        unsafe {
            let mut n: c_uint = 0;
            if (self.count)(&mut n) != 0 {
                return out;
            }
            for i in 0..n {
                let mut d: Device = std::ptr::null_mut();
                if (self.handle)(i, &mut d) != 0 {
                    continue;
                }
                let mut p: PciInfo = std::mem::zeroed();
                if (self.pci)(d, &mut p) == 0 {
                    let bytes: Vec<u8> = p
                        .bus_id
                        .iter()
                        .take_while(|c| **c != 0)
                        .map(|c| *c as u8)
                        .collect();
                    let pci = super::nvml::normalize_pci(&String::from_utf8_lossy(&bytes));
                    out.push((d, pci));
                }
            }
        }
        out
    }

    fn read(&self, d: Device) -> Reading {
        let mut r = Reading::default();
        // SAFETY: out pointers to our own values.
        unsafe {
            let mut lost = false;
            let mut seen = |rc: Ret| {
                lost |= rc == NVML_ERROR_GPU_IS_LOST;
                rc == 0
            };
            if let Some(f) = self.ecc {
                let mut v: c_ulonglong = 0;
                r.ecc_uncorrected = seen(f(d, UNCORRECTED, VOLATILE, &mut v)).then_some(v);
                let mut v: c_ulonglong = 0;
                r.ecc_corrected = seen(f(d, CORRECTED, VOLATILE, &mut v)).then_some(v);
            }
            if let Some(f) = self.throttle {
                let mut v: c_ulonglong = 0;
                r.throttle = seen(f(d, &mut v)).then_some(v);
            }
            if let Some(f) = self.replays {
                let mut v: c_uint = 0;
                r.replays = seen(f(d, &mut v)).then_some(v as u64);
            }
            r.lost = lost;
        }
        r
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        // SAFETY: NVML was started by `open`.
        unsafe {
            (self.shutdown)();
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Watches the NVIDIA GPUs among `gpus` (listed by PCI address and index)
/// until dropped.
pub struct Watcher {
    stop: Arc<AtomicBool>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Watcher {
    /// `None` without NVML or NVIDIA GPUs to watch.
    pub fn start(gpus: Vec<(String, u32)>, events: GpuEvents) -> Option<Self> {
        if gpus.is_empty() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("gpu-health".into())
            .spawn(move || {
                let Some(api) = Api::open() else {
                    debug!("no NVML: GPU health is not watched");
                    return;
                };
                run(api, gpus, events, flag);
            })
            .ok()?;
        Some(Self { stop })
    }
}

fn run(api: Api, gpus: Vec<(String, u32)>, events: GpuEvents, stop: Arc<AtomicBool>) {
    let index_of: HashMap<String, u32> = gpus.into_iter().collect();
    let devices: Vec<(Device, u32)> = api
        .devices()
        .into_iter()
        .filter_map(|(d, pci)| Some((d, *index_of.get(&pci)?)))
        .collect();
    if devices.is_empty() {
        return;
    }
    // Xid errors through an event set, where NVML has them (Linux).
    let set = match (api.set_create, api.register) {
        (Some(create), Some(register)) => {
            let mut set: *mut c_void = std::ptr::null_mut();
            // SAFETY: NVML calls with our out pointer and its devices.
            unsafe {
                if create(&mut set) != 0 {
                    None
                } else {
                    let mut any = false;
                    for (d, _) in &devices {
                        let mut types: c_ulonglong = XID_CRITICAL_ERROR;
                        if let Some(f) = api.supported {
                            let _ = f(*d, &mut types);
                        }
                        if types & XID_CRITICAL_ERROR != 0
                            && register(*d, XID_CRITICAL_ERROR, set) == 0
                        {
                            any = true;
                        }
                    }
                    any.then_some(set)
                }
            }
        }
        _ => None,
    };
    info!(
        gpus = devices.len(),
        xid = set.is_some(),
        "watching NVIDIA GPU health"
    );
    let mut tracker = Tracker::default();
    let mut next_poll = std::time::Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if std::time::Instant::now() >= next_poll {
            next_poll += POLL;
            let now = now_unix();
            for (d, index) in &devices {
                for kind in tracker.observe(*index, api.read(*d), now) {
                    events.push(GpuEvent {
                        gpu: *index,
                        kind,
                        unix: now,
                    });
                }
            }
        }
        match (set, api.wait) {
            (Some(set), Some(wait)) => {
                let mut data: EventData = unsafe { std::mem::zeroed() };
                // SAFETY: our set and an out pointer to our own value.
                let rc = unsafe { wait(set, &mut data, 1000) };
                if rc == 0 && data.event_type & XID_CRITICAL_ERROR != 0 {
                    if let Some((_, index)) = devices.iter().find(|(d, _)| *d == data.device) {
                        events.push(GpuEvent {
                            gpu: *index,
                            kind: GpuEventKind::Xid(data.event_data),
                            unix: now_unix(),
                        });
                    }
                } else if rc != 0 && rc != NVML_ERROR_TIMEOUT {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            _ => std::thread::sleep(Duration::from_secs(1)),
        }
    }
    if let (Some(set), Some(free)) = (set, api.set_free) {
        // SAFETY: our set, freed once.
        unsafe {
            free(set);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumasi_proto::gpuwatch::{THROTTLE_HW_SLOWDOWN, THROTTLE_HW_THERMAL};

    fn r(u: u64, c: u64, t: u64, replays: u64) -> Reading {
        Reading {
            ecc_uncorrected: Some(u),
            ecc_corrected: Some(c),
            throttle: Some(t),
            replays: Some(replays),
            lost: false,
        }
    }

    /// Readings as an A100 with a failing memory row and a hot RTX 3080
    /// (no ECC) gave them, one poll apart.
    #[test]
    fn readings_become_events() {
        let mut t = Tracker::default();
        // What the counters held when the agent started is not news.
        assert!(t.observe(0, r(2, 500, 0x1, 40), 1000).is_empty());
        // Idle and power cap reasons are normal.
        assert!(t.observe(0, r(2, 520, 0x4, 60), 1005).is_empty());
        // An uncorrected error, then corrected ones adding up to the step.
        assert_eq!(
            t.observe(0, r(3, 560, 0x4, 60), 1010),
            vec![GpuEventKind::Ecc {
                uncorrected: 1,
                corrected: 60
            }]
        );
        assert!(t.observe(0, r(3, 600, 0, 60), 1015).is_empty());
        assert_eq!(
            t.observe(0, r(3, 660, 0, 60), 1020),
            vec![GpuEventKind::Ecc {
                uncorrected: 0,
                corrected: 100
            }]
        );
        // PCIe replays add up too.
        assert_eq!(
            t.observe(0, r(3, 660, 0, 170), 1025),
            vec![GpuEventKind::PcieReplays(130)]
        );
        // A GeForce card: no ECC, a thermal slowdown that comes and goes.
        let hot = Reading {
            throttle: Some(THROTTLE_HW_THERMAL | 0x4),
            ..Default::default()
        };
        let cool = Reading {
            throttle: Some(0x4),
            ..Default::default()
        };
        assert!(t.observe(1, cool, 1000).is_empty());
        assert_eq!(
            t.observe(1, hot, 1005),
            vec![GpuEventKind::Throttle(THROTTLE_HW_THERMAL)]
        );
        assert_eq!(t.observe(1, cool, 1010), vec![GpuEventKind::Throttle(0)]);
        // Back within the quiet time: not again...
        assert!(t.observe(1, hot, 1015).is_empty());
        assert!(t.observe(1, cool, 1020).is_empty());
        // ...unless a new reason joins.
        let worse = Reading {
            throttle: Some(THROTTLE_HW_THERMAL | THROTTLE_HW_SLOWDOWN),
            ..Default::default()
        };
        assert_eq!(
            t.observe(1, worse, 1025),
            vec![GpuEventKind::Throttle(
                THROTTLE_HW_THERMAL | THROTTLE_HW_SLOWDOWN
            )]
        );
        // A GPU that falls off the bus.
        let lost = Reading {
            lost: true,
            ..Default::default()
        };
        assert_eq!(t.observe(1, lost, 1030), vec![GpuEventKind::Lost]);
        assert!(t.observe(1, lost, 1035).is_empty());
    }

    #[test]
    fn the_queue_keeps_the_newest() {
        let q = GpuEvents::default();
        for i in 0..(MAX_QUEUED as u64 + 10) {
            q.push(GpuEvent {
                gpu: 0,
                kind: GpuEventKind::Xid(i),
                unix: i,
            });
        }
        let got = q.take();
        assert_eq!(got.len(), MAX_QUEUED);
        assert_eq!(got[0].kind, GpuEventKind::Xid(10));
        assert!(q.take().is_empty());
    }

    #[test]
    fn watching_without_nvml_does_nothing() {
        // CI machines have no NVIDIA driver.
        let w = Watcher::start(vec![("0000:01:00.0".into(), 0)], GpuEvents::default());
        drop(w);
        assert!(Watcher::start(Vec::new(), GpuEvents::default()).is_none());
    }
}
