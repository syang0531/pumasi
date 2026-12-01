//! What each access ticket may do (phase 10). The cluster's admin ticket
//! and admin-role tickets may do everything; a viewer only reads; a
//! submitter works with one account's jobs, schedules and datasets and sees
//! only those.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use pumasi_proto::{
    job::{JobId, JobSubmission},
    msg::{AdminOp, AdminResponse},
    store::{MountSource, StoreTarget},
};

use crate::{manage::Caller, state::State};

/// A short name for an admin call, for messages.
fn op_name(op: &AdminOp) -> &'static str {
    use AdminOp::*;
    match op {
        CreateJoinToken {
            invite: Some(_), ..
        } => "invite machines",
        CreateJoinToken { .. } => "create join tickets",
        Submit(_) => "submit jobs",
        Status => "read the status",
        Job { .. } => "read jobs",
        TaskFiles { .. } => "read task outputs",
        Cancel { .. } => "cancel jobs",
        RemoveNode { .. } => "remove nodes",
        Receipts { .. } | ReceiptsFull { .. } => "read receipts",
        Accounts => "read accounts",
        Ledger { .. } => "read the ledger",
        Deposit { .. } => "grant CU",
        Payout { .. } => "pay CU out",
        Benchmark { .. } => "benchmark nodes",
        GetPolicy => "read prices",
        SetPolicy(_) => "change prices",
        UploadRelease { .. } | Rollout { .. } | CancelRollout => "roll out upgrades",
        RolloutStatus => "read the rollout",
        StoreUpload { .. } | StoreCommit { .. } => "upload to the store",
        StoreList { .. } => "list datasets",
        StoreRemove { .. } => "remove datasets",
        StoreOpen { .. } => "download from the store",
        StoreUsage => "read store usage",
        StoreQuota { .. } => "set storage quotas",
        SecretSet { .. } | SecretRemove { .. } => "change secrets",
        SecretList => "list secrets",
        GetStoragePolicy => "read storage prices",
        SetStoragePolicy(_) => "change storage prices",
        EditNode { .. } => "change nodes",
        Drain { .. } => "drain nodes",
        SetQuota { .. } => "set quotas",
        Quotas => "read quotas",
        CreateAccess { .. } | RevokeAccess { .. } => "manage access tickets",
        ListAccess => "list access tickets",
        WhoAmI => "ask who it is",
        SetSchedule(_) | RemoveSchedule { .. } => "change schedules",
        Schedules => "list schedules",
        RunSchedule { .. } => "run schedules",
        Apply(_) => "apply cluster files",
        Metrics { .. } => "read metrics",
        Events { .. } => "read events",
        Logs { .. } => "read task output",
        Alerts => "read alerts",
        SetAlertPolicy(_) => "change alert rules",
        SetWebhook(_) | RemoveWebhook { .. } => "change webhooks",
        TestWebhook { .. } => "test webhooks",
        HaStatus => "read the control plane replicas",
        Replicas => "read the control plane addresses",
        HaInvite { .. } | HaRemove { .. } | HaStepDown { .. } => {
            "change the control plane replicas"
        }
        Backup { .. } => "back up the control plane",
        SetAccountPolicy { .. } => "set job policies",
        Confidential => "read the confidential tier",
        TrustMeasurement { .. } => "trust launch measurements",
        TrustNode { .. } => "trust nodes",
        Audit { .. } | AuditVerify => "read the audit log",
        RotateAdminSecret => "replace the admin ticket",
        SsoGet => "read the SSO settings",
        SsoSet(_) => "change the SSO settings",
        SsoInfo
        | SsoStart { .. }
        | SsoFinish { .. }
        | SsoDeviceStart
        | SsoDevicePoll { .. }
        | LdapLogin { .. } => "sign in",
        ListJoinTokens => "list join tickets",
        RevokeJoinToken { .. } => "revoke join tickets",
        RenameNode { .. } => "rename nodes",
        LatestRelease { check: false } => "read the release check",
        LatestRelease { check: true } => "check for releases",
        UpgradeToLatest { .. } => "roll out upgrades",
        TaskDetails { .. } | TaskExecutors { .. } | JobWait { .. } => "read jobs",
        LogsWait { .. } => "read task output",
        JobCaps => "read quotas",
        SetJobCaps { .. } => "set job policies",
        NodePower => "read the status",
        WakeNode { .. } => "wake nodes",
        AlertTuning => "read alerts",
        SetAlertTuning(_) => "change alert rules",
        Silence(_) | Unsilence { .. } => "silence alerts",
        Net => "read the network between nodes",
        CheckJob { .. } => "check jobs",
        StartSession { .. } | Sessions | RevokeSession { .. } | EndSession => "manage sessions",
        NodeSettings { .. } => "read node settings",
        SetNodeSettings { .. } => "change nodes",
        CanaryRollout { .. } | CanaryUpgradeToLatest { .. } | PromoteCanary { .. } => {
            "roll out upgrades"
        }
        Canary => "read the rollout",
        Replication { .. } => "read where the store's copies are",
        SetReplication { .. } => "change how many copies datasets have",
        Scrub { .. } => "check the store",
        StoreFiles { .. } => "list datasets",
        S3Commit { .. } => "upload to the store",
        S3KeyCreate { .. } | S3Keys | S3KeyRevoke { .. } => "manage S3 keys",
        S3Auth { .. } => "check S3 signatures",
        SubmitPlaced { .. } | SubmitExt { .. } | SubmitNet { .. } => "submit jobs",
        CheckJobPlaced { .. } | CheckJobExt { .. } | CheckJobNet { .. } => "check jobs",
        SetScheduleExt { .. } => "change schedules",
        ApplyExt { .. } => "apply cluster files",
        Resources => "read quotas",
        SetResources { .. } => "set quotas",
        Placement { .. } => "read jobs",
        AuditPrune { .. } => "prune the audit log",
        AuditCheckpoint | AuditFrom { .. } => "read the audit log",
        Limit(_) => "share request limits (a dashboard's own ticket)",
        Scim(_) => "provision users",
        ScimTokenCreate { .. } | ScimTokenRevoke { .. } => "manage SCIM tokens",
        ScimView | ScimAccess => "read provisioned users",
        FollowerRead(inner) => op_name(inner),
        ControlPlanes => "read the control plane replicas",
        ReleaseChunk { .. } => "download release binaries",
        ApplyMore { .. } => "apply cluster files",
        MetricsWait { .. } => "read metrics",
        EventsKeyed { .. } | AlertTexts => "read events",
        Verify => "read honeypots and scores",
        SetVerifyPolicy(_) | HoneypotRemove { .. } | HoneypotRelease { .. } => "change honeypots",
        HoneypotAdd { .. } => "add honeypots",
        SubmitRun { .. } => "submit jobs",
        CheckJobRun { .. } => "check jobs",
        JobRuns { .. } => "read jobs",
        Rerun { .. } => "rerun jobs",
        Suspend { .. } | Resume { .. } => "suspend jobs",
        SetScheduleMore { .. } => "change schedules",
        ApplySched { .. } => "apply cluster files",
        Energy { .. } => "read energy",
        SetNodeEnergy { .. } => "change electricity prices",
        AlertsFull | AlertsKnown { .. } => "read alerts",
        ScoreHistory { .. } => "read honeypots and scores",
        PushKey => "read the push key",
        HoneypotSend { .. } => "send honeypots",
        GpuHealth => "read GPU health",
        GpuCordon { .. } => "cordon GPUs",
        StoreSettings { .. } => "read dataset settings",
        SetStoreSettings { .. } => "change dataset settings",
        StorePrune { .. } => "prune datasets",
        SetImageCache(_) => "change the image cache",
    }
}

