//! Network front of the control plane: accepts agent and admin connections
//! over iroh and drives the [`State`] machine.
//!
//! A control plane with replicas (phase 13, see [`crate::ha`]) runs the
//! same services, but only on the replica that leads: [`Shared`] is what
//! a replica keeps for its whole life (endpoint, file store, Raft), and
//! [`Inner`] is one term of leadership (the state machine and the tasks
//! that drive it), started when the replica becomes the leader and
//! stopped when it is not anymore. Other replicas answer agents and admin
//! calls with where the leader is.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use iroh::{
    Endpoint, EndpointAddr, SecretKey,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use pumasi_proto::{
    ADMIN_ALPN, AGENT_ALPN, BLOBS_ALPN, HA_PROTOCOL, MIN_AGENT_PROTOCOL, PROTOCOL_VERSION,
    RAFT_ALPN, Secret, blobs,
    job::JobId,
    msg::{
        AdminOp, AdminRequest, AdminResponse, AgentHello, ClusterStatus, FetchReply, FetchRequest,
        FromAgent, HelloReply, Invite, RELEASE_CHUNK, ReportTail, Role, TaskReport, ToAgent,
    },
    net::{NetMode, bind_endpoint_with, dialable_addr, load_or_create_key, write_private},
    perf::DiskClass,
    perf::kernel_native,
    release::SignedRelease,
    secrets_eq,
    store::{BlobHash, MAX_STORE_OUTPUT_BYTES, StoreTarget, StoredOutput, format_size},
    ticket::{AdminTicket, JoinTicket, ReplicaTicket},
    wire::{read_frame, read_msg, read_msg_tail, write_msg},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tracing::{debug, info, warn};

use crate::{
    access,
    datasets::StoreCmd,
    files::{FileStore, Peer},
    ha::{self, Ha},
    manage::Caller,
    rollout::{ReleaseStore, release_dir},
    state::State,
    store::{Sink, Store},
};

const KEY_FILE: &str = "secret.key";
const DB_FILE: &str = "state.redb";
pub const ADMIN_TICKET_FILE: &str = "admin.ticket";
const ADMIN_SECRET_META: &str = "admin_secret";
const NAME_META: &str = "cluster_name";
/// How long a backup made for `pumasi backup` is kept for its chunks.
mod own_rollout;

/// A look at the nodes this much later than its time means the control
/// plane itself was held up (1.13).
const STALL: Duration = Duration::from_secs(2);
const BACKUP_TTL: Duration = Duration::from_secs(600);
/// Largest chunk of a backup in one answer.
const BACKUP_CHUNK: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClusterConfig {
    pub data_dir: PathBuf,
    /// Used only when the cluster is created; kept afterwards.
    pub name: String,
    pub net: NetMode,
    /// Relay servers in public mode (empty: n0's public relays). Tickets
    /// carry them, so nodes and clients use them too.
    pub relays: Vec<pumasi_proto::net::RelayUrl>,
    pub bind: Option<SocketAddr>,
    pub heartbeat: Duration,
    /// A node silent for this long is considered gone.
    pub node_timeout: Duration,
    /// How often the file store deletes data nothing refers to.
    pub gc_interval: Duration,
    /// How often storage is charged.
    pub storage_bill_every: Duration,
    /// The control plane's disk, which picks the storage rate.
    pub disk_class: DiskClass,
    /// Serve Prometheus metrics over HTTP on this address (opt-in).
    pub metrics_addr: Option<SocketAddr>,
    /// Require `Authorization: Bearer <token>` on `/metrics`.
    pub metrics_token: Option<String>,
    /// How long node metrics and events are kept.
    pub metrics_retention: Duration,
    /// Hourly averages kept past the retention (`--keep-metrics`, 1.22);
    /// zero keeps none.
    pub keep_metrics: Duration,
    /// How often a follower copies the leader's file store.
    pub mirror_every: Duration,
    /// How long finished jobs are kept (zero: forever).
    pub keep_jobs: Duration,
    /// How long audit entries are kept before they are pruned behind a
    /// signed checkpoint (zero: forever, the default; 1.12).
    pub keep_audit: Duration,
    /// Sign-in calls without a ticket one peer may make per minute (and in
    /// a burst); 1.12. Tests that sign many people in from one client
    /// raise it.
    pub sign_in_per_min: f64,
    /// Accept the test stand-in for a TEE, so confidential jobs run on
    /// machines without SEV-SNP or TDX (tests only: nothing is protected).
    pub insecure_test_tee: bool,
    /// Where `pumasi upgrade latest` finds published releases (GitHub's
    /// release pages of the pumasi repository by default).
    pub release_source: String,
    /// The release keys `upgrade latest` checks published releases against
    /// (1.28): the ones built into this binary. Empty (a build without a
    /// key): releases are taken unsigned, as before.
    pub release_keys: Vec<[u8; 32]>,
    /// The agent protocol this control plane speaks:
    /// [`PROTOCOL_VERSION`]. Tests stand in a newer one to upgrade across a
    /// protocol change (1.28).
    #[doc(hidden)]
    pub protocol: u32,
    /// Wake a sleeping node (Wake-on-LAN) for work that has waited this
    /// long for a busy node. `None`: only for work no online node can run.
    pub wake_after: Option<Duration>,
    /// Ask an agent to measure the network to another this often (1.6;
    /// `None`: never).
    pub probe_every: Option<Duration>,
    /// How long a storage node may stay offline before its replicas are
    /// placed on other nodes (1.8).
    pub replica_repair_after: Duration,
    /// Time between scrubs of each store (1.8).
    pub scrub_every: Duration,
    /// How often the leader checks that its store has every dataset
    /// version, fetching what it lacks from node replicas (1.8).
    pub repair_every: Duration,
    /// The longest a write waits for its copies before it is acknowledged
    /// anyway (1.8).
    pub replica_ack_timeout: Duration,
    /// How much the disk and memory challenges write and touch at most
    /// (1.20; tests use less).
    pub challenge_bytes: (u64, u64),
}

impl ClusterConfig {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            name: "my-cluster".into(),
            net: NetMode::Public,
            relays: Vec::new(),
            bind: None,
            heartbeat: Duration::from_secs(2),
            node_timeout: Duration::from_secs(10),
            gc_interval: Duration::from_secs(600),
            storage_bill_every: Duration::from_secs(3600),
            disk_class: DiskClass::Unknown,
            metrics_addr: None,
            metrics_token: None,
            metrics_retention: Duration::from_secs(7 * 86_400),
            keep_metrics: Duration::ZERO,
            keep_jobs: crate::retention::DEFAULT_KEEP_JOBS,
            keep_audit: Duration::ZERO,
            sign_in_per_min: crate::limits::PEER_PER_MIN,
            mirror_every: Duration::from_secs(30),
            insecure_test_tee: false,
            release_source: pumasi_proto::release::DEFAULT_RELEASE_SOURCE.into(),
            release_keys: pumasi_proto::signing::builtin_keys(),
            protocol: PROTOCOL_VERSION,
            wake_after: Some(Duration::from_secs(600)),
            probe_every: Some(crate::net::DEFAULT_PROBE_EVERY),
            replica_repair_after: crate::replicas::DEFAULT_REPAIR_AFTER,
            scrub_every: crate::replicas::DEFAULT_SCRUB_EVERY,
            repair_every: Duration::from_secs(60),
            replica_ack_timeout: Duration::from_secs(300),
            challenge_bytes: (
                crate::verify::DISK_CHALLENGE_BYTES,
                crate::verify::MEMORY_CHALLENGE_BYTES,
            ),
        }
    }
}

/// What a control plane replica keeps for its whole life.
pub(crate) struct Shared {
    pub(crate) endpoint: Endpoint,
    pub(crate) config: ClusterConfig,
    addr: Mutex<EndpointAddr>,
    pub(crate) releases: ReleaseStore,
    pub(crate) files: FileStore,
    /// The cluster key: signs releases and receipts.
    key: SecretKey,
    /// The state database, writing directly (the state machine's side).
    store: Store,
    /// Raft, when replication is on.
    ha: RwLock<Option<Arc<Ha>>>,
    /// The services of the current term, on the leader.
    active: RwLock<Option<Arc<Inner>>>,
    /// The last backup made, and when.
    backup: Mutex<Option<CachedBackup>>,
    /// Follows Raft: starts and stops the services (replicas only).
    lead: Mutex<Option<JoinHandle<()>>>,
    /// The newest published release and its download (1.3).
    pub(crate) latest: Mutex<crate::latest::LatestState>,
    /// This control plane's own upgrades (1.13).
    own: crate::own::OwnTrial,
    own_rollout: Mutex<own_rollout::OwnRollout>,
    /// Set while this leader hands leadership over (1.28): the services
    /// are not started again meanwhile.
    stepping_down: std::sync::atomic::AtomicBool,
}

impl Shared {
    /// Hands leadership to another replica (1.28): `to` names it (endpoint
    /// id or prefix), else the most up-to-date voting follower that
    /// answers. Returns the new leader's address. If no replica takes over,
    /// this one keeps leading and its services start afresh.
    pub(crate) async fn step_down(&self, to: Option<&str>) -> Result<EndpointAddr> {
        use std::sync::atomic::Ordering;
        let ha = self
            .ha()
            .context("replication is off: there is no other replica to lead")?;
        let (id, addr) = ha.transfer_target(to)?;
        anyhow::ensure!(
            !self.stepping_down.swap(true, Ordering::AcqRel),
            "this replica is already handing over leadership"
        );
        info!(to = %addr.id.fmt_short(), "handing control plane leadership over");
        let res = ha.transfer_to(id).await;
        if res.is_err() && ha.is_leader() {
            // Writes made during the attempt were turned away: start the
            // services again rather than keep a term that lost them.
            let taken = self.active.write().unwrap().take();
            if let Some(inner) = taken {
                inner.stop();
            }
        }
        self.stepping_down.store(false, Ordering::Release);
        match res {
            Ok(leader) => {
                let leader = leader.unwrap_or(addr);
                info!(leader = %leader.id.fmt_short(), "another replica leads the control plane now");
                Ok(leader)
            }
            Err(e) => {
                warn!("could not hand leadership over: {e:#}");
                Err(e)
            }
        }
    }

    fn addr(&self) -> EndpointAddr {
        self.addr.lock().unwrap().clone()
    }

    pub(crate) fn active(&self) -> Option<Arc<Inner>> {
        self.active.read().unwrap().clone()
    }

    fn ha(&self) -> Option<Arc<Ha>> {
        self.ha.read().unwrap().clone()
    }

    /// The cluster's key as an address (with this replica's addresses
    /// when it is the replica that created the cluster), and the
    /// replicas, for tickets.
    fn ticket_addrs(&self) -> (EndpointAddr, Vec<EndpointAddr>) {
        let me = self.addr();
        let cluster_id = self.key.public();
        let Some(ha) = self.ha() else {
            return (me, Vec::new());
        };
        let mut replicas = ha.replica_addrs();
        if let Some(r) = replicas.iter_mut().find(|r| r.id == me.id) {
            *r = me.clone();
        }
        let cluster = if me.id == cluster_id {
            me
        } else {
            replicas
                .iter()
                .find(|r| r.id == cluster_id)
                .cloned()
                .unwrap_or_else(|| EndpointAddr::new(cluster_id))
        };
        (cluster, replicas)
    }

    /// Where the leader is, when this replica is not it.
    fn leader_hint(&self) -> Option<EndpointAddr> {
        self.ha().and_then(|h| h.leader_addr())
    }

    /// Who may use the file store: members of the cluster, and the other
    /// control plane replicas (they copy everything).
    fn store_peer(&self, id: &iroh::EndpointId) -> Peer {
        if self.ha().is_some_and(|h| h.is_replica(id)) && *id != self.endpoint.id() {
            return Peer {
                member: true,
                pusher: false,
            };
        }
        match self.active() {
            Some(inner) => inner.state().store_peer(id),
            None => Peer::default(),
        }
    }

    fn write_admin_ticket(&self, secret: Secret) {
        let (cluster, replicas) = self.ticket_addrs();
        let t = AdminTicket {
            cluster,
            secret,
            replicas,
        };
        if let Err(e) = write_private(
            &self.config.data_dir.join(ADMIN_TICKET_FILE),
            t.to_string().as_bytes(),
        ) {
            warn!("could not write the admin ticket: {e:#}");
        }
    }
}

/// One term of leadership: the state machine and what drives it.
pub(crate) struct Inner {
    shared: Arc<Shared>,
    state: Mutex<State>,
    /// Replaced by `pumasi admin rotate` (phase 17).
    admin_secret: Mutex<Secret>,
    /// SSO sign-ins under way and the providers' keys (phase 17).
    sso: crate::sso::Runtime,
    /// Set when this term ends; sessions close.
    stopped: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    metrics_addr: Option<SocketAddr>,
    /// Sign-in limits and the counts dashboards share (1.12).
    limits: crate::limits::Limits,
}

impl std::ops::Deref for Inner {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.shared
    }
}

impl Inner {
    pub(crate) fn admin_secret(&self) -> Secret {
        *self.admin_secret.lock().unwrap()
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("state lock poisoned")
    }

    /// Whether `secret` is the admin ticket's or an admin access ticket's.
    fn is_admin(&self, secret: &Secret) -> bool {
        secrets_eq(secret, &self.admin_secret())
            || matches!(
                self.state().access_caller(secret),
                Some(Caller::Admin { .. })
            )
    }

    fn ticket_addrs(&self) -> (EndpointAddr, Vec<EndpointAddr>) {
        self.shared.ticket_addrs()
    }

