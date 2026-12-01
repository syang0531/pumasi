//! Control plane high availability (phase 13): the control plane's state
//! replicated over Raft ([openraft]) to 3 or 5 replicas.
//!
//! What is replicated is the state database itself. Every write the
//! state machine makes is a [`Batch`](crate::store::Batch) of row puts
//! and deletes; the leader proposes it as a log entry and every replica
//! (the leader too) applies committed entries to its own `state.redb`, in
//! the same order, in one transaction per entry that also records the
//! applied log id. A replica's database therefore always holds exactly a
//! committed prefix of the history: a money move (`write_ledger`) is one
//! entry, so it is on every replica or on none.
//!
//! Only the leader runs the cluster: it loads the state machine from its
//! database once it has applied everything committed, serves agents, the
//! CLI and the dashboard, and runs the scheduler. Its memory runs ahead of
//! its database by one commit; writes it made but could not commit before
//! it died are lost, exactly as if a single control plane had restarted
//! (running tasks are placed again, receipts and charges that never
//! committed never happened). Followers answer agents and admin calls
//! with where the leader is. A leader that cannot reach a majority stops
//! serving within a few seconds, so a cut-off old leader does not keep
//! running the cluster beside the new one.
//!
//! Each replica has its own iroh endpoint key (`endpoint.key`); the
//! cluster key in `secret.key`, which signs releases and receipts and
//! which agents know the cluster by, is the same on every replica (the
//! replica that created the cluster uses it as its endpoint key too, so
//! existing agents keep reaching it).
//!
//! The file store's data is not in the log: followers copy the leader's
//! tagged collections in the background ([`mirror`]).

// openraft's own error type is large; the network traits return it.
#![allow(clippy::result_large_err)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Debug,
    io::{self, Cursor},
    ops::RangeBounds,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures::TryStreamExt;
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::Connection};
use openraft::{
    AnyError, ChangeMembers, Config, EntryPayload, LogState, OptionalSend, Raft, RaftLogReader,
    RaftMetrics, RaftNetworkFactory, RaftSnapshotBuilder, ServerState, Snapshot, SnapshotMeta,
    SnapshotPolicy, StoredMembership,
    async_runtime::WatchReceiver,
    errors::{ChangeMembershipError, ClientWriteError, RPCError, RaftError, Unreachable},
    network::RPCOption,
    raft::{
        AppendEntriesRequest, TransferLeaderRequest, TransferLeaderResponse, VoteRequest,
        VoteResponse,
    },
    storage::{EntryResponder, IOFlushed, RaftLogStorage, RaftStateMachine},
    type_config::alias::{
        EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
    },
};
use openraft_legacy::network_v1::{
    Adapter, AppendEntriesResponse, ChunkedSnapshotReceiver, InstallSnapshotError,
    InstallSnapshotRequest, InstallSnapshotResponse, RaftNetwork, SnapshotReceiverFactory,
};
use pumasi_proto::{
    RAFT_ALPN, Secret,
    ha::{HaView, ReplicaView},
    secrets_eq,
    store::BlobHash,
};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, info, warn};

use crate::store::{self, Op};

/// The Raft log, vote and committed index (separate from the state).
pub const RAFT_DB: &str = "raft.redb";
/// The latest snapshot of the state, for replicas that are far behind.
const SNAPSHOT_FILE: &str = "snapshot.bin";
/// This replica's own iroh key, when it is not the cluster key.
pub const ENDPOINT_KEY_FILE: &str = "endpoint.key";
/// Replicas a joining replica trusts until it has a membership.
const JOIN_PEERS_FILE: &str = "join.peers";

/// Largest Raft message (a batch of entries can carry job modules).
const MAX_RAFT_FRAME: usize = 512 * 1024 * 1024;
/// A leader that heard from no majority for this long stops serving.
pub const LEASE: Duration = Duration::from_secs(3);
/// How often a replica checks that the membership has its address (1.19).
pub const ADDRESS_EVERY: Duration = Duration::from_secs(30);
/// How old a signed address may be when the leader gets it.
const MOVED_MAX_AGE: Duration = Duration::from_secs(600);
/// How long a leadership transfer may take before the old leader gives up
/// waiting for it (1.28).
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);

/// What a replica signs when it tells the leader its new address.
fn moved_bytes(addr: &EndpointAddr, unix_ms: u64) -> Vec<u8> {
    let mut b = b"pumasi/replica-moved/v1\0".to_vec();
    b.extend(postcard::to_stdvec(addr).unwrap_or_default());
    b.extend(unix_ms.to_be_bytes());
    b
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Whether the address the membership has (`stored`) no longer reaches a
/// replica that is now at `now`: they share no direct address and no
/// relay. A replica on the same relay stays reachable through it, so
/// that alone is no reason to change the membership.
pub fn moved(stored: &EndpointAddr, now: &EndpointAddr) -> bool {
    if now.addrs.is_empty() || stored.id != now.id {
        return false;
    }
    let ips: BTreeSet<&std::net::SocketAddr> = now.ip_addrs().collect();
    let relays: BTreeSet<&iroh::RelayUrl> = now.relay_urls().collect();
    !(stored.ip_addrs().any(|a| ips.contains(a)) || stored.relay_urls().any(|r| relays.contains(r)))
}

const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("log");
const LOG_META: TableDefinition<&str, &[u8]> = TableDefinition::new("log_meta");
/// In the state database: the applied log id and membership, written in
/// the same transaction as the rows they cover.
const SM_META: TableDefinition<&str, &[u8]> = TableDefinition::new("raft_sm");

const VOTE: &str = "vote";
const COMMITTED: &str = "committed";
const PURGED: &str = "purged";
const APPLIED: &str = "applied";
const MEMBERSHIP: &str = "membership";

/// A replica as Raft knows it: its address.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replica {
    pub addr: Option<EndpointAddr>,
}

impl std::fmt::Display for Replica {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.addr {
            Some(a) => write!(f, "{}", a.id.fmt_short()),
            None => f.write_str("?"),
        }
    }
}

/// A log entry's payload: the row writes of one or more store calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request(pub Vec<Op>);

impl std::fmt::Display for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} writes", self.0.len())
    }
}

// The default (advanced) leader id, as openraft 0.9 had: entries, votes
// and memberships stored by 1.27 read back unchanged (1.28).
openraft::declare_raft_types!(
    pub TypeConfig:
        D = Request,
        R = (),
        NodeId = u64,
        Node = Replica,
);

pub type NodeId = u64;
type C = TypeConfig;
type RaftLogId = LogIdOf<C>;
type RaftVote = VoteOf<C>;
type RaftEntry = EntryOf<C>;
type Stored = StoredMembershipOf<C>;
type Meta = SnapshotMetaOf<C>;
/// What snapshots are held in.
type SnapshotData = Cursor<Vec<u8>>;
type RaftSnapshot = SnapshotOf<C, SnapshotData>;
pub type RaftNode = Raft<C, StateMachine>;

/// The Raft node id of an endpoint: its first 8 bytes.
pub fn node_id(id: &EndpointId) -> NodeId {
    u64::from_le_bytes(id.as_bytes()[..8].try_into().expect("8 bytes"))
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

fn enc<T: Serialize>(v: &T) -> Vec<u8> {
    postcard::to_stdvec(v).expect("raft state encodes")
}

fn dec<T: serde::de::DeserializeOwned>(b: &[u8]) -> Result<T, io::Error> {
    postcard::from_bytes(b).map_err(io_err)
}

pub fn raft_config() -> Result<Arc<Config>> {
    let c = Config {
        cluster_name: "pumasi".into(),
        heartbeat_interval: 250,
        election_timeout_min: 1000,
        election_timeout_max: 2000,
        install_snapshot_timeout: 30_000,
        max_payload_entries: 64,
        snapshot_policy: SnapshotPolicy::LogsSinceLast(5000),
        max_in_snapshot_log_to_keep: 1000,
        purge_batch_size: 256,
        snapshot_max_chunk_size: 4 * 1024 * 1024,
        // Pre-Vote is a message 1.27 replicas do not know; off, as in 0.9.
        enable_pre_vote: Some(false),
        ..Default::default()
    };
    Ok(Arc::new(c.validate().context("raft config")?))
}

// ---------------------------------------------------------------------------
// Log storage
// ---------------------------------------------------------------------------

/// The Raft log in its own redb file. Entries, the vote and the log ids
/// are stored as openraft 0.9 wrote them (the encodings did not change in
/// 0.10), so a 1.27 replica's log is read as it is.
#[derive(Clone)]
pub struct LogStore {
    db: Arc<Database>,
}

impl LogStore {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path).with_context(|| format!("open {}", path.display()))?;
        let tx = db.begin_write()?;
        tx.open_table(LOG)?;
        tx.open_table(LOG_META)?;
        tx.commit()?;
        Ok(Self { db: Arc::new(db) })
    }

    fn meta<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>, io::Error> {
        let tx = self.db.begin_read().map_err(io_err)?;
        let t = tx.open_table(LOG_META).map_err(io_err)?;
        match t.get(key).map_err(io_err)? {
            Some(v) => Ok(Some(dec(v.value())?)),
            None => Ok(None),
        }
    }

    fn put_meta<T: Serialize>(&self, key: &str, v: &T) -> Result<(), io::Error> {
        let tx = self.db.begin_write().map_err(io_err)?;
        tx.open_table(LOG_META)
            .map_err(io_err)?
            .insert(key, enc(v).as_slice())
            .map_err(io_err)?;
        tx.commit().map_err(io_err)
    }
}

impl RaftLogReader<C> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<RaftEntry>, io::Error> {
        let tx = self.db.begin_read().map_err(io_err)?;
        let t = tx.open_table(LOG).map_err(io_err)?;
        let mut out = Vec::new();
        for row in t.range(range).map_err(io_err)? {
            let (_, v) = row.map_err(io_err)?;
            out.push(dec(v.value())?);
        }
        Ok(out)
    }

    async fn read_vote(&mut self) -> Result<Option<RaftVote>, io::Error> {
        self.meta(VOTE)
    }
}