fn denied(caller: &Caller, op: &AdminOp) -> anyhow::Error {
    anyhow::anyhow!(
        "a {} ticket cannot {}; that needs an admin ticket",
        match caller {
            Caller::Admin { .. } => "admin",
            Caller::Submitter { .. } => "submitter",
            Caller::Viewer { .. } => "viewer",
        },
        op_name(op)
    )
}

/// Checks a call against the caller's role. A submitter's calls are
/// pinned to its account (and refused for anything of another account).
pub fn admit(st: &State, caller: &Caller, op: AdminOp) -> Result<AdminOp> {
    use AdminOp::*;
    match caller {
        Caller::Admin { .. } => Ok(op),
        Caller::Viewer { .. } => match op {
            Status
            | Job { .. }
            | TaskDetails { .. }
            | TaskExecutors { .. }
            | NodePower
            | TaskFiles { .. }
            | Receipts { .. }
            | ReceiptsFull { .. }
            | Accounts
            | Ledger { .. }
            | GetPolicy
            | GetStoragePolicy
            | RolloutStatus
            | LatestRelease { check: false }
            | StoreList { .. }
            | StoreUsage
            | Quotas
            | Schedules
            | WhoAmI
            | Metrics { .. }
            | Events { .. }
            | Logs { .. }
            | Alerts
            | AlertTuning
            | Net
            | Confidential
            | Canary
            | NodeSettings { .. }
            | Replication { .. }
            | StoreFiles { .. }
            | Resources
            | Placement { .. }
            | ControlPlanes
            | MetricsWait { .. }
            | EventsKeyed { .. }
            | AlertTexts
            | JobWait { .. }
            | LogsWait { .. }
            | JobCaps
            | Verify
            | JobRuns { .. }
            | Energy { .. }
            | AlertsFull
            | AlertsKnown { .. }
            | ScoreHistory { .. }
            | PushKey
            | GpuHealth
            | StoreSettings { .. }
            | Replicas
            | HaStatus => Ok(op),
            other => Err(denied(caller, &other)),
        },
        Caller::Submitter { account, .. } => submitter(st, caller, account, op),
    }
}

