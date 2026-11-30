//! Warm microVMs (1.14): a few guests booted ahead of time, each waiting
//! for one task of an image it already has mounted.
//!
//! When a task that can run warm starts, the executor takes a warm guest of
//! the same image and size if there is one, writes the task's input onto
//! that guest's control disk (see `pumasi_guest::ControlLayout`), and boots
//! another one for the next task. A warm guest runs one task and powers
//! off, like any other; what it saves is the VMM start, the kernel boot and
//! the mounts, which on an old Intel Mac are most of a short task.
//!
//! The pool is bounded by a number of guests and by memory, stays empty on
//! battery power, and lets guests go after some idle minutes. Since 1.24
//! the memory bound follows the machine's free memory rather than a fixed
//! share of it: a guest boots only while enough stays free, guests go when
//! free memory runs short, and an idle guest gives most of its memory back
//! through its balloon (charged at [`IDLE_MIB`] while it waits). A guest whose
//! host went away (an agent restart) powers itself off after the same idle
//! limit. Should a backend not pass the control disk's new contents to the
//! guest (the guest never says it got the task), the pool turns itself off
//! and tasks boot as before.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tracing::{debug, info, warn};

use super::vmm::Vmm;
use crate::tempdir::TempDir;

/// How many warm guests at most, and how much memory they may take.
#[derive(Debug, Clone)]
pub struct WarmConfig {
    /// Guests kept booted at most (0 turns the pool off).
    pub max: usize,
    /// Memory all warm guests together may be given, in MiB (0: whatever
    /// leaves [`reserve_mib`] free, up to half the machine, 1.24).
    pub max_mem_mib: u64,
    /// How long a warm guest waits for a task before it is let go.
    pub idle: Duration,
    /// Whether first tasks restore a saved guest where the backend can
    /// (1.24; `PUMASI_VM_SNAPSHOTS=0` also turns it off).
    pub snapshots: bool,
}

impl Default for WarmConfig {
    fn default() -> Self {
        Self {
            max: DEFAULT_WARM_VMS,
            max_mem_mib: 0,
            idle: DEFAULT_IDLE,
            snapshots: true,
        }
    }
}

/// Warm guests by default.
pub const DEFAULT_WARM_VMS: usize = 2;
/// How long a warm guest stays without a task.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(10 * 60);
/// How long a guest has to boot and say it is ready.
pub const READY_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a ready guest has to say it got the task.
pub const TAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// What an idle warm guest keeps of its memory once its balloon took the
/// rest (1.24), in MiB: the kernel, the init and its mounts.
pub const IDLE_MIB: u64 = 80;

/// Memory the pool leaves free when it follows free memory (1.24): a
/// tenth of the machine, at least 1 GiB.
pub fn reserve_mib(total_mib: u64) -> u64 {
    (total_mib / 10).max(1024)
}

/// What a warm guest was booted for: a task fits it when it runs the same
/// image with the same CPUs and memory, and with a network card when it
/// needs one (1.24).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub digest: String,
    pub vcpus: u32,
    pub mem_mib: u64,
    /// The guest has a network card on a closed gateway, which the task
    /// that takes it opens with its allow list.
    pub net: bool,
}

/// A booted guest waiting for its task, and its disks.
pub struct WarmVm {
    pub key: PoolKey,
    pub vmm: Vmm,
    pub running: super::RunningVm,
    /// Holds the guest's disks; removed with it.
    pub dir: TempDir,
    pub control: PathBuf,
    pub output: PathBuf,
    pub spawned: Instant,
    /// How to reach its VMM, for the balloon (1.24).
    pub ctl: Option<super::ctl::VmCtl>,
    /// Its balloon holds all but [`IDLE_MIB`] of its memory.
    pub ballooned: bool,
    /// It came from a snapshot.
    pub restored: bool,
    /// Its control socket, removed with it.
    pub sock: Option<super::ctl::SockFile>,
    /// Its network card's gateway, closed until a task takes it (1.24).
    pub gateway: Option<super::net::Gateway>,
    /// Firecracker's TAP device for that card.
    #[cfg(target_os = "linux")]
    pub tap: Option<super::tap::Tap>,
}

impl WarmVm {
    fn alive(&mut self) -> bool {
        matches!(self.running.child.try_wait(), Ok(None))
    }