    /// Ends this term: sessions close, tasks stop.
    fn stop(&self) {
        let _ = self.stopped.send(true);
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

/// Starts the services of a term on `store` (writing directly on a single
/// control plane, to Raft on a leader).
async fn start_services(shared: &Arc<Shared>, store: Store) -> Result<Arc<Inner>> {
    let config = &shared.config;
    let admin_secret: Secret = match store.get_meta(ADMIN_SECRET_META)? {
        Some(b) => b
            .try_into()
            .map_err(|_| anyhow::anyhow!("corrupt admin secret"))?,
        None => {
            let s = pumasi_proto::new_secret();
            store.put_meta(ADMIN_SECRET_META, &s)?;
            s
        }
    };
    let name = match store.get_meta(NAME_META)? {
        Some(b) => String::from_utf8(b).unwrap_or_else(|_| config.name.clone()),
        None => {
            store.put_meta(NAME_META, config.name.as_bytes())?;
            config.name.clone()
        }
    };
    let mut state = State::load(
        name.clone(),
        shared.key.public().to_string(),
        store,
        shared.key.clone(),
    )?;
    state.audit(
        &crate::audit::Actor::system(),
        "control-plane.start",
        shared.key.public().fmt_short().to_string(),
        format!("version {}", pumasi_proto::version()),
        true,
    );
    state.protocol = config.protocol;
    state.set_metrics_retention(config.metrics_retention);
    state.set_keep_metrics(config.keep_metrics);
    state.power.wake_after = config.wake_after;
    state.set_probe_every(config.probe_every);
    state.set_replica_timing(config.replica_repair_after, config.scrub_every);
    state.verify.disk_bytes = config
        .challenge_bytes
        .0
        .min(pumasi_proto::verify::MAX_DISK_CHALLENGE_BYTES);
    state.verify.memory_bytes = config
        .challenge_bytes
        .1
        .min(pumasi_proto::verify::MAX_MEMORY_CHALLENGE_BYTES);
    if config.insecure_test_tee {
        warn!(
            "--insecure-test-tee: confidential tasks may run without a TEE; nothing they hold is protected"
        );
    }
    state.attach_verifier(Arc::new(crate::attest::Verifier::new(
        config.insecure_test_tee,
    )?));
    let (stopped, _) = watch::channel(false);
    let prometheus = match config.metrics_addr {
        Some(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("bind the metrics address {addr}"))?;
            let local = listener.local_addr()?;
            if !local.ip().is_loopback() && config.metrics_token.is_none() {
                warn!(
                    "metrics are served on {local} without a token; anyone who reaches it sees node names and usage"
                );
            }
            info!(addr = %local, "serving Prometheus metrics on /metrics");
            Some((listener, local))
        }
        None => None,
    };
    let inner = Arc::new(Inner {
        shared: shared.clone(),
        state: Mutex::new(state),
        admin_secret: Mutex::new(admin_secret),
        sso: Default::default(),
        stopped,
        tasks: Mutex::new(Vec::new()),
        metrics_addr: prometheus.as_ref().map(|(_, a)| *a),
        limits: crate::limits::Limits::new(config.sign_in_per_min),
    });
    // The limits the leader before kept (1.19).
    match shared
        .store
        .meta_record::<crate::limits::LimitsCopy>(crate::limits::LIMITS_META)
    {
        Ok(Some(copy)) => inner.limits.restore(&copy),
        Ok(None) => {}
        Err(e) => warn!("could not read the stored request limits: {e:#}"),
    }

    let mut tasks = Vec::new();
    let (store_tx, store_rx) = mpsc::unbounded_channel();
    inner
        .state()
        .attach_store(store_tx, config.disk_class, config.storage_bill_every);
    tasks.push(tokio::spawn(store_worker(inner.clone(), store_rx)));
    tasks.push(tokio::spawn(replica_worker(inner.clone())));
    tasks.push(tokio::spawn(push_reads(inner.clone())));
    let (hook_tx, hook_rx) = mpsc::unbounded_channel();
    inner.state().attach_webhooks(hook_tx);
    tasks.push(tokio::spawn(crate::prometheus::webhook_worker(
        inner.clone(),
        hook_rx,
    )));
    if let Some((listener, _)) = prometheus {
        tasks.push(tokio::spawn(crate::prometheus::serve(
            inner.clone(),
            listener,
            config.metrics_token.clone(),
        )));
    }
    tasks.push({
        let inner = inner.clone();
        tokio::spawn(async move {
            const EVERY: Duration = Duration::from_millis(500);
            let mut tick = tokio::time::interval(EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ticks: u64 = 0;
            let mut last = Instant::now();
            loop {
                tick.tick().await;
                // The control plane's own disk, every 30 seconds.
                if ticks.is_multiple_of(60) {
                    let dir = inner.config.data_dir.clone();
                    if let Ok(disk) =
                        tokio::task::spawn_blocking(move || crate::prometheus::disk_of(&dir)).await
                    {
                        inner.state().monitor_cp_disk(disk);
                    }
                }
                // Old finished jobs, every 10 minutes (the first a minute
                // after taking over).
                if ticks % 1200 == 120 {
                    inner
                        .state()
                        .expire_jobs(inner.config.keep_jobs, crate::state::now_unix());
                }
                // The private image cache's settings, and images past
                // them (1.26), every 10 minutes.
                if ticks % 1200 == 2 {
                    let p = inner.state().image_cache_policy();
                    inner.files.set_image_policy(p).await;
                    inner.files.prune_images().await;
                }
                // Old audit entries, hourly when asked for (1.12).
                if ticks % 7200 == 240 && !inner.config.keep_audit.is_zero() {
                    inner
                        .state()
                        .audit_prune_older(inner.config.keep_audit, crate::state::now_unix());
                }
                ticks += 1;
                {
                    let mut st = inner.state();
                    // How long past its time this look comes: the runtime
                    // or the state lock was held up for that long.
                    let now = Instant::now();
                    let late = now.saturating_duration_since(last).saturating_sub(EVERY);
                    last = now;
                    let stalled = if late >= STALL { late } else { Duration::ZERO };
                    if !stalled.is_zero() {
                        warn!(secs = stalled.as_secs_f32(), "the control plane was held up; not counting that time against the nodes");
                    }
                    st.tick_after(inner.config.node_timeout, stalled);
                }
                if ticks.is_multiple_of(10) {
                    let admin = inner.admin_secret();
                    inner.state().tick_sessions(&admin);
                }
                // The shared limits into the replicated state, when they
                // changed (1.19): one write per interval, however many
                // requests counted.
                if ticks.is_multiple_of(4)
                    && let Some(copy) = inner.limits.copy_if_changed()
                    && let Err(e) = inner
                        .state()
                        .store
                        .put_meta_record(crate::limits::LIMITS_META, &copy)
                {
                    debug!("could not store the request limits: {e:#}");
                }
                // Keep the advertised address fresh (relay may change).
                let fresh = inner.endpoint.addr();
                if !fresh.addrs.is_empty() {
                    *inner.shared.addr.lock().unwrap() = fresh;
                }
                let addr = inner.shared.addr.lock().unwrap().clone();
                inner.state().net.store_addr = Some(addr);
            }
        })
    });
    *inner.tasks.lock().unwrap() = tasks;
    // The local CLI picks this up to talk to the cluster.
    shared.write_admin_ticket(admin_secret);
    *shared.active.write().unwrap() = Some(inner.clone());
    Ok(inner)
}

/// A release binary for the control plane's own platform, from
/// [`Cluster::own_upgrade`].
#[derive(Debug, Clone)]
pub struct OwnUpgrade {
    pub file: pumasi_proto::release::ReleaseFile,
    /// The verified binary in the release store.
    pub path: PathBuf,
}

/// A running control plane (or control plane replica).
pub struct Cluster {
    shared: Arc<Shared>,
    router: Router,
}

/// The endpoint key of the replica in `dir`: its own when it has one, else
/// the cluster key.
fn endpoint_key(dir: &std::path::Path, cluster_key: &SecretKey) -> Result<SecretKey> {
    let path = dir.join(ha::ENDPOINT_KEY_FILE);
    if path.exists() {
        load_or_create_key(&path)
    } else {
        Ok(cluster_key.clone())
    }
}

impl Cluster {
    pub async fn start(config: ClusterConfig) -> Result<Self> {
        Self::start_on(config, None).await
    }

    async fn bind(config: &ClusterConfig, key: SecretKey) -> Result<Endpoint> {
        bind_endpoint_with(
            key,
            config.net,
            &config.relays,
            vec![
                AGENT_ALPN.to_vec(),
                ADMIN_ALPN.to_vec(),
                BLOBS_ALPN.to_vec(),
                RAFT_ALPN.to_vec(),
                pumasi_proto::PROBE_ALPN.to_vec(),
            ],
            config.bind,
        )
        .await
    }

    /// Starts on an endpoint already bound (a replica that just joined
    /// keeps the address it joined with), or binds one.
    async fn start_on(config: ClusterConfig, endpoint: Option<Endpoint>) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("create {}", config.data_dir.display()))?;
        let key = load_or_create_key(&config.data_dir.join(KEY_FILE))?;
        let store = Store::open(&config.data_dir.join(DB_FILE))?;
        let replicated = Ha::enabled_in(&config.data_dir);

        let files = FileStore::open(&config.data_dir.join("blobs"), config.gc_interval).await?;
        let endpoint = match endpoint {
            Some(e) => e,
            None => {
                let bound = match endpoint_key(&config.data_dir, &key) {
                    Ok(k) => Self::bind(&config, k).await,
                    Err(e) => Err(e),
                };
                match bound {
                    Ok(e) => e,
                    Err(e) => {
                        // The file store keeps its database locked until
                        // it is shut down: without this, a second start
                        // in this process could not open it.
                        files.store.shutdown().await.ok();
                        return Err(e);
                    }
                }
            }
        };
        let addr = dialable_addr(&endpoint, config.net).await;
        let shared = Arc::new(Shared {
            endpoint: endpoint.clone(),
            config: config.clone(),
            addr: Mutex::new(addr),
            releases: ReleaseStore::new(release_dir(&config.data_dir)),
            files,
            key,
            store,
            ha: RwLock::new(None),
            active: RwLock::new(None),
            backup: Mutex::new(None),
            lead: Mutex::new(None),
            latest: Mutex::new(Default::default()),
            own: crate::own::OwnTrial::new(&config.data_dir),
            own_rollout: Default::default(),
            stepping_down: Default::default(),
        });

        let blobs_protocol = {
            let gate = shared.clone();
            let egress = shared.clone();
            shared.files.protocol(
                Arc::new(move |id| gate.store_peer(id)),
                Arc::new(move |account, bytes| {
                    if let Some(inner) = egress.active() {
                        inner.state().charge_egress(account, bytes);
                    }
                }),
            )
        };
        let router = Router::builder(endpoint.clone())
            .accept(AGENT_ALPN, AgentHandler(shared.clone()))
            .accept(ADMIN_ALPN, AdminHandler(shared.clone()))
            .accept(BLOBS_ALPN, blobs_protocol)
            .accept(RAFT_ALPN, RaftHandler(shared.clone()))
            // Agents measure the network to the file store (1.15).
            .accept(
                pumasi_proto::PROBE_ALPN,
                pumasi_proto::probe::ProbeServer::default(),
            )
            .spawn();

        let cluster = Self {
            shared: shared.clone(),
            router,
        };
        let started: Result<()> = async {
            if replicated {
                let ha = Ha::start(
                    &config.data_dir,
                    endpoint.clone(),
                    shared.addr(),
                    shared.store.db().clone(),
                    false,
                )
                .await?;
                *shared.ha.write().unwrap() = Some(ha.clone());
                *shared.lead.lock().unwrap() = Some(tokio::spawn(lead(shared.clone(), ha)));
                info!(id = %endpoint.id(), cluster = %shared.key.public(), "control plane replica started");
            } else {
                let inner = start_services(&shared, shared.store.with_sink(Sink::Direct)).await?;
                info!(name = %inner.state().cluster_name, id = %endpoint.id(), "control plane started");
            }
            Ok(())
        }
        .await;
        if let Err(e) = started {
            // Let go of everything this start opened (the endpoint, the
            // file store's and the state's databases), so that another
            // start in this process, or the previous binary after a
            // rollback, can open them (1.13).
            drop(shared);
            if let Err(stop) = cluster.shutdown().await {
                warn!("cleaning up after a failed start: {stop:#}");
            }
            return Err(e);
        }
        Ok(cluster)
    }

    /// Joins an existing cluster's control plane as a new replica with a
    /// replica ticket, then runs like [`Cluster::start`] (which restarts
    /// it later). `config.data_dir` must not hold a control plane yet.
    pub async fn join_replica(config: ClusterConfig, ticket: &ReplicaTicket) -> Result<Self> {
        let dir = &config.data_dir;
        anyhow::ensure!(
            !dir.join(DB_FILE).exists() && !dir.join(KEY_FILE).exists(),
            "{} already holds a control plane; use an empty directory",
            dir.display()
        );
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let own = load_or_create_key(&dir.join(ha::ENDPOINT_KEY_FILE))?;
        // The endpoint this replica keeps: the leader records its address.
        let endpoint = Self::bind(&config, own).await?;
        let addr = dialable_addr(&endpoint, config.net).await;
        let res = ha::request_join(&endpoint, addr, &ticket.candidates(), ticket.secret).await;
        let (cluster_key, leader, replicas) = match res {
            Ok(r) => r,
            Err(e) => {
                endpoint.close().await;
                let _ = std::fs::remove_file(dir.join(ha::ENDPOINT_KEY_FILE));
                return Err(e);
            }
        };
        let key = SecretKey::from_bytes(&cluster_key);
        anyhow::ensure!(
            key.public() == ticket.cluster.id,
            "the control plane sent a key that is not the cluster's"
        );
        pumasi_proto::net::save_key(&dir.join(KEY_FILE), &key)?;
        let mut peers: Vec<iroh::EndpointId> = replicas.iter().map(|r| r.id).collect();
        peers.push(leader.id);
        Ha::prepare_join(dir, &peers)?;
        info!(leader = %leader.id.fmt_short(), "joined the control plane; catching up");
        Self::start_on(config, Some(endpoint)).await
    }

    fn inner(&self) -> Arc<Inner> {
        self.shared
            .active()
            .expect("this control plane replica is not the leader")
    }

    /// Whether this replica runs the cluster now (always, without
    /// replicas).
    pub fn is_leader(&self) -> bool {
        self.shared.active().is_some()
    }

    /// The Raft state, when replication is on.
    pub fn ha_view(&self) -> Option<pumasi_proto::ha::HaView> {
        self.shared.ha().map(|h| h.view())
    }

    /// The replicas' addresses as the membership has them (1.19), this
    /// replica's included as written there.
    pub fn membership(&self) -> Vec<EndpointAddr> {
        self.shared
            .ha()
            .map(|h| {
                h.members()
                    .into_iter()
                    .filter_map(|(_, n)| n.addr)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// This replica's own endpoint id.
    pub fn endpoint_id(&self) -> iroh::EndpointId {
        self.shared.endpoint.id()
    }

    pub fn name(&self) -> String {
        self.inner().state().cluster_name.clone()
    }

    pub fn addr(&self) -> EndpointAddr {
        self.shared.addr()
    }

    pub fn admin_ticket(&self) -> AdminTicket {
        let (cluster, replicas) = self.shared.ticket_addrs();
        AdminTicket {
            cluster,
            secret: self.inner().admin_secret(),
            replicas,
        }
    }

    pub fn create_join_ticket(&self, ttl: Duration, uses: Option<u32>) -> Result<JoinTicket> {
        self.create_invite(ttl, uses, None)
    }

    /// A join ticket; with `invite`, for someone else's machine joining as
    /// a provider.
    pub fn create_invite(
        &self,
        ttl: Duration,
        uses: Option<u32>,
        invite: Option<Invite>,
    ) -> Result<JoinTicket> {
        let token = self.inner().state().create_token(ttl, uses, invite)?;
        let (cluster, replicas) = self.shared.ticket_addrs();
        Ok(JoinTicket {
            cluster,
            secret: token.secret,
            replicas,
        })
    }

    pub fn status(&self) -> ClusterStatus {
        self.inner().state().status()
    }

    /// Whether no upgrade is under way: no release download, and no node
    /// still waiting for, draining for or installing the rollout. Always
    /// true on a replica that does not lead.
    pub fn rollout_settled(&self) -> bool {
        self.shared.agents_settled()
    }

    /// Where uploaded release binaries are kept.
    pub fn release_store(&self) -> ReleaseStore {
        self.shared.releases.clone()
    }

    /// Sends a release to a node as is. For tests of forged releases.
    #[doc(hidden)]
    pub fn send_release_for_tests(&self, node: &str, release: SignedRelease) -> Result<()> {
        self.inner().state().send_release_for_tests(node, release)
    }

    /// Bytes the file store takes on disk.
    pub fn store_disk_bytes(&self) -> u64 {
        self.shared.files.disk_bytes()
    }

    /// Where `/metrics` is served, when it is.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.shared.active().and_then(|i| i.metrics_addr)
    }

    /// The Prometheus text `/metrics` serves.
    pub fn prometheus_text(&self) -> String {
        self.inner().state().prometheus()
    }

    /// The honeypots, scores and timings `pumasi honeypot` shows (1.20).
    pub fn verify_view(&self) -> pumasi_proto::verify::VerifyView {
        self.inner().state().verify_view()
    }

    /// Changes the honeypot policy, as `pumasi honeypot set` does.
    pub fn set_verify_policy(&self, patch: &pumasi_proto::verify::VerifyPolicyPatch) -> Result<()> {
        self.inner().state().set_verify_policy(patch)
    }

    /// Alerts sent to webhooks lately (for tests).
    pub fn recent_notices(&self) -> Vec<crate::monitor::Notice> {
        self.inner().state().recent_notices()
    }

    /// Stops at once without saving anything pending, like a crash or a
    /// power cut: writes not yet committed are lost. For tests.
    #[doc(hidden)]
    pub async fn crash(self) {
        let lead_task = self.shared.lead.lock().unwrap().take();
        if let Some(l) = lead_task {
            l.abort();
            let _ = l.await;
        }
        let active = self.shared.active.write().unwrap().take();
        if let Some(inner) = active {
            inner.stop();
        }
        let ha = self.shared.ha.write().unwrap().take();
        if let Some(ha) = ha {
            ha.shutdown().await;
        }
        self.shared.endpoint.close().await;
        let _ = self.router.shutdown().await;
        self.shared.files.store.shutdown().await.ok();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&self.shared) > 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn shutdown(self) -> Result<()> {
        let lead_task = self.shared.lead.lock().unwrap().take();
        if let Some(l) = lead_task {
            l.abort();
            let _ = l.await;
        }
        let active = self.shared.active.write().unwrap().take();
        if let Some(inner) = active {
            inner.stop();
            let tasks: Vec<_> = inner.tasks.lock().unwrap().drain(..).collect();
            for t in tasks {
                let _ = t.await;
            }
            // Pending metrics and events (with replicas, only if this is
            // still the leader: Raft takes them while it runs).
            {
                let mut st = inner.state();
                st.keep_open_steps();
                st.flush_monitor();
                st.save_links(true);
                st.save_sessions();
            }
            if let Some(ha) = self.shared.ha() {
                // Give the last writes a moment to commit.
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    ha.raft.ensure_linearizable(openraft::ReadPolicy::ReadIndex),
                )
                .await;
            }
            drop(inner);
        }
        let ha = self.shared.ha.write().unwrap().take();
        if let Some(ha) = ha {
            ha.shutdown().await;
        }
        self.router.shutdown().await.context("router shutdown")?;
        self.shared.files.store.shutdown().await.ok();
        // Tasks of ended sessions let go of the state as their connections
        // close; the database stays locked until the last one has.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&self.shared) > 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

/// Turns replication on for a running single control plane: Raft starts
/// with this replica alone, the state machine's writes go through it from
/// now on, and a snapshot covers everything from before.
async fn enable_ha(inner: &Arc<Inner>) -> Result<Arc<Ha>> {
    use openraft::async_runtime::WatchReceiver;
    let shared = &inner.shared;
    if let Some(ha) = shared.ha() {
        return Ok(ha);
    }
    let ha = Ha::start(
        &shared.config.data_dir,
        shared.endpoint.clone(),
        shared.addr(),
        shared.store.db().clone(),
        true,
    )
    .await?;
    // Wait until this replica leads its cluster of one.
    let mut m = ha.raft.metrics();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !ha.is_leader() {
            if m.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .context("timed out waiting for the first election")?;
    let (sink, rx) = crate::store::pipe();
    inner
        .tasks
        .lock()
        .unwrap()
        .push(tokio::spawn(ha.clone().replicate(rx)));
    {
        let mut st = inner.state();
        let store = st.store.with_sink(sink);
        st.store = store;
    }
    // Whatever was written before is in the database but in no log entry:
    // new replicas must start from a snapshot of it.
    ha.compact().await?;
    *shared.ha.write().unwrap() = Some(ha.clone());
    *shared.lead.lock().unwrap() = Some(tokio::spawn(lead(shared.clone(), ha.clone())));
    shared.write_admin_ticket(inner.admin_secret());
    Ok(ha)
}

/// Follows Raft on a replica: serves while this replica is the leader and
/// a majority answers it, stops serving otherwise; copies the file store
/// while following.
async fn lead(shared: Arc<Shared>, ha: Arc<Ha>) {
    use openraft::async_runtime::WatchReceiver;
    let mut metrics = ha.raft.metrics();
    let mut last_quorum = Instant::now();
    let mut last_check: Option<Instant> = None;
    let mut last_mirror: Option<Instant> = None;
    let mut replicas: Vec<EndpointAddr> = Vec::new();
    let mut last_versions: Option<Instant> = None;
    // This replica's address in the membership (1.19): looked at soon
    // after starting and then every half minute.
    let mut last_address: Option<Instant> = None;
    let announcing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut check = tokio::time::interval(Duration::from_millis(500));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let leader = ha.is_leader();
        let active = shared.active();
        if leader && last_check.is_none_or(|t| t.elapsed() >= Duration::from_millis(450)) {
            // A leader cut off from the majority must stop serving before
            // the others elect a new one: confirm it with a heartbeat
            // round to a majority.
            last_check = Some(Instant::now());
            let ok = tokio::time::timeout(
                Duration::from_secs(1),
                ha.raft.get_read_log_id(openraft::ReadPolicy::ReadIndex),
            )
            .await
            .is_ok_and(|r| r.is_ok());
            if ok {
                last_quorum = Instant::now();
            }
        } else if !leader {
            last_check = None;
        }
        if last_address.is_none_or(|t| t.elapsed() >= ha::ADDRESS_EVERY)
            && !announcing.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            last_address = Some(Instant::now());
            let (ha, announcing) = (ha.clone(), announcing.clone());
            tokio::spawn(async move {
                // Soon, before the leader's silence makes this replica
                // stand for election: retried every second for a while.
                for _ in 0..30 {
                    match ha.announce_address().await {
                        Ok(true) => {
                            info!("updated this replica's address in the membership");
                            break;
                        }
                        Ok(false) => break,
                        Err(e) => debug!("could not update this replica's address: {e:#}"),
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                announcing.store(false, std::sync::atomic::Ordering::Release);
            });
        }
        let serve = leader && last_quorum.elapsed() < ha::LEASE;
        let stepping_down = shared
            .stepping_down
            .load(std::sync::atomic::Ordering::Acquire);
        match (serve, active) {
            (true, None) if stepping_down => {}
            (true, None) => {
                // Everything committed must be applied before the state
                // machine loads.
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    ha.raft.ensure_linearizable(openraft::ReadPolicy::ReadIndex),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        // Replicating before the state loads: loading
                        // writes, and reads wait for those writes.
                        let (sink, rx) = crate::store::pipe();
                        let replicate = tokio::spawn(ha.clone().replicate(rx));
                        match start_services(&shared, shared.store.with_sink(sink)).await {
                            Ok(inner) => {
                                inner.tasks.lock().unwrap().push(replicate);
                                replicas.clear();
                                info!(
                                    term = ha.metrics().current_term,
                                    "this replica leads the control plane"
                                );
                            }
                            Err(e) => {
                                replicate.abort();
                                warn!("could not start the control plane: {e:#}")
                            }
                        }
                    }
                    Ok(Err(e)) => debug!("not ready to lead: {e}"),
                    Err(_) => debug!("not ready to lead: timed out"),
                }
            }
            (false, Some(inner)) => {
                *shared.active.write().unwrap() = None;
                inner.stop();
                warn!("this replica stopped leading the control plane");
            }
            (true, Some(inner)) => {
                let now = ha.replica_addrs();
                if now != replicas {
                    inner.state().send_replicas(&now);
                    shared.write_admin_ticket(inner.admin_secret());
                    replicas = now;
                }
                // What every replica runs, for their own upgrades (1.13).
                if last_versions.is_none_or(|t| t.elapsed() >= own_rollout::VERSIONS_EVERY) {
                    last_versions = Some(Instant::now());
                    let (shared, ha) = (shared.clone(), ha.clone());
                    tokio::spawn(async move { shared.poll_versions(&ha).await });
                }
            }
            (false, None) => {
                let due = last_mirror.is_none_or(|t| t.elapsed() >= shared.config.mirror_every);
                if due
                    && let Some(leader) = ha.leader_addr()
                    && leader.id != shared.endpoint.id()
                {
                    last_mirror = Some(Instant::now());
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        match ha::mirror::sync(&shared.endpoint, &shared.files, leader.clone())
                            .await
                        {
                            Ok(0) => {}
                            Ok(n) => info!(collections = n, "copied from the leader's file store"),
                            Err(e) => debug!("copying the leader's file store: {e:#}"),
                        }
                        match ha::mirror::sync_releases(&shared.endpoint, &shared.releases, leader)
                            .await
                        {
                            Ok(0) => {}
                            Ok(n) => info!(binaries = n, "copied the leader's release binaries"),
                            Err(e) => debug!("copying the leader's release binaries: {e:#}"),
                        }
                        // Keep a local admin ticket that works with any
                        // replica once the state has the admin secret.
                        if let Ok(Some(b)) = shared.store.get_meta(ADMIN_SECRET_META)
                            && let Ok(secret) = <Secret>::try_from(b)
                        {
                            shared.write_admin_ticket(secret);
                        }
                    });
                }
            }
        }
        tokio::select! {
            _ = metrics.changed() => {}
            _ = check.tick() => {}
        }
    }
}

