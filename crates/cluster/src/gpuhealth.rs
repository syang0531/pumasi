//! GPU health on the control plane (1.25): the events agents send about
//! their NVIDIA GPUs (Xid errors, ECC errors, throttling, PCIe replays),
//! logged as events, and cordoned GPUs.
//!
//! A GPU with [`CORDON_AFTER`] hardware errors within
//! [`CORDON_WINDOW_SECS`] (the Xid errors [`xid_is_hardware`] names,
//! uncorrected ECC errors, a lost GPU) is cordoned: placement treats it as
//! taken, so its node's other GPUs (and other nodes) get the work, and the
//! `gpu` alert fires until an admin clears it (`pumasi gpu uncordon`). An
//! admin can cordon a GPU by hand too. Runs already on it go on; a GPU
//! that fails takes them down, and their retries go elsewhere. Cordons are
//! kept in a meta record (`gpu_cordons`), so they survive a restart and
//! reach the replicas; the error counts and recent events are kept in
//! memory, the events also in the event log.
//!
//! [`xid_is_hardware`]: pumasi_proto::gpuwatch::xid_is_hardware

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use anyhow::{Result, bail};
use pumasi_proto::{
    gpuwatch::{
        CORDON_AFTER, CORDON_WINDOW_SECS, GpuCordonView, GpuEvent, GpuEventKind, GpuEventView,
        GpuHealthView,
    },
    monitor::EventLevel,
    text::Text,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::state::{State, now_unix};

const CORDONS_META: &str = "gpu_cordons";
/// Events kept for `pumasi gpu health`.
const RECENT: usize = 200;
/// Events one message may carry; more are dropped.
const MAX_PER_MESSAGE: usize = 64;

/// A cordoned GPU. The layout is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CordonRecord {
    pub node: String,
    pub gpu: u32,
    pub reason: String,
    pub by: String,
    pub since_unix: u64,
}

/// GPU health, by (node, GPU index).
#[derive(Debug, Default)]
pub(crate) struct GpuHealthState {
    pub cordons: BTreeMap<(String, u32), CordonRecord>,
    /// When each hardware error happened, within the window.
    pub errors: HashMap<(String, u32), VecDeque<(u64, String)>>,
    pub recent: VecDeque<GpuEventView>,
}

impl State {
    pub(crate) fn load_gpu_health(&mut self) -> Result<()> {
        self.gpu_health.cordons = self
            .store
            .meta_record::<Vec<CordonRecord>>(CORDONS_META)?
            .unwrap_or_default()
            .into_iter()
            .map(|c| ((c.node.clone(), c.gpu), c))
            .collect();
        Ok(())
    }

    fn save_cordons(&self) {
        let rows: Vec<&CordonRecord> = self.gpu_health.cordons.values().collect();
        if let Err(e) = self.store.put_meta_record(CORDONS_META, &rows) {
            warn!("persist GPU cordons: {e:#}");
        }
    }

    /// The cordoned GPUs of a node, by index.
    pub(crate) fn cordoned_gpus(&self, node: &str) -> HashSet<u32> {
        self.gpu_health
            .cordons
            .keys()
            .filter(|(n, _)| n == node)
            .map(|(_, g)| *g)
            .collect()
    }

    /// Why a GPU is cordoned, for the GPU's note.
    pub(crate) fn gpu_cordon_note(&self, node: &str, gpu: u32) -> Option<String> {
        let c = self.gpu_health.cordons.get(&(node.to_string(), gpu))?;
        Some(format!(
            "cordoned {} by {}: {} (`pumasi gpu uncordon {} {gpu}`)",
            pumasi_proto::audit::rfc3339(c.since_unix),
            c.by,
            c.reason,
            self.node_name(node),
        ))
    }