    /// The memory it takes from the machine while it waits, as the pool
    /// counts it.
    fn charge(&self) -> u64 {
        if self.ballooned {
            IDLE_MIB.min(self.key.mem_mib)
        } else {
            self.key.mem_mib
        }
    }
}

/// Free memory in MiB, as the pool asks for it (tests give their own).
pub type FreeMemory = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The machine's available memory in MiB.
pub fn free_mib() -> u64 {
    let mut s = sysinfo::System::new();
    s.refresh_memory();
    s.available_memory() >> 20
}

#[derive(Default)]
struct State {
    vms: Vec<WarmVm>,
    /// Guests being booted.
    booting: Vec<PoolKey>,
    /// Tasks waiting for one of those, one task per booting guest.
    waiting: Vec<PoolKey>,
    /// Why the pool turned itself off, if it did.
    broken: Option<String>,
    on_battery: bool,
}

/// The warm guests of one executor.
pub struct WarmPool {
    pub config: WarmConfig,
    /// Memory warm guests may take together, in MiB.
    mem_budget: u64,
    /// Free memory to keep when following it (0: a fixed budget).
    reserve: u64,
    free: FreeMemory,
    state: Mutex<State>,
    /// Wakes tasks waiting for a booting guest.
    changed: tokio::sync::Notify,
}

impl WarmPool {
    pub fn new(config: WarmConfig, machine_mem_mib: u64) -> Arc<Self> {
        Self::with_free(config, machine_mem_mib, Arc::new(free_mib))
    }

    /// A pool that asks `free` how much memory is free.
    pub fn with_free(config: WarmConfig, machine_mem_mib: u64, free: FreeMemory) -> Arc<Self> {
        let (mem_budget, reserve) = if config.max_mem_mib > 0 {
            (config.max_mem_mib, 0)
        } else {
            (machine_mem_mib / 2, reserve_mib(machine_mem_mib))
        };
        Arc::new(Self {
            config,
            mem_budget,
            reserve,
            free,
            state: Mutex::default(),
            changed: tokio::sync::Notify::new(),
        })
    }

    /// Whether a task waits for a guest of `key` that is booting: then its
    /// balloon stays empty.
    pub fn awaited(&self, key: &PoolKey) -> bool {
        self.state.lock().unwrap().waiting.contains(key)
    }

    /// Whether warm guests are used at all here.
    pub fn enabled(&self) -> bool {
        self.config.max > 0 && self.mem_budget > 0 && self.state.lock().unwrap().broken.is_none()
    }

    /// A live warm guest for `key`, the oldest first.
    pub fn take(&self, key: &PoolKey) -> Option<WarmVm> {
        let mut st = self.state.lock().unwrap();
        loop {
            let i = st.vms.iter().position(|v| v.key == *key)?;
            let mut vm = st.vms.remove(i);
            if vm.alive() {
                return Some(vm);
            }
            debug!(digest = %key.digest, "a warm microVM had stopped; dropping it");
        }
    }