/// Lists the file store's tags for followers.
#[derive(Clone)]
struct Tags(Arc<Shared>);

impl ha::AsyncTags for Tags {
    async fn list(&self) -> Result<Vec<(String, BlobHash)>> {
        self.0.files.tags().await
    }

    async fn mirror(&self, leader: EndpointAddr) -> Result<usize> {
        let shared = &self.0;
        let n = ha::mirror::sync(&shared.endpoint, &shared.files, leader.clone()).await?;
        if let Err(e) = ha::mirror::sync_releases(&shared.endpoint, &shared.releases, leader).await
        {
            debug!("copying the leader's release binaries: {e:#}");
        }
        Ok(n)
    }

    fn releases(&self) -> Result<Vec<([u8; 32], u64)>> {
        let inner = self.0.active().context("not leading")?;
        let files = inner.state().rollout_files();
        Ok(files
            .into_iter()
            .filter(|(sha, size)| self.0.releases.has(sha, *size))
            .collect())
    }

    fn release_chunk(&self, sha256: &[u8; 32], offset: u64) -> Result<Vec<u8>> {
        self.0.releases.read(sha256, offset, 4 << 20)
    }

    fn version(&self) -> pumasi_proto::release::ReplicaVersion {
        self.0.own_version()
    }

    fn turn(&self, peer: iroh::EndpointId, version: &str) -> Result<(), String> {
        self.0.grant_turn(peer, version)
    }
}

#[derive(Clone)]
struct RaftHandler(Arc<Shared>);

impl std::fmt::Debug for RaftHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RaftHandler")
    }
}

impl ProtocolHandler for RaftHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(ha) = self.0.ha() else {
            conn.close(1u32.into(), b"replication is off");
            return Ok(());
        };
        let key = self.0.key.to_bytes();
        if let Err(e) = ha.serve(conn, key, Tags(self.0.clone())).await {
            debug!("raft connection ended: {e:#}");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AgentHandler(Arc<Shared>);

impl std::fmt::Debug for AgentHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentHandler")
    }
}

impl ProtocolHandler for AgentHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if let Err(e) = agent_session(self.0.clone(), conn).await {
            debug!("agent session ended: {e:#}");
        }
        Ok(())
    }
}

async fn agent_session(shared: Arc<Shared>, conn: Connection) -> Result<()> {
    let node_id = conn.remote_id().to_string();
    let (mut send, mut recv) = conn.accept_bi().await?;
    let Some(frame) = read_frame(&mut recv).await? else {
        return Ok(());
    };
    let hello = AgentHello::decode(&frame).context("decode hello")?;
    // What the agent knows beyond its protocol version (agents from 1.5
    // say so after the hello; the tail is only looked for when the hello
    // itself decodes as this protocol's).
    let minor = postcard::take_from_bytes::<AgentHello>(&frame)
        .ok()
        .and_then(|(_, rest)| postcard::from_bytes::<pumasi_proto::msg::HelloTail>(rest).ok())
        .map_or(0, |t| t.minor);
    let Some(inner) = shared.active() else {
        // A replica that is not the leader: say where it is to agents that
        // understand, close on older ones (they retry).
        if hello.protocol_version >= HA_PROTOCOL {
            let (_, replicas) = shared.ticket_addrs();
            write_msg(
                &mut send,
                &HelloReply::NotLeader {
                    leader: shared.leader_hint(),
                    replicas,
                },
            )
            .await?;
            send.finish()?;
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        } else {
            conn.close(2u32.into(), b"not the leader");
        }
        return Ok(());
    };
    let mut stopped = inner.stopped.subscribe();
    if *stopped.borrow() {
        return Ok(());
    }

    let speaks = inner.shared.config.protocol;
    let verdict: Result<(Role, String)> = if hello.protocol_version > speaks {
        Err(anyhow::anyhow!(
            "protocol version {} not supported (cluster speaks {speaks}); upgrade the control plane first",
            hello.protocol_version
        ))
    } else if hello.protocol_version < MIN_AGENT_PROTOCOL {
        Err(anyhow::anyhow!(
            "protocol version {} not supported (cluster speaks {MIN_AGENT_PROTOCOL} to {speaks}); upgrade the agent",
            hello.protocol_version
        ))
    } else {
        inner
            .state()
            .authorize(&node_id, &hello.node, hello.join_secret.as_ref())
    };
    let (role, account) = match verdict {
        Ok(v) => v,
        Err(e) => {
            warn!(node = %node_id, "rejected node: {e:#}");
            write_msg(
                &mut send,
                &HelloReply::Rejected {
                    reason: format!("{e:#}"),
                },
            )
            .await?;
            send.finish()?;
            // Give the reply a moment to flush before the connection drops.
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            return Ok(());
        }
    };

    let cluster_name = inner.state().cluster_name.clone();
    pumasi_proto::wire::write_msg_tail(
        &mut send,
        &HelloReply::Welcome {
            cluster_name,
            heartbeat_ms: inner.config.heartbeat.as_millis() as u64,
            role,
            account: account.clone(),
        },
        Some(&pumasi_proto::msg::WelcomeTail {
            minor: pumasi_proto::PROTOCOL_MINOR,
        }),
    )
    .await?;

    let (tx, mut rx) = mpsc::unbounded_channel::<ToAgent>();
    if hello.protocol_version >= HA_PROTOCOL {
        let (_, replicas) = inner.ticket_addrs();
        if !replicas.is_empty() {
            let _ = tx.send(ToAgent::Replicas(replicas));
        }
    }
    let (kill_tx, mut kill_rx) = oneshot::channel();
    let generation = inner.state().on_connect(
        &node_id,
        hello.protocol_version,
        hello.node.clone(),
        hello.upgrade.clone(),
        hello.availability.clone(),
        tx,
        kill_tx,
    );
    inner.state().on_minor(&node_id, generation, minor);
    // Release downloads come on their own streams of this connection.
    let fetcher = tokio::spawn(serve_fetches(inner.clone(), conn.clone(), node_id.clone()));
    info!(node = %node_id, name = %hello.node.name, slots = hello.node.slots, %role, %account, "node online");

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Err(e) = write_msg(&mut send, &msg).await {
                debug!("write to agent failed: {e:#}");
                break;
            }
        }
    });
    // What followed the last message in its frame.
    let mut tail: Option<ReportTail> = None;

    let result: Result<()> = loop {
        tokio::select! {
            msg = read_msg_tail::<_, FromAgent, ReportTail>(&mut recv) => match split_tail(msg, &mut tail) {
                Ok(Some(FromAgent::Heartbeat { .. })) => {
                    let (rtt, relayed) = path_rtt(&conn);
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_rtt(&node_id, generation, rtt, relayed);
                }
                Ok(Some(FromAgent::Perf(p))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    if let Err(e) = st.on_perf(&node_id, generation, *p) {
                        warn!(node = %node_id, "rejected performance profile: {e:#}");
                    }
                }
                Ok(Some(FromAgent::BenchResult { nonce, result })) => {
                    let taken = {
                        let mut st = inner.state();
                        st.on_heartbeat(&node_id, generation);
                        st.take_challenge(&node_id, generation, nonce)
                    };
                    if let Some((challenge, took)) = taken {
                        // Recompute the answer off the state lock: it takes
                        // about as long as the node's run.
                        let inner = inner.clone();
                        let node_id = node_id.clone();
                        tokio::spawn(async move {
                            let b = challenge.bench;
                            let expect = tokio::task::spawn_blocking(move || {
                                kernel_native(b.seed, b.iters)
                            })
                            .await;
                            if let Ok(expect) = expect {
                                inner.state().apply_challenge(
                                    &node_id,
                                    &challenge,
                                    took,
                                    expect == result,
                                );
                            }
                        });
                    }
                }
                Ok(Some(FromAgent::ChallengeResult { nonce, result })) => {
                    let answered = {
                        let mut st = inner.state();
                        st.on_heartbeat(&node_id, generation);
                        st.on_challenge_result(&node_id, generation, nonce, result)
                    };
                    // Checked off the state lock: the control plane makes
                    // the data again (1.20).
                    match answered {
                        crate::verify::Answered::Nothing => {}
                        crate::verify::Answered::Disk(d) => {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                let d2 = d.clone();
                                if let Ok(ok) = tokio::task::spawn_blocking(move || d2.check()).await {
                                    inner.state().apply_disk_check(&d, ok);
                                }
                            });
                        }
                        crate::verify::Answered::Memory(m) => {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                let m2 = m.clone();
                                if let Ok(ok) = tokio::task::spawn_blocking(move || m2.check()).await {
                                    inner.state().apply_memory_check(&m, ok);
                                }
                            });
                        }
                    }
                }
                Ok(Some(FromAgent::Done(report))) => {
                    // In a statement of its own: as the `match`'s operand
                    // the lock would be held through the arms, and the
                    // second one takes it again.
                    let open = inner.state().open_info(&report.task);
                    match open {
                        Some(info) => {
                            let inner = inner.clone();
                            let node_id = node_id.clone();
                            tokio::spawn(async move {
                                open_confidential(&inner, &node_id, generation, *report, None, info)
                                    .await;
                            });
                        }
                        None => {
                            let mut st = inner.state();
                            st.on_heartbeat(&node_id, generation);
                            st.on_report(&node_id, generation, *report);
                        }
                    }
                }
                Ok(Some(FromAgent::Report { report, stored })) => {
                    // What the node measured of the run (agents from 1.4).
                    if let Some(t) = tail.take() {
                        let mut st = inner.state();
                        st.note_timing(&node_id, generation, report.task, t.timing);
                        if let Some(net) = t.net {
                            st.note_net(&node_id, generation, report.task, net);
                        }
                        if let Some(u) = t.usage {
                            st.note_use(&node_id, generation, report.task, u);
                        }
                        if let Some(e) = t.energy {
                            st.note_energy(&node_id, generation, report.task, e);
                        }
                        if let Some(g) = t.gpu {
                            st.note_gpu(&node_id, generation, report.task, g);
                        }
                    }
                    // A stored output must be complete in the store and be
                    // what the report says before the result counts.
                    let verdict: Result<(), String> = match &stored {
                        None => Ok(()),
                        Some(s) if s.size > MAX_STORE_OUTPUT_BYTES => Err(format!(
                            "stored output of {} is over the {} limit",
                            format_size(s.size),
                            format_size(MAX_STORE_OUTPUT_BYTES)
                        )),
                        Some(s) => match inner.files.stored(&s.root).await {
                            Ok(got) if got == *s => Ok(()),
                            Ok(got) => Err(format!(
                                "the stored output has {} files of {} bytes, not {} of {}",
                                got.files, got.size, s.files, s.size
                            )),
                            Err(e) => Err(format!("stored output: {e:#}")),
                        },
                    };
                    // A confidential run's result is opened (off the lock)
                    // before it counts.
                    let open = inner.state().open_info(&report.task);
                    match (verdict, open) {
                        (Ok(()), Some(info)) => {
                            let inner = inner.clone();
                            let node_id = node_id.clone();
                            tokio::spawn(async move {
                                open_confidential(&inner, &node_id, generation, *report, stored, info)
                                    .await;
                            });
                        }
                        (verdict, _) => {
                            let mut st = inner.state();
                            st.on_heartbeat(&node_id, generation);
                            match verdict {
                                Ok(()) => st.on_report_stored(&node_id, generation, *report, stored),
                                Err(why) => {
                                    st.on_report_rejected(&node_id, generation, report.task, &why)
                                }
                            }
                        }
                    }
                }
                Ok(Some(FromAgent::Stopped { task, checkpoint, error })) => {
                    // A checkpoint counts only when it is complete in the
                    // store, like a stored output.
                    let (checkpoint, error) = match checkpoint {
                        None => (None, error),
                        Some(c) if c.size > MAX_STORE_OUTPUT_BYTES => (
                            None,
                            Some(format!(
                                "the checkpoint of {} is over the {} limit",
                                format_size(c.size),
                                format_size(MAX_STORE_OUTPUT_BYTES)
                            )),
                        ),
                        Some(c) => match inner.files.stored(&c.root).await {
                            Ok(got) if got == c => (Some(c), error),
                            Ok(got) => (
                                None,
                                Some(format!(
                                    "the checkpoint has {} files of {} bytes, not {} of {}",
                                    got.files, got.size, c.files, c.size
                                )),
                            ),
                            Err(e) => (None, Some(format!("checkpoint: {e:#}"))),
                        },
                    };
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_stopped(&node_id, generation, task, checkpoint, error);
                }
                Ok(Some(FromAgent::Checkpointed { task, checkpoint })) => {
                    // Like a stopping run's: only when complete in the store.
                    let ok = checkpoint.size <= MAX_STORE_OUTPUT_BYTES
                        && matches!(inner.files.stored(&checkpoint.root).await, Ok(got) if got == checkpoint);
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    if ok {
                        st.on_checkpointed(&node_id, generation, task, checkpoint);
                    } else {
                        warn!(node = %node_id, task = %task, "periodic checkpoint not complete in the store; kept the last one");
                    }
                }
                Ok(Some(FromAgent::Held { roots, failed, scrub })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_held(&node_id, generation, roots, failed, scrub);
                }
                Ok(Some(FromAgent::StoreState { addr, full, added, removed })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_store_state(&node_id, generation, addr, full, added, removed);
                }
                Ok(Some(FromAgent::UpgradeFailed { sha256, reason })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_upgrade_failed(&node_id, generation, sha256, reason);
                }
                Ok(Some(FromAgent::Devices(d))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    if let Err(e) = st.on_devices(&node_id, generation, *d) {
                        warn!(node = %node_id, "rejected device profile: {e:#}");
                    }
                }
                Ok(Some(FromAgent::WebGpu(w))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    if let Err(e) = st.on_webgpu(&node_id, generation, *w) {
                        warn!(node = %node_id, "rejected WebGPU profile: {e:#}");
                    }
                }
                Ok(Some(FromAgent::WebGpuExtra(e))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    if let Err(e) = st.on_webgpu_extra(&node_id, generation, *e) {
                        warn!(node = %node_id, "rejected WebGPU extra: {e:#}");
                    }
                }
                Ok(Some(FromAgent::GpuResult { nonce, solutions })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_gpu_result(&node_id, generation, nonce, solutions);
                }
                Ok(Some(FromAgent::Availability(a))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_availability(&node_id, generation, a);
                }
                Ok(Some(FromAgent::Metrics(m))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_metrics(&node_id, generation, *m);
                }
                Ok(Some(FromAgent::MetricsExtra(x))) => {
                    let mut st = inner.state();
                    st.on_metrics_extra(&node_id, generation, *x);
                }
                Ok(Some(FromAgent::Fans(f))) => {
                    let mut st = inner.state();
                    st.on_fans(&node_id, generation, f);
                }
                Ok(Some(FromAgent::GpuHealth(events))) => {
                    let mut st = inner.state();
                    let cordoned = st.gpu_health.cordons.len();
                    st.on_gpu_health(&node_id, generation, events);
                    if st.gpu_health.cordons.len() != cordoned {
                        st.schedule();
                    }
                }
                Ok(Some(FromAgent::GpuSharing(x))) => {
                    let mut st = inner.state();
                    st.on_gpu_sharing(&node_id, generation, *x);
                }
                Ok(Some(FromAgent::Logs { task, stdout, stderr })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_logs(&node_id, generation, task, stdout, stderr);
                }
                Ok(Some(FromAgent::Executors(r))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_executors(&node_id, generation, *r);
                }
                Ok(Some(FromAgent::DockerNet(r))) => {
                    inner.state().on_docker_net(&node_id, generation, r);
                }
                Ok(Some(FromAgent::Image { task, image, digest })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_image(&node_id, generation, task, image, digest);
                }
                Ok(Some(FromAgent::Power(r))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_power(&node_id, generation, *r);
                }
                Ok(Some(FromAgent::Sleeping)) => {
                    inner.state().on_sleeping(&node_id, generation);
                }
                Ok(Some(FromAgent::Probe(r))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_probe(&node_id, generation, *r);
                }
                Ok(Some(FromAgent::Settings { report, error })) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_settings(&node_id, generation, *report, error);
                }
                Ok(Some(FromAgent::Tee(r))) => {
                    let mut st = inner.state();
                    st.on_heartbeat(&node_id, generation);
                    st.on_tee(&node_id, generation, *r);
                }
                Ok(Some(FromAgent::Attest { task, evidence })) => {
                    let begun = {
                        let mut st = inner.state();
                        st.on_heartbeat(&node_id, generation);
                        st.begin_attest(&node_id, generation, task, &evidence)
                    };
                    // The checks may fetch from AMD or Intel: off the lock.
                    let inner = inner.clone();
                    let node_id = node_id.clone();
                    tokio::spawn(async move {
                        let reply = match begun {
                            Err(why) => {
                                warn!(node = %node_id, task = %task, "keys refused: {why}");
                                Err(why)
                            }
                            Ok((expected, verifier)) => {
                                let checked = verifier.check(&evidence, &expected).await;
                                inner.state().finish_attest(&node_id, task, &evidence, checked)
                            }
                        };
                        let tx = inner.state().nodes.get(&node_id).and_then(|n| n.tx.clone());
                        if let Some(tx) = tx {
                            let _ = tx.send(ToAgent::Keys { task, reply });
                        }
                    });
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            },
            _ = &mut kill_rx => break Ok(()),
            _ = stopped.changed() => break Ok(()),
        }
    };

    inner.state().on_disconnect(&node_id, generation);
    info!(node = %node_id, "node offline");
    writer.abort();
    fetcher.abort();
    conn.close(0u32.into(), b"session ended");
    // Wait until the fetcher has let go of the state, so a shutdown that
    // waits for sessions really releases the database.
    let _ = fetcher.await;
    result
}