/// The account a submitter's request names must be its own.
fn pin(asked: &mut Option<String>, account: &str) -> Result<()> {
    if let Some(a) = asked.as_deref() {
        ensure!(
            a == account,
            "this ticket submits for account {account}, not {a}"
        );
    }
    *asked = Some(account.to_string());
    Ok(())
}

fn own_job(st: &State, account: &str, id: &JobId) -> Result<()> {
    let job = st.jobs.get(id).context("no such job")?;
    ensure!(
        job.meta.account == account,
        "job {id} belongs to another account"
    );
    Ok(())
}

fn own_dataset(st: &State, account: &str, name: &str, version: Option<u32>) -> Result<()> {
    let d = st.dataset(name, version)?;
    ensure!(
        d.account == account,
        "dataset {name} belongs to account {}",
        d.account
    );
    Ok(())
}

/// The dataset is the account's own or shared with it (1.26).
fn readable_dataset(st: &State, account: &str, name: &str, version: Option<u32>) -> Result<()> {
    st.dataset(name, version)?;
    if st.may_read_dataset(account, name) {
        return Ok(());
    }
    anyhow::bail!(
        "dataset {name} belongs to account {} (and is not shared with {account})",
        st.dataset_owner(name).unwrap_or_default()
    )
}

/// A write to dataset `name` (when it exists) by `account`: its own, or
/// shared with it for writing, in which case the version is the owner's
/// (1.26). Returns the account the version goes to.
fn writable_dataset(st: &State, account: &str, name: &str) -> Result<String> {
    let Some(owner) = st.dataset_owner(name) else {
        return Ok(account.to_string());
    };
    if owner == account {
        return Ok(account.to_string());
    }
    ensure!(
        st.may_write_dataset(account, name),
        "dataset {name} belongs to account {owner} (and is not shared with {account} for writing)"
    );
    Ok(owner.to_string())
}

/// A submitter mounts only datasets of its own account or shared with it.
fn own_mounts(st: &State, account: &str, sub: &JobSubmission) -> Result<()> {
    for m in sub.mounts.iter().chain(sub.task_mounts.iter().flatten()) {
        if let MountSource::Dataset { name, version } = &m.source {
            readable_dataset(st, account, name, *version)?;
        }
    }
    Ok(())
}

