//! Honeypots and scores (1.20): `pumasi honeypot` and `pumasi score`.

use std::path::Path;

use anyhow::{Result, bail};
use clap::Subcommand;
use pumasi_proto::{
    job::{Executor, JobId, parse_duration_ms},
    monitor::human_duration,
    msg::{AdminOp, AdminResponse},
    verify::{ProviderScore, VerifyPolicyPatch, VerifyView},
};

use crate::{AdminArgs, connect_admin, manage::Output, monitor::local_time};

// Written, not printed: account names count as sensitive to CodeQL's log
// checks, as in `pumasi quota`.
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($t)*);
    }};
}
macro_rules! err {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($t)*);
    }};
}

#[derive(Subcommand)]
pub enum HoneypotCmd {
    /// The honeypot policy, the account honeypots and the latest runs.
    List {
        #[arg(long, value_enum, default_value = "table")]
        output: Output,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Make honeypots of a finished job's succeeded tasks (or one with
    /// --task): copies of them are slipped into providers' queues once one
    /// of your own machines has run them again with the same result.
    /// Tasks must not use the file store.
    Add {
        job: String,
        #[arg(long)]
        task: Option<u32>,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Send a built-in honeypot to one node now, whatever its trust level
    /// (your own machines too): `--gpu` makes it a GPU one, WGSL over
    /// WebGPU for wasm (any GPU) or a CUDA image for docker (NVIDIA). The
    /// result shows in `pumasi honeypot list` when it ends.
    Send {
        /// The node: its name or an id prefix.
        node: String,
        /// A GPU honeypot.
        #[arg(long)]
        gpu: bool,
        /// How it runs.
        #[arg(long, value_enum, default_value = "wasm")]
        executor: HoneypotExec,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Stop using an account honeypot.
    Remove {
        id: u32,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Release an account's earnings held after a failed honeypot (they
    /// still wait out the usual hold period).
    Release {
        account: String,
        #[command(flatten)]
        admin: AdminArgs,
    },
    /// Change how often providers get honeypots and the rest of the
    /// policy.
    Set {
        /// Send honeypots (the default).
        #[arg(long, conflicts_with = "off")]
        on: bool,
        /// Send none.
        #[arg(long)]
        off: bool,
        /// Chance in thousandths after each task, for providers with fewer
        /// than 10 passed checks and honeypots (default 100).
        #[arg(long, value_name = "PER_MILLE")]
        new: Option<u32>,
        /// ...for other providers (default 20).
        #[arg(long, value_name = "PER_MILLE")]
        provider: Option<u32>,
        /// ...for providers' nodes an admin trusts (default 0).
        #[arg(long, value_name = "PER_MILLE")]
        trusted: Option<u32>,
        /// ...for providers with a strike (default 250).
        #[arg(long, value_name = "PER_MILLE")]
        struck: Option<u32>,
        /// The image of built-in Docker and microVM honeypots: any image
        /// with a POSIX sh; one your jobs use hides them best. "" for none.
        #[arg(long)]
        image: Option<String>,
        /// How long a failed honeypot holds the provider's earnings
        /// (default 24h).
        #[arg(long)]
        hold: Option<String>,
        /// Time providers' CPU, disk and memory again this often (default
        /// 24h, 0 for only when their benchmark changes).
        #[arg(long)]
        retime: Option<String>,
        #[command(flatten)]
        admin: AdminArgs,
    },
}

async fn call(home: &Path, admin: &AdminArgs, op: AdminOp) -> Result<VerifyView> {
    let client = connect_admin(home, admin).await?;
    let r = client.call(op).await;
    client.close().await;
    match r? {
        AdminResponse::Verify(v) => Ok(*v),
        AdminResponse::Error(e) => bail!("{e}"),
        _ => bail!("unexpected response (is the control plane older than 1.20?)"),
    }
}

fn secs(s: &str) -> Result<u64> {
    if s.trim() == "0" {
        return Ok(0);
    }
    Ok(parse_duration_ms(s)? / 1000)
}

/// What a honeypot sent by hand runs as.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum HoneypotExec {
    Wasm,
    Docker,
    Microvm,
}

pub async fn honeypot(home: &Path, cmd: HoneypotCmd) -> Result<i32> {
    match cmd {
        HoneypotCmd::Send {
            node,
            gpu,
            executor,
            admin,
        } => {
            let executor = match executor {
                HoneypotExec::Wasm => Executor::Wasm,
                HoneypotExec::Docker => Executor::Docker,
                HoneypotExec::Microvm => Executor::Microvm,
            };
            let before = call(home, &admin, AdminOp::Verify).await?;
            let v = call(
                home,
                &admin,
                AdminOp::HoneypotSend {
                    node: node.clone(),
                    executor,
                    gpu,
                },
            )
            .await?;
            let sent = v
                .runs
                .iter()
                .find(|r| !before.runs.iter().any(|b| b.job == r.job));
            match sent {
                Some(r) => err!(
                    "{} {executor} honeypot sent to {} (job {}); `pumasi honeypot list` shows how it went",
                    if gpu { "a GPU" } else { "a" },
                    r.node_name,
                    r.job
                ),
                None => err!("honeypot sent to {node}"),
            }
        }
        HoneypotCmd::List { output, admin } => {
            let v = call(home, &admin, AdminOp::Verify).await?;
            match output {
                Output::Json => out!("{}", serde_json::to_string_pretty(&v)?),
                Output::Table => print_honeypots(&v),
            }
        }
        HoneypotCmd::Add { job, task, admin } => {
            let job: JobId = job.parse()?;
            let before = call(home, &admin, AdminOp::Verify).await?;
            let v = call(home, &admin, AdminOp::HoneypotAdd { job, task }).await?;
            let added: Vec<_> = v
                .honeypots
                .iter()
                .filter(|h| !before.honeypots.iter().any(|b| b.id == h.id))
                .collect();
            for h in &added {
                err!(
                    "honeypot {} from task {}/{}: waiting for one of your machines to confirm it",
                    h.id,
                    h.source,
                    h.task
                );
            }
        }
        HoneypotCmd::Remove { id, admin } => {
            call(home, &admin, AdminOp::HoneypotRemove { id }).await?;
            err!("honeypot {id} removed");
        }
        HoneypotCmd::Release { account, admin } => {
            call(
                home,
                &admin,
                AdminOp::HoneypotRelease {
                    account: account.clone(),
                },
            )
            .await?;
            err!("{account}'s earnings are released after their usual hold period");
        }
        HoneypotCmd::Set {
            on,
            off,
            new,
            provider,
            trusted,
            struck,
            image,
            hold,
            retime,
            admin,
        } => {
            let patch = VerifyPolicyPatch {
                honeypots: if on {
                    Some(true)
                } else if off {
                    Some(false)
                } else {
                    None
                },
                new_permille: new,
                provider_permille: provider,
                trusted_permille: trusted,
                struck_permille: struck,
                image,
                hold_secs: hold.as_deref().map(secs).transpose()?,
                retime_secs: retime.as_deref().map(secs).transpose()?,
            };
            if patch.is_empty() {
                bail!("nothing to change (see `pumasi honeypot set --help`)");
            }
            let v = call(home, &admin, AdminOp::SetVerifyPolicy(patch)).await?;
            print_policy(&v);
        }
    }
    Ok(0)
}

fn print_policy(v: &VerifyView) {
    let p = &v.policy;
    if p.honeypots {
        out!(
            "honeypots after each task: new providers {}‰, providers {}‰, trusted {}‰, struck {}‰",
            p.new_permille,
            p.provider_permille,
            p.trusted_permille,
            p.struck_permille
        );
    } else {
        out!("honeypots: off");
    }
    out!(
        "built-in image honeypots: {}",
        if p.image.is_empty() {
            "none".to_string()
        } else {
            p.image.clone()
        }
    );
    out!(
        "a failed honeypot holds the account's earnings for {}",
        human_duration(p.hold_secs)
    );
    out!(
        "providers are timed again {}",
        if p.retime_secs == 0 {
            "only when their benchmark changes".to_string()
        } else {
            format!("every {}", human_duration(p.retime_secs))
        }
    );
}

fn print_honeypots(v: &VerifyView) {
    print_policy(v);
    for (account, until) in &v.held {
        out!(
            "HELD: {account}'s earnings until {} (`pumasi honeypot release {account}`)",
            local_time(*until, true)
        );
    }
    out!();
    if v.honeypots.is_empty() {
        out!("no account honeypots (`pumasi honeypot add JOB`); built-in ones only");
    } else {
        out!(
            "{:<4} {:<12} {:<20} {:<8} {:<10} {:>5} {:>6} {:>6}  FROM",
            "ID",
            "ACCOUNT",
            "NAME",
            "EXEC",
            "STATE",
            "SENT",
            "PASSED",
            "FAILED"
        );
        for h in &v.honeypots {
            let state = if h.problem.is_some() {
                "unusable"
            } else if h.confirmed {
                "in use"
            } else {
                "confirming"
            };
            out!(
                "{:<4} {:<12} {:<20} {:<8} {:<10} {:>5} {:>6} {:>6}  {}/{}",
                h.id,
                crate::truncate(&h.account, 12),
                crate::truncate(&h.name, 20),
                h.executor.to_string(),
                state,
                h.sent,
                h.passed,
                h.failed,
                h.source,
                h.task
            );
            if let Some(p) = &h.problem {
                out!("     {p}");
            }
        }
    }
    if !v.runs.is_empty() {
        out!();
        out!(
            "{:<17} {:<16} {:<12} {:<8} RESULT",
            "SENT",
            "NODE",
            "HONEYPOT",
            "EXEC"
        );
        for r in &v.runs {
            out!(
                "{:<17} {:<16} {:<12} {:<8} {}",
                local_time(r.sent_unix, true),
                crate::truncate(&r.node_name, 16),
                match r.honeypot {
                    Some(h) => format!("#{h}"),
                    None if v.gpu_runs.contains(&r.job) => "built-in GPU".to_string(),
                    None => "built-in".to_string(),
                },
                r.executor.to_string(),
                r.result
                    .as_ref()
                    .map_or("running".to_string(), |x| x.to_string())
            );
        }
    }
}

/// `pumasi score`.
pub async fn score(home: &Path, output: Output, admin: &AdminArgs) -> Result<i32> {
    let v = call(home, admin, AdminOp::Verify).await?;
    match output {
        Output::Json => out!("{}", serde_json::to_string_pretty(&v.scores)?),
        Output::Table => {
            out!(
                "{:<16} {:<10} {:>5} {:>7} {:>7} {:>7} {:>9} {:>6}  DISK",
                "NODE",
                "LEVEL",
                "SCORE",
                "UPTIME",
                "CHECKS",
                "RUNS",
                "HONEYPOTS",
                "LOST"
            );
            for s in &v.scores {
                out!(
                    "{:<16} {:<10} {:>5} {:>6}% {:>6}% {:>6}% {:>9} {:>6}  {}",
                    crate::truncate(&s.name, 16),
                    s.level.to_string(),
                    s.score,
                    s.uptime_permille / 10,
                    s.checks_permille / 10,
                    s.completion_permille / 10,
                    format!("{}/{}", s.honeypots_passed, s.honeypots_failed),
                    s.runs_lost,
                    disk_note(s)
                );
            }
        }
    }
    Ok(0)
}

/// `pumasi score --days N` (1.23): each node's hourly scores as a line of
/// blocks, one a day (its lowest score that day), with the lowest and the
/// latest.
pub async fn score_history(
    home: &Path,
    days: u32,
    output: Output,
    admin: &AdminArgs,
) -> Result<i32> {
    let client = connect_admin(home, admin).await?;
    let res = client.call(AdminOp::ScoreHistory { days }).await;
    client.close().await;
    let hist = match res {
        Ok(AdminResponse::ScoreHistory(h)) => h,
        Ok(_) => bail!("unexpected response"),
        Err(e) => {
            return Err(e.context(
                "this control plane keeps no score history (it came in 1.23); upgrade it with `pumasi upgrade`",
            ));
        }
    };
    match output {
        Output::Json => out!("{}", serde_json::to_string_pretty(&hist)?),
        Output::Table => {
            out!(
                "{:<16} {:>6} {:>6}  ONE BLOCK A DAY (ITS LOWEST), OLDEST FIRST",
                "NODE",
                "LOWEST",
                "NOW"
            );
            for s in &hist {
                let lowest = s.points.iter().map(|p| p.1).min().unwrap_or(0);
                let now = s.points.last().map_or(0, |p| p.1);
                out!(
                    "{:<16} {:>6} {:>6}  {}",
                    crate::truncate(&s.name, 16),
                    lowest,
                    now,
                    daily_blocks(&s.points)
                );
            }
            if hist.is_empty() {
                err!("(no scores yet: the control plane records them once an hour)");
            }
        }
    }
    Ok(0)
}

/// One block per day with points, by the day's lowest score.
pub fn daily_blocks(points: &[(u64, u16)]) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let mut days: std::collections::BTreeMap<u64, u16> = std::collections::BTreeMap::new();
    for &(t, v) in points {
        let d = days.entry(t / 86_400).or_insert(v);
        *d = (*d).min(v);
    }
    days.values()
        .map(|&v| BLOCKS[(v.min(1000) as usize * 7 + 500) / 1000])
        .collect()
}

fn disk_note(s: &ProviderScore) -> String {
    match (&s.disk, s.disk_label) {
        (Some(d), Some(l)) => format!(
            "{l} (timed {} MB/s, {} us a read)",
            d.seq_read_mb_s, d.read_us
        ),
        (Some(d), None) => format!(
            "claims {}, timed {} ({} MB/s, {} us)",
            d.claimed_class, d.class, d.seq_read_mb_s, d.read_us
        ),
        (None, Some(l)) => l.to_string(),
        (None, None) => "-".into(),
    }
}

/// What `pumasi node NODE` adds about the node's score and the cluster's
/// timings.
pub fn print_node_score(s: &ProviderScore) {
    out!(
        "  score {} ({}): uptime {}%, checks {}%, runs {}% ({} done, {} lost)",
        s.score,
        s.level,
        s.uptime_permille / 10,
        s.checks_permille / 10,
        s.completion_permille / 10,
        s.runs_done,
        s.runs_lost
    );
    if s.honeypots_passed + s.honeypots_failed > 0 {
        out!(
            "  honeypots passed {}, failed {}",
            s.honeypots_passed,
            s.honeypots_failed
        );
    }
    if let Some(d) = &s.disk {
        out!(
            "  disk timed by the cluster: {} MB/s read, {} MB/s write, {} us a read: {}{}",
            d.seq_read_mb_s,
            d.seq_write_mb_s,
            d.read_us,
            d.class,
            if d.correct { "" } else { " (WRONG ANSWER)" }
        );
    }
    if let Some(m) = &s.memory {
        out!(
            "  memory timed by the cluster: {} MB/s (claims {}){}",
            m.measured_mb_s,
            m.claimed_mb_s,
            if m.correct { "" } else { " (WRONG ANSWER)" }
        );
    }
    if let Some(until) = s.held_until {
        out!(
            "  earnings HELD after a failed honeypot until {}",
            local_time(until, true)
        );
    }
}

/// The node's score, from a 1.20 control plane.
pub async fn node_score(client: &pumasi_cluster::AdminClient, id: &str) -> Option<ProviderScore> {
    match client.call(AdminOp::Verify).await {
        Ok(AdminResponse::Verify(v)) => v.scores.into_iter().find(|s| s.node == id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_block_a_day_by_its_lowest() {
        let pts = [(0, 1000), (3600, 400), (86_400, 0), (2 * 86_400, 1000)];
        assert_eq!(super::daily_blocks(&pts), "▄▁█");
    }
}