/// Alerts for a client that may be older than 1.22: webhooks in the
/// formats 1.22 added show as JSON.
/// The view with the formats past the first `known` shown as JSON.
fn formats_known(
    mut v: pumasi_proto::monitor::AlertsView,
    known: u8,
) -> pumasi_proto::monitor::AlertsView {
    for w in &mut v.webhooks {
        w.format = w.format.shown_to(known);
    }
    v
}

fn old_formats(mut v: pumasi_proto::monitor::AlertsView) -> pumasi_proto::monitor::AlertsView {
    for w in &mut v.webhooks {
        if w.format.is_new() {
            w.format = pumasi_proto::monitor::WebhookFormat::Json;
        }
    }
    v
}

/// Takes the tail off a message read with `read_msg_tail`, so the agent loop
/// matches on the message alone. `tail` holds what came with this message, or
/// nothing: a tail never outlives the message it followed.
fn split_tail(
    msg: Result<Option<(FromAgent, Option<ReportTail>)>>,
    tail: &mut Option<ReportTail>,
) -> Result<Option<FromAgent>> {
    *tail = None;
    Ok(msg?.map(|(msg, t)| {
        *tail = t;
        msg
    }))
}

/// Round-trip time of the connection's selected path, and whether that
/// path goes through a relay.
fn path_rtt(conn: &Connection) -> (Option<Duration>, bool) {
    let paths = conn.paths();
    paths
        .iter()
        .find(|p| p.is_selected())
        .map(|p| (Some(p.rtt()), p.is_relay()))
        .unwrap_or((None, false))
}

/// Serves chunks of release binaries to an agent: one [`FetchRequest`] and
/// one [`FetchReply`] per stream.
async fn serve_fetches(inner: Arc<Inner>, conn: Connection, node_id: String) {
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        let inner = inner.clone();
        let node_id = node_id.clone();
        tokio::spawn(async move {
            let res: Result<()> = async {
                let Some(req) = read_msg::<_, FetchRequest>(&mut recv).await? else {
                    return Ok(());
                };
                let reply = if !inner.state().may_fetch(&node_id, &req.sha256) {
                    FetchReply::Error("not a binary of the current rollout".into())
                } else {
                    let store = inner.releases.clone();
                    let len = req.len.min(RELEASE_CHUNK);
                    match tokio::task::spawn_blocking(move || {
                        store.read(&req.sha256, req.offset, len)
                    })
                    .await?
                    {
                        Ok(bytes) => FetchReply::Data(bytes),
                        Err(e) => FetchReply::Error(format!("{e:#}")),
                    }
                };
                write_msg(&mut send, &reply).await?;
                send.finish()?;
                Ok(())
            }
            .await;
            if let Err(e) = res {
                debug!("release fetch failed: {e:#}");
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Admin protocol
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AdminHandler(Arc<Shared>);

impl std::fmt::Debug for AdminHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdminHandler")
    }
}

impl ProtocolHandler for AdminHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        // Who is calling, for the audit log.
        let peer = conn.remote_id().fmt_short().to_string();
        loop {
            let (mut send, mut recv) = match conn.accept_bi().await {
                Ok(s) => s,
                Err(_) => return Ok(()),
            };
            let shared = self.0.clone();
            let peer = peer.clone();
            tokio::spawn(async move {
                let res: Result<()> = async {
                    let Some(req) = read_msg::<_, AdminRequest>(&mut recv).await? else {
                        return Ok(());
                    };
                    let Some(inner) = shared.active() else {
                        // A read a follower may answer, from what the
                        // leader handed it a moment ago (1.12).
                        if let AdminOp::FollowerRead(op) = &req.op
                            && op.follower_may_answer()
                            && let Some(ha) = shared.ha()
                            && let Some(reads) = ha.fresh_reads()
                            && let Some(resp) = follower_answer(
                                &shared.store,
                                &req.secret,
                                op,
                                &reads,
                                ha.in_step(),
                            )
                        {
                            write_msg(&mut send, &resp).await?;
                            send.finish()?;
                            return Ok(());
                        }
                        // Nothing done: the client asks the leader instead.
                        write_msg(
                            &mut send,
                            &AdminResponse::NotLeader {
                                leader: shared.leader_hint(),
                            },
                        )
                        .await?;
                        send.finish()?;
                        return Ok(());
                    };
                    let resp = if req.op.is_scim() {
                        let dashboard = inner.is_admin(&req.secret);
                        handle_scim(&inner, req.op, &peer, dashboard)
                    } else if req.op.is_sign_in() {
                        // A dashboard signs people in with its admin
                        // ticket and limits each browser itself; anyone
                        // else is limited per peer (1.12).
                        let limited = if inner.is_admin(&req.secret) {
                            Ok(())
                        } else {
                            inner.limits.sign_in(&peer, &req.op)
                        };
                        match limited {
                            Ok(()) => handle_sign_in(&inner, req.op, &peer).await,
                            Err(wait) => AdminResponse::Error(format!(
                                "too many sign-in attempts from this machine; try again in {} s",
                                wait.as_secs().max(1)
                            )),
                        }
                    } else {
                        admin_call(&inner, &req.secret, req.op, &peer).await
                    };
                    write_msg(&mut send, &resp).await?;
                    send.finish()?;
                    Ok(())
                }
                .await;
                if let Err(e) = res {
                    debug!("admin request failed: {e:#}");
                }
            });
        }
    }
}

/// Runs one ticket-holding admin call: checks the ticket and its role,
/// runs the call, filters the reply, and writes the audit log.
async fn admin_call(inner: &Arc<Inner>, secret: &Secret, op: AdminOp, peer: &str) -> AdminResponse {
    // 1.9 carries placements, time zones and CPU quotas beside the old
    // calls; from here on they are the old calls with those filled in.
    let op = match op.joined() {
        // The leader answers a follower read itself (1.12).
        AdminOp::FollowerRead(inner) if inner.follower_may_answer() => *inner,
        AdminOp::FollowerRead(_) => {
            return AdminResponse::Error("not a read a follower may answer".into());
        }
        op => op,
    };
    let admin = inner.admin_secret();
    let by_ticket = |st: &crate::state::State, secret: &Secret| {
        if secrets_eq(secret, &admin) {
            Some(Caller::Admin {
                name: "cluster admin".into(),
            })
        } else {
            st.access_caller(secret)
        }
    };
    // A dashboard session (1.7) acts as the ticket it signed in with, and
    // so does the credential of a checked S3 signature (1.8).
    let (caller, session, s3) = {
        let mut st = inner.state();
        match by_ticket(&st, secret) {
            Some(c) => (Some(c), None, false),
            None => match st.find_session(secret) {
                Some(found) => match by_ticket(&st, &found.parent) {
                    Some(c) => (Some(c), Some(found), false),
                    None => {
                        st.end_sessions(&[found.hash], "its ticket is gone");
                        (None, None, false)
                    }
                },
                None => match st.find_s3_token(secret) {
                    Some(parent) => (by_ticket(&st, &parent), None, true),
                    None => (None, None, false),
                },
            },
        }
    };
    let Some(caller) = caller else {
        return AdminResponse::Error(
            "invalid admin credentials (a wrong, expired or revoked ticket)".into(),
        );
    };
    let who = crate::audit::Actor::caller(&caller, peer);
    if matches!(
        op,
        AdminOp::StartSession { .. }
            | AdminOp::Sessions
            | AdminOp::RevokeSession { .. }
            | AdminOp::EndSession
    ) {
        return session_call(inner, secret, &caller, session, op, &who);
    }
    if matches!(
        op,
        AdminOp::S3KeyCreate { .. }
            | AdminOp::S3Keys
            | AdminOp::S3KeyRevoke { .. }
            | AdminOp::S3Auth { .. }
    ) {
        if s3 {
            return AdminResponse::Error("an S3 credential cannot manage S3 keys".into());
        }
        let parent = session.as_ref().map_or(*secret, |s| s.parent);
        return s3_key_call(inner, &parent, &caller, op, &who);
    }
    let admitted = {
        let st = inner.state();
        let refused = crate::audit::refused_action(&op);
        let target = crate::audit::describe(&op).map(|d| d.1).unwrap_or_default();
        access::admit(&st, &caller, op).map_err(|e| (e, refused, target))
    };
    let resp = match admitted {
        Err((e, action, target)) => {
            let msg = format!("{e:#}");
            inner.state().audit(&who, &action, target, &msg, false);
            AdminResponse::Error(msg)
        }
        Ok(AdminOp::MetricsWait {
            node,
            since_secs,
            after_unix,
            wait_secs,
        }) => metrics_wait(inner, node, since_secs, after_unix, wait_secs)
            .await
            .unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}"))),
        Ok(AdminOp::JobWait { id, wait_ms }) => job_wait(inner, id, wait_ms).await,
        Ok(AdminOp::LogsWait {
            job,
            index,
            attempt,
            stdout_from,
            stderr_from,
            wait_ms,
        }) => logs_wait(
            inner,
            (job, index, attempt, stdout_from, stderr_from),
            wait_ms,
        )
        .await
        .unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}"))),
        Ok(op) => {
            let described = crate::audit::describe(&op);
            let resp = match handle_store_admin(inner, &caller, op).await {
                Ok(r) => Ok(r),
                Err(op) => handle_release_admin(inner, op).await,
            };
            let resp = match resp {
                Ok(r) => r.unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}"))),
                Err(op) => handle_admin(inner, &caller, op),
            };
            if let Some((action, target, detail)) = described {
                match &resp {
                    AdminResponse::Error(e) => {
                        let detail = if detail.is_empty() {
                            e.clone()
                        } else {
                            format!("{detail}; {e}")
                        };
                        inner.state().audit(&who, action, target, detail, false)
                    }
                    _ => inner.state().audit(&who, action, target, detail, true),
                }
            }
            resp
        }
    };
    let shared = match (&caller, &resp) {
        (
            Caller::Submitter { account, .. },
            AdminResponse::Datasets(_) | AdminResponse::StoreSettings(_),
        ) => inner.state().datasets_shared_with(account),
        _ => Default::default(),
    };
    access::scope_shared(&caller, resp, &shared)
}

/// [`AdminOp::MetricsWait`] (1.15): the metrics once a sample newer than
/// `after_unix` came (or at once, or when the wait is over), so the
/// dashboard's charts follow the samples as the control plane gets them.
async fn metrics_wait(
    inner: &Arc<Inner>,
    node: Option<String>,
    since_secs: u64,
    after_unix: u64,
    wait_secs: u32,
) -> Result<AdminResponse> {
    let mut rx = inner.state().monitor.samples.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(wait_secs.min(30)));
    if after_unix > 0 {
        // A node that is not there is an error now rather than after the
        // wait.
        inner.state().metrics_view(node.as_deref(), 0)?;
        loop {
            if inner.state().latest_sample_unix(node.as_deref()) > after_unix {
                break;
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => break,
            }
        }
    }
    let st = inner.state();
    Ok(AdminResponse::MetricsPush(Box::new(
        pumasi_proto::monitor::MetricsPush {
            view: st.metrics_view(node.as_deref(), since_secs)?,
            extra: st.metrics_extra(node.as_deref()),
            fans: st.fans(node.as_deref()),
        },
    )))
}

/// Waits for `changes` to move (tasks written, live output) or for the
/// deadline or the end of the term; `false` when it is time to answer
/// with what there is. Changes that come close together wake it once.
async fn wait_change(
    changes: &mut watch::Receiver<u64>,
    stopped: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> bool {
    let woke = tokio::select! {
        r = tokio::time::timeout_at(deadline, changes.changed()) => matches!(r, Ok(Ok(()))),
        _ = stopped.changed() => false,
    };
    if woke {
        // Let the writes that come with this one land first.
        tokio::time::sleep(Duration::from_millis(5)).await;
        changes.borrow_and_update();
    }
    woke && !*stopped.borrow()
}

/// [`AdminOp::JobWait`] (1.19): the job once it has ended, or how it is
/// when the wait is over.
async fn job_wait(inner: &Arc<Inner>, id: JobId, wait_ms: u64) -> AdminResponse {
    let mut changes = inner.state().store.changes();
    let mut stopped = inner.stopped.subscribe();
    let wait = Duration::from_millis(wait_ms.min(pumasi_proto::msg::MAX_WAIT_MS));
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let ended = inner
            .state()
            .jobs
            .get(&id)
            .map(|j| State::summary(j).state.is_terminal());
        let Some(ended) = ended else {
            return AdminResponse::Error(format!("no job {id}"));
        };
        if ended || !wait_change(&mut changes, &mut stopped, deadline).await {
            let view = inner.state().job_view(id, false);
            return match view {
                Some(v) => AdminResponse::Job(Box::new(v)),
                None => AdminResponse::Error(format!("no job {id}")),
            };
        }
    }
}

/// [`AdminOp::LogsWait`] (1.19): the task's output from the offsets once
/// there is some, the run ended or moved on, or the wait is over.
async fn logs_wait(
    inner: &Arc<Inner>,
    (job, index, attempt, stdout_from, stderr_from): (JobId, u32, u32, u64, u64),
    wait_ms: u64,
) -> Result<AdminResponse> {
    let mut changes = inner.state().store.changes();
    let mut stopped = inner.stopped.subscribe();
    let wait = Duration::from_millis(wait_ms.min(pumasi_proto::msg::MAX_WAIT_MS));
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let chunk = inner
            .state()
            .logs(job, index, attempt, stdout_from, stderr_from)?;
        let news = !chunk.stdout.is_empty()
            || !chunk.stderr.is_empty()
            || chunk.done
            || chunk.attempt != attempt
            || !matches!(
                chunk.state,
                pumasi_proto::msg::TaskState::Pending
                    | pumasi_proto::msg::TaskState::Running { .. }
            );
        if news || !wait_change(&mut changes, &mut stopped, deadline).await {
            return Ok(AdminResponse::Logs(Box::new(chunk)));
        }
    }
}

/// The S3 key calls (1.8): any ticket makes keys that act as itself and
/// sees and revokes its own; an admin sees and revokes every one. Any
/// caller may have a signature checked: the signature is the proof.
fn s3_key_call(
    inner: &Arc<Inner>,
    parent: &Secret,
    caller: &Caller,
    op: AdminOp,
    who: &crate::audit::Actor,
) -> AdminResponse {
    let of = (!matches!(caller, Caller::Admin { .. })).then_some(parent);
    let admin = inner.admin_secret();
    let mut st = inner.state();
    let res: Result<AdminResponse> = match op {
        AdminOp::S3KeyCreate { label } => {
            st.create_s3_key(*parent, &label).map(|(secret, view)| {
                st.audit(
                    who,
                    "s3.key.create",
                    view.id.clone(),
                    view.label.clone(),
                    true,
                );
                AdminResponse::S3Key { secret, view }
            })
        }
        AdminOp::S3Keys => Ok(AdminResponse::S3Keys(st.list_s3_keys(of))),
        AdminOp::S3KeyRevoke { id } => match st.revoke_s3_key(&id, of) {
            Ok(v) => {
                st.audit(who, "s3.key.revoke", v.id.clone(), v.name.clone(), true);
                Ok(AdminResponse::S3Keys(st.list_s3_keys(of)))
            }
            Err(e) => {
                st.audit(who, "s3.key.revoke", id.clone(), format!("{e:#}"), false);
                Err(e)
            }
        },
        AdminOp::S3Auth {
            key,
            string_to_sign,
            signature,
            expires,
        } => st
            .s3_auth(&key, &string_to_sign, &signature, expires)
            .and_then(|(token, signing_key, parent)| {
                let c = if secrets_eq(&parent, &admin) {
                    Some(Caller::Admin {
                        name: "cluster admin".into(),
                    })
                } else {
                    st.access_caller(&parent)
                };
                let c = c.context("InvalidAccessKeyId: the key's ticket is gone")?;
                Ok(AdminResponse::S3Auth {
                    token,
                    signing_key,
                    name: c.name().to_string(),
                    role: c.role(),
                })
            }),
        _ => Err(anyhow::anyhow!("not an S3 key call")),
    };
    res.unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}")))
}