fn submitter(st: &State, caller: &Caller, account: &str, op: AdminOp) -> Result<AdminOp> {
    use AdminOp::*;
    match &op {
        StoreFiles { name, version } => readable_dataset(st, account, name, *version)?,
        StoreSettings { name: Some(name) } => readable_dataset(st, account, name, None)?,
        SetStoreSettings {
            name: Some(name), ..
        }
        | StorePrune {
            name: Some(name), ..
        } => own_dataset(st, account, name, None)?,
        SetReplication {
            name: Some(name), ..
        } => {
            for d in st.list_datasets(Some(name)) {
                ensure!(
                    d.account == account,
                    "dataset {name} has versions of account {}",
                    d.account
                );
            }
        }
        Cancel { id }
        | Receipts { id }
        | ReceiptsFull { id }
        | TaskFiles { id, .. }
        | Job { id, .. }
        | TaskDetails { id }
        | TaskExecutors { id }
        | Placement { id }
        | JobWait { id, .. }
        | LogsWait { job: id, .. }
        | HoneypotAdd { job: id, .. }
        | JobRuns { id }
        | Rerun { id, .. }
        | Suspend { id }
        | Resume { id }
        | Logs { job: id, .. } => own_job(st, account, id)?,
        RemoveSchedule { name } | RunSchedule { name } => {
            if let Some(other) = st.schedule_account(name) {
                ensure!(
                    other == account,
                    "schedule {name} belongs to account {other}"
                );
            }
        }
        _ => {}
    }
    Ok(match op {
        Submit(mut sub) => {
            pin(&mut sub.account, account)?;
            own_mounts(st, account, &sub)?;
            st.admit_policy(account, &mut sub)?;
            Submit(sub)
        }
        // Checked exactly as the submission would be.
        CheckJob {
            mut sub,
            upload_bytes,
        } => {
            pin(&mut sub.account, account)?;
            own_mounts(st, account, &sub)?;
            st.admit_policy(account, &mut sub)?;
            CheckJob { sub, upload_bytes }
        }
        op @ (Cancel { .. }
        | Receipts { .. }
        | ReceiptsFull { .. }
        | TaskFiles { .. }
        | Job { .. }
        | TaskDetails { .. }
        | TaskExecutors { .. }
        | Placement { .. }
        | JobWait { .. }
        | LogsWait { .. }
        | HoneypotAdd { .. }
        | JobRuns { .. }
        | Rerun { .. }
        | Suspend { .. }
        | Resume { .. }
        | Logs { .. }) => op,
        op @ (Metrics { .. }
        | Events { .. }
        | Alerts
        | AlertsFull
        | AlertsKnown { .. }
        | Energy { .. }
        | AlertTuning
        | Net
        | MetricsWait { .. }
        | EventsKeyed { .. }
        | AlertTexts) => op,
        op @ (Status
        | Verify
        | GpuHealth
        | ScoreHistory { .. }
        | PushKey
        | JobCaps
        | NodePower
        | Accounts
        | GetPolicy
        | GetStoragePolicy
        | StoreUsage
        | Quotas
        | Resources
        | Schedules
        | WhoAmI
        | Replicas
        | Confidential
        | Canary
        | StoreList { .. }
        | StoreFiles { .. }
        | Replication { .. }
        | SetReplication { name: Some(_), .. }
        | StoreSettings { .. }
        | SetStoreSettings { name: Some(_), .. }
        | StorePrune { name: Some(_), .. }
        | StoreUpload { .. }) => op,
        S3Commit {
            name,
            base,
            root,
            account: mut asked,
            meta,
        } => {
            pin(&mut asked, account)?;
            asked = Some(writable_dataset(st, account, &name)?);
            S3Commit {
                name,
                base,
                root,
                account: asked,
                meta,
            }
        }
        Ledger {
            account: mut asked,
            limit,
        } => {
            pin(&mut asked, account)?;
            Ledger {
                account: asked,
                limit,
            }
        }
        StoreCommit {
            root,
            name,
            account: mut asked,
        } => {
            pin(&mut asked, account)?;
            if let Some(n) = &name {
                asked = Some(writable_dataset(st, account, n)?);
            }
            StoreCommit {
                root,
                name,
                account: asked,
            }
        }
        StoreRemove { name, version } => {
            match version {
                Some(v) => own_dataset(st, account, &name, Some(v))?,
                None => {
                    for d in st.list_datasets(Some(&name)) {
                        ensure!(
                            d.account == account,
                            "dataset {name} has versions of account {}",
                            d.account
                        );
                    }
                }
            }
            StoreRemove { name, version }
        }
        StoreOpen { reader, target } => {
            match &target {
                StoreTarget::Dataset { name, version } => {
                    readable_dataset(st, account, name, *version)?
                }
                StoreTarget::Job { id } => own_job(st, account, id)?,
            }
            StoreOpen { reader, target }
        }
        SetSchedule(mut spec) => {
            pin(&mut spec.job.account, account)?;
            own_mounts(st, account, &spec.job)?;
            st.admit_policy(account, &mut spec.job)?;
            if let Some(other) = st.schedule_account(&spec.name) {
                ensure!(
                    other == account,
                    "schedule {} belongs to account {other}",
                    spec.name
                );
            }
            let cap = st.priority_cap(account, true);
            ensure!(
                spec.job.priority <= cap,
                "priority {} is above the {cap} account {account} may use",
                spec.job.priority
            );
            SetSchedule(spec)
        }
        op @ (RemoveSchedule { .. } | RunSchedule { .. }) => op,
        other => return Err(denied(caller, &other)),
    })
}