    /// A warm guest for `key`, waiting up to `wait` for one that is
    /// booting when none is ready. A task arriving while the guest for its
    /// image boots (the previous task was short) gets that guest rather
    /// than booting a second one: it started earlier, so it is never the
    /// slower choice. One task waits per booting guest.
    pub async fn take_or_wait(&self, key: &PoolKey, wait: Duration) -> Option<WarmVm> {
        if let Some(vm) = self.take(key) {
            return Some(vm);
        }
        {
            let mut st = self.state.lock().unwrap();
            let booting = st.booting.iter().filter(|k| *k == key).count();
            let waiting = st.waiting.iter().filter(|k| *k == key).count();
            if booting <= waiting {
                return None;
            }
            st.waiting.push(key.clone());
        }
        let deadline = tokio::time::Instant::now() + wait;
        let vm = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(vm) = self.take(key) {
                break Some(vm);
            }
            if !self.state.lock().unwrap().booting.contains(key) {
                break None;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                break None;
            }
        };
        let mut st = self.state.lock().unwrap();
        if let Some(i) = st.waiting.iter().position(|k| k == key) {
            st.waiting.remove(i);
        }
        vm
    }

    /// Whether another guest for `key` may boot now; if so it counts as
    /// booting until [`Self::booted`] or [`Self::boot_failed`]. Makes room
    /// by letting go of the oldest guest of another image that waited a
    /// while.
    pub fn may_boot(&self, key: &PoolKey) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.broken.is_some() || st.on_battery || self.config.max == 0 {
            return false;
        }
        // One spare per image and size at a time: a task takes it and its
        // replacement boots while the task runs.
        let spare = st.vms.iter().filter(|v| v.key == *key).count()
            + st.booting.iter().filter(|k| *k == key).count();
        if spare >= 1 {
            return false;
        }
        // Following free memory (1.24): what booting guests will take is
        // not free yet either.
        let free = if self.reserve > 0 {
            let booting: u64 = st.booting.iter().map(|k| k.mem_mib).sum();
            Some((self.free)().saturating_sub(booting))
        } else {
            None
        };
        if free.is_some_and(|f| f < key.mem_mib + self.reserve) {
            return false;
        }
        loop {
            let count = st.vms.len() + st.booting.len();
            let mem: u64 = st
                .vms
                .iter()
                .map(WarmVm::charge)
                .chain(st.booting.iter().map(|k| k.mem_mib))
                .sum();
            if count < self.config.max && mem + key.mem_mib <= self.mem_budget {
                st.booting.push(key.clone());
                return true;
            }
            let evict = st
                .vms
                .iter()
                .enumerate()
                .filter(|(_, v)| v.key != *key && v.spawned.elapsed() > Duration::from_secs(30))
                .min_by_key(|(_, v)| v.spawned)
                .map(|(i, _)| i);
            match evict {
                Some(i) => {
                    let v = st.vms.remove(i);
                    debug!(digest = %v.key.digest, "letting a warm microVM go to make room");
                }
                None => return false,
            }
        }
    }

    pub fn booted(&self, vm: WarmVm) {
        let mut st = self.state.lock().unwrap();
        if let Some(i) = st.booting.iter().position(|k| *k == vm.key) {
            st.booting.remove(i);
        }
        if st.broken.is_none() && !st.on_battery {
            st.vms.push(vm);
        }
        drop(st);
        self.changed.notify_waiters();
    }

    pub fn boot_failed(&self, key: &PoolKey) {
        let mut st = self.state.lock().unwrap();
        if let Some(i) = st.booting.iter().position(|k| k == key) {
            st.booting.remove(i);
        }
        drop(st);
        self.changed.notify_waiters();
    }

    /// Turns the pool off for good (this agent run): warm guests do not
    /// work here.
    pub fn break_with(&self, why: String) {
        let mut st = self.state.lock().unwrap();
        if st.broken.is_none() {
            warn!(
                "warm microVMs are off on this machine: {why}. Tasks boot their own VM as before"
            );
            st.broken = Some(why);
        }
        st.vms.clear();
        drop(st);
        self.changed.notify_waiters();
    }

    /// Lets go of guests that waited too long or stopped, and of all of
    /// them on battery power.
    pub fn tidy(&self, on_battery: bool) {
        let mut st = self.state.lock().unwrap();
        if on_battery && !st.on_battery && !st.vms.is_empty() {
            info!(
                count = st.vms.len(),
                "on battery power: stopping the warm microVMs"
            );
        }
        st.on_battery = on_battery;
        if on_battery {
            st.vms.clear();
            return;
        }
        let idle = self.config.idle;
        st.vms
            .retain_mut(|v| v.alive() && v.spawned.elapsed() < idle);
        // Memory short (1.24): the oldest guests go until what they took
        // would cover it.
        if self.reserve > 0 && !st.vms.is_empty() {
            let free = (self.free)();
            let mut short = self.reserve.saturating_sub(free);
            if short > 0 {
                st.vms.sort_by_key(|v| v.spawned);
                let mut gone = 0;
                while short > 0 && gone < st.vms.len() {
                    short = short.saturating_sub(st.vms[gone].charge());
                    gone += 1;
                }
                info!(
                    count = gone,
                    free_mib = free,
                    "memory is short: stopping warm microVMs"
                );
                st.vms.drain(..gone);
            }
        }
    }

    /// How many guests are warm now, and how many are booting.
    pub fn counts(&self) -> (usize, usize) {
        let st = self.state.lock().unwrap();
        (st.vms.len(), st.booting.len())
    }
}