/// The session calls (1.7): any ticket starts sessions for itself and
/// sees and ends its own; an admin sees and ends every one.
fn session_call(
    inner: &Arc<Inner>,
    secret: &Secret,
    caller: &Caller,
    session: Option<crate::sessions::Found>,
    op: AdminOp,
    who: &crate::audit::Actor,
) -> AdminResponse {
    let parent = session.as_ref().map_or(*secret, |s| s.parent);
    let current = session.as_ref().map(|s| s.hash);
    let of = (!matches!(caller, Caller::Admin { .. })).then_some(&parent);
    let mut st = inner.state();
    let res: Result<AdminResponse> = match op {
        AdminOp::StartSession { label } => {
            if session.is_some() {
                Err(anyhow::anyhow!("a session cannot start another session"))
            } else {
                st.start_session(parent, &label).map(|(secret, view)| {
                    st.audit(
                        who,
                        "session.start",
                        view.id.clone(),
                        view.label.clone(),
                        true,
                    );
                    AdminResponse::Session { secret, view }
                })
            }
        }
        AdminOp::Sessions => Ok(AdminResponse::Sessions(
            st.list_sessions(of, current.as_ref()),
        )),
        AdminOp::RevokeSession { id } => match st.revoke_session(&id, of) {
            Ok(v) => {
                st.audit(
                    who,
                    "session.revoke",
                    v.id.clone(),
                    format!("{} ({})", v.name, v.label),
                    true,
                );
                Ok(AdminResponse::Sessions(
                    st.list_sessions(of, current.as_ref()),
                ))
            }
            Err(e) => {
                st.audit(who, "session.revoke", id.clone(), format!("{e:#}"), false);
                Err(e)
            }
        },
        AdminOp::EndSession => match current {
            Some(h) => {
                st.end_sessions(&[h], "signed out");
                st.audit(
                    who,
                    "session.end",
                    pumasi_proto::ui::session_id(&h),
                    String::new(),
                    true,
                );
                Ok(AdminResponse::Ok)
            }
            None => Err(anyhow::anyhow!("this call was not made with a session")),
        },
        _ => Err(anyhow::anyhow!("not a session call")),
    };
    res.unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}")))
}

/// How often the leader hands its followers what they answer reads with.
const PUSH_READS_EVERY: Duration = Duration::from_secs(2);

/// On the leader with replicas: sends the followers the status, the
/// newest events and the latest metrics every couple of seconds, so they
/// can answer those reads themselves (1.12).
async fn push_reads(inner: Arc<Inner>) {
    let mut conns = std::collections::HashMap::new();
    // When this leader saw each job end, so ended jobs stay readable on
    // followers for a while (1.19).
    let mut ended: std::collections::HashMap<JobId, Option<Instant>> = Default::default();
    let mut tick = tokio::time::interval(PUSH_READS_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(ha) = inner.ha() else { continue };
        if ha.members().len() < 2 {
            continue;
        }
        let cache = {
            let st = inner.state();
            let mut events = st.events(0, 0, pumasi_proto::ha::READ_CACHE_EVENTS as u32 + 1);
            let events_cut = events.len() > pumasi_proto::ha::READ_CACHE_EVENTS;
            if events_cut {
                events.remove(0);
            }
            let Ok(metrics) = st.metrics_view(None, 0) else {
                continue;
            };
            let cache = pumasi_proto::ha::ReadCache {
                at_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64),
                status: st.status_for(Some(pumasi_proto::msg::OWNER_ACCOUNT)),
                events,
                events_cut,
                metrics,
            };
            (cache, read_more(&st, &mut ended))
        };
        let (cache, more) = cache;
        ha.push_reads(cache, more, &mut conns).await;
    }
}

/// What followers answer the API's and the CLI's reads with beside the
/// [`pumasi_proto::ha::ReadCache`] (1.19): the jobs still going and those
/// that ended in the last ten minutes, each submitter account's capacity,
/// and the nodes' power states.
fn read_more(
    st: &State,
    ended: &mut std::collections::HashMap<JobId, Option<Instant>>,
) -> pumasi_proto::ha::ReadMore {
    use pumasi_proto::ha::{JobRead, READ_CAPACITY_ACCOUNTS, READ_JOBS_DONE_SECS, READ_JOBS_TASKS};
    let now = Instant::now();
    let keep = Duration::from_secs(READ_JOBS_DONE_SECS);
    let status = st.status_for(None);
    // `None`: seen going; `Some`: seen ending then. Jobs that had ended
    // before this leader saw them are left to the leader.
    ended.retain(|id, _| status.jobs.iter().any(|j| j.id == *id));
    for j in &status.jobs {
        if !j.state.is_terminal() {
            ended.insert(j.id, None);
        } else if let Some(at) = ended.get_mut(&j.id)
            && at.is_none()
        {
            *at = Some(now);
        }
    }
    let mut jobs = Vec::new();
    let mut tasks = 0usize;
    // Newest first, as the status lists them.
    for j in &status.jobs {
        if j.state.is_terminal()
            && !matches!(ended.get(&j.id), Some(Some(at)) if now.duration_since(*at) <= keep)
        {
            continue;
        }
        let Some(view) = st.job_view(j.id, false) else {
            continue;
        };
        tasks += view.tasks.len();
        if tasks > READ_JOBS_TASKS {
            break;
        }
        jobs.push(JobRead {
            details: st.task_details(j.id).unwrap_or_default(),
            executors: st.task_executors(j.id).unwrap_or_default(),
            view,
        });
    }
    let mut accounts: Vec<String> = st
        .list_access()
        .into_iter()
        .filter_map(|a| match a.role {
            pumasi_proto::manage::AccessRole::Submitter { account } => Some(account),
            _ => None,
        })
        .collect();
    accounts.sort();
    accounts.dedup();
    accounts.truncate(READ_CAPACITY_ACCOUNTS);
    pumasi_proto::ha::ReadMore {
        jobs,
        capacity: accounts
            .into_iter()
            .map(|a| {
                let c = st.capacity(&a);
                (a, c)
            })
            .collect(),
        power: st.node_power(),
    }
}

/// Who a secret is, read from this replica's copy of the state (a
/// follower has no state machine running): the admin ticket, a live
/// access ticket, or a dashboard session of either.
fn follower_caller(store: &Store, secret: &Secret) -> Option<Caller> {
    let admin: Option<Secret> = store
        .get_meta(ADMIN_SECRET_META)
        .ok()
        .flatten()
        .and_then(|b| b.try_into().ok());
    let by_ticket = |s: &Secret| -> Option<Caller> {
        if admin.as_ref().is_some_and(|a| secrets_eq(a, s)) {
            return Some(Caller::Admin {
                name: "cluster admin".into(),
            });
        }
        let r = store.access_record(s).ok().flatten()?;
        if !r.live(crate::state::now_unix()) {
            return None;
        }
        Some(match r.role {
            pumasi_proto::manage::AccessRole::Admin => Caller::Admin { name: r.name },
            pumasi_proto::manage::AccessRole::Viewer => Caller::Viewer { name: r.name },
            pumasi_proto::manage::AccessRole::Submitter { account } => Caller::Submitter {
                name: r.name,
                account,
            },
        })
    };
    if let Some(c) = by_ticket(secret) {
        return Some(c);
    }
    let session = store
        .ui_session(&pumasi_proto::ui::session_hash(secret))
        .ok()
        .flatten()?;
    let idle = crate::state::now_unix().saturating_sub(session.last_used_unix)
        >= pumasi_proto::ui::SESSION_IDLE_SECS;
    if idle {
        return None;
    }
    by_ticket(&session.parent)
}

/// A follower's answer to a [`AdminOp::FollowerRead`] from the leader's
/// cache; `None` sends the caller to the leader (a read the cache cannot
/// answer in full, a job it does not have, or one of another account).
/// `in_step`: this replica has applied (nearly) all the leader's log, so
/// its own copy of the state can answer metrics history (1.19).
fn follower_answer(
    store: &Store,
    secret: &Secret,
    op: &AdminOp,
    reads: &ha::Reads,
    in_step: bool,
) -> Option<AdminResponse> {
    let caller = follower_caller(store, secret)?;
    let resp = follower_read(store, &caller, op, reads, in_step)?;
    Some(access::scope(&caller, resp))
}

fn follower_read(
    store: &Store,
    caller: &Caller,
    op: &AdminOp,
    reads: &ha::Reads,
    in_step: bool,
) -> Option<AdminResponse> {
    let cache = &reads.cache;
    let account = match caller {
        Caller::Submitter { account, .. } => Some(account.as_str()),
        _ => None,
    };
    // A job the leader handed over, when the caller may read it.
    let job = |id: &JobId| {
        let j = reads
            .more
            .as_ref()?
            .jobs
            .iter()
            .find(|j| j.view.summary.id == *id)?;
        account
            .is_none_or(|a| j.view.summary.account == a)
            .then_some(j)
    };
    match op {
        AdminOp::Status => {
            let mut status = cache.status.clone();
            if let Some(a) = account {
                // Its own capacity, which a 1.18 leader does not send.
                let more = reads.more.as_ref()?;
                status.capacity = Some(more.capacity.iter().find(|(n, _)| n == a)?.1.clone());
            }
            return Some(AdminResponse::Status(status));
        }
        AdminOp::Job {
            id,
            with_output: false,
        } => return Some(AdminResponse::Job(Box::new(job(id)?.view.clone()))),
        AdminOp::TaskDetails { id } => {
            return Some(AdminResponse::TaskDetails(job(id)?.details.clone()));
        }
        AdminOp::TaskExecutors { id } => {
            return Some(AdminResponse::TaskExecutors(job(id)?.executors.clone()));
        }
        AdminOp::NodePower => {
            return Some(AdminResponse::NodePower(reads.more.as_ref()?.power.clone()));
        }
        AdminOp::Metrics { node, since_secs } if *since_secs > 0 => {
            if !in_step {
                return None;
            }
            let AdminResponse::Metrics(mut m) = follower_read(
                store,
                caller,
                &AdminOp::Metrics {
                    node: node.clone(),
                    since_secs: 0,
                },
                reads,
                in_step,
            )?
            else {
                return None;
            };
            crate::monitor::stored_series(store, &mut m.nodes, *since_secs).ok()?;
            return Some(AdminResponse::Metrics(m));
        }
        _ => {}
    }
    match op {
        AdminOp::Events {
            after,
            since_unix,
            limit,
        } => {
            let limit = (*limit).max(1) as usize;
            let all: Vec<&pumasi_proto::monitor::EventView> = cache
                .events
                .iter()
                .filter(|e| e.seq > *after && e.unix >= *since_unix)
                .collect();
            let first = cache.events.first().map_or(u64::MAX, |e| e.seq);
            if *after == 0 {
                // The newest: complete when the cache holds that many or
                // everything since `since_unix`.
                if all.len() < limit
                    && cache.events_cut
                    && cache.events.first().is_none_or(|e| e.unix >= *since_unix)
                {
                    return None;
                }
                let skip = all.len().saturating_sub(limit);
                Some(AdminResponse::Events(
                    all[skip..].iter().map(|e| (*e).clone()).collect(),
                ))
            } else {
                // From `after` on: only when nothing between is missing.
                if cache.events_cut && *after + 1 < first {
                    return None;
                }
                Some(AdminResponse::Events(
                    all.into_iter().take(limit).cloned().collect(),
                ))
            }
        }
        AdminOp::Metrics {
            node,
            since_secs: 0,
        } => {
            let mut m = cache.metrics.clone();
            if let Some(n) = node {
                let hits: Vec<usize> = (0..m.nodes.len())
                    .filter(|&i| m.nodes[i].id.starts_with(n.as_str()) || m.nodes[i].name == *n)
                    .collect();
                // Unknown or ambiguous: the leader says why.
                let [i] = hits.as_slice() else {
                    return None;
                };
                let one = m.nodes.swap_remove(*i);
                m.nodes = vec![one];
            }
            Some(AdminResponse::Metrics(Box::new(m)))
        }
        _ => None,
    }
}

/// A SCIM request (1.12): checked against the SCIM tokens, not tickets.
/// A wrong token costs the peer like a failed sign-in, unless the peer is
/// a dashboard with the admin secret: it counts wrong tokens per client
/// address itself, and charging its endpoint would let anyone shut the
/// identity provider out through it.
fn handle_scim(inner: &Arc<Inner>, op: AdminOp, peer: &str, dashboard: bool) -> AdminResponse {
    let AdminOp::Scim(req) = op else {
        return AdminResponse::Error("not a SCIM call".into());
    };
    let res = inner.state().scim_request(&req, peer);
    match res {
        Ok(r) => AdminResponse::Scim(Box::new(r)),
        Err(r) if dashboard => AdminResponse::Scim(Box::new(r)),
        Err(r) => match inner.limits.wrong_credential(peer) {
            Ok(()) => AdminResponse::Scim(Box::new(r)),
            Err(wait) => AdminResponse::Error(format!(
                "too many wrong SCIM tokens from this machine; try again in {} s",
                wait.as_secs().max(1)
            )),
        },
    }
}

/// Sign-in calls (phase 17), which need no ticket: the control plane
/// checks the identity provider's or directory's answer instead.
async fn handle_sign_in(inner: &Arc<Inner>, op: AdminOp, peer: &str) -> AdminResponse {
    let res: Result<AdminResponse> = async {
        let config = inner.state().sso_config();
        let oidc = || {
            config
                .oidc
                .clone()
                .context("this cluster has no OpenID Connect sign-in (pumasi sso oidc)")
        };
        match op {
            // No network here: the sign-in page asks on every visit.
            AdminOp::SsoInfo => Ok(AdminResponse::SsoInfo(inner.state().sso_info())),
            AdminOp::SsoStart { redirect_uri } => {
                let (url, state) = inner.sso.start(&oidc()?, &redirect_uri).await?;
                Ok(AdminResponse::SsoRedirect { url, state })
            }
            AdminOp::SsoFinish { state, code } => {
                let o = oidc()?;
                let who = inner.sso.finish(&o, &state, &code).await?;
                session_ticket(inner, &who, "sso", peer)
            }
            AdminOp::SsoDeviceStart => {
                let o = oidc()?;
                anyhow::ensure!(
                    config.device,
                    "sign-in from a terminal (the device flow) is off on this cluster; sign in through the dashboard, or ask an admin to turn it on (pumasi sso device on)"
                );
                Ok(AdminResponse::SsoDevice(Box::new(
                    inner.sso.device_start(&o).await?,
                )))
            }
            AdminOp::SsoDevicePoll { handle } => {
                match inner.sso.device_poll(&oidc()?, &handle).await? {
                    Ok(who) => session_ticket(inner, &who, "sso", peer),
                    Err(interval_secs) => Ok(AdminResponse::SsoPending { interval_secs }),
                }
            }
            AdminOp::LdapLogin { user, password } => {
                let l = config
                    .ldap
                    .clone()
                    .context("this cluster has no LDAP sign-in (pumasi sso ldap)")?;
                match inner.sso.ldap_login(&l, &user, password.expose()).await {
                    Ok(who) => session_ticket(inner, &who, "ldap", peer),
                    Err((e, known)) => {
                        if let Some(name) = known {
                            inner
                                .state()
                                .sso_refused(&name, "ldap", peer, "wrong password");
                        }
                        Err(e)
                    }
                }
            }
            other => anyhow::bail!(
                "not a sign-in call: {}",
                crate::audit::refused_action(&other)
            ),
        }
    }
    .await;
    res.unwrap_or_else(|e| {
        debug!("sign-in failed: {e:#}");
        AdminResponse::Error(format!("{e:#}"))
    })
}

/// An access ticket for a checked identity.
fn session_ticket(
    inner: &Arc<Inner>,
    who: &pumasi_proto::sso::Identity,
    method: &str,
    peer: &str,
) -> Result<AdminResponse> {
    let r = inner.state().sso_session(who, method, peer)?;
    let (cluster, replicas) = inner.ticket_addrs();
    let ticket = AdminTicket {
        cluster,
        secret: r.secret,
        replicas,
    };
    Ok(AdminResponse::AccessTicket {
        ticket: ticket.to_string(),
        view: r.view(),
    })
}

/// Opens a confidential run's sealed result and hands both the report as
/// sent (for its receipt) and the opened one to the state. A sealed output
/// that does not open is the node's doing: a strike, and the run again.
async fn open_confidential(
    inner: &Arc<Inner>,
    node_id: &str,
    generation: u64,
    report: TaskReport,
    stored: Option<StoredOutput>,
    info: Option<crate::confidential::OpenInfo>,
) {
    let task = report.task;
    let Some(info) = info else {
        inner.state().on_report_rejected(
            node_id,
            generation,
            task,
            "the run's key lease is gone (the control plane restarted)",
        );
        return;
    };
    let tag = if task.check {
        crate::files::chk_tag(task.job.0, task.index, task.attempt)
    } else {
        crate::files::out_tag(task.job.0, task.index)
    };
    let opened =
        crate::confidential::open_output(&inner.files, &info, &report, stored.as_ref(), &tag).await;
    let mut st = inner.state();
    st.on_heartbeat(node_id, generation);
    match opened {
        Ok(o) => st.on_report_opened(node_id, generation, report, stored, Some(o)),
        Err(e) => {
            let why = format!("{e:#}");
            warn!(node = %node_id, task = %task, "confidential result rejected: {why}");
            st.strike(node_id, &format!("confidential result: {why}"));
            st.on_report_rejected(node_id, generation, task, &why);
        }
    }
}

/// Runs the file store worker: tags, image pulls and output datasets, in
/// the order the state machine asked for them.
async fn store_worker(inner: Arc<Inner>, mut rx: mpsc::UnboundedReceiver<StoreCmd>) {
    while let Some(cmd) = rx.recv().await {
        let files = &inner.files;
        let res = match cmd {
            StoreCmd::Tag(name, root) => files.tag(&name, blobs::to_hash(&root)).await,
            StoreCmd::Untag(name) => files.untag(&name).await,
            StoreCmd::UntagPrefix(prefix) => files.untag_prefix(&prefix).await,
            StoreCmd::Reconcile(tags) => files.reconcile(&tags).await,
            StoreCmd::PrepareImage {
                job,
                arch,
                reference,
                seal,
            } => {
                let inner = inner.clone();
                tokio::spawn(async move {
                    let creds = inner.state().registry_credentials();
                    let owner = format!("{job}/{arch}");
                    let mut r = inner
                        .files
                        .pull_image(&reference, &arch, &owner, creds)
                        .await;
                    // A confidential job's image replaces the plain one
                    // under the same tag, sealed.
                    if let (Some(key), Ok(plain)) = (seal, &r) {
                        let tag = crate::files::img_tag(&owner, &plain.digest);
                        r = crate::confidential::seal_image(&inner.files, plain, &key, &tag)
                            .await
                            .context("seal the image");
                    }
                    inner.state().on_image_ready(job, &arch, r);
                });
                Ok(())
            }
            StoreCmd::SealInput(req) => {
                let inner = inner.clone();
                tokio::spawn(async move {
                    let (job, index) = (req.job, req.index);
                    // Under the job's input tags: dropped when it ends.
                    let tag = format!("{}sealed-{index}", crate::files::in_prefix(job.0));
                    let r = crate::confidential::seal_input(&inner.files, *req, &tag).await;
                    inner.state().on_input_sealed(job, index, r);
                });
                Ok(())
            }
            StoreCmd::FinishJob { job, parts } => {
                let inner = inner.clone();
                tokio::spawn(async move {
                    let r = inner.files.combine(&parts, &format!("job/{job}")).await;
                    inner.state().on_job_output(job, r);
                });
                Ok(())
            }
        };
        if let Err(e) = res {
            warn!("file store: {e:#}");
        }
    }
}