impl RaftLogStorage<C> for LogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<C>, io::Error> {
        // Stored as an `Option` (see `purge`). Decoding it as a bare
        // `LogId` read the option's tag as the term and the leader's node id
        // as the index: a replica that had purged at an entry of a leader
        // with a nonzero id could not start again (1.13).
        let purged: Option<RaftLogId> = self.meta::<Option<RaftLogId>>(PURGED)?.flatten();
        let last = {
            let tx = self.db.begin_read().map_err(io_err)?;
            let t = tx.open_table(LOG).map_err(io_err)?;
            match t.last().map_err(io_err)? {
                Some((_, v)) => Some(dec::<RaftEntry>(v.value())?.log_id),
                None => None,
            }
        };
        Ok(LogState {
            last_purged_log_id: purged.clone(),
            last_log_id: last.or(purged),
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &RaftVote) -> Result<(), io::Error> {
        self.put_meta(VOTE, vote)
    }

    async fn save_committed(&mut self, c: Option<RaftLogId>) -> Result<(), io::Error> {
        self.put_meta(COMMITTED, &c)
    }

    async fn read_committed(&mut self) -> Result<Option<RaftLogId>, io::Error> {
        Ok(self.meta::<Option<RaftLogId>>(COMMITTED)?.flatten())
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<C>) -> Result<(), io::Error>
    where
        I: IntoIterator<Item = RaftEntry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let res = (|| {
            let tx = self.db.begin_write().map_err(io_err)?;
            {
                let mut t = tx.open_table(LOG).map_err(io_err)?;
                for e in entries {
                    t.insert(e.log_id.index, enc(&e).as_slice())
                        .map_err(io_err)?;
                }
            }
            tx.commit().map_err(io_err)
        })();
        callback.io_completed(res.as_ref().map(|_| ()).map_err(io_err));
        res
    }

    async fn truncate_after(&mut self, last: Option<RaftLogId>) -> Result<(), io::Error> {
        let from = last.map_or(0, |l| l.index + 1);
        let tx = self.db.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(LOG).map_err(io_err)?;
            t.retain_in(from.., |_, _| false).map_err(io_err)?;
        }
        tx.commit().map_err(io_err)
    }

    async fn purge(&mut self, log_id: RaftLogId) -> Result<(), io::Error> {
        let tx = self.db.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(LOG).map_err(io_err)?;
            t.retain_in(..=log_id.index, |_, _| false).map_err(io_err)?;
            tx.open_table(LOG_META)
                .map_err(io_err)?
                .insert(PURGED, enc(&Some(log_id)).as_slice())
                .map_err(io_err)?;
        }
        tx.commit().map_err(io_err)
    }
}

// ---------------------------------------------------------------------------
// State machine: the state database
// ---------------------------------------------------------------------------

/// A snapshot on disk. `meta` keeps the 0.9 layout (openraft 0.10 still
/// writes an empty snapshot id in its place), so either version reads it.
#[derive(Serialize, Deserialize)]
struct StoredSnapshot {
    meta: Meta,
    data: Vec<u8>,
}

/// Applies committed entries to `state.redb`.
#[derive(Clone)]
pub struct StateMachine {
    db: Arc<Database>,
    dir: PathBuf,
}

type Applied = (Option<RaftLogId>, Stored);

fn read_applied(db: &Database) -> Result<Applied, io::Error> {
    let tx = db.begin_read().map_err(io_err)?;
    applied_in(&tx)
}

fn applied_in(tx: &redb::ReadTransaction) -> Result<Applied, io::Error> {
    let t = match tx.open_table(SM_META) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Default::default()),
        Err(e) => return Err(io_err(e)),
    };
    let applied = match t.get(APPLIED).map_err(io_err)? {
        Some(v) => dec(v.value())?,
        None => None,
    };
    let membership = match t.get(MEMBERSHIP).map_err(io_err)? {
        Some(v) => dec(v.value())?,
        None => StoredMembership::default(),
    };
    Ok((applied, membership))
}

impl StateMachine {
    pub fn new(db: Arc<Database>, dir: &Path) -> Self {
        Self {
            db,
            dir: dir.to_path_buf(),
        }
    }

    fn save_snapshot(&self, s: &StoredSnapshot) -> Result<(), io::Error> {
        let path = self.dir.join(SNAPSHOT_FILE);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, enc(s))?;
        std::fs::rename(&tmp, &path)
    }

    fn build(&self) -> Result<RaftSnapshot, io::Error> {
        let tx = self.db.begin_read().map_err(io_err)?;
        let (applied, membership) = applied_in(&tx)?;
        let dump = store::dump(&tx).map_err(io_err)?;
        drop(tx);
        let data = enc(&dump);
        let meta = SnapshotMeta {
            last_log_id: applied,
            last_membership: membership,
        };
        let stored = StoredSnapshot { meta, data };
        self.save_snapshot(&stored)?;
        Ok(Snapshot {
            meta: stored.meta,
            snapshot: Cursor::new(stored.data),
        })
    }
}

impl RaftSnapshotBuilder<C> for StateMachine {
    type SnapshotData = SnapshotData;

    async fn build_snapshot(&mut self) -> Result<RaftSnapshot, io::Error> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.build())
            .await
            .map_err(io_err)?
    }
}

impl RaftStateMachine<C> for StateMachine {
    type SnapshotData = SnapshotData;
    type SnapshotBuilder = Self;