/// Keeps the pool tidy until it is dropped.
pub fn spawn_tidier(pool: &Arc<WarmPool>) {
    let weak = Arc::downgrade(pool);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let Some(pool) = weak.upgrade() else { return };
            if pool.config.max == 0 {
                return;
            }
            let on_battery = tokio::task::spawn_blocking(|| {
                use crate::availability::Probe;
                crate::availability::SystemProbe.on_battery() == Some(true)
            })
            .await
            .unwrap_or(false);
            pool.tidy(on_battery);
        }
    });
}

/// Whether the console at `path` has a line with `needle` (whole line,
/// after the guest's prefix), reading from `*seen` on.
pub fn console_has(path: &Path, needle: &str, seen: &mut u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let from = seen.saturating_sub(256);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return false;
    }
    let mut new = Vec::new();
    let _ = f.read_to_end(&mut new);
    *seen = from + new.len() as u64;
    String::from_utf8_lossy(&new)
        .lines()
        .any(|l| l.trim_end_matches('\r').trim_end() == needle)
}

/// The file in a warm guest's directory that names its VMM process.
pub const PID_FILE: &str = "vmm.pid";

/// Stops the warm guests an earlier run of this agent left (it restarted
/// without stopping them): each one's directory under `run_dir` names its
/// VMM, which is killed when its command line still points into that
/// directory (so a reused process id is left alone).
pub fn kill_stale(run_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return;
    };
    let mut stale = Vec::new();
    for e in entries.flatten() {
        let dir = e.path();
        let Ok(pid) = std::fs::read_to_string(dir.join(PID_FILE)) else {
            continue;
        };
        if let Ok(pid) = pid.trim().parse::<u32>() {
            stale.push((sysinfo::Pid::from_u32(pid), dir));
        }
    }
    if stale.is_empty() {
        return;
    }
    let mut sys = sysinfo::System::new();
    let pids: Vec<sysinfo::Pid> = stale.iter().map(|(p, _)| *p).collect();
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&pids),
        true,
        sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
    );
    for (pid, dir) in stale {
        let Some(p) = sys.process(pid) else { continue };
        let needle = dir.to_string_lossy().into_owned();
        if p.cmd()
            .iter()
            .any(|a| a.to_string_lossy().contains(needle.as_str()))
        {
            info!(
                pid = pid.as_u32(),
                "stopping a warm microVM left by an earlier run"
            );
            p.kill();
        }
    }
}

/// The machine's memory in MiB.
pub fn machine_mem_mib() -> u64 {
    let mut s = sysinfo::System::new();
    s.refresh_memory();
    s.total_memory() >> 20
}