/// Waits until a new dataset version is on as many copies as it can have
/// now (1.8): control plane replicas asked to copy it, node replicas
/// reported complete, or [`ClusterConfig::replica_ack_timeout`].
async fn wait_copies(inner: &Arc<Inner>, v: &pumasi_proto::store::DatasetView) {
    let timeout = inner.config.replica_ack_timeout;
    let deadline = tokio::time::Instant::now() + timeout;
    // Followers copy what the leader's tags name: tag it now, not when the
    // store worker gets to it.
    if let Err(e) = inner
        .files
        .tag(
            &crate::files::ds_tag(&v.name, v.version),
            blobs::to_hash(&v.root),
        )
        .await
    {
        warn!("tag {}@{}: {e:#}", v.name, v.version);
    }
    let cps = match inner.ha() {
        Some(ha) if ha.is_leader() => {
            1 + ha
                .mirror_followers(timeout.min(Duration::from_secs(120)))
                .await as u8
        }
        _ => 1,
    };
    loop {
        let (have, can) = inner.state().copies_of(&v.root, cps);
        if have >= can {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!(
                dataset = %format!("{}@{}", v.name, v.version),
                copies = have,
                "acknowledging a write on fewer copies than it can have"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The leader's replica housekeeping (1.8): counts control plane replicas,
/// ends S3 keys of gone tickets, fetches dataset versions its store lacks
/// from node replicas, and scrubs its store every `scrub_every`.
async fn replica_worker(inner: Arc<Inner>) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_repair: Option<Instant> = None;
    let mut ticks: u64 = 0;
    // The first check a few seconds in, once nodes reconnected.
    let started = Instant::now();
    loop {
        tick.tick().await;
        ticks += 1;
        let cps = inner.ha().map_or(1, |h| h.members().len().clamp(1, 255)) as u8;
        inner.state().set_control_planes(cps);
        if ticks.is_multiple_of(5) {
            let admin = inner.admin_secret();
            inner.state().tick_s3_keys(&admin);
        }
        let due = match last_repair {
            None => started.elapsed() >= Duration::from_secs(3),
            Some(t) => t.elapsed() >= inner.config.repair_every,
        };
        if due {
            last_repair = Some(Instant::now());
            repair_leader(&inner).await;
        }
        let scrub_due = {
            let st = inner.state();
            let every = st.reps.scrub_every.as_secs();
            let last = st
                .reps
                .leader_scrub
                .map_or(st.monitor.started_unix, |s| s.0);
            crate::state::now_unix().saturating_sub(last) >= every
        };
        if scrub_due {
            scrub_leader(&inner).await;
        }
    }
}

/// Fetches the dataset versions the leader's store lacks from the nodes
/// that hold them.
async fn repair_leader(inner: &Arc<Inner>) {
    let sources = inner.state().repair_sources();
    let files = &inner.files;
    let mut missing = std::collections::HashSet::new();
    let mut fetched = Vec::new();
    for (root, addrs) in sources {
        let hash = blobs::to_hash(&root);
        match blobs::missing(files.api(), hash).await {
            Ok((_, true)) => continue,
            Ok((_, false)) => {}
            Err(e) => {
                debug!("check {}: {e:#}", hash.fmt_short());
                continue;
            }
        }
        let mut done = false;
        for addr in addrs {
            let from = addr.id;
            let got: Result<()> = async {
                let conn = tokio::time::timeout(
                    Duration::from_secs(15),
                    inner.endpoint.connect(addr, BLOBS_ALPN),
                )
                .await
                .context("timed out")??;
                let r = blobs::fetch(files.api(), conn.clone(), hash).await;
                conn.close(0u32.into(), b"done");
                r.map(|_| ())
            }
            .await;
            match got {
                Ok(()) => {}
                Err(e) => {
                    debug!(from = %from.fmt_short(), "fetch {} back: {e:#}", hash.fmt_short())
                }
            }
            if matches!(blobs::missing(files.api(), hash).await, Ok((_, true))) {
                done = true;
                fetched.push((root, from.to_string()));
                break;
            }
        }
        if !done {
            missing.insert(root);
        }
    }
    let mut st = inner.state();
    for (root, node) in fetched {
        let label = st
            .files
            .datasets
            .values()
            .filter(|d| d.root == root)
            .map(|d| format!("{}@{}", d.name, d.version))
            .collect::<Vec<_>>()
            .join(", ");
        let name = st.node_name(&node);
        st.event(
            pumasi_proto::monitor::EventLevel::Info,
            "store.repaired",
            Some(&node),
            None,
            pumasi_proto::text::Text::new("store.repaired", [label.clone(), name.clone()]),
        );
    }
    if !missing.is_empty() && st.reps.leader_missing.is_empty() {
        st.event(
            pumasi_proto::monitor::EventLevel::Critical,
            "store.missing",
            None,
            None,
            pumasi_proto::text::Text::new("store.missing", [missing.len()]),
        );
    }
    st.reps.leader_missing = missing;
}

/// Reads back every dataset version the leader has against its hashes.
async fn scrub_leader(inner: &Arc<Inner>) {
    let roots: Vec<BlobHash> = inner
        .state()
        .repair_sources()
        .into_iter()
        .map(|(r, _)| r)
        .collect();
    let files = &inner.files;
    let mut report = pumasi_proto::replica::ScrubReport::default();
    for root in roots {
        let hash = blobs::to_hash(&root);
        if !matches!(blobs::missing(files.api(), hash).await, Ok((_, true))) {
            continue;
        }
        match blobs::verify(files.api(), hash).await {
            Ok(b) => {
                report.checked += 1;
                report.bytes += b;
            }
            Err(e) => {
                warn!("scrub: {e:#}");
                report.checked += 1;
                report.bad.push(root);
            }
        }
    }
    inner.state().on_leader_scrub(report);
}

fn endpoint_id(bytes: &[u8; 32]) -> Result<iroh::EndpointId> {
    iroh::EndpointId::from_bytes(bytes).context("bad endpoint id")
}

/// File store admin calls, which wait on the store. Other calls come back
/// as `Err` for [`handle_admin`].
/// Calls about published releases (1.3), which wait on the release
/// site; the others come back as `Err`.
async fn handle_release_admin(
    inner: &Arc<Inner>,
    op: AdminOp,
) -> Result<Result<AdminResponse>, AdminOp> {
    let source = inner.config.release_source.clone();
    let view = |shared: &Shared| {
        AdminResponse::LatestRelease(Box::new(shared.latest.lock().unwrap().view(&source)))
    };
    Ok(match op {
        AdminOp::LatestRelease { check } => {
            let stale = {
                let l = inner.latest.lock().unwrap();
                l.checked_unix + 60 <= crate::state::now_unix()
            };
            if check && stale {
                let found = crate::latest::latest_tag(&source).await;
                let mut l = inner.latest.lock().unwrap();
                l.checked_unix = crate::state::now_unix();
                match found {
                    Ok(tag) => {
                        l.latest = Some(tag);
                        l.check_error = None;
                    }
                    Err(e) => l.check_error = Some(format!("{e:#}")),
                }
            }
            Ok(view(inner))
        }
        AdminOp::SetNodeSettings { node, settings } => {
            set_node_settings(inner, &node, *settings).await
        }
        AdminOp::CanaryUpgradeToLatest {
            version,
            force,
            canary,
        } => {
            // A selector that picks no node fails now, not after the
            // download.
            let checked = inner.state().new_canary((*canary).clone(), Vec::new());
            match checked {
                Ok(_) => start_latest(inner, version, force, Some(*canary)).map(|_| view(inner)),
                Err(e) => Err(e),
            }
        }
        AdminOp::UpgradeToLatest { version, force } => {
            start_latest(inner, version, force, None).map(|_| view(inner))
        }
        other => return Err(other),
    })
}

/// Starts downloading a published release in the background.
fn start_latest(
    inner: &Arc<Inner>,
    version: Option<String>,
    force: bool,
    canary: Option<pumasi_proto::release::CanarySpec>,
) -> Result<()> {
    let tag = version
        .as_deref()
        .map(crate::latest::check_tag)
        .transpose()?;
    {
        let mut l = inner.latest.lock().unwrap();
        if let pumasi_proto::release::FetchState::Running { version, .. } = &l.fetch {
            anyhow::bail!("already downloading {version}; wait for it to finish");
        }
        l.fetch = pumasi_proto::release::FetchState::Running {
            version: tag.clone().unwrap_or_else(|| "latest".into()),
            step: "looking up the release".into(),
            started_unix: crate::state::now_unix(),
        };
    }
    tokio::spawn(upgrade_to_latest(inner.shared.clone(), tag, force, canary));
    Ok(())
}

/// Sends a node new settings and waits for its agent's answer.
async fn set_node_settings(
    inner: &Arc<Inner>,
    node: &str,
    settings: pumasi_proto::ui::NodeSettings,
) -> Result<AdminResponse> {
    let (id, reply) = inner.state().request_settings(node, settings)?;
    match tokio::time::timeout(Duration::from_secs(20), reply).await {
        Ok(Ok(Ok(_))) => Ok(AdminResponse::NodeSettings(Box::new(
            inner.state().node_settings(&id)?,
        ))),
        Ok(Ok(Err(e))) => anyhow::bail!("the node did not change its settings: {e}"),
        Ok(Err(_)) => anyhow::bail!("the node went offline before it answered"),
        Err(_) => anyhow::bail!("the node did not answer within 20 seconds"),
    }
}

/// Downloads a published release and starts its rollout, recording how
/// far it got in `shared.latest`.
async fn upgrade_to_latest(
    shared: Arc<Shared>,
    tag: Option<String>,
    force: bool,
    canary: Option<pumasi_proto::release::CanarySpec>,
) {
    use pumasi_proto::release::{FetchState, Target, is_older, same_version};
    let source = shared.config.release_source.clone();
    let started = crate::state::now_unix();
    let set_step = |version: &str, step: String| {
        shared.latest.lock().unwrap().fetch = FetchState::Running {
            version: version.to_string(),
            step,
            started_unix: started,
        };
    };
    let tag_seen = Mutex::new(tag.clone());
    // The newest release must have a fresh signature (1.28); a release
    // named by hand may be an older one.
    let fresh_wanted = tag.is_none();
    let result: Result<(String, String)> = async {
        let tag = match tag {
            Some(t) => t,
            None => {
                let t = crate::latest::latest_tag(&source).await?;
                let mut l = shared.latest.lock().unwrap();
                l.latest = Some(t.clone());
                l.checked_unix = crate::state::now_unix();
                l.check_error = None;
                t
            }
        };
        *tag_seen.lock().unwrap() = Some(tag.clone());
        set_step(&tag, "finding the platforms that need it".into());
        let not_leader = || anyhow::anyhow!("this control plane replica stopped leading");
        let inner = shared.active().ok_or_else(not_leader)?;
        let (targets, current) = {
            let st = inner.state();
            let mut targets = std::collections::BTreeSet::new();
            let mut current = 0;
            for m in st.members.values() {
                let v = &m.info.agent_version;
                if same_version(v, &tag) || is_older(&tag, v) {
                    current += 1;
                } else {
                    targets.insert(Target::new(&m.info.os, &m.info.arch));
                }
            }
            // The control plane's own binary too: on a machine without a
            // member agent it installs that itself (`Cluster::own_upgrade`).
            if is_older(pumasi_proto::version(), &tag) {
                targets.insert(Target::host());
            }
            // And the other replicas' (1.13).
            targets.extend(shared.replica_targets_older_than(&tag));
            (targets, current)
        };
        if targets.is_empty() {
            return Ok((
                tag.clone(),
                format!("all {current} node(s) already run {tag} or newer; nothing to roll out"),
            ));
        }
        let progress = |step: String| set_step(&tag, step);
        let trust = crate::latest::Trust {
            keys: &shared.config.release_keys,
            fresh: fresh_wanted,
        };
        let (fetched, missing) = crate::latest::fetch_release(
            &source,
            &tag,
            &targets,
            &shared.releases,
            &trust,
            &progress,
        )
        .await?;
        let missing = missing
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::ensure!(
            !fetched.is_empty(),
            "release {tag} has no binary for {missing}"
        );
        set_step(&tag, "starting the rollout".into());
        let inner = shared.active().ok_or_else(not_leader)?;
        let files = fetched;
        let platforms = files
            .iter()
            .map(|f| f.target.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let mut summary = format!("rollout started for {platforms}");
        if !missing.is_empty() {
            summary.push_str(&format!(" (the release has no binary for {missing})"));
        }
        {
            let mut st = inner.state();
            st.start_rollout_with(files, force, canary, |f| {
                shared.releases.has(&f.sha256, f.size)
            })?;
            shared.releases.prune(&st.rollout_hashes());
            st.event(
                pumasi_proto::monitor::EventLevel::Info,
                "rollout.latest",
                None,
                None,
                pumasi_proto::text::Text::new("rollout.latest", [tag.clone(), summary.clone()]),
            );
        }
        Ok((tag, summary))
    }
    .await;
    let now = crate::state::now_unix();
    let fetch = match result {
        Ok((version, summary)) => {
            info!(%version, "{summary}");
            FetchState::Done {
                version,
                summary,
                finished_unix: now,
            }
        }
        Err(e) => {
            let reason = format!("{e:#}");
            warn!("upgrade to the published release failed: {reason}");
            let version = tag_seen.lock().unwrap().clone();
            if let Some(inner) = shared.active() {
                inner.state().event(
                    pumasi_proto::monitor::EventLevel::Warning,
                    "rollout.latest.failed",
                    None,
                    None,
                    match version.as_deref() {
                        Some(v) => pumasi_proto::text::Text::new(
                            "rollout.latest.failed",
                            [v.to_string(), reason.to_string()],
                        ),
                        None => pumasi_proto::text::Text::new(
                            "rollout.newest.failed",
                            [reason.to_string()],
                        ),
                    },
                );
            }
            FetchState::Failed {
                version,
                reason,
                finished_unix: now,
            }
        }
    };
    shared.latest.lock().unwrap().fetch = fetch;
}

async fn handle_store_admin(
    inner: &Arc<Inner>,
    caller: &Caller,
    op: AdminOp,
) -> Result<Result<AdminResponse>, AdminOp> {
    let files = &inner.files;
    Ok(match op {
        AdminOp::StoreSettings { name } => inner
            .state()
            .store_settings(name.as_deref())
            .map(|v| AdminResponse::StoreSettings(Box::new(v))),
        AdminOp::SetStoreSettings { name, patch } => {
            let mut st = inner.state();
            st.set_store_settings(name.as_deref(), &patch)
                .and_then(|()| st.store_settings(name.as_deref()))
                .map(|v| AdminResponse::StoreSettings(Box::new(v)))
        }
        AdminOp::StorePrune { name, dry_run } => inner
            .state()
            .prune_versions(name.as_deref(), dry_run, crate::state::now_unix())
            .map(AdminResponse::Datasets),
        AdminOp::SetImageCache(p) => {
            let set = inner.state().set_image_cache_policy(p);
            match set {
                Ok(()) => {
                    files.set_image_policy(p).await;
                    inner
                        .state()
                        .store_settings(None)
                        .map(|v| AdminResponse::StoreSettings(Box::new(v)))
                }
                Err(e) => Err(e),
            }
        }
        AdminOp::StoreUpload { uploader, root } => {
            async {
                let who = endpoint_id(&uploader)?;
                let hash = blobs::to_hash(&root);
                files.allow_upload(who, hash);
                let (missing, have) = blobs::missing(files.api(), hash).await?;
                Ok(AdminResponse::StoreMissing { missing, have })
            }
            .await
        }
        AdminOp::StoreCommit {
            root,
            name,
            account,
        } => {
            async {
                let stored = files.stored(&root).await?;
                let view = inner.state().commit_upload(stored, name, account)?;
                Ok(match view {
                    Some(v) => {
                        wait_copies(inner, &v).await;
                        AdminResponse::Datasets(vec![v])
                    }
                    None => AdminResponse::Ok,
                })
            }
            .await
        }
        AdminOp::S3Commit {
            name,
            base,
            root,
            account,
            meta,
        } => {
            async {
                let stored = files.stored(&root).await?;
                let v = inner
                    .state()
                    .s3_commit(stored, &name, base, account, meta)?;
                wait_copies(inner, &v).await;
                Ok(AdminResponse::Datasets(vec![v]))
            }
            .await
        }
        AdminOp::StoreFiles { name, version } => {
            async {
                let (d, s3) = {
                    let st = inner.state();
                    let d = st.dataset(&name, version)?.view();
                    (d, st.s3_meta_of(&name))
                };
                let entries = files.entries(&d.root).await?;
                let hashes: std::collections::HashMap<&str, BlobHash> = entries
                    .iter()
                    .map(|e| (e.name.as_str(), blobs::from_hash(e.hash)))
                    .collect();
                let s3 = s3
                    .into_iter()
                    .filter(|(p, m)| hashes.get(p.as_str()) == Some(&m.hash))
                    .collect();
                let files = entries
                    .iter()
                    .map(|e| pumasi_proto::replica::FileView {
                        path: e.name.clone(),
                        size: e.size,
                        hash: blobs::from_hash(e.hash),
                    })
                    .collect();
                Ok(AdminResponse::StoreFiles {
                    dataset: d,
                    files,
                    s3,
                })
            }
            .await
        }
        AdminOp::Replication { name } => inner
            .state()
            .replication_view(name.as_deref())
            .map(|v| AdminResponse::Replication(Box::new(v))),
        AdminOp::SetReplication { name, factor } => {
            let mut st = inner.state();
            st.set_replication(name.as_deref(), factor).and_then(|()| {
                st.replication_view(name.as_deref())
                    .map(|v| AdminResponse::Replication(Box::new(v)))
            })
        }
        AdminOp::Scrub { node } => {
            let asked = inner.state().scrub_now(node.as_deref());
            if node.is_none() {
                let inner = inner.clone();
                tokio::spawn(async move { scrub_leader(&inner).await });
            }
            asked.map(|_| AdminResponse::Ok)
        }
        AdminOp::StoreList { name } => Ok(AdminResponse::Datasets(
            inner.state().list_datasets(name.as_deref()),
        )),
        AdminOp::StoreRemove { name, version } => inner
            .state()
            .remove_datasets(&name, version)
            .map(AdminResponse::Datasets),
        AdminOp::StoreOpen { reader, target } => (|| {
            let who = endpoint_id(&reader)?;
            let (mut account, items) = inner.state().open_target(&target)?;
            // A dataset shared with the caller (1.26): its downloads are
            // the caller's, its storage stays the owner's.
            if let Caller::Submitter {
                account: reader, ..
            } = caller
            {
                account = reader.clone();
            }
            if let StoreTarget::Job { .. } = target {
                anyhow::ensure!(!items.is_empty(), "the job has no outputs in the store");
            }
            let roots: Vec<_> = items.iter().map(|i| blobs::to_hash(&i.root)).collect();
            files.allow_read(who, &account, &roots);
            Ok(AdminResponse::StoreItems(items))
        })(),
        AdminOp::StoreUsage => {
            let usage = inner.state().store_usage();
            let f = files.clone();
            let disk_bytes = tokio::task::spawn_blocking(move || f.disk_bytes())
                .await
                .unwrap_or(0);
            Ok(AdminResponse::StoreUsage { usage, disk_bytes })
        }
        AdminOp::StoreQuota { account, bytes } => inner
            .state()
            .set_quota(&account, bytes)
            .map(|()| AdminResponse::Ok),
        AdminOp::SecretSet { name, value } => inner
            .state()
            .set_secret(&name, &value)
            .map(|()| AdminResponse::Ok),
        AdminOp::SecretList => Ok(AdminResponse::Secrets(inner.state().secrets())),
        AdminOp::SecretRemove { name } => inner
            .state()
            .remove_secret(&name)
            .map(|()| AdminResponse::Ok),
        AdminOp::GetStoragePolicy => {
            let (policy, class) = inner.state().storage_policy();
            Ok(AdminResponse::StoragePolicy { policy, class })
        }
        AdminOp::SetStoragePolicy(p) => {
            let mut st = inner.state();
            st.set_storage_policy(p).map(|()| {
                let (policy, class) = st.storage_policy();
                AdminResponse::StoragePolicy { policy, class }
            })
        }
        AdminOp::TestWebhook { name } => {
            async {
                let (tx, rx) = oneshot::channel();
                let sent = inner.state().test_delivery(&name, Some(tx))?;
                crate::prometheus::deliver(inner.clone(), sent);
                match rx.await {
                    Ok(Ok(())) => Ok(AdminResponse::Ok),
                    Ok(Err(e)) => Err(anyhow::anyhow!("webhook {name}: {e}")),
                    Err(_) => Err(anyhow::anyhow!("webhook {name}: no answer")),
                }
            }
            .await
        }
        AdminOp::ControlPlanes => Ok(AdminResponse::ControlPlanes(inner.shared.control_planes())),
        AdminOp::ReleaseChunk { sha256, offset } => {
            let known = inner
                .state()
                .rollout_files()
                .iter()
                .any(|(s, _)| *s == sha256);
            if known {
                inner
                    .shared
                    .releases
                    .read(&sha256, offset, 4 << 20)
                    .map(AdminResponse::ReleaseChunk)
            } else {
                Err(anyhow::anyhow!(
                    "no binary with that SHA-256 in the current rollout"
                ))
            }
        }
        AdminOp::HaStatus => Ok(AdminResponse::Ha(Box::new(match inner.ha() {
            Some(ha) => ha.view(),
            None => pumasi_proto::ha::HaView {
                enabled: false,
                leader: inner.endpoint.id().to_string(),
                replicas: vec![pumasi_proto::ha::ReplicaView {
                    id: inner.endpoint.id().to_string(),
                    voter: true,
                    leader: true,
                    matched: None,
                    last_seen_ms: Some(0),
                }],
                ..Default::default()
            },
        }))),
        AdminOp::HaInvite { ttl_secs } => {
            async {
                let ttl = Duration::from_secs(ttl_secs.clamp(60, 7 * 86_400));
                let ha = enable_ha(inner).await?;
                let secret = ha.invite(ttl);
                let (cluster, replicas) = inner.ticket_addrs();
                let ticket = ReplicaTicket {
                    cluster,
                    secret,
                    replicas,
                };
                Ok(AdminResponse::JoinToken {
                    ticket: ticket.to_string(),
                    expires_unix: crate::state::now_unix() + ttl.as_secs(),
                })
            }
            .await
        }
        AdminOp::HaRemove { id } => {
            async {
                let ha = inner.ha().context("this control plane has no replicas")?;
                ha.remove(&id).await?;
                Ok(AdminResponse::Ha(Box::new(ha.view())))
            }
            .await
        }
        AdminOp::HaStepDown { to } => {
            async {
                let ha = inner.ha().context("this control plane has no replicas")?;
                inner.shared.step_down(to.as_deref()).await?;
                Ok(AdminResponse::Ha(Box::new(ha.view())))
            }
            .await
        }
        AdminOp::Replicas => {
            let (cluster, replicas) = inner.ticket_addrs();
            Ok(AdminResponse::Replicas { cluster, replicas })
        }
        AdminOp::Backup { offset } => {
            async {
                let (bytes, digest) = backup_bytes(&inner.shared, offset == 0).await?;
                let start = (offset as usize).min(bytes.len());
                let end = (start + BACKUP_CHUNK).min(bytes.len());
                Ok(AdminResponse::Backup {
                    total: bytes.len() as u64,
                    digest,
                    bytes: bytes[start..end].to_vec(),
                })
            }
            .await
        }
        other => return Err(other),
    })
}

/// The current backup: made anew when `fresh` or when the last one is
/// old.
async fn backup_bytes(shared: &Arc<Shared>, fresh: bool) -> Result<(Arc<Vec<u8>>, [u8; 32])> {
    {
        let b = shared.backup.lock().unwrap();
        if let Some((made, bytes, digest)) = &*b
            && !fresh
            && made.elapsed() < BACKUP_TTL
        {
            return Ok((bytes.clone(), *digest));
        }
    }
    let db = shared.store.db().clone();
    let key = shared.key.to_bytes();
    let bytes = tokio::task::spawn_blocking(move || crate::backup::make(&db, key)).await??;
    let digest = *blake3::hash(&bytes).as_bytes();
    let bytes = Arc::new(bytes);
    *shared.backup.lock().unwrap() = Some((Instant::now(), bytes.clone(), digest));
    Ok((bytes, digest))
}

fn handle_admin(inner: &Inner, caller: &Caller, op: AdminOp) -> AdminResponse {
    let result: Result<AdminResponse> = (|| match op {
        AdminOp::CreateJoinToken {
            ttl_secs,
            uses,
            invite,
        } => {
            let token = inner
                .state()
                .create_token(Duration::from_secs(ttl_secs), uses, invite)?;
            let (cluster, replicas) = inner.ticket_addrs();
            let ticket = JoinTicket {
                cluster,
                secret: token.secret,
                replicas,
            };
            Ok(AdminResponse::JoinToken {
                ticket: ticket.to_string(),
                expires_unix: token.expires_unix,
            })
        }
        AdminOp::Submit(sub) => {
            let submitter = matches!(caller, Caller::Submitter { .. });
            let id = inner
                .state()
                .submit_by(*sub, submitter, None, caller.name().to_string())?;
            Ok(AdminResponse::Submitted { id })
        }
        AdminOp::Status => {
            let account = match caller {
                Caller::Submitter { account, .. } => account.as_str(),
                _ => pumasi_proto::msg::OWNER_ACCOUNT,
            };
            Ok(AdminResponse::Status(
                inner.state().status_for(Some(account)),
            ))
        }
        AdminOp::Job { id, with_output } => {
            let view = inner.state().job_view(id, with_output);
            match view {
                Some(v) => Ok(AdminResponse::Job(Box::new(v))),
                None => Ok(AdminResponse::Error(format!("no job {id}"))),
            }
        }
        AdminOp::TaskDetails { id } => {
            let details = inner.state().task_details(id);
            match details {
                Some(v) => Ok(AdminResponse::TaskDetails(v)),
                None => Ok(AdminResponse::Error(format!("no job {id}"))),
            }
        }
        AdminOp::TaskExecutors { id } => {
            let ran = inner.state().task_executors(id);
            match ran {
                Some(v) => Ok(AdminResponse::TaskExecutors(v)),
                None => Ok(AdminResponse::Error(format!("no job {id}"))),
            }
        }
        AdminOp::NodePower => Ok(AdminResponse::NodePower(inner.state().node_power())),
        AdminOp::JobCaps => Ok(AdminResponse::JobCaps(inner.state().job_caps_view())),
        AdminOp::SetJobCaps { account, caps } => {
            let mut st = inner.state();
            st.set_job_caps(&account, caps)?;
            Ok(AdminResponse::JobCaps(st.job_caps_view()))
        }
        AdminOp::Verify => Ok(AdminResponse::Verify(Box::new(inner.state().verify_view()))),
        AdminOp::SetVerifyPolicy(patch) => {
            let mut st = inner.state();
            st.set_verify_policy(&patch)?;
            Ok(AdminResponse::Verify(Box::new(st.verify_view())))
        }
        AdminOp::HoneypotAdd { job, task } => {
            let mut st = inner.state();
            st.add_honeypots(job, task)?;
            Ok(AdminResponse::Verify(Box::new(st.verify_view())))
        }
        AdminOp::HoneypotRemove { id } => {
            let mut st = inner.state();
            st.remove_honeypot(id)?;
            Ok(AdminResponse::Verify(Box::new(st.verify_view())))
        }
        AdminOp::HoneypotRelease { account } => {
            let mut st = inner.state();
            st.release_held(&account)?;
            Ok(AdminResponse::Verify(Box::new(st.verify_view())))
        }
        AdminOp::HoneypotSend {
            node,
            executor,
            gpu,
        } => {
            let mut st = inner.state();
            st.send_honeypot_now(&node, executor, gpu)?;
            st.schedule();
            Ok(AdminResponse::Verify(Box::new(st.verify_view())))
        }
        AdminOp::GpuHealth => Ok(AdminResponse::GpuHealth(Box::new(
            inner.state().gpu_health_view(),
        ))),
        AdminOp::GpuCordon { node, gpu, cordon } => {
            let mut st = inner.state();
            let by = caller.name().to_string();
            st.set_gpu_cordon(&node, gpu, cordon, &by)?;
            if !cordon {
                st.schedule();
            }
            Ok(AdminResponse::GpuHealth(Box::new(st.gpu_health_view())))
        }
        AdminOp::WakeNode { node } => Ok(AdminResponse::Applied(inner.state().wake_node(&node)?)),
        AdminOp::CheckJob { sub, upload_bytes } => {
            let submitter = matches!(caller, Caller::Submitter { .. });
            Ok(AdminResponse::JobCheck(Box::new(inner.state().check_job(
                *sub,
                upload_bytes,
                submitter,
            )?)))
        }
        AdminOp::TaskFiles { id, index } => {
            Ok(AdminResponse::Files(inner.state().task_files(id, index)?))
        }
        AdminOp::Cancel { id } => {
            inner.state().cancel(id)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::JobRuns { id } => Ok(AdminResponse::JobRuns(Box::new(
            inner.state().job_runs_view(id).context("no such job")?,
        ))),
        AdminOp::Rerun { id, which } => {
            let mut st = inner.state();
            st.rerun_job(id, &which, caller.name())?;
            Ok(AdminResponse::JobRuns(Box::new(
                st.job_runs_view(id).context("no such job")?,
            )))
        }
        AdminOp::Suspend { id } => {
            let mut st = inner.state();
            st.suspend_job(id, caller.name())?;
            Ok(AdminResponse::JobRuns(Box::new(
                st.job_runs_view(id).context("no such job")?,
            )))
        }
        AdminOp::Resume { id } => {
            let mut st = inner.state();
            st.resume_job(id, caller.name())?;
            Ok(AdminResponse::JobRuns(Box::new(
                st.job_runs_view(id).context("no such job")?,
            )))
        }
        AdminOp::RemoveNode { id } => {
            inner.state().remove_node(&id)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Receipts { id } => Ok(AdminResponse::Receipts(inner.state().receipts(id)?)),
        AdminOp::ReceiptsFull { id } => Ok(AdminResponse::ReceiptsFull(
            inner
                .state()
                .receipts(id)?
                .iter()
                .map(|r| r.encode())
                .collect(),
        )),
        AdminOp::Accounts => Ok(AdminResponse::Accounts(inner.state().accounts())),
        AdminOp::Ledger { account, limit } => Ok(AdminResponse::Ledger(
            inner
                .state()
                .ledger(account.as_deref(), limit.clamp(1, 10_000) as usize)?,
        )),
        AdminOp::Deposit {
            account,
            amount,
            memo,
        } => {
            let a = inner.state().deposit(&account, amount, &memo)?;
            Ok(AdminResponse::Accounts(vec![a]))
        }
        AdminOp::Payout {
            account,
            amount,
            memo,
        } => {
            let a = inner.state().payout(&account, amount, &memo)?;
            Ok(AdminResponse::Accounts(vec![a]))
        }
        AdminOp::Benchmark { id } => {
            inner.state().request_benchmark(&id)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::GetPolicy => Ok(AdminResponse::Policy(inner.state().policy())),
        AdminOp::SetPolicy(p) => {
            let mut st = inner.state();
            st.set_policy(p)?;
            Ok(AdminResponse::Policy(st.policy()))
        }
        AdminOp::UploadRelease {
            sha256,
            size,
            offset,
            bytes,
        } => {
            anyhow::ensure!(bytes.len() <= RELEASE_CHUNK as usize, "chunk too large");
            let have = inner.releases.upload(&sha256, size, offset, &bytes)?;
            Ok(AdminResponse::Uploaded { have })
        }
        AdminOp::Rollout { files, force } => {
            let mut st = inner.state();
            let view = st.start_rollout(files, force, |f| inner.releases.has(&f.sha256, f.size))?;
            inner.releases.prune(&st.rollout_hashes());
            Ok(AdminResponse::Rollout(view))
        }
        AdminOp::RolloutStatus => Ok(AdminResponse::Rollout(inner.state().rollout_view())),
        AdminOp::CanaryRollout {
            files,
            force,
            canary,
        } => {
            let mut st = inner.state();
            let view = st.start_rollout_with(files, force, Some(*canary), |f| {
                inner.releases.has(&f.sha256, f.size)
            })?;
            inner.releases.prune(&st.rollout_hashes());
            Ok(AdminResponse::Rollout(view))
        }
        AdminOp::Canary => Ok(AdminResponse::Canary(
            inner.state().canary_view().map(Box::new),
        )),
        AdminOp::PromoteCanary { nodes } => Ok(AdminResponse::Canary(
            inner
                .state()
                .promote_canary(&nodes, caller.name())?
                .map(Box::new),
        )),
        AdminOp::NodeSettings { node } => Ok(AdminResponse::NodeSettings(Box::new(
            inner.state().node_settings(&node)?,
        ))),
        AdminOp::CancelRollout => {
            inner.state().cancel_rollout()?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::EditNode { node, edit } => {
            inner.state().edit_node(&node, &edit)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::RenameNode { node, name } => {
            inner.state().rename_node(&node, name.as_deref())?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Drain { node } => Ok(AdminResponse::Drained {
            moved: inner.state().drain(&node)?,
        }),
        AdminOp::SetQuota { account, quota } => {
            inner.state().set_account_quota(&account, quota)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Quotas => Ok(AdminResponse::Quotas(inner.state().quotas())),
        AdminOp::Resources => Ok(AdminResponse::Resources(inner.state().resources())),
        AdminOp::SetResources { account, quota } => {
            inner.state().set_resources(&account, *quota)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Placement { id } => Ok(AdminResponse::Placement(Box::new(
            inner.state().placement_view(id).context("no such job")?,
        ))),
        AdminOp::SetAccountPolicy { account, policy } => {
            inner.state().set_account_policy(&account, *policy)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Confidential => Ok(AdminResponse::Confidential(Box::new(
            inner.state().confidential_view(),
        ))),
        AdminOp::TrustMeasurement { id, trusted, note } => {
            inner.state().trust_measurement(&id, trusted, &note)?;
            Ok(AdminResponse::Confidential(Box::new(
                inner.state().confidential_view(),
            )))
        }
        AdminOp::TrustNode { node, trusted } => {
            inner.state().trust_node(&node, trusted)?;
            Ok(AdminResponse::Confidential(Box::new(
                inner.state().confidential_view(),
            )))
        }
        AdminOp::CreateAccess {
            name,
            role,
            ttl_secs,
        } => {
            let r = inner
                .state()
                .create_access(&name, role, ttl_secs.map(Duration::from_secs))?;
            let (cluster, replicas) = inner.ticket_addrs();
            let ticket = AdminTicket {
                cluster,
                secret: r.secret,
                replicas,
            };
            Ok(AdminResponse::AccessTicket {
                ticket: ticket.to_string(),
                view: r.view(),
            })
        }
        AdminOp::ListJoinTokens => Ok(AdminResponse::JoinTokens(inner.state().list_tokens())),
        AdminOp::RevokeJoinToken { id } => Ok(AdminResponse::JoinTokens(vec![
            inner.state().revoke_token(&id)?,
        ])),
        AdminOp::ListAccess => Ok(AdminResponse::AccessList(inner.state().list_access())),
        AdminOp::RevokeAccess { id } => {
            Ok(AdminResponse::AccessList(inner.state().revoke_access(&id)?))
        }
        AdminOp::WhoAmI => Ok(AdminResponse::WhoAmI {
            name: caller.name().to_string(),
            role: caller.role(),
        }),
        AdminOp::SetSchedule(spec) => {
            inner.state().set_schedule(*spec)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::Schedules => Ok(AdminResponse::Schedules(inner.state().schedules())),
        AdminOp::RemoveSchedule { name } => {
            inner.state().remove_schedule(&name)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::RunSchedule { name } => Ok(AdminResponse::Submitted {
            id: inner.state().run_schedule(&name, true)?,
        }),
        AdminOp::Apply(spec) => Ok(AdminResponse::Applied(inner.state().apply(*spec)?)),
        AdminOp::Metrics { node, since_secs } => Ok(AdminResponse::Metrics(Box::new(
            inner.state().metrics_view(node.as_deref(), since_secs)?,
        ))),
        AdminOp::Events {
            after,
            since_unix,
            limit,
        } => Ok(AdminResponse::Events(
            inner.state().events(after, since_unix, limit),
        )),
        AdminOp::EventsKeyed {
            after,
            since_unix,
            limit,
        } => Ok(AdminResponse::EventsKeyed(
            inner.state().events_keyed(after, since_unix, limit),
        )),
        AdminOp::AlertTexts => Ok(AdminResponse::AlertTexts(inner.state().alert_texts())),
        AdminOp::Logs {
            job,
            index,
            attempt,
            stdout_from,
            stderr_from,
        } => Ok(AdminResponse::Logs(Box::new(inner.state().logs(
            job,
            index,
            attempt,
            stdout_from,
            stderr_from,
        )?))),
        // A 1.21 client cannot decode the formats 1.22 added: they show
        // as JSON here, and as themselves in `AlertsFull`.
        AdminOp::Alerts => Ok(AdminResponse::Alerts(Box::new(old_formats(
            inner.state().alerts_view(),
        )))),
        // 1.22 clients know the formats up to email.
        AdminOp::AlertsFull => Ok(AdminResponse::Alerts(Box::new(formats_known(
            inner.state().alerts_view(),
            6,
        )))),
        AdminOp::AlertsKnown { formats } => Ok(AdminResponse::Alerts(Box::new(formats_known(
            inner.state().alerts_view(),
            formats,
        )))),
        AdminOp::ScoreHistory { days } => Ok(AdminResponse::ScoreHistory(
            inner.state().score_history(days),
        )),
        AdminOp::PushKey => Ok(AdminResponse::PushKey(
            inner.state().vapid_key()?.public_b64(),
        )),
        AdminOp::Energy { days } => Ok(AdminResponse::Energy(Box::new(
            inner.state().energy_view(days),
        ))),
        AdminOp::SetNodeEnergy { node, settings } => {
            let mut st = inner.state();
            // The node's settings and today, alone.
            let id = st.set_node_energy(&node, settings)?;
            let mut v = st.energy_view(1);
            v.nodes.retain(|n| n.id == id);
            v.days.retain(|d| d.node == id);
            Ok(AdminResponse::Energy(Box::new(v)))
        }
        AdminOp::SetAlertPolicy(p) => {
            let mut st = inner.state();
            st.set_alert_policy(*p)?;
            Ok(AdminResponse::Alerts(Box::new(old_formats(
                st.alerts_view(),
            ))))
        }
        AdminOp::SetWebhook(w) => {
            inner.state().set_webhook(*w)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::RemoveWebhook { name } => {
            inner.state().remove_webhook(&name)?;
            Ok(AdminResponse::Ok)
        }
        AdminOp::AlertTuning => Ok(AdminResponse::AlertTuning(Box::new(
            inner.state().alert_tuning_view(),
        ))),
        AdminOp::SetAlertTuning(t) => {
            let mut st = inner.state();
            st.set_alert_tuning(*t)?;
            Ok(AdminResponse::AlertTuning(Box::new(st.alert_tuning_view())))
        }
        AdminOp::Silence(spec) => {
            let mut st = inner.state();
            st.add_silence(*spec, caller.name())?;
            Ok(AdminResponse::AlertTuning(Box::new(st.alert_tuning_view())))
        }
        AdminOp::Unsilence { id } => {
            let mut st = inner.state();
            st.remove_silence(&id)?;
            Ok(AdminResponse::AlertTuning(Box::new(st.alert_tuning_view())))
        }
        AdminOp::Net => Ok(AdminResponse::Net(Box::new(inner.state().net_view()))),
        AdminOp::Audit { after, limit } => Ok(AdminResponse::Audit(
            inner.state().audit_entries(after, limit)?,
        )),
        AdminOp::AuditVerify => Ok(AdminResponse::AuditHead(Box::new(
            inner.state().audit_verify()?,
        ))),
        AdminOp::RotateAdminSecret => {
            let secret = pumasi_proto::new_secret();
            inner.state().store.put_meta(ADMIN_SECRET_META, &secret)?;
            *inner.admin_secret.lock().unwrap() = secret;
            inner.write_admin_ticket(secret);
            let (cluster, replicas) = inner.ticket_addrs();
            let ticket = AdminTicket {
                cluster,
                secret,
                replicas,
            };
            warn!("the admin secret was replaced; older admin tickets no longer work");
            Ok(AdminResponse::AdminTicket {
                ticket: ticket.to_string(),
            })
        }
        AdminOp::AuditFrom { from, limit } => {
            Ok(AdminResponse::Audit(inner.state().audit_from(from, limit)?))
        }
        AdminOp::AuditCheckpoint => Ok(AdminResponse::AuditCheckpoint(
            inner.state().audit_checkpoint().map(Box::new),
        )),
        AdminOp::AuditPrune { through, hash } => {
            let who = crate::audit::Actor::caller(caller, "");
            let (cp, _) = inner.state().audit_prune(through, Some(hash), &who)?;
            Ok(AdminResponse::AuditCheckpoint(Some(Box::new(cp))))
        }
        AdminOp::Limit(op) => Ok(AdminResponse::Limit(Box::new(inner.limits.call(*op)?))),
        AdminOp::ScimTokenCreate { label } => {
            let (token, view) = inner.state().scim_token_create(&label)?;
            Ok(AdminResponse::ScimToken { token, view })
        }
        AdminOp::ScimTokenRevoke { id } => {
            let mut st = inner.state();
            st.scim_token_revoke(&id)?;
            Ok(AdminResponse::ScimView(Box::new(st.scim_view())))
        }
        AdminOp::ScimView => Ok(AdminResponse::ScimView(Box::new(inner.state().scim_view()))),
        AdminOp::ScimAccess => Ok(AdminResponse::ScimAccess(inner.state().scim_access())),
        AdminOp::SsoGet => Ok(AdminResponse::Sso(Box::new(inner.state().sso_view()))),
        AdminOp::SsoSet(u) => Ok(AdminResponse::Sso(Box::new(inner.state().sso_update(*u)?))),
        other => anyhow::bail!(
            "unexpected admin call {}",
            crate::audit::refused_action(&other)
        ),
    })();
    result.unwrap_or_else(|e| AdminResponse::Error(format!("{e:#}")))
}

// ---------------------------------------------------------------------------
// Admin client
// ---------------------------------------------------------------------------

/// Client for the admin protocol, used by the CLI and tests.
///
/// With control plane replicas it tries the ticket's addresses until one
/// answers and follows a replica that is not the leader to the leader. A
/// call is sent again only when it certainly did not run: the replica
/// said it is not the leader, or the call could not be sent at all.
pub struct AdminClient {
    pub(crate) endpoint: Endpoint,
    conn: Arc<Mutex<Connection>>,
    secret: Secret,
    /// The ticket's cluster address: its id is the cluster key.
    pub(crate) cluster: EndpointAddr,
    /// Every address worth trying, newest knowledge first.
    candidates: Arc<Mutex<Vec<EndpointAddr>>>,
    /// A connection to a follower for [`AdminClient::read`] (1.12).
    reader: Arc<Reader>,
}

/// The follower [`AdminClient::read`] asks, and when not to.
#[derive(Default)]
struct Reader {
    conn: tokio::sync::Mutex<Option<Connection>>,
    /// Reads go to the leader until then (no follower answered).
    off_until: Mutex<Option<Instant>>,
}

/// Connects to the first of `candidates` that answers on the admin ALPN.
async fn connect_any(endpoint: &Endpoint, candidates: &[EndpointAddr]) -> Result<Connection> {
    let per = if candidates.len() > 1 {
        Duration::from_secs(8)
    } else {
        Duration::from_secs(20)
    };
    let mut last = anyhow::anyhow!("the ticket names no control plane");
    for addr in candidates {
        match tokio::time::timeout(per, endpoint.connect(addr.clone(), ADMIN_ALPN)).await {
            Ok(Ok(c)) => return Ok(c),
            Ok(Err(e)) if is_wrong_peer_key(&e) => {
                last = anyhow::anyhow!(
                    "the control plane at this ticket's address is not cluster {}: it answered with another key, so the ticket belongs to another cluster or to one that was created again. Use the admin ticket of the cluster that runs now (`pumasi login <TICKET>`)",
                    addr.id.fmt_short()
                )
            }
            Ok(Err(e)) => last = anyhow::Error::from(e).context("could not connect to the cluster"),
            Err(_) => last = anyhow::anyhow!("timed out connecting to the cluster"),
        }
    }
    Err(last)
}

/// The peer answered the handshake with another key than the address names
/// (iroh reports it as a certificate from an unknown issuer): something else,
/// usually another cluster on the same port, now listens there.
fn is_wrong_peer_key(e: &iroh::endpoint::ConnectError) -> bool {
    let text = format!("{e:#}");
    text.contains("invalid peer certificate") && text.contains("UnknownIssuer")
}

/// A backup made, when, and its digest.
type CachedBackup = (Instant, Arc<Vec<u8>>, [u8; 32]);

/// How sending one call went.
enum Sent {
    Answered(AdminResponse),
    /// The call never left: safe to send elsewhere.
    Unsent(anyhow::Error),
    /// It may have run; the answer was lost.
    Lost(anyhow::Error),
}

async fn send_call(conn: &Connection, req: &AdminRequest) -> Sent {
    let (mut send, mut recv) = match conn.open_bi().await {
        Ok(s) => s,
        Err(e) => return Sent::Unsent(e.into()),
    };
    if let Err(e) = write_msg(&mut send, req).await {
        return Sent::Unsent(e);
    }
    if let Err(e) = send.finish() {
        return Sent::Lost(e.into());
    }
    match read_msg::<_, AdminResponse>(&mut recv).await {
        Ok(Some(r)) => Sent::Answered(r),
        Ok(None) => Sent::Lost(anyhow::anyhow!(
            "cluster closed the stream without replying"
        )),
        Err(e) => Sent::Lost(e),
    }
}

impl AdminClient {
    pub async fn connect(ticket: &AdminTicket, net: NetMode) -> Result<Self> {
        // A cluster with its own relays is reached through them alone.
        let relays = pumasi_proto::net::custom_relays(&ticket.candidates());
        let endpoint =
            bind_endpoint_with(iroh::SecretKey::generate(), net, &relays, vec![], None).await?;
        match Self::connect_with(endpoint.clone(), ticket).await {
            Ok(client) => Ok(client),
            Err(e) => {
                // Close it ourselves: a dropped endpoint logs an error of its own.
                endpoint.close().await;
                Err(e)
            }
        }
    }

    pub async fn connect_with(endpoint: Endpoint, ticket: &AdminTicket) -> Result<Self> {
        let candidates = ticket.candidates();
        let conn = connect_any(&endpoint, &candidates).await?;
        Ok(Self {
            endpoint,
            conn: Arc::new(Mutex::new(conn)),
            secret: ticket.secret,
            cluster: ticket.cluster.clone(),
            candidates: Arc::new(Mutex::new(candidates)),
            reader: Arc::default(),
        })
    }

    /// The same connection, making calls with another ticket's secret (the
    /// dashboard's browser sessions). The control plane checks each call
    /// against that secret's role. Closing it closes the shared connection.
    pub fn with_secret(&self, secret: Secret) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            conn: self.conn.clone(),
            secret,
            cluster: self.cluster.clone(),
            candidates: self.candidates.clone(),
            reader: self.reader.clone(),
        }
    }

    fn conn(&self) -> Connection {
        self.conn.lock().unwrap().clone()
    }

    /// The connection is gone (the control plane restarted, the network
    /// dropped); calls fail until [`Self::reconnect`].
    pub fn is_closed(&self) -> bool {
        self.conn().close_reason().is_some()
    }

    /// A new connection from the same endpoint, with the same secret.
    pub async fn reconnect(&self) -> Result<Self> {
        let candidates = self.candidates.lock().unwrap().clone();
        let conn = connect_any(&self.endpoint, &candidates).await?;
        Ok(Self {
            endpoint: self.endpoint.clone(),
            conn: Arc::new(Mutex::new(conn)),
            secret: self.secret,
            cluster: self.cluster.clone(),
            candidates: self.candidates.clone(),
            reader: self.reader.clone(),
        })
    }

    /// Asks the control plane where its replicas are now (1.28) and tries
    /// them first from then on. Returns `ticket` naming them when that
    /// differs from what it names, for whoever keeps the ticket to store in
    /// its place: a ticket follows the cluster as replicas come, go and
    /// move.
    pub async fn follow_replicas(&self, ticket: &AdminTicket) -> Result<Option<AdminTicket>> {
        let AdminResponse::Replicas { cluster, replicas } = self.call(AdminOp::Replicas).await?
        else {
            anyhow::bail!("unexpected answer to Replicas");
        };
        {
            let mut known = self.candidates.lock().unwrap();
            let mut next = pumasi_proto::ticket::candidates(&cluster, &replicas);
            // The ones it no longer names last, in case this answer is old.
            for old in known.iter() {
                if !next.iter().any(|n| n.id == old.id) {
                    next.push(old.clone());
                }
            }
            *known = next;
        }
        let fresh = AdminTicket {
            cluster,
            secret: ticket.secret,
            replicas,
        };
        Ok((fresh.cluster != ticket.cluster || fresh.replicas != ticket.replicas).then_some(fresh))
    }

    /// The replica the main connection is to now.
    pub fn connected_to(&self) -> iroh::EndpointId {
        self.conn().remote_id()
    }

    pub fn cluster_id(&self) -> iroh::EndpointId {
        self.cluster.id
    }

    /// The address of the control plane replica this client talks to.
    pub(crate) fn current_addr(&self) -> EndpointAddr {
        let id = self.conn().remote_id();
        self.candidates
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .unwrap_or_else(|| EndpointAddr::new(id))
    }

    /// Moves to another replica: `leader` when one was named, else the
    /// next address that answers.
    async fn switch(&self, leader: Option<EndpointAddr>) -> Result<()> {
        let current = self.conn().remote_id();
        let order: Vec<EndpointAddr> = {
            let mut c = self.candidates.lock().unwrap();
            if let Some(l) = &leader {
                c.retain(|a| a.id != l.id);
                c.insert(0, l.clone());
            }
            let mut order: Vec<EndpointAddr> =
                c.iter().filter(|a| a.id != current).cloned().collect();
            // The current one last: it may have become the leader.
            order.extend(c.iter().filter(|a| a.id == current).cloned());
            order
        };
        let conn = connect_any(&self.endpoint, &order).await?;
        let old = std::mem::replace(&mut *self.conn.lock().unwrap(), conn);
        if old.remote_id() != self.conn().remote_id() {
            old.close(0u32.into(), b"moved to the leader");
        }
        Ok(())
    }

    /// A read that a follower may answer ([`AdminOp::follower_may_answer`]),
    /// a couple of seconds behind the leader: asked of a follower when the
    /// cluster has replicas, so a busy leader does less (1.12). Falls back
    /// to [`Self::call`] when no follower can answer.
    pub async fn read(&self, op: AdminOp) -> Result<AdminResponse> {
        if !op.follower_may_answer() || self.candidates.lock().unwrap().len() < 2 {
            return self.call(op).await;
        }
        let off = self
            .reader
            .off_until
            .lock()
            .unwrap()
            .is_some_and(|t| Instant::now() < t);
        if !off {
            match self.follower_read(&op).await {
                Some(AdminResponse::Error(e)) => anyhow::bail!(e),
                Some(resp) => return Ok(resp),
                None => {
                    *self.reader.off_until.lock().unwrap() =
                        Some(Instant::now() + Duration::from_secs(30));
                }
            }
        }
        self.call(op).await
    }

    /// Asks a follower; `None` when none answers for itself.
    async fn follower_read(&self, op: &AdminOp) -> Option<AdminResponse> {
        let req = AdminRequest {
            secret: self.secret,
            op: AdminOp::FollowerRead(Box::new(op.clone())),
        };
        let mut guard = self.reader.conn.lock().await;
        for attempt in 0..2 {
            let conn = match guard.as_ref().filter(|c| c.close_reason().is_none()) {
                Some(c) => c.clone(),
                None => {
                    let leader = self.conn().remote_id();
                    let others: Vec<EndpointAddr> = self
                        .candidates
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|a| a.id != leader)
                        .cloned()
                        .collect();
                    let mut found = None;
                    for addr in others {
                        if let Ok(Ok(c)) = tokio::time::timeout(
                            Duration::from_secs(3),
                            self.endpoint.connect(addr, ADMIN_ALPN),
                        )
                        .await
                        {
                            found = Some(c);
                            break;
                        }
                    }
                    let c = found?;
                    *guard = Some(c.clone());
                    c
                }
            };
            match send_call(&conn, &req).await {
                // The leader moved here: the main connection follows on
                // its next call; reads go to whoever this is now.
                Sent::Answered(AdminResponse::NotLeader { .. }) => return None,
                Sent::Answered(resp) => return Some(resp),
                Sent::Unsent(_) | Sent::Lost(_) if attempt == 0 => {
                    *guard = None;
                }
                Sent::Unsent(_) | Sent::Lost(_) => return None,
            }
        }
        None
    }

    pub async fn call(&self, op: AdminOp) -> Result<AdminResponse> {
        let req = AdminRequest {
            secret: self.secret,
            op,
        };
        // Elections take a few seconds; keep trying a little longer.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut last: anyhow::Error;
        loop {
            match send_call(&self.conn(), &req).await {
                Sent::Answered(AdminResponse::Error(e)) => anyhow::bail!(e),
                Sent::Answered(AdminResponse::NotLeader { leader }) => {
                    last = anyhow::anyhow!("no control plane replica is the leader right now");
                    if tokio::time::Instant::now() > deadline {
                        return Err(last);
                    }
                    if leader.is_none() {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    if let Err(e) = self.switch(leader).await {
                        last = e;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                Sent::Answered(resp) => return Ok(resp),
                Sent::Unsent(e) => {
                    last = e;
                    if tokio::time::Instant::now() > deadline
                        || self.candidates.lock().unwrap().len() < 2
                    {
                        return Err(last);
                    }
                    if let Err(e) = self.switch(None).await {
                        last = e;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                Sent::Lost(e) => return Err(e),
            }
            let _ = &last;
        }
    }

    pub async fn close(self) {
        self.conn().close(0u32.into(), b"done");
        self.endpoint.close().await;
    }
}