    async fn applied_state(&mut self) -> Result<Applied, io::Error> {
        read_applied(&self.db)
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        // One transaction per call; the answers go out once it commits.
        let tx = self.db.begin_write().map_err(io_err)?;
        let mut responders = Vec::new();
        {
            let mut meta = tx.open_table(SM_META).map_err(io_err)?;
            let mut last = None;
            let mut membership = None;
            while let Some((e, responder)) = entries.try_next().await? {
                match e.payload {
                    EntryPayload::Blank => {}
                    EntryPayload::Normal(req) => store::apply_ops(&tx, &req.0)
                        .map_err(|err| io_err(format!("apply {}: {err:#}", e.log_id)))?,
                    EntryPayload::Membership(m) => {
                        membership = Some(StoredMembership::new(Some(e.log_id.clone()), m));
                    }
                }
                last = Some(e.log_id);
                responders.push(responder);
            }
            if let Some(m) = membership {
                meta.insert(MEMBERSHIP, enc(&m).as_slice())
                    .map_err(io_err)?;
            }
            if last.is_some() {
                meta.insert(APPLIED, enc(&last).as_slice())
                    .map_err(io_err)?;
            }
        }
        tx.commit().map_err(io_err)?;
        for r in responders.into_iter().flatten() {
            r.send(());
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &Meta,
        snapshot: SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let dump: store::Dump = dec(&data)?;
        let this = self.clone();
        let m = meta.clone();
        tokio::task::spawn_blocking(move || -> Result<(), io::Error> {
            let tx = this.db.begin_write().map_err(io_err)?;
            store::load_dump(&tx, &dump).map_err(io_err)?;
            {
                let mut t = tx.open_table(SM_META).map_err(io_err)?;
                t.insert(APPLIED, enc(&m.last_log_id).as_slice())
                    .map_err(io_err)?;
                t.insert(MEMBERSHIP, enc(&m.last_membership).as_slice())
                    .map_err(io_err)?;
            }
            tx.commit().map_err(io_err)?;
            this.save_snapshot(&StoredSnapshot {
                meta: m.clone(),
                data,
            })?;
            info!(
                index = m.last_log_id.as_ref().map(|l| l.index).unwrap_or(0),
                "installed a snapshot of the control plane state"
            );
            Ok(())
        })
        .await
        .map_err(io_err)?
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<RaftSnapshot>, io::Error> {
        let path = self.dir.join(SNAPSHOT_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let s: StoredSnapshot = dec(&bytes)?;
        Ok(Some(Snapshot {
            meta: s.meta,
            snapshot: Cursor::new(s.data),
        }))
    }
}

impl SnapshotReceiverFactory<C> for StateMachine {
    type SnapshotReceiver = SnapshotData;

    async fn begin_receiving_snapshot(&mut self) -> Result<SnapshotData, io::Error> {
        Ok(Cursor::new(Vec::new()))
    }
}

// ---------------------------------------------------------------------------
// Network: Raft over iroh
// ---------------------------------------------------------------------------

/// A vote request as 1.27 (openraft 0.9) sends it: no leadership transfer.
/// Every replica sends and takes this form, so replicas of both versions
/// elect leaders together during an upgrade.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoteV1 {
    pub vote: RaftVote,
    pub last_log_id: Option<RaftLogId>,
}

/// What one replica asks another on [`RAFT_ALPN`], one per stream.
#[derive(Debug, Serialize, Deserialize)]
pub enum RaftReq {
    Append(AppendEntriesRequest<C>),
    Vote(VoteV1),
    Snapshot(InstallSnapshotRequest<C>),
    /// A new replica with a replica ticket's secret.
    Join {
        secret: Secret,
        addr: EndpointAddr,
    },
    /// The leader's file store tags, for followers' copies.
    Tags,
    // 1.8 from here.
    /// To a follower: copy what the leader's file store has now, and
    /// answer once done (a write waits for its copies).
    Mirror,
    /// The release binaries of the leader's rollout (SHA-256, size).
    Releases,
    /// One chunk of a release binary.
    ReleaseChunk {
        sha256: [u8; 32],
        offset: u64,
    },
    // 1.12 from here.
    /// From the leader: what followers answer reads with. No answer is
    /// sent (an older follower cannot read it and drops it).
    Reads(Box<pumasi_proto::ha::ReadCache>),
    // 1.13 from here. An older replica cannot read these and closes the
    // stream: its version shows as unknown.
    /// From the leader: what this replica runs.
    Version,
    /// To the leader: may this replica restart into `version` now? One
    /// replica at a time, and never when that would cost the quorum.
    Turn {
        version: String,
    },
    // 1.19 from here.
    /// From a replica whose address changed (it moved, or restarted on
    /// another port): its new address, signed with its endpoint key, for
    /// the leader to put in the membership. A replica that moves keeps its
    /// place without being removed and invited again.
    Moved {
        addr: EndpointAddr,
        unix_ms: u64,
        sig: Vec<u8>,
    },
    /// [`RaftReq::Reads`] with what followers answer the API's and the
    /// CLI's reads with too. No answer is sent; a 1.18 follower drops it.
    ReadsMore {
        cache: Box<pumasi_proto::ha::ReadCache>,
        more: Box<pumasi_proto::ha::ReadMore>,
    },
    // 1.28 from here (openraft 0.10). Older replicas cannot read these:
    // a transfer goes only to a replica that runs 1.28.
    /// From the leader: take over leadership.
    TransferLeader(TransferLeaderRequest<C>),
    /// A vote request of a leadership transfer, which voters grant even
    /// while they still hear from the old leader.
    VoteTransfer(VoteRequest<C>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum RaftResp {
    /// `Ok` is the 0.9 layout; an error is text (openraft's error types
    /// differ between versions).
    Append(Result<AppendEntriesResponse<C>, String>),
    Vote(Result<VoteResponse<C>, String>),
    Snapshot(Result<InstallSnapshotResponse<C>, String>),
    Join(JoinReply),
    Tags(Vec<(String, BlobHash)>),
    /// Refused: not a replica, or not ready.
    Refused(String),
    // 1.8 from here.
    /// Collections copied by a [`RaftReq::Mirror`].
    Mirrored(usize),
    Releases(Vec<([u8; 32], u64)>),
    Chunk(Vec<u8>),
    // 1.13 from here.
    Version(pumasi_proto::release::ReplicaVersion),
    /// `Err` says why not yet.
    Turn(Result<(), String>),
    // 1.19 from here.
    /// The answer to [`RaftReq::Moved`]: whether the membership has the
    /// address now, and otherwise the leader to ask.
    Moved {
        updated: bool,
        leader: Option<EndpointAddr>,
    },
    // 1.28 from here.
    TransferLeader(Result<TransferLeaderResponse<C>, String>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum JoinReply {
    /// Welcome: the cluster key, and the leader that will add the replica.
    Accepted {
        cluster_key: [u8; 32],
        leader: EndpointAddr,
        replicas: Vec<EndpointAddr>,
    },
    NotLeader {
        leader: Option<EndpointAddr>,
    },
    Rejected(String),
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(msg).context("encode raft message")?;
    if bytes.len() > MAX_RAFT_FRAME {
        bail!("raft message too large: {} bytes", bytes.len());
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(
    r: &mut R,
) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.context("read raft frame")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_RAFT_FRAME {
        bail!("raft frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.context("read raft frame")?;
    postcard::from_bytes(&buf).context("decode raft message")
}

/// One request and its answer on a new stream of `conn`.
pub async fn call(conn: &Connection, req: &RaftReq) -> Result<RaftResp> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, req).await?;
    send.finish()?;
    read_frame(&mut recv).await
}

/// When each replica last answered this one.
pub type Seen = Arc<Mutex<HashMap<NodeId, Instant>>>;

#[derive(Clone)]
pub struct Network {
    endpoint: Endpoint,
    seen: Seen,
}

pub struct Peer {
    endpoint: Endpoint,
    target: NodeId,
    addr: Option<EndpointAddr>,
    conn: Option<Connection>,
    seen: Seen,
}

impl RaftNetworkFactory<C> for Network {
    type Network = Adapter<C, Peer, SnapshotData>;

    async fn new_client(&mut self, target: NodeId, node: &Replica) -> Self::Network {
        Peer {
            endpoint: self.endpoint.clone(),
            target,
            addr: node.addr.clone(),
            conn: None,
            seen: self.seen.clone(),
        }
        .into_v2()
    }
}

/// A failed call: unreachable, or reached and failed. Either way openraft
/// tries again; a remote error is reported as unreachable, as openraft
/// 0.10 asks.
fn unreachable<E: std::error::Error>(e: impl std::fmt::Display) -> RPCError<C, E> {
    RPCError::Unreachable(Unreachable::new(&AnyError::error(e.to_string())))
}

impl Peer {
    async fn rpc(&mut self, req: RaftReq, ttl: Duration) -> Result<RaftResp> {
        let Some(addr) = self.addr.clone() else {
            bail!("no address for replica {}", self.target);
        };
        let conn = match self.conn.take() {
            Some(c) if c.close_reason().is_none() => c,
            _ => tokio::time::timeout(
                ttl.max(Duration::from_secs(2)),
                self.endpoint.connect(addr, RAFT_ALPN),
            )
            .await
            .map_err(|_| anyhow::anyhow!("timed out connecting"))??,
        };
        match tokio::time::timeout(ttl, call(&conn, &req)).await {
            Ok(Ok(resp)) => {
                self.conn = Some(conn);
                self.seen
                    .lock()
                    .unwrap()
                    .insert(self.target, Instant::now());
                Ok(resp)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                // Keep the connection: the answer was just slow.
                self.conn = Some(conn);
                bail!("no answer in {ttl:?}")
            }
        }
    }
}

fn unexpected(r: RaftResp) -> String {
    match r {
        RaftResp::Refused(why) => why,
        other => format!("unexpected answer {other:?}"),
    }
}

impl RaftNetwork<C> for Peer {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<C>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<C>, RPCError<C, RaftError<C>>> {
        match self.rpc(RaftReq::Append(rpc), option.hard_ttl()).await {
            Ok(RaftResp::Append(r)) => r.map_err(unreachable),
            Ok(other) => Err(unreachable(unexpected(other))),
            Err(e) => Err(unreachable(format!("{e:#}"))),
        }
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<C>,
        option: RPCOption,
    ) -> Result<InstallSnapshotResponse<C>, RPCError<C, RaftError<C, InstallSnapshotError>>> {
        match self.rpc(RaftReq::Snapshot(rpc), option.hard_ttl()).await {
            Ok(RaftResp::Snapshot(r)) => r.map_err(unreachable),
            Ok(other) => Err(unreachable(unexpected(other))),
            Err(e) => Err(unreachable(format!("{e:#}"))),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<C>,
        option: RPCOption,
    ) -> Result<VoteResponse<C>, RPCError<C, RaftError<C>>> {
        let req = match rpc.leadership_transfer_from {
            Some(_) => RaftReq::VoteTransfer(rpc),
            None => RaftReq::Vote(VoteV1 {
                vote: rpc.vote,
                last_log_id: rpc.last_log_id,
            }),
        };
        match self.rpc(req, option.hard_ttl()).await {
            Ok(RaftResp::Vote(r)) => r.map_err(unreachable),
            Ok(other) => Err(unreachable(unexpected(other))),
            Err(e) => Err(unreachable(format!("{e:#}"))),
        }
    }

    async fn transfer_leader(
        &mut self,
        req: TransferLeaderRequest<C>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<C>, RPCError<C>> {
        match self
            .rpc(RaftReq::TransferLeader(req), option.hard_ttl())
            .await
        {
            Ok(RaftResp::TransferLeader(r)) => r.map_err(unreachable),
            Ok(other) => Err(unreachable(unexpected(other))),
            Err(e) => Err(unreachable(format!(
                "{e:#} (a replica older than 1.28 cannot take over leadership)"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// The replica
// ---------------------------------------------------------------------------

/// What a follower answers reads from.
#[derive(Clone)]
pub struct Reads {
    pub cache: Arc<pumasi_proto::ha::ReadCache>,
    /// From a 1.19 leader.
    pub more: Option<Arc<pumasi_proto::ha::ReadMore>>,
}

/// This replica's Raft node and what goes with it.
pub struct Ha {
    pub raft: RaftNode,
    pub id: NodeId,
    pub endpoint: Endpoint,
    dir: PathBuf,
    seen: Seen,
    /// Replica ticket secrets this leader handed out, and until when.
    invites: Mutex<HashMap<Secret, Instant>>,
    /// Who may send Raft messages before this replica has a membership.
    join_peers: Mutex<HashSet<EndpointId>>,
    /// On a follower: the leader's latest [`RaftReq::Reads`] (1.12), with
    /// what [`RaftReq::ReadsMore`] adds (1.19).
    reads: Mutex<Option<(Instant, Reads)>>,
}

impl Ha {
    /// Starts the Raft node over `state_db`. With `bootstrap`, a cluster
    /// of this replica alone is initialized (replication turned on).
    pub async fn start(
        dir: &Path,
        endpoint: Endpoint,
        addr: EndpointAddr,
        state_db: Arc<Database>,
        bootstrap: bool,
    ) -> Result<Arc<Self>> {
        let id = node_id(&endpoint.id());
        let log = LogStore::open(&dir.join(RAFT_DB))?;
        let sm = StateMachine::new(state_db, dir);
        let seen: Seen = Default::default();
        let network = Network {
            endpoint: endpoint.clone(),
            seen: seen.clone(),
        };
        let raft = RaftNode::new(id, raft_config()?, network, log, sm)
            .await
            .map_err(|e| anyhow::anyhow!("start raft: {e}"))?;
        let join_peers = match std::fs::read_to_string(dir.join(JOIN_PEERS_FILE)) {
            Ok(text) => text
                .lines()
                .filter_map(|l| l.trim().parse::<EndpointId>().ok())
                .collect(),
            Err(_) => HashSet::new(),
        };
        let ha = Arc::new(Self {
            raft,
            id,
            endpoint: endpoint.clone(),
            dir: dir.to_path_buf(),
            seen,
            invites: Default::default(),
            join_peers: Mutex::new(join_peers),
            reads: Mutex::new(None),
        });
        if bootstrap && !ha.raft.is_initialized().await? {
            let mut members = BTreeMap::new();
            members.insert(id, Replica { addr: Some(addr) });
            ha.raft
                .initialize(members)
                .await
                .map_err(|e| anyhow::anyhow!("initialize raft: {e}"))?;
            info!("control plane replication turned on");
        }
        Ok(ha)
    }

    /// Whether this data directory has replication on.
    pub fn enabled_in(dir: &Path) -> bool {
        dir.join(RAFT_DB).exists()
    }

    /// Before a new replica first starts: who may talk Raft to it until it
    /// has a membership.
    pub fn prepare_join(dir: &Path, peers: &[EndpointId]) -> Result<()> {
        let text: String = peers.iter().map(|p| format!("{p}\n")).collect();
        std::fs::write(dir.join(JOIN_PEERS_FILE), text)?;
        // The log's existence marks replication as on.
        LogStore::open(&dir.join(RAFT_DB))?;
        Ok(())
    }

    pub fn metrics(&self) -> RaftMetrics<C> {
        self.raft.metrics().borrow_watched().clone()
    }

    pub fn is_leader(&self) -> bool {
        let m = self.raft.metrics();
        let m = m.borrow_watched();
        m.state == ServerState::Leader && m.current_leader == Some(self.id)
    }

    /// Every replica in the membership, with its address.
    pub fn members(&self) -> Vec<(NodeId, Replica)> {
        let m = self.raft.metrics();
        let m = m.borrow_watched();
        m.membership_config
            .membership()
            .nodes()
            .map(|(id, n)| (*id, n.clone()))
            .collect()
    }

    /// The replicas' addresses (this one's fresh).
    pub fn replica_addrs(&self) -> Vec<EndpointAddr> {
        let me = self.endpoint.addr();
        self.members()
            .into_iter()
            .filter_map(|(id, n)| {
                if id == self.id {
                    Some(me.clone())
                } else {
                    n.addr
                }
            })
            .collect()
    }

    pub fn leader_addr(&self) -> Option<EndpointAddr> {
        let leader = self.raft.metrics().borrow_watched().current_leader?;
        if leader == self.id {
            return Some(self.endpoint.addr());
        }
        self.members()
            .into_iter()
            .find(|(id, _)| *id == leader)
            .and_then(|(_, n)| n.addr)
    }

    /// Whether `peer` is a replica (or, before this replica has a
    /// membership, one it was told to trust).
    pub fn is_replica(&self, peer: &EndpointId) -> bool {
        let id = node_id(peer);
        let members = self.members();
        if members
            .iter()
            .any(|(m, n)| *m == id && n.addr.as_ref().is_none_or(|a| a.id == *peer))
        {
            return true;
        }
        members.is_empty() && self.join_peers.lock().unwrap().contains(peer)
    }

    /// The Raft state for `pumasi ha status`.
    pub fn view(&self) -> HaView {
        let m = self.metrics();
        let membership = m.membership_config.membership();
        let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
        let seen = self.seen.lock().unwrap().clone();
        let mut replicas: Vec<ReplicaView> = membership
            .nodes()
            .map(|(id, n)| ReplicaView {
                id: n
                    .addr
                    .as_ref()
                    .map(|a| a.id.to_string())
                    .unwrap_or_else(|| id.to_string()),
                voter: voters.contains(id),
                leader: m.current_leader == Some(*id),
                matched: if *id == self.id {
                    m.last_log_index
                } else {
                    m.replication
                        .as_ref()
                        .and_then(|r| r.get(id).cloned().flatten())
                        .map(|l| l.index)
                },
                last_seen_ms: if *id == self.id {
                    Some(0)
                } else {
                    seen.get(id).map(|t| t.elapsed().as_millis() as u64)
                },
            })
            .collect();
        replicas.sort_by(|a, b| b.leader.cmp(&a.leader).then(a.id.cmp(&b.id)));
        HaView {
            enabled: true,
            leader: self.endpoint.id().to_string(),
            term: m.current_term,
            committed: m.last_log_index,
            applied: m.last_applied.as_ref().map(|l| l.index),
            snapshot: m.snapshot.as_ref().map(|l| l.index),
            replicas,
        }
    }

    /// A one-time secret for a replica ticket.
    pub fn invite(&self, ttl: Duration) -> Secret {
        let s = pumasi_proto::new_secret();
        let mut inv = self.invites.lock().unwrap();
        inv.retain(|_, t| *t > Instant::now());
        inv.insert(s, Instant::now() + ttl);
        s
    }

    fn take_invite(&self, secret: &Secret) -> bool {
        let mut inv = self.invites.lock().unwrap();
        inv.retain(|_, t| *t > Instant::now());
        let found = inv.keys().find(|k| secrets_eq(k, secret)).copied();
        match found {
            Some(k) => {
                inv.remove(&k);
                true
            }
            None => false,
        }
    }

    /// Takes a snapshot of everything applied and drops the log before it,
    /// so a new replica starts from the snapshot (needed right after
    /// replication is turned on: the state from before is in no entry).
    pub async fn compact(&self) -> Result<()> {
        let applied = self
            .metrics()
            .last_applied
            .as_ref()
            .map(|l| l.index)
            .unwrap_or(0);
        let mut m = self.raft.metrics();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        // openraft ignores the trigger while a snapshot is being built (one
        // can start on its own right after replication is turned on), and
        // that one may end before `applied`: ask again until one covers it.
        loop {
            self.raft
                .trigger()
                .snapshot()
                .await
                .map_err(|e| anyhow::anyhow!("snapshot: {e}"))?;
            let until = (tokio::time::Instant::now() + Duration::from_secs(3)).min(deadline);
            let covered = tokio::time::timeout_at(until, async {
                loop {
                    if m.borrow_watched()
                        .snapshot
                        .as_ref()
                        .is_some_and(|s| s.index >= applied)
                    {
                        return true;
                    }
                    if m.changed().await.is_err() {
                        return false;
                    }
                }
            })
            .await;
            match covered {
                Ok(true) => break,
                Ok(false) => bail!("raft stopped while taking a snapshot"),
                Err(_) if tokio::time::Instant::now() >= deadline => {
                    bail!("timed out taking a snapshot")
                }
                Err(_) => {}
            }
        }
        self.raft
            .trigger()
            .purge_log(applied)
            .await
            .map_err(|e| anyhow::anyhow!("purge: {e}"))?;
        Ok(())
    }

    /// Adds a replica that joined with a ticket: as a learner until it
    /// has caught up, then as a voter.
    async fn add_replica(self: Arc<Self>, peer: EndpointId, addr: EndpointAddr) {
        let id = node_id(&peer);
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            match self
                .raft
                .add_learner(
                    id,
                    Replica {
                        addr: Some(addr.clone()),
                    },
                    true,
                )
                .await
            {
                Ok(_) => break,
                // Shut down (a crash or a stop): nothing more to add, and
                // this task must let go of the endpoint.
                Err(RaftError::Fatal(e)) => {
                    debug!(replica = %peer.fmt_short(), "not adding the replica: {e}");
                    return;
                }
                Err(e) if Instant::now() < deadline => {
                    debug!(replica = %peer.fmt_short(), "adding a learner: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => {
                    warn!(replica = %peer.fmt_short(), "could not add the replica: {e}");
                    return;
                }
            }
        }
        // Replicas joining at the same time each change the membership,
        // and Raft takes one change at a time: wait for the other one.
        loop {
            let voters = BTreeSet::from([id]);
            match self
                .raft
                .change_membership(ChangeMembers::AddVoterIds(voters), false)
                .await
            {
                Ok(_) => {
                    info!(replica = %peer.fmt_short(), "a control plane replica joined");
                    break;
                }
                Err(RaftError::Fatal(e)) => {
                    debug!(replica = %peer.fmt_short(), "not making the replica a voter: {e}");
                    break;
                }
                Err(e) if Instant::now() < deadline => {
                    debug!(replica = %peer.fmt_short(), "making the replica a voter: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => {
                    warn!(replica = %peer.fmt_short(), "could not make the replica a voter: {e}");
                    break;
                }
            }
        }
    }

    /// Takes a replica (id or prefix of its endpoint id) out of the
    /// membership.
    pub async fn remove(&self, prefix: &str) -> Result<()> {
        let prefix = prefix.trim();
        anyhow::ensure!(!prefix.is_empty(), "name a replica");
        let found: Vec<(NodeId, String)> = self
            .members()
            .into_iter()
            .map(|(id, n)| (id, n.addr.map(|a| a.id.to_string()).unwrap_or_default()))
            .filter(|(_, s)| s.starts_with(prefix))
            .collect();
        let (id, name) = match found.as_slice() {
            [one] => one.clone(),
            [] => bail!("no replica {prefix}"),
            _ => bail!("{prefix} matches more than one replica"),
        };
        let voters: BTreeSet<NodeId> = self
            .metrics()
            .membership_config
            .membership()
            .voter_ids()
            .collect();
        anyhow::ensure!(
            !(voters.len() == 1 && voters.contains(&id)),
            "{name} is the only voting replica"
        );
        let mut ids = BTreeSet::new();
        ids.insert(id);
        if voters.contains(&id) {
            self.change_membership(ChangeMembers::RemoveVoters(ids.clone()))
                .await
                .map_err(|e| anyhow::anyhow!("remove {name}: {e}"))?;
        }
        if self.members().iter().any(|(m, _)| *m == id) {
            self.change_membership(ChangeMembers::RemoveNodes(ids))
                .await
                .map_err(|e| anyhow::anyhow!("remove {name}: {e}"))?;
        }
        info!(replica = %name, "removed a control plane replica");
        Ok(())
    }

    /// One membership change. Raft takes one at a time, and another (a
    /// replica that just joined becoming a voter) may still be committing:
    /// wait for it rather than fail.
    async fn change_membership(
        &self,
        change: ChangeMembers<NodeId, Replica>,
    ) -> std::result::Result<(), RaftError<C, ClientWriteError<C>>> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.raft.change_membership(change.clone(), false).await {
                Ok(_) => return Ok(()),
                Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(
                    e @ (ChangeMembershipError::InProgress(_)
                    | ChangeMembershipError::UncommittedLeaderLog(_)),
                ))) if Instant::now() < deadline => {
                    debug!("waiting for a membership change to finish: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Serves another replica's connection on [`RAFT_ALPN`]. `tags` lists
    /// the file store's tags (on the leader).
    pub async fn serve(
        self: Arc<Self>,
        conn: Connection,
        cluster_key: [u8; 32],
        tags: impl AsyncTags,
    ) -> Result<()> {
        let peer = conn.remote_id();
        loop {
            let (mut send, mut recv) = match conn.accept_bi().await {
                Ok(s) => s,
                Err(_) => return Ok(()),
            };
            let req: RaftReq = match read_frame(&mut recv).await {
                Ok(r) => r,
                Err(e) => {
                    debug!("raft request: {e:#}");
                    continue;
                }
            };
            let this = self.clone();
            let tags = tags.clone();
            tokio::spawn(async move {
                let resp = this.handle(peer, req, cluster_key, tags).await;
                if write_frame(&mut send, &resp).await.is_ok() {
                    let _ = send.finish();
                }
            });
        }
    }

    async fn handle(
        self: Arc<Self>,
        peer: EndpointId,
        req: RaftReq,
        cluster_key: [u8; 32],
        tags: impl AsyncTags,
    ) -> RaftResp {
        if let RaftReq::Join { secret, addr } = req {
            return RaftResp::Join(self.join(peer, secret, addr, cluster_key).await);
        }
        if !self.is_replica(&peer) {
            return RaftResp::Refused("not a replica of this cluster".into());
        }
        match req {
            RaftReq::Append(r) => RaftResp::Append(
                self.raft
                    .append_entries(r)
                    .await
                    .map(AppendEntriesResponse::from)
                    .map_err(|e| e.to_string()),
            ),
            RaftReq::Vote(v) => RaftResp::Vote(
                self.raft
                    .vote(VoteRequest::new(v.vote, v.last_log_id))
                    .await
                    .map_err(|e| e.to_string()),
            ),
            RaftReq::VoteTransfer(r) => {
                RaftResp::Vote(self.raft.vote(r).await.map_err(|e| e.to_string()))
            }
            RaftReq::Snapshot(r) => RaftResp::Snapshot(
                self.raft
                    .install_snapshot(r)
                    .await
                    .map_err(|e| e.to_string()),
            ),
            RaftReq::TransferLeader(r) => RaftResp::TransferLeader(
                self.raft
                    .handle_transfer_leader(r)
                    .await
                    .map_err(|e| e.to_string()),
            ),
            RaftReq::Tags => match tags.list().await {
                Ok(t) => RaftResp::Tags(t),
                Err(e) => RaftResp::Refused(format!("{e:#}")),
            },
            RaftReq::Mirror => match self.leader_addr() {
                Some(leader) if leader.id != self.endpoint.id() => {
                    match tags.mirror(leader).await {
                        Ok(n) => RaftResp::Mirrored(n),
                        Err(e) => RaftResp::Refused(format!("{e:#}")),
                    }
                }
                _ => RaftResp::Refused("not a follower".into()),
            },
            RaftReq::Releases => match tags.releases() {
                Ok(r) => RaftResp::Releases(r),
                Err(e) => RaftResp::Refused(format!("{e:#}")),
            },
            RaftReq::ReleaseChunk { sha256, offset } => match tags.release_chunk(&sha256, offset) {
                Ok(b) => RaftResp::Chunk(b),
                Err(e) => RaftResp::Refused(format!("{e:#}")),
            },
            RaftReq::Reads(cache) => {
                // Only the leader's word counts.
                if self.leader_addr().is_some_and(|l| l.id == peer) && peer != self.endpoint.id() {
                    let reads = Reads {
                        cache: Arc::new(*cache),
                        more: None,
                    };
                    *self.reads.lock().unwrap() = Some((Instant::now(), reads));
                }
                RaftResp::Mirrored(0)
            }
            RaftReq::ReadsMore { cache, more } => {
                if self.leader_addr().is_some_and(|l| l.id == peer) && peer != self.endpoint.id() {
                    let reads = Reads {
                        cache: Arc::new(*cache),
                        more: Some(Arc::new(*more)),
                    };
                    *self.reads.lock().unwrap() = Some((Instant::now(), reads));
                }
                RaftResp::Mirrored(0)
            }
            RaftReq::Moved { addr, unix_ms, sig } => self.moved_to(peer, addr, unix_ms, sig).await,
            RaftReq::Version => RaftResp::Version(tags.version()),
            RaftReq::Turn { version } => RaftResp::Turn(tags.turn(peer, &version)),
            RaftReq::Join { .. } => unreachable!("handled above"),
        }
    }

    /// A replica's new address ([`RaftReq::Moved`]), on the leader: checked
    /// against the caller and its signature, then put in the membership.
    async fn moved_to(
        &self,
        peer: EndpointId,
        addr: EndpointAddr,
        unix_ms: u64,
        sig: Vec<u8>,
    ) -> RaftResp {
        if addr.id != peer {
            return RaftResp::Refused("the address is not the caller's".into());
        }
        let Ok(sig) = <[u8; 64]>::try_from(sig.as_slice()) else {
            return RaftResp::Refused("bad signature".into());
        };
        let sig = iroh::Signature::from_bytes(&sig);
        if peer.verify(&moved_bytes(&addr, unix_ms), &sig).is_err() {
            return RaftResp::Refused("bad signature".into());
        }
        let age = unix_ms.abs_diff(self::unix_ms());
        if age > MOVED_MAX_AGE.as_millis() as u64 {
            return RaftResp::Refused(
                "the signed address is too old (are the clocks right?)".into(),
            );
        }
        if !self.is_leader() {
            return RaftResp::Moved {
                updated: false,
                leader: self.leader_addr(),
            };
        }
        match self.set_address(node_id(&peer), addr).await {
            Ok(()) => RaftResp::Moved {
                updated: true,
                leader: None,
            },
            Err(e) => RaftResp::Refused(format!("{e:#}")),
        }
    }

    /// Puts `addr` in the membership for replica `id` (on the leader).
    async fn set_address(&self, id: NodeId, addr: EndpointAddr) -> Result<()> {
        let stored = self
            .members()
            .into_iter()
            .find(|(m, _)| *m == id)
            .context("not a replica of this cluster")?
            .1;
        if stored.addr.as_ref() == Some(&addr) {
            return Ok(());
        }
        let name = addr.id.fmt_short().to_string();
        let mut nodes = BTreeMap::new();
        nodes.insert(id, Replica { addr: Some(addr) });
        self.change_membership(ChangeMembers::SetNodes(nodes))
            .await
            .map_err(|e| anyhow::anyhow!("update the address of {name}: {e}"))?;
        info!(replica = %name, "a control plane replica moved; its address is updated");
        Ok(())
    }

    /// Makes sure the membership has an address that reaches this replica
    /// (1.19): when the one there shares nothing with where this replica is
    /// now, it tells the leader (or is the leader and writes it). `true`
    /// when it changed the membership.
    pub async fn announce_address(&self) -> Result<bool> {
        let me = self.endpoint.addr();
        let Some(stored) = self
            .members()
            .into_iter()
            .find(|(id, _)| *id == self.id)
            .and_then(|(_, n)| n.addr)
        else {
            return Ok(false);
        };
        if !moved(&stored, &me) {
            return Ok(false);
        }
        if self.is_leader() {
            self.set_address(self.id, me).await?;
            return Ok(true);
        }
        let unix_ms = self::unix_ms();
        let sig = self.endpoint.secret_key().sign(&moved_bytes(&me, unix_ms));
        let req = RaftReq::Moved {
            addr: me,
            unix_ms,
            sig: sig.to_bytes().to_vec(),
        };
        // The leader if this replica knows it, else whoever answers.
        let mut queue: Vec<EndpointAddr> = self
            .members()
            .into_iter()
            .filter(|(id, _)| *id != self.id)
            .filter_map(|(_, n)| n.addr)
            .collect();
        if let Some(l) = self.leader_addr().filter(|l| l.id != self.endpoint.id()) {
            queue.retain(|a| a.id != l.id);
            queue.push(l);
        }
        let mut tried = HashSet::new();
        let mut last = anyhow::anyhow!("no other replica to ask");
        while let Some(target) = queue.pop() {
            if !tried.insert(target.id) {
                continue;
            }
            match self.ask(target.clone(), &req, Duration::from_secs(5)).await {
                Ok(RaftResp::Moved { updated: true, .. }) => return Ok(true),
                Ok(RaftResp::Moved {
                    updated: false,
                    leader,
                }) => {
                    last = anyhow::anyhow!("{} is not the leader", target.id.fmt_short());
                    if let Some(l) = leader.filter(|l| l.id != self.endpoint.id()) {
                        tried.remove(&l.id);
                        queue.push(l);
                    }
                }
                Ok(RaftResp::Refused(why)) => last = anyhow::anyhow!("{why}"),
                Ok(other) => last = anyhow::anyhow!("unexpected answer {other:?}"),
                Err(e) => {
                    last = e.context(format!(
                        "{} did not answer (down, or older than 1.19)",
                        target.id.fmt_short()
                    ))
                }
            }
        }
        Err(last)
    }

    async fn join(
        self: Arc<Self>,
        peer: EndpointId,
        secret: Secret,
        addr: EndpointAddr,
        cluster_key: [u8; 32],
    ) -> JoinReply {
        if !self.is_leader() {
            return JoinReply::NotLeader {
                leader: self.leader_addr(),
            };
        }
        if addr.id != peer {
            return JoinReply::Rejected("the address is not the caller's".into());
        }
        if !self.take_invite(&secret) {
            return JoinReply::Rejected(
                "invalid replica ticket (wrong, used, expired, or made by another leader)".into(),
            );
        }
        info!(replica = %peer.fmt_short(), "a control plane replica is joining");
        let mut replicas = self.replica_addrs();
        replicas.push(addr.clone());
        tokio::spawn(self.clone().add_replica(peer, addr));
        JoinReply::Accepted {
            cluster_key,
            leader: self.endpoint.addr(),
            replicas,
        }
    }

    /// Hands the leader's store writes to Raft, in order, several store
    /// calls per entry. Ends when this replica stops being the leader.
    pub async fn replicate(self: Arc<Self>, pipe: store::Pipe) {
        const MAX_ENTRY: usize = 16 * 1024 * 1024;
        let store::Pipe { mut rx, in_flight } = pipe;
        while let Some((mut last, first)) = rx.recv().await {
            let mut ops = first;
            let mut size: usize = ops.iter().map(op_size).sum();
            while size < MAX_ENTRY {
                match rx.try_recv() {
                    Ok((n, more)) => {
                        size += more.iter().map(op_size).sum::<usize>();
                        ops.extend(more);
                        last = n;
                    }
                    Err(_) => break,
                }
            }
            // `client_write` returns once the entry is applied here.
            if let Err(e) = self.raft.client_write(Request(ops)).await {
                warn!("could not replicate a state change: {e}");
                in_flight.applied(u64::MAX);
                return;
            }
            in_flight.applied(last);
        }
        in_flight.applied(u64::MAX);
    }

    /// Asks every follower to copy the leader's file store now (1.8).
    /// Returns how many did within `wait`.
    pub async fn mirror_followers(&self, wait: Duration) -> usize {
        let followers: Vec<EndpointAddr> = self
            .members()
            .into_iter()
            .filter(|(id, _)| *id != self.id)
            .filter_map(|(_, n)| n.addr)
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for addr in followers {
            let endpoint = self.endpoint.clone();
            set.spawn(async move {
                let r: Result<usize> = async {
                    let conn = endpoint.connect(addr, RAFT_ALPN).await?;
                    let resp = call(&conn, &RaftReq::Mirror).await;
                    conn.close(0u32.into(), b"done");
                    match resp? {
                        RaftResp::Mirrored(n) => Ok(n),
                        RaftResp::Refused(why) => bail!("{why}"),
                        other => bail!("unexpected answer {other:?}"),
                    }
                }
                .await;
                r
            });
        }
        let mut ok = 0;
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Some(r)) = tokio::time::timeout_at(deadline, set.join_next()).await {
            match r {
                Ok(Ok(_)) => ok += 1,
                Ok(Err(e)) => debug!("a follower did not copy the store: {e:#}"),
                Err(_) => {}
            }
        }
        ok
    }

    pub async fn shutdown(&self) {
        let _ = self.raft.shutdown().await;
    }

    /// The leader's read cache, while it is fresh and this replica is a
    /// follower of a known leader (1.12).
    pub fn fresh_reads(&self) -> Option<Reads> {
        if self.is_leader() || self.leader_addr().is_none() {
            return None;
        }
        let guard = self.reads.lock().unwrap();
        let (at, reads) = guard.as_ref()?;
        (at.elapsed() < Duration::from_millis(pumasi_proto::ha::READ_CACHE_FRESH_MS))
            .then(|| reads.clone())
    }

    /// Sends the read cache to every follower, keeping one connection to
    /// each in `conns` (1.12). Fire and forget: a follower that misses one
    /// gets the next, two seconds later.
    pub async fn push_reads(
        &self,
        cache: pumasi_proto::ha::ReadCache,
        more: pumasi_proto::ha::ReadMore,
        conns: &mut HashMap<EndpointId, Connection>,
    ) {
        let followers: Vec<EndpointAddr> = self
            .members()
            .into_iter()
            .filter(|(id, _)| *id != self.id)
            .filter_map(|(_, n)| n.addr)
            .collect();
        conns.retain(|id, c| c.close_reason().is_none() && followers.iter().any(|f| f.id == *id));
        let req = RaftReq::ReadsMore {
            cache: Box::new(cache),
            more: Box::new(more),
        };
        for addr in followers {
            let conn = match conns.get(&addr.id) {
                Some(c) => c.clone(),
                None => match tokio::time::timeout(
                    Duration::from_secs(3),
                    self.endpoint.connect(addr.clone(), RAFT_ALPN),
                )
                .await
                {
                    Ok(Ok(c)) => {
                        conns.insert(addr.id, c.clone());
                        c
                    }
                    _ => continue,
                },
            };
            let sent: Result<()> = async {
                let (mut send, _recv) = conn.open_bi().await?;
                write_frame(&mut send, &req).await?;
                send.finish()?;
                Ok(())
            }
            .await;
            if let Err(e) = sent {
                debug!("read cache to {}: {e:#}", addr.id.fmt_short());
                conns.remove(&addr.id);
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// One request to the replica at `addr`, on its own connection.
    async fn ask(&self, addr: EndpointAddr, req: &RaftReq, ttl: Duration) -> Result<RaftResp> {
        let conn = tokio::time::timeout(ttl, self.endpoint.connect(addr, RAFT_ALPN))
            .await
            .context("timed out connecting")??;
        let resp = tokio::time::timeout(ttl, call(&conn, req)).await;
        conn.close(0u32.into(), b"done");
        resp.context("no answer in time")?
    }

    /// What every other replica runs (1.13): `None` for one that did not
    /// answer (down, or older than 1.13).
    pub async fn versions(
        &self,
    ) -> Vec<(EndpointId, Option<pumasi_proto::release::ReplicaVersion>)> {
        let others: Vec<EndpointAddr> = self
            .members()
            .into_iter()
            .filter(|(id, _)| *id != self.id)
            .filter_map(|(_, n)| n.addr)
            .collect();
        let asks = others.into_iter().map(|addr| async move {
            let id = addr.id;
            let v = match self
                .ask(addr, &RaftReq::Version, Duration::from_secs(5))
                .await
            {
                Ok(RaftResp::Version(v)) => Some(v),
                Ok(other) => {
                    debug!("version of {}: {other:?}", id.fmt_short());
                    None
                }
                Err(e) => {
                    debug!("version of {}: {e:#}", id.fmt_short());
                    None
                }
            };
            (id, v)
        });
        n0_future::join_all(asks).await
    }

    /// Asks the leader whether this follower may restart into `version`
    /// now (1.13).
    pub async fn ask_turn(&self, version: &str) -> Result<(), String> {
        let leader = self
            .leader_addr()
            .ok_or_else(|| "no leader is known".to_string())?;
        if leader.id == self.endpoint.id() {
            return Err("this replica leads".into());
        }
        let req = RaftReq::Turn {
            version: version.to_string(),
        };
        match self.ask(leader, &req, Duration::from_secs(10)).await {
            Ok(RaftResp::Turn(r)) => r,
            Ok(RaftResp::Refused(why)) => Err(why),
            Ok(other) => Err(format!("unexpected answer {other:?}")),
            Err(e) => Err(format!(
                "the leader did not answer ({e:#}); it may be older than 1.13"
            )),
        }
    }

    /// The replica a leadership transfer should go to (1.28): the one named
    /// by `to` (endpoint id or prefix), or else the voting follower with
    /// the most of the log that answered lately.
    pub fn transfer_target(&self, to: Option<&str>) -> Result<(NodeId, EndpointAddr)> {
        anyhow::ensure!(self.is_leader(), "this replica does not lead");
        let m = self.metrics();
        let voters: BTreeSet<NodeId> = m.membership_config.membership().voter_ids().collect();
        let seen = self.seen.lock().unwrap().clone();
        let mut candidates: Vec<(NodeId, EndpointAddr, u64, bool)> = self
            .members()
            .into_iter()
            .filter(|(id, _)| *id != self.id && voters.contains(id))
            .filter_map(|(id, n)| {
                let matched = m
                    .replication
                    .as_ref()
                    .and_then(|r| r.get(&id).cloned().flatten())
                    .map_or(0, |l| l.index);
                let up = seen
                    .get(&id)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                Some((id, n.addr?, matched, up))
            })
            .collect();
        if let Some(prefix) = to.map(str::trim).filter(|p| !p.is_empty()) {
            candidates.retain(|(_, a, _, _)| a.id.to_string().starts_with(prefix));
            match candidates.as_slice() {
                [] => bail!("no other voting replica {prefix}"),
                [(_, _, _, false)] => bail!("replica {prefix} does not answer"),
                [(id, addr, _, true)] => return Ok((*id, addr.clone())),
                _ => bail!("{prefix} matches more than one replica"),
            }
        }
        candidates
            .into_iter()
            .filter(|c| c.3)
            .max_by_key(|c| c.2)
            .map(|(id, addr, _, _)| (id, addr))
            .context("no other voting replica answers to take over")
    }

    /// Hands leadership to replica `id` and waits until another replica
    /// leads (1.28, openraft 0.10's leadership transfer). Returns the new
    /// leader's address. A replica older than 1.28 cannot take over: the
    /// transfer then times out and this replica keeps leading.
    pub async fn transfer_to(&self, id: NodeId) -> Result<Option<EndpointAddr>> {
        self.raft
            .trigger()
            .transfer_leader(id)
            .await
            .map_err(|e| anyhow::anyhow!("transfer leadership: {e}"))?;
        let mut m = self.raft.metrics();
        let done = tokio::time::timeout(TRANSFER_TIMEOUT, async {
            loop {
                {
                    let now = m.borrow_watched();
                    if now.current_leader.is_some_and(|l| l != self.id)
                        && now.state != ServerState::Leader
                    {
                        return true;
                    }
                }
                if m.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await;
        match done {
            Ok(true) => Ok(self.leader_addr()),
            Ok(false) => bail!("raft stopped during the transfer"),
            Err(_) => bail!(
                "no other replica took over within {}s (is it older than 1.28?)",
                TRANSFER_TIMEOUT.as_secs()
            ),
        }
    }

    /// Whether this replica is caught up with a leader it knows, or leads.
    pub fn in_step(&self) -> bool {
        let m = self.metrics();
        let Some(leader) = m.current_leader else {
            return false;
        };
        if leader == self.id {
            return m.state == ServerState::Leader;
        }
        // Follows a leader and has applied (nearly) all of its log.
        m.last_applied.as_ref().map(|l| l.index) >= m.last_log_index.map(|i| i.saturating_sub(64))
    }
}

fn op_size(op: &Op) -> usize {
    match op {
        Op::Put { key, value, .. } => key.len() + value.len() + 8,
        Op::Del { key, .. } => key.len() + 8,
    }
}

/// Lists the file store's tags (name, root), for followers' copies, and
/// the release binaries; copies the leader's on a follower.
pub trait AsyncTags: Clone + Send + Sync + 'static {
    fn list(&self) -> impl std::future::Future<Output = Result<Vec<(String, BlobHash)>>> + Send;
    /// On a follower: one copy pass from the leader at `leader`.
    fn mirror(
        &self,
        leader: EndpointAddr,
    ) -> impl std::future::Future<Output = Result<usize>> + Send;
    /// On the leader: the rollout's binaries (SHA-256, size).
    fn releases(&self) -> Result<Vec<([u8; 32], u64)>>;
    fn release_chunk(&self, sha256: &[u8; 32], offset: u64) -> Result<Vec<u8>>;
    /// What this replica runs (1.13).
    fn version(&self) -> pumasi_proto::release::ReplicaVersion;
    /// On the leader: whether replica `peer` may restart into `version`
    /// now (1.13).
    fn turn(&self, peer: EndpointId, version: &str) -> Result<(), String>;
}

/// Asks the replicas in `candidates` to let this one join, following
/// redirects to the leader.
pub async fn request_join(
    endpoint: &Endpoint,
    addr: EndpointAddr,
    candidates: &[EndpointAddr],
    secret: Secret,
) -> Result<([u8; 32], EndpointAddr, Vec<EndpointAddr>)> {
    let mut queue: Vec<EndpointAddr> = candidates.to_vec();
    let mut tried: HashSet<EndpointId> = HashSet::new();
    let mut last_err = anyhow::anyhow!("the ticket names no control plane");
    while let Some(target) = queue.pop() {
        if !tried.insert(target.id) {
            continue;
        }
        let conn = match tokio::time::timeout(
            Duration::from_secs(15),
            endpoint.connect(target.clone(), RAFT_ALPN),
        )
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                last_err = anyhow::anyhow!("{}: {e}", target.id.fmt_short());
                continue;
            }
            Err(_) => {
                last_err = anyhow::anyhow!("{}: timed out", target.id.fmt_short());
                continue;
            }
        };
        let resp = call(
            &conn,
            &RaftReq::Join {
                secret,
                addr: addr.clone(),
            },
        )
        .await;
        conn.close(0u32.into(), b"done");
        match resp {
            Ok(RaftResp::Join(JoinReply::Accepted {
                cluster_key,
                leader,
                replicas,
            })) => return Ok((cluster_key, leader, replicas)),
            Ok(RaftResp::Join(JoinReply::NotLeader { leader })) => match leader {
                Some(l) => {
                    tried.remove(&l.id);
                    queue.push(l);
                    last_err = anyhow::anyhow!("{} is not the leader", target.id.fmt_short());
                }
                None => {
                    last_err = anyhow::anyhow!(
                        "{} is not the leader and knows no leader (is a majority of replicas up?)",
                        target.id.fmt_short()
                    )
                }
            },
            Ok(RaftResp::Join(JoinReply::Rejected(why))) => bail!("{why}"),
            Ok(other) => last_err = anyhow::anyhow!("unexpected answer {other:?}"),
            Err(e) => last_err = e,
        }
    }
    Err(last_err.context("could not join the control plane"))
}

/// Followers copy the leader's file store: every tagged collection, then
/// the same tags, so a new leader has the data its state refers to.
pub mod mirror {
    use super::*;
    use crate::files::FileStore;
    use pumasi_proto::{BLOBS_ALPN, blobs};

    /// One pass: fetch what is missing from the leader at `leader`.
    pub async fn sync(
        endpoint: &Endpoint,
        files: &FileStore,
        leader: EndpointAddr,
    ) -> Result<usize> {
        let conn = tokio::time::timeout(
            Duration::from_secs(15),
            endpoint.connect(leader.clone(), RAFT_ALPN),
        )
        .await
        .context("timed out")??;
        let tags = match call(&conn, &RaftReq::Tags).await? {
            RaftResp::Tags(t) => t,
            RaftResp::Refused(why) => bail!("{why}"),
            other => bail!("unexpected answer {other:?}"),
        };
        conn.close(0u32.into(), b"done");
        let mut fetched = 0;
        let mut blobs_conn: Option<Connection> = None;
        let mut have: Vec<(String, BlobHash)> = Vec::new();
        for (name, root) in tags {
            let hash = blobs::to_hash(&root);
            let (_, complete) = blobs::missing(files.api(), hash).await?;
            if !complete {
                let c = match &blobs_conn {
                    Some(c) if c.close_reason().is_none() => c.clone(),
                    _ => {
                        let c = tokio::time::timeout(
                            Duration::from_secs(15),
                            endpoint.connect(leader.clone(), BLOBS_ALPN),
                        )
                        .await
                        .context("timed out")??;
                        blobs_conn = Some(c.clone());
                        c
                    }
                };
                match blobs::fetch(files.api(), c, hash).await {
                    Ok(_) => fetched += 1,
                    Err(e) => {
                        debug!(tag = %name, "copy from the leader: {e:#}");
                        continue;
                    }
                }
            }
            have.push((name, root));
        }
        if let Some(c) = blobs_conn {
            c.close(0u32.into(), b"done");
        }
        files.reconcile(&have).await?;
        Ok(fetched)
    }

    /// Copies the leader's release binaries (1.8), so a rollout continues
    /// after a failover; drops binaries the leader no longer offers.
    pub async fn sync_releases(
        endpoint: &Endpoint,
        releases: &crate::rollout::ReleaseStore,
        leader: EndpointAddr,
    ) -> Result<usize> {
        const CHUNK: u64 = 4 << 20;
        let conn = tokio::time::timeout(
            Duration::from_secs(15),
            endpoint.connect(leader.clone(), RAFT_ALPN),
        )
        .await
        .context("timed out")??;
        let list = match call(&conn, &RaftReq::Releases).await? {
            RaftResp::Releases(l) => l,
            RaftResp::Refused(why) => bail!("{why}"),
            other => bail!("unexpected answer {other:?}"),
        };
        let mut copied = 0;
        for (sha, size) in &list {
            if releases.has(sha, *size) {
                continue;
            }
            let mut offset = 0;
            while offset < *size {
                let bytes = match call(
                    &conn,
                    &RaftReq::ReleaseChunk {
                        sha256: *sha,
                        offset,
                    },
                )
                .await?
                {
                    RaftResp::Chunk(b) if !b.is_empty() => b,
                    RaftResp::Refused(why) => bail!("{why}"),
                    other => bail!("unexpected answer {other:?}"),
                };
                let len = (bytes.len() as u64).min(CHUNK);
                offset = releases.upload(sha, *size, offset, &bytes[..len as usize])?;
            }
            copied += 1;
        }
        conn.close(0u32.into(), b"done");
        let keep: Vec<[u8; 32]> = list.iter().map(|(s, _)| *s).collect();
        releases.prune(&keep);
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openraft::{LogId, vote::leader_id_adv::CommittedLeaderId};

    fn log_id(index: u64, leader: NodeId) -> RaftLogId {
        LogId::new(
            CommittedLeaderId {
                term: 3,
                node_id: leader,
            },
            index,
        )
    }

    fn entry(index: u64, leader: NodeId) -> RaftEntry {
        openraft::Entry {
            log_id: log_id(index, leader),
            payload: EntryPayload::Blank,
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pumasi-ha-{name}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The purge point comes back as written, whatever the leader's node
    /// id (an id read as the index made restarts fail, 1.13).
    #[tokio::test]
    async fn the_purge_point_survives_a_restart() {
        let dir = temp("purge");
        let path = dir.join(RAFT_DB);
        // A real node id: the first 8 bytes of an endpoint id.
        let leader: NodeId = 31_975_955_732_986_110;
        {
            let mut log = LogStore::open(&path).unwrap();
            let tx = log.db.begin_write().unwrap();
            {
                let mut t = tx.open_table(LOG).unwrap();
                for i in 1..=5 {
                    t.insert(i, enc(&entry(i, leader)).as_slice()).unwrap();
                }
            }
            tx.commit().unwrap();
            log.purge(log_id(2, leader)).await.unwrap();
        }
        let mut log = LogStore::open(&path).unwrap();
        let st = log.get_log_state().await.unwrap();
        assert_eq!(st.last_purged_log_id, Some(log_id(2, leader)));
        assert_eq!(st.last_log_id, Some(log_id(5, leader)));
        let rest = log.try_get_log_entries(3..=5).await.unwrap();
        assert_eq!(rest.len(), 3);
        // Truncating after 3 keeps 3.
        log.truncate_after(Some(log_id(3, leader))).await.unwrap();
        assert_eq!(
            log.get_log_state().await.unwrap().last_log_id,
            Some(log_id(3, leader))
        );
        // Purged up to the last entry: the purge point is the last log id.
        log.purge(log_id(3, leader)).await.unwrap();
        let st = log.get_log_state().await.unwrap();
        assert_eq!(st.last_log_id, Some(log_id(3, leader)));
        assert_eq!(st.last_purged_log_id, Some(log_id(3, leader)));
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.27's Raft types: openraft 0.9 with the same application types.
    mod old {
        use super::super::{Replica, Request};
        use iroh::EndpointAddr;
        use pumasi_proto::Secret;
        use serde::{Deserialize, Serialize};
        use std::io::Cursor;

        openraft09::declare_raft_types!(
            pub Old:
                D = Request,
                R = (),
                NodeId = u64,
                Node = Replica,
        );
        pub type N = u64;

        /// [`super::super::RaftReq`] as 1.27 has it, up to the variants
        /// 1.28 added.
        #[allow(dead_code)]
        #[derive(Debug, Serialize, Deserialize)]
        pub enum RaftReq {
            Append(openraft09::raft::AppendEntriesRequest<Old>),
            Vote(openraft09::raft::VoteRequest<N>),
            Snapshot(openraft09::raft::InstallSnapshotRequest<Old>),
            Join { secret: Secret, addr: EndpointAddr },
            Tags,
            Mirror,
            Releases,
            ReleaseChunk { sha256: [u8; 32], offset: u64 },
            Reads(Box<pumasi_proto::ha::ReadCache>),
            Version,
            Turn { version: String },
        }

        #[allow(dead_code)]
        #[derive(Debug, Serialize, Deserialize)]
        pub enum RaftResp {
            Append(
                Result<openraft09::raft::AppendEntriesResponse<N>, openraft09::error::RaftError<N>>,
            ),
            Vote(Result<openraft09::raft::VoteResponse<N>, openraft09::error::RaftError<N>>),
            Snapshot(
                Result<
                    openraft09::raft::InstallSnapshotResponse<N>,
                    openraft09::error::RaftError<N, openraft09::error::InstallSnapshotError>,
                >,
            ),
        }

        #[derive(Serialize, Deserialize)]
        pub struct StoredSnapshot {
            pub meta: openraft09::SnapshotMeta<N, Replica>,
            pub data: Vec<u8>,
        }
    }

    fn old_log_id(index: u64, leader: u64) -> openraft09::LogId<u64> {
        openraft09::LogId::new(openraft09::CommittedLeaderId::new(3, leader), index)
    }

    fn old_vote(leader: u64) -> openraft09::Vote<u64> {
        let mut v = openraft09::Vote::new(3, leader);
        v.commit();
        v
    }

    fn members() -> (BTreeSet<u64>, BTreeMap<u64, Replica>) {
        let key = iroh::SecretKey::from_bytes(&[7; 32]);
        let addr = EndpointAddr::new(key.public()).with_ip_addr("192.0.2.1:4433".parse().unwrap());
        let mut nodes = BTreeMap::new();
        nodes.insert(1, Replica { addr: Some(addr) });
        nodes.insert(2, Replica::default());
        (BTreeSet::from([1, 2]), nodes)
    }

    fn old_entries() -> Vec<openraft09::Entry<old::Old>> {
        let (voters, nodes) = members();
        vec![
            openraft09::Entry {
                log_id: old_log_id(5, 1),
                payload: openraft09::EntryPayload::Blank,
            },
            openraft09::Entry {
                log_id: old_log_id(6, 1),
                payload: openraft09::EntryPayload::Normal(Request(vec![Op::Del {
                    table: 3,
                    key: b"j1".to_vec(),
                }])),
            },
            openraft09::Entry {
                log_id: old_log_id(7, 1),
                payload: openraft09::EntryPayload::Membership(openraft09::Membership::new(
                    vec![voters],
                    nodes,
                )),
            },
        ]
    }

    fn roundtrip<A: Serialize, B: serde::de::DeserializeOwned>(a: &A) -> B {
        postcard::from_bytes(&postcard::to_stdvec(a).unwrap()).unwrap()
    }

    /// Every Raft message and answer a 1.27 replica sends reads in 1.28,
    /// and the other way round, so a rolling upgrade keeps one cluster.
    #[test]
    fn raft_messages_cross_versions() {
        // AppendEntries, 1.27 -> 1.28.
        let old = old::RaftReq::Append(openraft09::raft::AppendEntriesRequest {
            vote: old_vote(1),
            prev_log_id: Some(old_log_id(4, 1)),
            entries: old_entries(),
            leader_commit: Some(old_log_id(4, 1)),
        });
        let RaftReq::Append(new) = roundtrip(&old) else {
            panic!("not an append")
        };
        assert_eq!(new.vote.leader_id.term, 3);
        assert!(new.vote.committed);
        assert_eq!(new.prev_log_id, Some(log_id(4, 1)));
        assert_eq!(new.entries.len(), 3);
        assert!(matches!(&new.entries[1].payload, EntryPayload::Normal(r) if r.0.len() == 1));
        let EntryPayload::Membership(m) = &new.entries[2].payload else {
            panic!("not a membership")
        };
        assert_eq!(m.voter_ids().collect::<Vec<_>>(), vec![1, 2]);
        assert!(m.get_node(&1).unwrap().addr.is_some());
        // ... and back, 1.28 -> 1.27.
        let old: old::RaftReq = roundtrip(&RaftReq::Append(new));
        let old::RaftReq::Append(back) = old else {
            panic!("not an append")
        };
        assert_eq!(
            format!("{:?}", back.entries),
            format!("{:?}", old_entries())
        );
        assert_eq!(back.vote, old_vote(1));

        // Votes both ways.
        let old = old::RaftReq::Vote(openraft09::raft::VoteRequest::new(
            openraft09::Vote::new(4, 2),
            Some(old_log_id(7, 1)),
        ));
        let RaftReq::Vote(v) = roundtrip(&old) else {
            panic!("not a vote")
        };
        assert_eq!(v.vote.leader_id.node_id, 2);
        assert_eq!(v.last_log_id, Some(log_id(7, 1)));
        let old::RaftReq::Vote(back) = roundtrip(&RaftReq::Vote(v)) else {
            panic!("not a vote")
        };
        assert_eq!(back.vote, openraft09::Vote::new(4, 2));

        // The answers.
        let old = old::RaftResp::Vote(Ok(openraft09::raft::VoteResponse {
            vote: openraft09::Vote::new(4, 2),
            vote_granted: true,
            last_log_id: Some(old_log_id(7, 1)),
        }));
        let RaftResp::Vote(Ok(r)) = roundtrip(&old) else {
            panic!("not a vote answer")
        };
        assert!(r.vote_granted);
        let old::RaftResp::Vote(Ok(back)) = roundtrip(&RaftResp::Vote(Ok(r))) else {
            panic!("not a vote answer")
        };
        assert_eq!(back.last_log_id, Some(old_log_id(7, 1)));
        let answers = || {
            [
                (openraft09::raft::AppendEntriesResponse::Success, "Success"),
                (
                    openraft09::raft::AppendEntriesResponse::Conflict,
                    "Conflict",
                ),
                (
                    openraft09::raft::AppendEntriesResponse::PartialSuccess(Some(old_log_id(6, 1))),
                    "PartialSuccess",
                ),
                (
                    openraft09::raft::AppendEntriesResponse::HigherVote(old_vote(9)),
                    "HigherVote",
                ),
            ]
        };
        for ((old, want), (again, _)) in answers().into_iter().zip(answers()) {
            let RaftResp::Append(Ok(new)) = roundtrip(&old::RaftResp::Append(Ok(again))) else {
                panic!("not an append answer")
            };
            assert!(format!("{new:?}").starts_with(want), "{new:?}");
            let old::RaftResp::Append(Ok(back)) = roundtrip(&RaftResp::Append(Ok(new))) else {
                panic!("not an append answer")
            };
            assert_eq!(back, old);
        }

        // Snapshot chunks and their answer.
        let (voters, nodes) = members();
        let old = old::RaftReq::Snapshot(openraft09::raft::InstallSnapshotRequest {
            vote: old_vote(1),
            meta: openraft09::SnapshotMeta {
                last_log_id: Some(old_log_id(7, 1)),
                last_membership: openraft09::StoredMembership::new(
                    Some(old_log_id(7, 1)),
                    openraft09::Membership::new(vec![voters], nodes),
                ),
                snapshot_id: "7-1700000000".into(),
            },
            offset: 4096,
            data: vec![1, 2, 3],
            done: true,
        });
        let RaftReq::Snapshot(new) = roundtrip(&old) else {
            panic!("not a snapshot chunk")
        };
        assert_eq!(new.meta.snapshot_id, "7-1700000000");
        assert_eq!((new.offset, new.done, new.data.len()), (4096, true, 3));
        let old::RaftReq::Snapshot(back) = roundtrip(&RaftReq::Snapshot(new)) else {
            panic!("not a snapshot chunk")
        };
        assert_eq!(back.meta.snapshot_id, "7-1700000000");
        let old = old::RaftResp::Snapshot(Ok(openraft09::raft::InstallSnapshotResponse {
            vote: old_vote(1),
        }));
        let RaftResp::Snapshot(Ok(r)) = roundtrip(&old) else {
            panic!("not a snapshot answer")
        };
        assert!(r.vote.committed);

        // 1.27 replicas still read the requests they know after 1.28
        // added variants.
        let old::RaftReq::Turn { version } = roundtrip(&RaftReq::Turn {
            version: "1.28.0".into(),
        }) else {
            panic!("not a turn")
        };
        assert_eq!(version, "1.28.0");
    }

    /// A replica's log, vote and state written by 1.27 open in 1.28 as
    /// they are: nothing to move over on first start.
    #[tokio::test]
    async fn stored_state_from_1_27_opens() {
        let dir = temp("from127");
        let (voters, nodes) = members();
        let old_membership = openraft09::StoredMembership::<u64, Replica>::new(
            Some(old_log_id(7, 1)),
            openraft09::Membership::new(vec![voters], nodes),
        );
        // The log store, as 1.27 wrote it.
        {
            let db = Database::create(dir.join(RAFT_DB)).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut t = tx.open_table(LOG).unwrap();
                for e in old_entries() {
                    t.insert(e.log_id.index, enc(&e).as_slice()).unwrap();
                }
                let mut m = tx.open_table(LOG_META).unwrap();
                m.insert(VOTE, enc(&old_vote(1)).as_slice()).unwrap();
                m.insert(COMMITTED, enc(&Some(old_log_id(7, 1))).as_slice())
                    .unwrap();
                m.insert(PURGED, enc(&Some(old_log_id(4, 1))).as_slice())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        // The state database's applied log id and membership, and a
        // snapshot file.
        let state = Arc::new(Database::create(dir.join("state.redb")).unwrap());
        {
            let tx = state.begin_write().unwrap();
            {
                let mut t = tx.open_table(SM_META).unwrap();
                t.insert(APPLIED, enc(&Some(old_log_id(7, 1))).as_slice())
                    .unwrap();
                t.insert(MEMBERSHIP, enc(&old_membership).as_slice())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        let dump = {
            let tx = state.begin_read().unwrap();
            store::dump(&tx).unwrap()
        };
        std::fs::write(
            dir.join(SNAPSHOT_FILE),
            enc(&old::StoredSnapshot {
                meta: openraft09::SnapshotMeta {
                    last_log_id: Some(old_log_id(7, 1)),
                    last_membership: old_membership.clone(),
                    snapshot_id: "7-1700000000".into(),
                },
                data: enc(&dump),
            }),
        )
        .unwrap();

        let mut log = LogStore::open(&dir.join(RAFT_DB)).unwrap();
        let st = log.get_log_state().await.unwrap();
        assert_eq!(st.last_purged_log_id, Some(log_id(4, 1)));
        assert_eq!(st.last_log_id, Some(log_id(7, 1)));
        let vote = log.read_vote().await.unwrap().unwrap();
        assert!(vote.committed && vote.leader_id.node_id == 1);
        assert_eq!(log.read_committed().await.unwrap(), Some(log_id(7, 1)));
        let entries = log.try_get_log_entries(5..=7).await.unwrap();
        assert!(matches!(entries[2].payload, EntryPayload::Membership(_)));

        let mut sm = StateMachine::new(state, &dir);
        let (applied, membership) = sm.applied_state().await.unwrap();
        assert_eq!(applied, Some(log_id(7, 1)));
        assert_eq!(membership.voter_ids().collect::<Vec<_>>(), vec![1, 2]);
        let snap = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(7, 1)));
        // What 1.28 writes, 1.27 reads back (a downgrade is not planned,
        // but a 1.27 follower installs a 1.28 leader's snapshot).
        let built = sm.build().unwrap();
        let back: old::StoredSnapshot =
            dec(&std::fs::read(dir.join(SNAPSHOT_FILE)).unwrap()).unwrap();
        assert_eq!(back.meta.last_log_id, Some(old_log_id(7, 1)));
        assert_eq!(built.meta.last_membership.voter_ids().count(), 2);
        drop(log);
        drop(sm);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