/// Every key in `pool`'s warm guests (tests).
#[cfg(test)]
fn keys(pool: &WarmPool) -> std::collections::HashMap<PoolKey, usize> {
    let st = pool.state.lock().unwrap();
    let mut m = std::collections::HashMap::new();
    for v in &st.vms {
        *m.entry(v.key.clone()).or_default() += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn key(d: &str, mem: u64) -> PoolKey {
        PoolKey {
            digest: d.into(),
            vcpus: 1,
            mem_mib: mem,
            net: false,
        }
    }

    /// A pool on an 8 GiB machine with all of it free, whatever this
    /// machine has free (CI runners can have little).
    fn roomy(config: WarmConfig) -> Arc<WarmPool> {
        WarmPool::with_free(config, 8 << 10, Arc::new(|| 8 << 10))
    }

    #[test]
    fn budget_counts_booting_guests_and_one_spare_per_image() {
        let pool = WarmPool::new(
            WarmConfig {
                max: 2,
                max_mem_mib: 1024,
                ..Default::default()
            },
            16 << 10,
        );
        assert!(pool.enabled());
        assert!(pool.may_boot(&key("a", 512)));
        // One spare per image and size.
        assert!(!pool.may_boot(&key("a", 512)));
        assert!(pool.may_boot(&key("b", 512)));
        assert_eq!(pool.counts(), (0, 2));
        // Two booting: no third, and nothing old enough to evict.
        assert!(!pool.may_boot(&key("c", 256)));
        pool.boot_failed(&key("b", 512));
        // Memory: 512 booting + 768 is over 1024.
        assert!(!pool.may_boot(&key("c", 768)));
        assert!(pool.may_boot(&key("c", 512)));
        assert!(keys(&pool).is_empty());
    }

    #[tokio::test]
    async fn a_task_waits_for_the_guest_booting_for_it() {
        let pool = roomy(WarmConfig::default());
        // Nothing booting: no wait.
        let t = std::time::Instant::now();
        assert!(
            pool.take_or_wait(&key("a", 256), Duration::from_secs(5))
                .await
                .is_none()
        );
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(pool.may_boot(&key("a", 256)));
        let waiter = {
            let pool = pool.clone();
            tokio::spawn(async move {
                pool.take_or_wait(&key("a", 256), Duration::from_secs(30))
                    .await
            })
        };
        while pool.state.lock().unwrap().waiting.is_empty() {
            tokio::task::yield_now().await;
        }
        // One task per booting guest: the next does not wait.
        let t = std::time::Instant::now();
        assert!(
            pool.take_or_wait(&key("a", 256), Duration::from_secs(5))
                .await
                .is_none()
        );
        assert!(t.elapsed() < Duration::from_secs(1));
        // The boot fails: the waiter stops waiting at once.
        pool.boot_failed(&key("a", 256));
        let got = tokio::time::timeout(Duration::from_secs(5), waiter).await;
        assert!(got.expect("the waiter woke").unwrap().is_none());
        assert!(pool.state.lock().unwrap().waiting.is_empty());
    }

    /// The pool follows free memory (1.24): a guest boots only while it
    /// leaves the reserve free, and guests go when memory runs short.
    #[test]
    fn the_pool_follows_free_memory() {
        let free = Arc::new(std::sync::atomic::AtomicU64::new(8 << 10));
        let f = free.clone();
        let pool = WarmPool::with_free(
            WarmConfig {
                max: 8,
                ..Default::default()
            },
            8 << 10,
            Arc::new(move || f.load(Ordering::Relaxed)),
        );
        // 8 GiB machine: 1 GiB reserve, at most 4 GiB of guests.
        assert_eq!(reserve_mib(8 << 10), 1024);
        assert!(pool.may_boot(&key("a", 2048)));
        // 8192 free less the 2048 booting leaves 6144: 2048 more fit.
        assert!(pool.may_boot(&key("b", 2048)));
        // The budget (half the machine) is full.
        assert!(!pool.may_boot(&key("c", 512)));
        pool.boot_failed(&key("a", 2048));
        pool.boot_failed(&key("b", 2048));
        // Little free memory: nothing boots.
        free.store(1500, Ordering::Relaxed);
        assert!(!pool.may_boot(&key("c", 512)));
        free.store(1600, Ordering::Relaxed);
        assert!(pool.may_boot(&key("c", 512)));
        pool.boot_failed(&key("c", 512));
        assert!(!pool.awaited(&key("c", 512)));
        // A fixed budget ignores free memory.
        let fixed = WarmPool::with_free(
            WarmConfig {
                max_mem_mib: 1024,
                ..Default::default()
            },
            8 << 10,
            Arc::new(|| 0),
        );
        assert!(fixed.may_boot(&key("a", 512)));
    }

    #[test]
    fn battery_and_breakage_turn_it_off() {
        let pool = roomy(WarmConfig::default());
        pool.tidy(true);
        assert!(!pool.may_boot(&key("a", 256)));
        pool.tidy(false);
        assert!(pool.may_boot(&key("a", 256)));
        pool.break_with("test".into());
        assert!(!pool.enabled());
        assert!(!pool.may_boot(&key("b", 256)));
        let off = WarmPool::new(
            WarmConfig {
                max: 0,
                ..Default::default()
            },
            8 << 10,
        );
        assert!(!off.enabled());
    }

    #[test]
    fn console_lines_are_found_once_written() {
        let dir = TempDir::new("pool-console").unwrap();
        let path = dir.path().join("console.log");
        let mut seen = 0;
        assert!(!console_has(
            &path,
            pumasi_guest::POOL_READY_LINE,
            &mut seen
        ));
        std::fs::write(&path, "[    0.1] Linux\r\npumasi-guest: readyish\n").unwrap();
        assert!(!console_has(
            &path,
            pumasi_guest::POOL_READY_LINE,
            &mut seen
        ));
        std::fs::write(
            &path,
            "[    0.1] Linux\r\npumasi-guest: readyish\npumasi-guest: ready\r\n",
        )
        .unwrap();
        assert!(console_has(&path, pumasi_guest::POOL_READY_LINE, &mut seen));
    }
}