/// Leaves out of a reply what a submitter may not see: other accounts'
/// jobs, balances, datasets, quotas and schedules.
pub fn scope(caller: &Caller, resp: AdminResponse) -> AdminResponse {
    scope_shared(caller, resp, &HashSet::new())
}

/// [`scope`], keeping the datasets other accounts shared with the caller
/// (`shared`, 1.26).
pub fn scope_shared(
    caller: &Caller,
    resp: AdminResponse,
    shared: &HashSet<String>,
) -> AdminResponse {
    let Caller::Submitter { account, .. } = caller else {
        return resp;
    };
    match resp {
        AdminResponse::Status(mut s) => {
            s.jobs.retain(|j| j.account == *account);
            AdminResponse::Status(s)
        }
        AdminResponse::Accounts(mut v) => {
            v.retain(|a| a.name == *account);
            AdminResponse::Accounts(v)
        }
        AdminResponse::Datasets(mut v) => {
            v.retain(|d| d.account == *account || shared.contains(&d.name));
            AdminResponse::Datasets(v)
        }
        // Its own datasets' settings, and of those shared with it only
        // that they are.
        AdminResponse::StoreSettings(mut v) => {
            v.datasets
                .retain(|d| d.owner == *account || shared.contains(&d.name));
            for d in &mut v.datasets {
                if d.owner != *account {
                    d.settings.shares.retain(|s| s.account == *account);
                }
            }
            AdminResponse::StoreSettings(v)
        }
        AdminResponse::Replication(mut r) => {
            r.datasets.retain(|d| d.account == *account);
            r.under = r.datasets.iter().filter(|d| d.copies < d.factor).count() as u32;
            r.leader_missing = r.datasets.iter().filter(|d| !d.leader_has).count() as u32;
            AdminResponse::Replication(r)
        }
        AdminResponse::StoreUsage { mut usage, .. } => {
            usage.retain(|u| u.account == *account);
            AdminResponse::StoreUsage {
                usage,
                disk_bytes: 0,
            }
        }
        AdminResponse::Quotas(mut v) => {
            v.retain(|q| q.account == *account);
            AdminResponse::Quotas(v)
        }
        AdminResponse::Resources(mut v) => {
            v.retain(|r| r.account == *account);
            AdminResponse::Resources(v)
        }
        AdminResponse::JobCaps(mut v) => {
            v.retain(|(a, _)| a == account);
            AdminResponse::JobCaps(v)
        }
        // Its own honeypots; which nodes got honeypots is the cluster's.
        AdminResponse::Verify(mut v) => {
            v.honeypots.retain(|h| h.account == *account);
            v.runs.clear();
            v.gpu_runs.clear();
            v.held.retain(|(a, _)| a == account);
            for s in &mut v.scores {
                if s.account != *account {
                    s.held_until = None;
                }
            }
            AdminResponse::Verify(v)
        }
        AdminResponse::Schedules(mut v) => {
            v.retain(|s| s.account == *account);
            AdminResponse::Schedules(v)
        }
        // Events about nodes and the cluster, and its own jobs.
        AdminResponse::Events(mut v) => {
            v.retain(|e| e.account.as_ref().is_none_or(|a| a == account));
            AdminResponse::Events(v)
        }
        AdminResponse::EventsKeyed(mut v) => {
            v.retain(|e| e.event.account.as_ref().is_none_or(|a| a == account));
            AdminResponse::EventsKeyed(v)
        }
        other => other,
    }
}