    fn gpu_name(&self, node: &str, gpu: u32) -> String {
        self.node_gpus(node)
            .iter()
            .find(|g| g.index == gpu)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| format!("GPU {gpu}"))
    }

    /// What a node said about its GPUs.
    pub fn on_gpu_health(&mut self, node: &str, generation: u64, events: Vec<GpuEvent>) {
        let current = self
            .nodes
            .get(node)
            .is_some_and(|n| n.generation == generation);
        if !current {
            return;
        }
        let known: HashSet<u32> = self.node_gpus(node).iter().map(|g| g.index).collect();
        let now = now_unix();
        for mut e in events.into_iter().take(MAX_PER_MESSAGE) {
            if !known.contains(&e.gpu) {
                continue;
            }
            // The node's clock is its own; the cluster's orders events.
            e.unix = now;
            self.gpu_event(node, e);
        }
    }

    fn gpu_event(&mut self, node: &str, e: GpuEvent) {
        let name = self.node_name(node);
        let gpu_name = self.gpu_name(node, e.gpu);
        let (key, args) = e.kind.text();
        let hardware = e.kind.hardware_errors();
        let level = match &e.kind {
            _ if hardware > 0 => EventLevel::Critical,
            GpuEventKind::Throttle(0) => EventLevel::Info,
            _ => EventLevel::Warning,
        };
        let mut all = vec![name.clone(), e.gpu.to_string(), gpu_name.clone()];
        all.extend(args);
        warn!(node = %name, gpu = e.gpu, "{}", e.kind.describe());
        self.event(level, key, Some(node), None, Text::new(key, all));
        self.gpu_health.recent.push_front(GpuEventView {
            node: node.to_string(),
            node_name: name.clone(),
            event: e.clone(),
        });
        self.gpu_health.recent.truncate(RECENT);
        if hardware == 0 {
            return;
        }
        let k = (node.to_string(), e.gpu);
        let errors = self.gpu_health.errors.entry(k.clone()).or_default();
        for _ in 0..hardware {
            errors.push_back((e.unix, e.kind.describe()));
        }
        while errors
            .front()
            .is_some_and(|(t, _)| t + CORDON_WINDOW_SECS < e.unix)
        {
            errors.pop_front();
        }
        while errors.len() > CORDON_AFTER as usize * 4 {
            errors.pop_front();
        }
        let count = errors.len() as u32;
        if count < CORDON_AFTER || self.gpu_health.cordons.contains_key(&k) {
            return;
        }
        let mut kinds: Vec<String> = errors.iter().map(|(_, d)| d.clone()).collect();
        kinds.dedup();
        let reason = format!(
            "{count} hardware errors within {} ({})",
            pumasi_proto::monitor::human_duration(CORDON_WINDOW_SECS),
            kinds.join(", ")
        );
        info!(node = %name, gpu = e.gpu, "GPU cordoned: {reason}");
        self.gpu_health.cordons.insert(
            k,
            CordonRecord {
                node: node.to_string(),
                gpu: e.gpu,
                reason: reason.clone(),
                by: "auto".into(),
                since_unix: e.unix,
            },
        );
        self.save_cordons();
        self.event(
            EventLevel::Critical,
            "gpu.cordoned",
            Some(node),
            None,
            Text::new(
                "gpu.cordoned",
                [name, e.gpu.to_string(), gpu_name, count.to_string()],
            ),
        );
    }

    /// Cordons a node's GPU, or clears it (and forgets its errors).
    pub fn set_gpu_cordon(&mut self, node: &str, gpu: u32, cordon: bool, by: &str) -> Result<()> {
        let id = self.resolve_member(node)?;
        let name = self.node_name(&id);
        let k = (id.clone(), gpu);
        if cordon {
            if !self.node_gpus(&id).iter().any(|g| g.index == gpu) {
                bail!("{name} has no GPU {gpu}");
            }
            if self.gpu_health.cordons.contains_key(&k) {
                return Ok(());
            }
            self.gpu_health.cordons.insert(
                k,
                CordonRecord {
                    node: id.clone(),
                    gpu,
                    reason: "cordoned by hand".into(),
                    by: by.to_string(),
                    since_unix: now_unix(),
                },
            );
        } else {
            if self.gpu_health.cordons.remove(&k).is_none() {
                bail!("GPU {gpu} of {name} is not cordoned");
            }
            self.gpu_health.errors.remove(&k);
        }
        self.save_cordons();
        let key = if cordon { "gpu.cordon" } else { "gpu.uncordon" };
        let gpu_name = self.gpu_name(&id, gpu);
        self.event(
            EventLevel::Info,
            key,
            Some(&id),
            None,
            Text::new(key, [name, gpu.to_string(), gpu_name, by.to_string()]),
        );
        Ok(())
    }

    /// A node left the cluster: its GPUs' state goes with it.
    pub(crate) fn forget_gpu_health(&mut self, node: &str) {
        let before = self.gpu_health.cordons.len();
        self.gpu_health.cordons.retain(|(n, _), _| n != node);
        self.gpu_health.errors.retain(|(n, _), _| n != node);
        self.gpu_health.recent.retain(|e| e.node != node);
        if self.gpu_health.cordons.len() != before {
            self.save_cordons();
        }
    }

    /// The `gpu` alert of a node: its cordoned GPUs.
    pub(crate) fn gpu_cordon_alert(&self, node: &str, name: &str) -> Option<Text> {
        let cordoned: Vec<&CordonRecord> = self
            .gpu_health
            .cordons
            .values()
            .filter(|c| c.node == node)
            .collect();
        let first = cordoned.first()?;
        let gpus: Vec<String> = cordoned.iter().map(|c| c.gpu.to_string()).collect();
        Some(Text::new(
            "alert.gpu",
            [name.to_string(), gpus.join(", "), first.reason.clone()],
        ))
    }

    pub fn gpu_health_view(&self) -> GpuHealthView {
        GpuHealthView {
            cordons: self
                .gpu_health
                .cordons
                .values()
                .map(|c| GpuCordonView {
                    node: c.node.clone(),
                    node_name: self.node_name(&c.node),
                    gpu: c.gpu,
                    gpu_name: self.gpu_name(&c.node, c.gpu),
                    reason: c.reason.clone(),
                    by: c.by.clone(),
                    since_unix: c.since_unix,
                })
                .collect(),
            events: self.gpu_health.recent.iter().cloned().collect(),
        }
    }
}
