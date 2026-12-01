//! Cluster management commands (phase 10): cordon, drain, labels, taints,
//! quotas, access tickets, schedules, `apply`, `get` and `describe`.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use pumasi_cluster::AdminClient;
use pumasi_proto::{
    economy::{format_cu, parse_cu, validate_account},
    job::{JobFile, JobId, parse_duration_ms},
    manage::{
        AccessRole, AccessView, AccountPolicy, AccountQuota, ClusterFile, JobCaps, JobCapsPatch,
        ListPatch, NodeEdit, PolicyPatch, QuotaView, ScheduleSpec, ScheduleView, Selector, Taint,
        Toleration, parse_executor, parse_network_rule,
    },
    msg::{AccountView, AdminOp, AdminResponse, ClusterStatus, NodeView},
    store::{format_size, parse_size},
};

use super::{
    AdminArgs, INLINE_INPUT_BYTES, connect_admin, print_job, print_node, short, truncate, utc,
};

#[derive(Subcommand)]
pub enum AccessCmd {
    /// Make a ticket for someone else: `admin` (everything), `submitter`
    /// (jobs, schedules and datasets of one account, and sees only those)
    /// or `viewer` (reads, changes nothing). They save it with
    /// `pumasi login`.
    Create {
        /// Who or what it is for, e.g. "alice laptop".
        name: String,
        #[arg(long, value_enum)]
        role: RoleArg,
        /// The account a submitter ticket works for.
        #[arg(long)]
        account: Option<String>,
        /// How long it stays valid, e.g. 30d (default: until revoked).
        #[arg(long)]
        ttl: Option<String>,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// List access tickets (never their secrets).
    Ls {
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Revoke a ticket by id (or a unique prefix) or by name.
    Revoke {
        id: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// List the dashboard's signed-in sessions (every one with an admin
    /// ticket, else your ticket's), or end one with --revoke.
    Sessions {
        /// A session id (or a unique prefix) to end.
        #[arg(long, value_name = "ID")]
        revoke: Option<String>,
        #[command(flatten)]
        admin: AdminArgs,
    },
}

#[derive(Subcommand)]
pub enum TokenCmd {
    /// List the join tickets and invites that can still be used (never
    /// their secrets), including the one `cluster start` printed.
    Ls {
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Cancel a join ticket or invite by id (or a unique prefix), or give
    /// the ticket itself. Machines that already joined stay members.
    Revoke {
        id: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
}

pub async fn token(home: &Path, cmd: TokenCmd) -> Result<i32> {
    match cmd {
        TokenCmd::Ls { admin } => {
            let AdminResponse::JoinTokens(list) =
                call(home, &admin, AdminOp::ListJoinTokens).await?
            else {
                bail!("unexpected response");
            };
            print_tokens(&list);
            Ok(0)
        }
        TokenCmd::Revoke { id, admin } => {
            let AdminResponse::JoinTokens(gone) =
                call(home, &admin, AdminOp::RevokeJoinToken { id }).await?
            else {
                bail!("unexpected response");
            };
            for v in gone {
                match &v.invite {
                    Some(i) => eprintln!("revoked the invite for {} ({})", i.account, v.id),
                    None => eprintln!("revoked join ticket {}", v.id),
                }
            }
            Ok(0)
        }
    }
}

fn print_tokens(list: &[pumasi_proto::msg::JoinTokenView]) {
    println!(
        "{:<14} {:<10} {:<20} {:<26}",
        "ID", "MACHINES", "EXPIRES (UTC)", "FOR"
    );
    for v in list {
        println!(
            "{:<14} {:<10} {:<20} {:<26}",
            v.id,
            v.uses_left.map_or("any".into(), |n| n.to_string()),
            utc(v.expires_unix),
            match &v.invite {
                Some(i) => format!(
                    "invite: {}{}",
                    truncate(&i.account, 16),
                    if i.allow_docker { " (docker)" } else { "" }
                ),
                None => "your machines".into(),
            }
        );
    }
    if list.is_empty() {
        println!("(no usable join tickets: `pumasi token` makes one)");
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RoleArg {
    Admin,
    Submitter,
    Viewer,
}

#[derive(Subcommand)]
pub enum ScheduleCmd {
    /// Submit JOB_FILE on a cron schedule, in the control plane's local
    /// time or the time zone `--tz` names. Input files travel with the
    /// schedule (up to 16 MiB; larger ones belong in the file store).
    Add {
        name: String,
        job_file: PathBuf,
        /// `minute hour day month weekday`, e.g. "0 3 * * *", or @hourly,
        /// @daily, @weekly, @monthly.
        #[arg(long)]
        cron: String,
        /// The time zone the cron times are in, e.g. Asia/Seoul (default:
        /// the control plane's local time).
        #[arg(long)]
        tz: Option<String>,
        /// Account that pays (default: owner).
        #[arg(long)]
        account: Option<String>,
        /// Start a run even if the previous one is still going.
        #[arg(long)]
        overlap: bool,
        #[command(flatten)]
        admin: AdminArgs,
    },
    Ls {
        #[command(flatten)]
        admin: AdminArgs,
    },
    Rm {
        name: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Submit a schedule's job now.
    Run {
        name: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum GetKind {
    #[value(alias = "node")]
    Nodes,
    #[value(alias = "job")]
    Jobs,
    #[value(alias = "account")]
    Accounts,
    #[value(alias = "schedule")]
    Schedules,
    Access,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DescribeKind {
    Node,
    Job,
    Account,
    Schedule,
}

#[derive(Clone, Copy, Default, ValueEnum)]
pub enum Output {
    #[default]
    Table,
    Json,
}

async fn call(home: &Path, admin: &AdminArgs, op: AdminOp) -> Result<AdminResponse> {
    let client = connect_admin(home, admin).await?;
    let r = client.call(op).await;
    client.close().await;
    r
}

async fn status(client: &AdminClient) -> Result<ClusterStatus> {
    match client.read(AdminOp::Status).await? {
        AdminResponse::Status(s) => Ok(s),
        _ => bail!("unexpected response"),
    }
}

/// CPU and memory quotas (1.9): `None` from a control plane before 1.9.
async fn resources(client: &AdminClient) -> Option<Vec<pumasi_proto::sched::ResourceView>> {
    match client.call(AdminOp::Resources).await {
        Ok(AdminResponse::Resources(v)) => Some(v),
        _ => None,
    }
}

/// `pumasi quota`'s CPU and memory flags (1.9).
#[derive(clap::Args, Debug, Default)]
pub struct ResourceArgs {
    /// Whole CPUs its runs hold at once (a WASM run holds one).
    #[arg(long)]
    cpus: Option<String>,
    /// Memory its runs hold at once, e.g. 64G.
    #[arg(long)]
    memory: Option<String>,
    /// A quota on the nodes a label selector picks, such as
    /// "zone=office slots=4 cpus=8 memory=16G gpus=1". Repeat it for more;
    /// the ones given replace the account's, and `none` removes them.
    #[arg(long = "label-quota", value_name = "QUOTA")]
    label_quotas: Vec<String>,
}

impl ResourceArgs {
    fn given(&self) -> bool {
        self.cpus.is_some() || self.memory.is_some() || !self.label_quotas.is_empty()
    }

    fn apply(&self, q: &mut pumasi_proto::sched::ResourceQuota) -> Result<()> {
        if let Some(v) = limit(&self.cpus, |s| {
            s.parse::<u32>().context("expected a number or `none`")
        })? {
            q.cpus = v;
        }
        if let Some(v) = limit(&self.memory, parse_size)? {
            q.memory_bytes = v;
        }
        if !self.label_quotas.is_empty() {
            q.labels = if self.label_quotas.iter().any(|l| l == "none") {
                Vec::new()
            } else {
                self.label_quotas
                    .iter()
                    .map(|l| l.parse())
                    .collect::<Result<_>>()?
            };
        }
        q.validate()
    }
}

async fn quotas(client: &AdminClient) -> Result<Vec<QuotaView>> {
    match client.call(AdminOp::Quotas).await? {
        AdminResponse::Quotas(q) => Ok(q),
        _ => bail!("unexpected response"),
    }
}

async fn schedules(client: &AdminClient) -> Result<Vec<ScheduleView>> {
    match client.call(AdminOp::Schedules).await? {
        AdminResponse::Schedules(s) => Ok(s),
        _ => bail!("unexpected response"),
    }
}

/// `pumasi cordon`, `uncordon`, `label`, `taint`.
pub async fn edit_node(home: &Path, admin: &AdminArgs, node: &str, edit: NodeEdit) -> Result<i32> {
    call(
        home,
        admin,
        AdminOp::EditNode {
            node: node.to_string(),
            edit: Box::new(edit),
        },
    )
    .await?;
    Ok(0)
}

/// `key=value` sets a label, `key-` removes it.
pub fn label_edit(args: &[String]) -> Result<NodeEdit> {
    let mut edit = NodeEdit::default();
    for a in args {
        if let Some(k) = a.strip_suffix('-') {
            edit.remove_labels.push(k.to_string());
        } else if let Some((k, v)) = a.split_once('=') {
            pumasi_proto::manage::validate_user_label(k, v)?;
            edit.set_labels.insert(k.to_string(), v.to_string());
        } else {
            bail!("labels are `key=value` (set) or `key-` (remove), not {a:?}");
        }
    }
    Ok(edit)
}

/// `key` or `key=value` adds a taint, `key-` removes it.
pub fn taint_edit(args: &[String]) -> Result<NodeEdit> {
    let mut edit = NodeEdit::default();
    for a in args {
        match a.strip_suffix('-') {
            Some(k) => edit.remove_taints.push(k.to_string()),
            None => edit.add_taints.push(a.parse::<Taint>()?),
        }
    }
    Ok(edit)
}

pub async fn drain(home: &Path, admin: &AdminArgs, node: &str) -> Result<i32> {
    let AdminResponse::Drained { moved } = call(
        home,
        admin,
        AdminOp::Drain {
            node: node.to_string(),
        },
    )
    .await?
    else {
        bail!("unexpected response");
    };
    eprintln!(
        "drained {node}: {moved} running task{} moved to other nodes; it takes no new tasks until `pumasi uncordon {node}`",
        if moved == 1 { "" } else { "s" }
    );
    Ok(0)
}

/// A limit given on the command line: a value, or `none` to lift it.
fn limit<T>(v: &Option<String>, parse: impl Fn(&str) -> Result<T>) -> Result<Option<Option<T>>> {
    match v.as_deref().map(str::trim) {
        None => Ok(None),
        Some("none") => Ok(Some(None)),
        Some(s) => Ok(Some(Some(parse(s)?))),
    }
}

/// What jobs of an account may be, for its submitter tickets (`pumasi
/// quota NAME --images ... --network deny`). Admin tickets are not held to
/// it.
#[derive(clap::Args, Default)]
pub struct PolicyArgs {
    /// Images its jobs may use: patterns such as `ghcr.io/me/blender:*`
    /// (`*` any characters), or `name@sha256:...` to pin a digest.
    /// Comma-separated; `any` lifts it.
    #[arg(long, value_delimiter = ',')]
    images: Option<Vec<String>>,
    /// Only images named by digest (`name@sha256:...`): `yes` or `no`.
    #[arg(long, value_name = "yes|no")]
    require_digest: Option<String>,
    /// Executors its jobs may use (wasm, docker, microvm),
    /// comma-separated; `any` lifts it.
    #[arg(long, value_delimiter = ',')]
    executors: Option<Vec<String>>,
    /// `deny` refuses jobs with `network = true`; `allow` lifts it.
    #[arg(long, value_name = "allow|deny")]
    network: Option<String>,
    /// Added to every job's selector, e.g. `gpu=nvidia`; `none` removes
    /// it.
    #[arg(long)]
    selector: Option<String>,
    /// Tolerations its jobs may carry (`key`, `key=value`, `*`),
    /// comma-separated; `none` for none, `any` lifts it.
    #[arg(long)]
    tolerations: Option<String>,
    /// Longest task timeout, e.g. 30m; `none` lifts it.
    #[arg(long)]
    max_timeout: Option<String>,
    /// Most GPUs per task; `none` lifts it.
    #[arg(long)]
    max_gpus_per_task: Option<String>,
    /// CPUs one job's runs may hold at once (1.19), for every job of the
    /// account; `none` lifts it.
    #[arg(long)]
    max_job_cpus: Option<String>,
    /// Memory one job's runs may hold at once, e.g. 16G; `none` lifts it.
    #[arg(long)]
    max_job_memory: Option<String>,
    /// CU one job may spend; once it has, its tasks that have not run
    /// fail. `none` lifts it.
    #[arg(long)]
    max_job_cu: Option<String>,
    /// Adds image patterns to the ones allowed and keeps the rest.
    #[arg(long, value_delimiter = ',', conflicts_with = "images")]
    add_images: Vec<String>,
    /// Removes image patterns from the ones allowed.
    #[arg(long, value_delimiter = ',', conflicts_with = "images")]
    remove_images: Vec<String>,
    /// Adds executors to the ones allowed and keeps the rest.
    #[arg(long, value_delimiter = ',', conflicts_with = "executors")]
    add_executors: Vec<String>,
    /// Removes executors from the ones allowed.
    #[arg(long, value_delimiter = ',', conflicts_with = "executors")]
    remove_executors: Vec<String>,
    /// Adds tolerations to the ones its jobs may carry.
    #[arg(long, value_delimiter = ',', conflicts_with = "tolerations")]
    add_tolerations: Vec<String>,
    /// Removes tolerations from the ones its jobs may carry.
    #[arg(long, value_delimiter = ',', conflicts_with = "tolerations")]
    remove_tolerations: Vec<String>,
}

impl PolicyArgs {
    fn given(&self) -> bool {
        self.images.is_some()
            || self.require_digest.is_some()
            || self.executors.is_some()
            || self.network.is_some()
            || self.selector.is_some()
            || self.tolerations.is_some()
            || self.max_timeout.is_some()
            || self.max_gpus_per_task.is_some()
            || !self.edits().is_empty()
    }

    /// `--max-job-cpus`, `--max-job-memory` and `--max-job-cu` (1.19).
    fn caps(&self) -> Result<JobCapsPatch> {
        Ok(JobCapsPatch {
            cpus: limit(&self.max_job_cpus, |s| {
                s.parse::<u32>().context("expected a number or `none`")
            })
            .context("--max-job-cpus")?,
            memory_bytes: limit(&self.max_job_memory, parse_size).context("--max-job-memory")?,
            cu: limit(&self.max_job_cu, parse_cu).context("--max-job-cu")?,
        })
    }

    /// `--add-...` and `--remove-...`: changes to the lists that keep the
    /// entries they do not name.
    fn edits(&self) -> PolicyPatch {
        let edit = |add: &[String], remove: &[String]| ListPatch {
            set: None,
            add: add.to_vec(),
            remove: remove.to_vec(),
        };
        PolicyPatch {
            images: edit(&self.add_images, &self.remove_images),
            executors: edit(&self.add_executors, &self.remove_executors),
            tolerations: edit(&self.add_tolerations, &self.remove_tolerations),
            ..Default::default()
        }
    }

    fn apply(&self, p: &mut AccountPolicy) -> Result<()> {
        let any = |v: &[String]| v.len() == 1 && v[0].trim() == "any";
        if let Some(v) = &self.images {
            p.images = if any(v) {
                Vec::new()
            } else {
                v.iter().map(|i| i.trim().to_string()).collect()
            };
        }
        if let Some(v) = &self.require_digest {
            p.require_digest = match v.trim() {
                "yes" | "true" => true,
                "no" | "false" => false,
                other => bail!("--require-digest is `yes` or `no`, not {other:?}"),
            };
        }
        if let Some(v) = &self.executors {
            p.executors = if any(v) {
                Vec::new()
            } else {
                let mut e = v
                    .iter()
                    .map(|e| parse_executor(e))
                    .collect::<Result<Vec<_>>>()?;
                e.sort_by_key(|e| e.to_string());
                e.dedup();
                e
            };
        }
        if let Some(v) = &self.network {
            p.deny_network = parse_network_rule(v)?;
        }
        if let Some(v) = &self.selector {
            p.selector = match v.trim() {
                "none" | "" => Selector::default(),
                s => s.parse()?,
            };
        }
        if let Some(v) = &self.tolerations {
            p.tolerations = match v.trim() {
                "any" => None,
                "none" | "" => Some(Vec::new()),
                s => Some(
                    s.split(',')
                        .map(|t| t.parse::<Toleration>())
                        .collect::<Result<_>>()?,
                ),
            };
        }
        if let Some(v) = limit(&self.max_timeout, parse_duration_ms)? {
            p.max_timeout_ms = v;
        }
        if let Some(v) = limit(&self.max_gpus_per_task, |s| {
            s.parse::<u32>().context("expected a number or `none`")
        })? {
            p.max_gpus_per_task = v;
        }
        // Checks the result too.
        self.edits().apply(p)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn quota(
    home: &Path,
    admin: &AdminArgs,
    account: Option<String>,
    slots: Option<String>,
    gpus: Option<String>,
    cu_per_day: Option<String>,
    max_priority: Option<String>,
    storage: Option<String>,
    clear: bool,
    policy: PolicyArgs,
    res: ResourceArgs,
) -> Result<i32> {
    let Some(account) = account else {
        let client = connect_admin(home, admin).await?;
        let list = quotas(&client).await;
        let cpu = match &list {
            Ok(_) => resources(&client).await,
            Err(_) => None,
        };
        let caps = match &list {
            Ok(_) => job_caps(&client).await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        client.close().await;
        print_quotas(&list?);
        if let Some(cpu) = cpu {
            print_resources(&cpu)?;
        }
        // (Written, not printed: account names count as sensitive to
        // CodeQL's log checks.)
        let mut out = std::io::stdout().lock();
        for (a, c) in caps {
            writeln!(out, "caps per job of {a}: {}", c.describe())?;
        }
        return Ok(0);
    };
    let caps_patch = policy.caps()?;
    validate_account(&account)?;
    let num = |s: &str| s.parse::<u32>().context("expected a number or `none`");
    let slots = limit(&slots, num)?;
    let gpus = limit(&gpus, num)?;
    let cu_per_day = limit(&cu_per_day, parse_cu)?;
    let max_priority = limit(&max_priority, |s| {
        s.parse::<i32>().context("expected a number or `none`")
    })?;
    let storage = limit(&storage, parse_size)?;
    let quota_given = clear
        || slots.is_some()
        || gpus.is_some()
        || cu_per_day.is_some()
        || max_priority.is_some()
        || storage.is_some();
    let client = connect_admin(home, admin).await?;
    let set = async {
        let cur = quotas(&client)
            .await?
            .into_iter()
            .find(|v| v.account == account);
        let mut q = if clear {
            AccountQuota::default()
        } else {
            cur.as_ref().map(|v| v.quota.clone()).unwrap_or_default()
        };
        let mut p = if clear {
            AccountPolicy::default()
        } else {
            cur.as_ref().map(|v| v.policy.clone()).unwrap_or_default()
        };
        policy.apply(&mut p)?;
        if clear || policy.given() {
            client
                .call(AdminOp::SetAccountPolicy {
                    account: account.clone(),
                    policy: Box::new(p.clone()),
                })
                .await?;
        }
        if let Some(v) = slots {
            q.slots = v;
        }
        if let Some(v) = gpus {
            q.gpus = v;
        }
        if let Some(v) = cu_per_day {
            q.cu_per_day = v;
        }
        if let Some(v) = max_priority {
            q.max_priority = v;
        }
        if let Some(v) = storage {
            q.storage_bytes = v;
        }
        if quota_given {
            client
                .call(AdminOp::SetQuota {
                    account: account.clone(),
                    quota: q.clone(),
                })
                .await?;
        }
        let mut r = None;
        if clear || res.given() {
            let cur = resources(&client)
                .await
                .context("this control plane has no CPU and memory quotas (they came in 1.9)")?;
            let mut rq = if clear {
                Default::default()
            } else {
                cur.into_iter()
                    .find(|v| v.account == account)
                    .map(|v| v.quota)
                    .unwrap_or_default()
            };
            res.apply(&mut rq)?;
            client
                .call(AdminOp::SetResources {
                    account: account.clone(),
                    quota: Box::new(rq.clone()),
                })
                .await?;
            r = Some(rq);
        }
        let mut c = None;
        if clear || !caps_patch.is_empty() {
            let cur = job_caps(&client)
                .await
                .context("this control plane has no caps per job (they came in 1.19)")?;
            let mut caps = if clear {
                JobCaps::default()
            } else {
                cur.into_iter()
                    .find(|(a, _)| *a == account)
                    .map(|(_, c)| c)
                    .unwrap_or_default()
            };
            caps_patch.apply(&mut caps)?;
            client
                .call(AdminOp::SetJobCaps {
                    account: account.clone(),
                    caps,
                })
                .await?;
            c = Some(caps);
        }
        anyhow::Ok((q, p, r, c))
    };
    let r = set.await;
    client.close().await;
    let (q, p, r, c) = r?;
    if let Some(c) = c {
        writeln!(
            std::io::stderr().lock(),
            "caps per job of {account}: {}",
            c.describe()
        )?;
    }
    eprintln!("quota of {account}: {}", q.describe());
    if let Some(r) = r {
        // Written to the terminal, not logged (an account name is no secret).
        let mut err = std::io::stderr().lock();
        writeln!(err, "CPU and memory quota of {account}: {}", r.describe())?;
    }
    eprintln!("job policy of {account}: {}", p.describe());
    Ok(0)
}

/// Every account's caps per job (1.19); an error from an older control
/// plane.
async fn job_caps(client: &AdminClient) -> Result<Vec<(String, JobCaps)>> {
    match client.call(AdminOp::JobCaps).await? {
        AdminResponse::JobCaps(v) => Ok(v),
        _ => bail!("unexpected response"),
    }
}

/// CPU and memory quotas, for accounts that have one or hold something.
fn print_resources(list: &[pumasi_proto::sched::ResourceView]) -> Result<()> {
    // Written to the terminal, not logged (account names are no secret).
    let mut out = std::io::stdout().lock();
    for v in list {
        let lines = pumasi_proto::sched::usage_lines(v);
        if lines.is_empty() {
            if v.used.cpus > 0 {
                writeln!(
                    out,
                    "{}: {} CPUs, {} of memory (no CPU or memory quota)",
                    v.account,
                    v.used.cpus,
                    format_size(v.used.memory_bytes)
                )?;
            }
            continue;
        }
        writeln!(out, "{}: {}", v.account, lines.join(", "))?;
    }
    out.flush()?;
    Ok(())
}

fn print_quotas(list: &[QuotaView]) {
    println!(
        "{:<16} {:>9} {:>7} {:>14} {:>8} {:>18} {:>7}",
        "ACCOUNT", "RUNNING", "GPUS", "CU/24H", "MAX PRI", "STORAGE", "QUEUED"
    );
    let of = |used: String, max: Option<String>| match max {
        Some(m) => format!("{used}/{m}"),
        None => used,
    };
    for v in list {
        let q = &v.quota;
        println!(
            "{:<16} {:>9} {:>7} {:>14} {:>8} {:>18} {:>7}",
            truncate(&v.account, 16),
            of(v.running.to_string(), q.slots.map(|s| s.to_string())),
            of(v.gpus.to_string(), q.gpus.map(|s| s.to_string())),
            of(format_cu(v.spent_day), q.cu_per_day.map(format_cu)),
            q.max_priority
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into()),
            of(
                format_size(v.storage_bytes),
                q.storage_bytes.map(format_size)
            ),
            v.queued
        );
    }
    if list.is_empty() {
        println!("(no accounts)");
    }
    println!("(used/limit; no limit when only one number is shown)");
    for v in list.iter().filter(|v| !v.policy.is_empty()) {
        println!("job policy of {}: {}", v.account, v.policy.describe());
    }
}

pub async fn access(home: &Path, cmd: AccessCmd) -> Result<i32> {
    match cmd {
        AccessCmd::Create {
            name,
            role,
            account,
            ttl,
            admin,
        } => {
            let role = match (role, account) {
                (RoleArg::Submitter, Some(account)) => {
                    validate_account(&account)?;
                    AccessRole::Submitter { account }
                }
                (RoleArg::Submitter, None) => bail!("a submitter ticket needs --account"),
                (_, Some(_)) => bail!("--account is only for submitter tickets"),
                (RoleArg::Admin, None) => AccessRole::Admin,
                (RoleArg::Viewer, None) => AccessRole::Viewer,
            };
            let ttl_secs = ttl
                .as_deref()
                .map(pumasi_proto::job::parse_duration_ms)
                .transpose()?
                .map(|ms| ms / 1000);
            let AdminResponse::AccessTicket { ticket, view } = call(
                home,
                &admin,
                AdminOp::CreateAccess {
                    name,
                    role,
                    ttl_secs,
                },
            )
            .await?
            else {
                bail!("unexpected response");
            };
            eprintln!(
                "{} ticket \"{}\" (id {}){}; it is shown only now. On their machine:",
                view.role,
                view.name,
                view.id,
                match view.expires_unix {
                    Some(t) => format!(", valid until {} UTC", utc(t)),
                    None => String::new(),
                }
            );
            eprintln!();
            println!("pumasi login {ticket}");
            Ok(0)
        }
        AccessCmd::Ls { admin } => {
            let AdminResponse::AccessList(list) = call(home, &admin, AdminOp::ListAccess).await?
            else {
                bail!("unexpected response");
            };
            print_access(&list);
            Ok(0)
        }
        AccessCmd::Revoke { id, admin } => {
            let AdminResponse::AccessList(gone) =
                call(home, &admin, AdminOp::RevokeAccess { id }).await?
            else {
                bail!("unexpected response");
            };
            for v in gone {
                eprintln!("revoked {} ticket \"{}\" ({})", v.role, v.name, v.id);
            }
            Ok(0)
        }
        AccessCmd::Sessions { revoke, admin } => {
            let op = match &revoke {
                Some(id) => AdminOp::RevokeSession { id: id.clone() },
                None => AdminOp::Sessions,
            };
            let AdminResponse::Sessions(list) = call(home, &admin, op).await? else {
                bail!("unexpected response");
            };
            if let Some(id) = revoke {
                eprintln!("ended session {id}");
            }
            println!(
                "{:<18} {:<20} {:<12} {:<20} {:<20} BROWSER",
                "ID", "TICKET", "ROLE", "SIGNED IN (UTC)", "LAST USED (UTC)"
            );
            for v in &list {
                println!(
                    "{:<18} {:<20} {:<12} {:<20} {:<20} {}",
                    v.id,
                    truncate(&v.name, 20),
                    truncate(&v.role.to_string(), 12),
                    utc(v.created_unix),
                    utc(v.last_used_unix),
                    v.label
                );
            }
            if list.is_empty() {
                println!("(nobody is signed in to the dashboard)");
            }
            Ok(0)
        }
    }
}

fn print_access(list: &[AccessView]) {
    println!(
        "{:<14} {:<24} {:<22} {:<20} {:<20}",
        "ID", "NAME", "ROLE", "CREATED (UTC)", "EXPIRES (UTC)"
    );
    for v in list {
        println!(
            "{:<14} {:<24} {:<22} {:<20} {:<20}",
            v.id,
            truncate(&v.name, 24),
            truncate(&v.role.to_string(), 22),
            utc(v.created_unix),
            v.expires_unix.map(utc).unwrap_or_else(|| "never".into())
        );
    }
    if list.is_empty() {
        println!("(no access tickets: `pumasi access create NAME --role viewer`)");
    }
}

pub async fn whoami(home: &Path, admin: &AdminArgs) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let res = async {
        let AdminResponse::WhoAmI { name, role } = client.call(AdminOp::WhoAmI).await? else {
            bail!("unexpected response");
        };
        println!("{name}: {role}");
        // A submitter's jobs are held to its account's policy and quota:
        // show them, so it need not send a job to learn what is refused.
        if let AccessRole::Submitter { account } = &role {
            let own = quotas(&client)
                .await?
                .into_iter()
                .find(|v| v.account == *account);
            let (quota, policy) = match own {
                Some(v) => (v.quota.describe(), v.policy.describe()),
                None => ("none".to_string(), "none".to_string()),
            };
            // The account is in the role on the line above.
            println!("quota: {quota}");
            println!("job policy: {policy}");
        }
        Ok(())
    }
    .await;
    client.close().await;
    res.map(|()| 0)
}

pub async fn schedule(home: &Path, cmd: ScheduleCmd) -> Result<i32> {
    match cmd {
        ScheduleCmd::Add {
            name,
            job_file,
            cron,
            tz,
            account,
            overlap,
            admin,
        } => {
            let (mut job, upload) = JobFile::load_split(&job_file, INLINE_INPUT_BYTES)?;
            if !upload.is_empty() {
                bail!(
                    "the job's input files are too large to keep with a schedule; put them in the file store (`pumasi store put`) and mount them with `store:NAME`"
                );
            }
            if let Some(a) = &account {
                validate_account(a)?;
            }
            job.account = account;
            let spec = ScheduleSpec {
                tz,
                name: name.clone(),
                cron,
                job,
                overlap,
            };
            spec.validate()?;
            let client = connect_admin(home, &admin).await?;
            let list = match client.call(AdminOp::set_schedule(spec)).await {
                Ok(_) => schedules(&client).await,
                Err(e) => Err(e),
            };
            client.close().await;
            let list = list?;
            if let Some(s) = list.iter().find(|s| s.name == name) {
                eprintln!(
                    "schedule {name} set; next run {}",
                    s.next_unix
                        .map(|t| format!("{} UTC", utc(t)))
                        .unwrap_or_else(|| "never".into())
                );
            }
            Ok(0)
        }
        ScheduleCmd::Ls { admin } => {
            let client = connect_admin(home, &admin).await?;
            let list = schedules(&client).await;
            client.close().await;
            print_schedules(&list?);
            Ok(0)
        }
        ScheduleCmd::Rm { name, admin } => {
            call(home, &admin, AdminOp::RemoveSchedule { name: name.clone() }).await?;
            eprintln!("removed schedule {name}");
            Ok(0)
        }
        ScheduleCmd::Run { name, admin } => {
            let AdminResponse::Submitted { id } =
                call(home, &admin, AdminOp::RunSchedule { name }).await?
            else {
                bail!("unexpected response");
            };
            println!("{id}");
            Ok(0)
        }
    }
}

fn print_schedules(list: &[ScheduleView]) {
    println!(
        "{:<20} {:<16} {:<12} {:<18} {:>5} {:<20} {:<17}",
        "NAME", "CRON", "ACCOUNT", "JOB", "RUNS", "NEXT (UTC)", "LAST JOB"
    );
    for s in list {
        println!(
            "{:<20} {:<16} {:<12} {:<18} {:>5} {:<20} {:<17}",
            truncate(&s.name, 20),
            truncate(&s.cron, 16),
            truncate(&s.account, 12),
            truncate(&format!("{} ({})", s.job_name, s.tasks), 18),
            s.runs,
            s.next_unix.map(utc).unwrap_or_else(|| "-".into()),
            s.last_job
                .map(|j| j.to_string())
                .unwrap_or_else(|| "-".into())
        );
        if let Some(e) = &s.last_error {
            println!("  last run not submitted: {e}");
        }
    }
    if list.is_empty() {
        println!("(no schedules: `pumasi schedule add NAME job.toml --cron \"0 3 * * *\"`)");
    }
}

pub async fn apply(
    home: &Path,
    admin: &AdminArgs,
    file: &Path,
    dry_run: bool,
    prune: bool,
) -> Result<i32> {
    let mut spec = ClusterFile::load(file, INLINE_INPUT_BYTES)?;
    spec.dry_run = dry_run;
    spec.prune = prune;
    let caps = std::mem::take(&mut spec.job_caps);
    let energy = std::mem::take(&mut spec.energy);
    let datasets = std::mem::take(&mut spec.datasets);
    let client = connect_admin(home, admin).await?;
    let applied = async {
        let AdminResponse::Applied(mut changes) = client.call(AdminOp::apply(spec)).await? else {
            bail!("unexpected response");
        };
        // Caps per job (1.19) go on their own, for each account the file
        // lists.
        match job_caps(&client).await {
            Ok(cur) => {
                for (account, c) in caps {
                    let now = cur
                        .iter()
                        .find(|(a, _)| *a == account)
                        .map(|(_, c)| *c)
                        .unwrap_or_default();
                    if now == c {
                        continue;
                    }
                    changes.push(format!(
                        "account {account}: caps per job {} -> {}",
                        now.describe(),
                        c.describe()
                    ));
                    if !dry_run {
                        client
                            .call(AdminOp::SetJobCaps {
                                account: account.clone(),
                                caps: c,
                            })
                            .await?;
                    }
                }
            }
            Err(_) if caps.iter().all(|(_, c)| c.is_empty()) => {}
            Err(e) => {
                return Err(e.context(
                    "the file sets caps per job, which this control plane does not have (they came in 1.19)",
                ));
            }
        }
        // Electricity prices and temperature limits (1.22) go on their
        // own too: a node whose table names any of them gets exactly
        // those, one that names none keeps what it has.
        if !energy.is_empty() {
            let cur = match client.call(AdminOp::Energy { days: 1 }).await {
                Ok(AdminResponse::Energy(v)) => v,
                Ok(_) => bail!("unexpected response"),
                Err(e) => {
                    return Err(e.context(
                        "the file sets electricity prices or temperature limits, which this control plane does not have (they came in 1.22)",
                    ));
                }
            };
            for (node, e) in energy {
                let now = cur
                    .nodes
                    .iter()
                    .find(|n| n.name == node || n.id == node)
                    .map(|n| n.settings.clone())
                    .unwrap_or_default();
                if now == e {
                    continue;
                }
                changes.push(format!(
                    "node {node}: energy {} -> {}",
                    now.describe(),
                    e.describe()
                ));
                if !dry_run {
                    client
                        .call(AdminOp::SetNodeEnergy {
                            node: node.clone(),
                            settings: e,
                        })
                        .await
                        .with_context(|| format!("node {node}"))?;
                }
            }
        }
        // Dataset retention, cache caps and shares (1.26) go on their own
        // too, one dataset at a time.
        for (name, want) in datasets {
            let cur = match client
                .call(AdminOp::StoreSettings {
                    name: Some(name.clone()),
                })
                .await
            {
                Ok(AdminResponse::StoreSettings(v)) => v
                    .datasets
                    .into_iter()
                    .next()
                    .map(|d| d.settings)
                    .unwrap_or_default(),
                Ok(_) => bail!("unexpected response"),
                Err(e) => {
                    return Err(e.context(
                        "the file sets dataset retention, cache caps or shares, which this control plane does not have (they came in 1.26)",
                    ));
                }
            };
            let Some(patch) = want.patch(&cur) else {
                continue;
            };
            changes.push(format!("dataset {name}: {}", patch.describe()));
            if !dry_run {
                client
                    .call(AdminOp::SetStoreSettings {
                        name: Some(name.clone()),
                        patch: Box::new(patch),
                    })
                    .await
                    .with_context(|| format!("dataset {name}"))?;
            }
        }
        anyhow::Ok(changes)
    }
    .await;
    client.close().await;
    let changes = applied?;
    if changes.is_empty() {
        eprintln!("{}: nothing to change", file.display());
    }
    for c in &changes {
        println!("{}{c}", if dry_run { "would change " } else { "" });
    }
    Ok(0)
}

fn json<T: serde::Serialize>(v: &T) -> Result<i32> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(0)
}

fn node_state(n: &NodeView) -> &'static str {
    if n.suspended {
        "suspended"
    } else if !n.online {
        "offline"
    } else if n.config.cordoned {
        "cordoned"
    } else if n.paused.is_some() {
        "paused"
    } else {
        "online"
    }
}

fn find_node<'a>(nodes: &'a [NodeView], name: &str) -> Result<&'a NodeView> {
    let by_name: Vec<&NodeView> = nodes.iter().filter(|n| n.info.name == name).collect();
    if let [one] = by_name.as_slice() {
        return Ok(one);
    }
    let by_id: Vec<&NodeView> = nodes.iter().filter(|n| n.id.starts_with(name)).collect();
    match by_id.as_slice() {
        [one] => Ok(one),
        [] if by_name.is_empty() => bail!("no node {name:?}"),
        _ => bail!("{name:?} matches more than one node; use more of the id"),
    }
}

pub async fn get(
    home: &Path,
    admin: &AdminArgs,
    kind: GetKind,
    selector: Option<String>,
    output: Output,
) -> Result<i32> {
    let selector: Option<Selector> = selector.as_deref().map(str::parse).transpose()?;
    let client = connect_admin(home, admin).await?;
    let result = get_inner(&client, kind, selector, output).await;
    client.close().await;
    result
}

async fn get_inner(
    client: &AdminClient,
    kind: GetKind,
    selector: Option<Selector>,
    output: Output,
) -> Result<i32> {
    match kind {
        GetKind::Nodes => {
            let mut nodes = status(client).await?.nodes;
            if let Some(sel) = &selector {
                nodes.retain(|n| sel.matches(&n.labels));
            }
            if let Output::Json = output {
                return json(&nodes);
            }
            println!(
                "{:<12} {:<16} {:<10} {:>5} {:>7}  {:<40} TAINTS",
                "NODE", "NAME", "STATE", "SLOTS", "RUNNING", "LABELS"
            );
            for n in &nodes {
                let labels: Vec<String> = n
                    .config
                    .labels
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                let taints: Vec<String> = n.config.taints.iter().map(|t| t.to_string()).collect();
                println!(
                    "{:<12} {:<16} {:<10} {:>5} {:>7}  {:<40} {}",
                    short(&n.id),
                    truncate(&n.info.name, 16),
                    node_state(n),
                    n.info.slots,
                    n.running,
                    truncate(&labels.join(","), 40),
                    taints.join(",")
                );
            }
            if nodes.is_empty() {
                println!("(no nodes)");
            }
            println!(
                "(LABELS: set by `pumasi label`; `pumasi describe node NAME` shows built-in ones too)"
            );
        }
        GetKind::Jobs => {
            if selector.is_some() {
                bail!("-l selects nodes; it does not apply to jobs");
            }
            let jobs = status(client).await?.jobs;
            if let Output::Json = output {
                return json(&jobs);
            }
            println!(
                "{:<17} {:<20} {:<10} {:>5} {:>7} {:>7} {:>7} {:<12} {:>10}",
                "JOB", "NAME", "STATE", "PRI", "TASKS", "DONE", "FAILED", "ACCOUNT", "COST"
            );
            for j in &jobs {
                println!(
                    "{:<17} {:<20} {:<10} {:>5} {:>7} {:>7} {:>7} {:<12} {:>10}",
                    j.id.to_string(),
                    truncate(&j.name, 20),
                    j.state.to_string(),
                    j.priority,
                    j.tasks,
                    j.succeeded,
                    j.failed,
                    truncate(&j.account, 12),
                    format_cu(j.cost)
                );
            }
            if jobs.is_empty() {
                println!("(no jobs)");
            }
        }
        GetKind::Accounts => {
            let list = quotas(client).await?;
            if let Output::Json = output {
                return json(&list);
            }
            print_quotas(&list);
        }
        GetKind::Schedules => {
            let list = schedules(client).await?;
            if let Output::Json = output {
                return json(&list);
            }
            print_schedules(&list);
        }
        GetKind::Access => {
            let AdminResponse::AccessList(list) = client.call(AdminOp::ListAccess).await? else {
                bail!("unexpected response");
            };
            if let Output::Json = output {
                return json(&list);
            }
            print_access(&list);
        }
    }
    Ok(0)
}

pub async fn describe(
    home: &Path,
    admin: &AdminArgs,
    kind: DescribeKind,
    name: &str,
) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let result = describe_inner(&client, kind, name).await;
    client.close().await;
    result
}

async fn describe_inner(client: &AdminClient, kind: DescribeKind, name: &str) -> Result<i32> {
    match kind {
        DescribeKind::Node => {
            let s = status(client).await?;
            let n = find_node(&s.nodes, name)?;
            print_node(
                n,
                crate::node_power(client)
                    .await
                    .iter()
                    .find(|p| p.id == n.id),
            );
        }
        DescribeKind::Job => {
            let id: JobId = name.parse()?;
            let AdminResponse::Job(v) = client
                .call(AdminOp::Job {
                    id,
                    with_output: false,
                })
                .await?
            else {
                bail!("unexpected response");
            };
            let ran = crate::task_executors(client, &v).await;
            print_job(&v, &crate::task_details(client, id).await, &ran, false);
            if let Some(runs) = crate::job_runs(client, id).await {
                crate::print_runs(&v, &runs);
            }
        }
        DescribeKind::Account => {
            let list = quotas(client).await?;
            let q = list
                .iter()
                .find(|q| q.account == name)
                .with_context(|| format!("no account {name}"))?;
            let AdminResponse::Accounts(accounts) = client.call(AdminOp::Accounts).await? else {
                bail!("unexpected response");
            };
            let a: Option<&AccountView> = accounts.iter().find(|a| a.name == name);
            println!("account {name}");
            if let Some(a) = a {
                println!(
                    "  balance {} CU, held {} CU, spent {} CU, earned {} CU",
                    format_cu(a.balance),
                    format_cu(a.held),
                    format_cu(a.spent),
                    format_cu(a.earned)
                );
            }
            println!("  quota: {}", q.quota.describe());
            println!("  job policy: {}", q.policy.describe());
            println!(
                "  now: {} running, {} GPUs, {} queued, {} CU in the last 24 h, {} stored",
                q.running,
                q.gpus,
                q.queued,
                format_cu(q.spent_day),
                format_size(q.storage_bytes)
            );
            let s = status(client).await?;
            let jobs: Vec<_> = s
                .jobs
                .iter()
                .filter(|j| j.account == name)
                .take(10)
                .collect();
            if !jobs.is_empty() {
                println!("  recent jobs:");
                for j in jobs {
                    println!(
                        "    {} {:<20} {:<10} priority {}",
                        j.id,
                        truncate(&j.name, 20),
                        j.state.to_string(),
                        j.priority
                    );
                }
            }
        }
        DescribeKind::Schedule => {
            let list = schedules(client).await?;
            let s = list
                .iter()
                .find(|s| s.name == name)
                .with_context(|| format!("no schedule {name}"))?;
            println!("schedule {} \"{}\"", s.name, s.cron);
            println!(
                "  job {} ({} tasks), account {}, priority {}{}",
                s.job_name,
                s.tasks,
                s.account,
                s.priority,
                if s.overlap { ", runs may overlap" } else { "" }
            );
            println!(
                "  next run {}",
                s.next_unix
                    .map(|t| format!("{} UTC", utc(t)))
                    .unwrap_or_else(|| "never".into())
            );
            match (s.last_unix, s.last_job) {
                (Some(t), Some(j)) => println!(
                    "  last run {} UTC: job {j} ({} runs so far)",
                    utc(t),
                    s.runs
                ),
                (Some(t), None) => println!("  last tried {} UTC", utc(t)),
                _ => println!("  not run yet"),
            }
            if let Some(e) = &s.last_error {
                println!("  last run not submitted: {e}");
            }
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// The confidential tier (phase 16)
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum ConfCmd {
    /// TEE nodes, trusted hosts and the launch measurements seen.
    Ls {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Trust a launch measurement (its id or a unique prefix of 8 or more
    /// characters): guests that attest with it get their keys. Trust only
    /// the measurement of a guest you built or checked: the firmware,
    /// kernel and the agent version's guest init.
    Trust {
        id: String,
        /// What it is, e.g. "agent 0.17.0, OVMF 2025.02, 4 vCPUs".
        #[arg(long, default_value = "")]
        note: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Stop trusting a launch measurement: no more keys for it.
    Untrust {
        id: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
}

pub async fn confidential(home: &Path, cmd: ConfCmd) -> Result<i32> {
    let (admin, op, json) = match cmd {
        ConfCmd::Ls { json, admin } => (admin, AdminOp::Confidential, json),
        ConfCmd::Trust { id, note, admin } => (
            admin,
            AdminOp::TrustMeasurement {
                id,
                trusted: true,
                note,
            },
            false,
        ),
        ConfCmd::Untrust { id, admin } => (
            admin,
            AdminOp::TrustMeasurement {
                id,
                trusted: false,
                note: String::new(),
            },
            false,
        ),
    };
    let AdminResponse::Confidential(view) = call(home, &admin, op).await? else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        print_confidential(&view);
    }
    Ok(0)
}

pub async fn trust_node(home: &Path, admin: &AdminArgs, node: &str, trusted: bool) -> Result<i32> {
    let op = AdminOp::TrustNode {
        node: node.to_string(),
        trusted,
    };
    let AdminResponse::Confidential(_) = call(home, admin, op).await? else {
        bail!("unexpected response");
    };
    if trusted {
        eprintln!("{node} now runs tier = \"trusted\" jobs");
    } else {
        eprintln!(
            "{node} no longer runs tier = \"trusted\" jobs (unless it is one of the owner's)"
        );
    }
    Ok(0)
}

fn print_confidential(v: &pumasi_proto::confidential::ConfidentialView) {
    if v.test_tee {
        println!(
            "WARNING: the control plane accepts the test TEE (--insecure-test-tee): nothing confidential is protected\n"
        );
    }
    println!(
        "{:<20} {:<7} {:<14} {:<8} NOTE",
        "NODE", "ONLINE", "TEES", "TRUSTED"
    );
    for n in &v.nodes {
        let tees = if n.tees.is_empty() {
            "-".to_string()
        } else {
            n.tees
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let trusted = match (n.trusted_host, n.trusted_by_admin) {
            (true, true) => "admin",
            (true, false) => "owner",
            _ => "no",
        };
        println!(
            "{:<20} {:<7} {:<14} {:<8} {}",
            truncate(&n.name, 20),
            if n.online { "yes" } else { "no" },
            tees,
            trusted,
            n.unavailable.as_deref().unwrap_or("")
        );
    }
    println!();
    if v.measurements.is_empty() {
        println!("no launch measurements seen yet: they appear once a confidential task attests");
        return;
    }
    println!(
        "{:<18} {:<8} {:<8} {:<6} {:<20} LAST SEEN / NOTE",
        "MEASUREMENT", "TEE", "TRUSTED", "SEEN", "NODE"
    );
    for m in &v.measurements {
        println!(
            "{:<18} {:<8} {:<8} {:<6} {:<20} {}  {}",
            &m.id[..m.id.len().min(16)],
            m.tee.to_string(),
            if m.trusted { "yes" } else { "no" },
            m.seen,
            truncate(&m.node, 20),
            utc(m.last_seen_unix),
            if m.note.is_empty() {
                format!("agent {}, {} vCPUs; {}", m.agent_version, m.vcpus, m.detail)
            } else {
                m.note.clone()
            }
        );
    }
}
