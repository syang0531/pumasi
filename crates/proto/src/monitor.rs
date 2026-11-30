//! Monitoring (phase 11): the metrics nodes report, the time series the
//! control plane keeps, cluster events, live task logs, alert rules and
//! the webhooks alerts go to.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    job::{JobId, parse_duration_ms},
    manage::{LabelSet, Selector},
    msg::TaskState,
};

/// How often an agent samples its machine.
pub const METRICS_EVERY_SECS: u64 = 5;

/// What a node measured about itself at one moment (protocol 10).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeMetrics {
    /// Busy share of all CPUs, 0 to 100.
    pub cpu_percent: f32,
    /// One-minute load average (0 where the OS has none, like Windows).
    pub load1: f32,
    pub memory_used: u64,
    pub memory_total: u64,
    /// The disk under the agent's data directory.
    pub disk_used: u64,
    pub disk_total: u64,
    /// Bytes received and sent on every interface but loopback, since the
    /// machine started (counters).
    pub net_rx: u64,
    pub net_tx: u64,
    /// The hottest temperature sensor, in °C, where the OS shows one.
    pub temp_c: Option<f32>,
    pub gpus: Vec<GpuMetrics>,
    /// Tasks running when sampled.
    pub running: u32,
}

/// One GPU at one moment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuMetrics {
    /// [`crate::gpu::GpuInfo::index`].
    pub index: u32,
    pub util_percent: f32,
    pub mem_used_mib: u64,
    pub mem_total_mib: u64,
    pub temp_c: Option<f32>,
    pub power_w: Option<f32>,
}

impl NodeMetrics {
    /// The hottest sensor, GPUs included.
    pub fn hottest(&self) -> Option<f32> {
        self.gpus
            .iter()
            .filter_map(|g| g.temp_c)
            .chain(self.temp_c)
            .fold(None, |a: Option<f32>, t| Some(a.map_or(t, |a| a.max(t))))
    }

    pub fn disk_percent(&self) -> Option<f32> {
        (self.disk_total > 0).then(|| self.disk_used as f32 * 100.0 / self.disk_total as f32)
    }
}

/// A node's metrics over one step of a time series: averages over the
/// step (temperatures: the highest), rates in bytes per second.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricPoint {
    /// Start of the step.
    pub unix: u64,
    pub cpu_percent: f32,
    pub load1: f32,
    pub memory_used: u64,
    pub memory_total: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub temp_c: Option<f32>,
    /// Mean use of the node's GPUs, when it has any.
    pub gpu_percent: Option<f32>,
    /// VRAM in use on all its GPUs.
    pub gpu_mem_used_mib: u64,
    pub running: f32,
}

/// What `pumasi metrics` and `pumasi top` show.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsView {
    pub nodes: Vec<NodeMetricsView>,
    pub cluster: ClusterMetrics,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeMetricsView {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub slots: u32,
    pub running: u32,
    /// The latest sample and when it came; none from agents older than
    /// protocol 10.
    pub latest: Option<NodeMetrics>,
    pub latest_unix: u64,
    /// Network rates between the last two samples.
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    /// The time series asked for, oldest first, `step_secs` apart.
    pub step_secs: u32,
    pub series: Vec<MetricPoint>,
}

/// The cluster's queue and run counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterMetrics {
    /// Runs waiting for a node, by job priority (highest first).
    pub queued: Vec<(i32, u32)>,
    pub running: u32,
    /// Jobs waiting for other jobs (`after`).
    pub waiting_jobs: u32,
    /// Queued runs held back by their account's quota in the last
    /// scheduling pass.
    pub quota_blocked: u32,
    /// Since the control plane started.
    pub runs_succeeded: u64,
    pub runs_failed: u64,
    pub preemptions: u64,
    pub check_mismatches: u64,
    pub alerts_firing: u32,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EventLevel {
    #[default]
    Info,
    Warning,
    Critical,
}

impl fmt::Display for EventLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EventLevel::Info => "info",
            EventLevel::Warning => "warning",
            EventLevel::Critical => "critical",
        })
    }
}

/// Something that happened in the cluster: a node came or went, a job
/// finished, a check disagreed, an alert fired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventView {
    pub seq: u64,
    pub unix: u64,
    pub level: EventLevel,
    /// `node.offline`, `job.failed`, `alert.firing`, ...
    pub kind: String,
    /// The node's name.
    pub node: Option<String>,
    pub job: Option<JobId>,
    /// The job's account.
    pub account: Option<String>,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Live logs
// ---------------------------------------------------------------------------

/// Output of one task from the offsets asked for: what its current run
/// printed so far, or all of it once the task is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunk {
    /// The run the output belongs to. When it is not the attempt asked
    /// for, the offsets start again from 0.
    pub attempt: u32,
    pub stdout_from: u64,
    pub stdout: Vec<u8>,
    pub stderr_from: u64,
    pub stderr: Vec<u8>,
    pub state: TaskState,
    /// The task finished: nothing more will come.
    pub done: bool,
    /// The output is streamed while the task runs (WASM and Docker, and
    /// microVMs on 1.6 agents; an older agent's microVM output comes when
    /// it finishes).
    pub live: bool,
}

/// Largest output one [`LogChunk`] carries per stream.
pub const LOG_CHUNK_BYTES: usize = 1 << 20;

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

/// When the cluster raises alerts. `None` (or `false`) turns a rule off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertPolicy {
    /// A node (not cordoned) offline for this long.
    pub node_offline_secs: Option<u64>,
    /// Too many runs failing across the cluster.
    pub failure_rate: Option<FailureRate>,
    /// A node's disk, or the control plane's, fuller than this percentage.
    pub disk_percent: Option<u8>,
    /// A CPU or GPU sensor hotter than this, in °C.
    pub temp_c: Option<u16>,
    /// A node's new benchmark this many percent slower than its last one.
    pub perf_drop_percent: Option<u8>,
    /// A drive's SMART health failing, worn out (90% used) or with media
    /// errors.
    pub smart: bool,
    /// A check run disagreeing with a provider's result.
    pub check_mismatch: bool,
}

impl Default for AlertPolicy {
    fn default() -> Self {
        Self {
            node_offline_secs: Some(60),
            failure_rate: Some(FailureRate::default()),
            disk_percent: Some(90),
            temp_c: Some(90),
            perf_drop_percent: Some(25),
            smart: true,
            check_mismatch: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRate {
    pub percent: u8,
    pub window_secs: u64,
    /// Fewer runs than this in the window never fire.
    pub min_runs: u32,
}

impl Default for FailureRate {
    fn default() -> Self {
        Self {
            percent: 50,
            window_secs: 900,
            min_runs: 10,
        }
    }
}

impl AlertPolicy {
    pub fn validate(&self) -> Result<()> {
        if let Some(f) = &self.failure_rate {
            ensure!(
                (1..=100).contains(&f.percent),
                "failure rate must be 1% to 100%"
            );
            ensure!(f.window_secs >= 60, "failure window must be at least 1m");
        }
        if let Some(p) = self.disk_percent {
            ensure!((1..=100).contains(&p), "disk must be 1% to 100%");
        }
        if let Some(p) = self.perf_drop_percent {
            ensure!((1..=99).contains(&p), "perf drop must be 1% to 99%");
        }
        Ok(())
    }

    /// One line per rule, for `pumasi alert ls`.
    pub fn describe(&self) -> Vec<(&'static str, String)> {
        self.describe_in(false)
    }

    /// One line per rule, in Korean with `ko`.
    pub fn describe_in(&self, ko: bool) -> Vec<(&'static str, String)> {
        if ko {
            return self.describe_ko();
        }
        let off = || "off".to_string();
        vec![
            (
                "node_offline",
                self.node_offline_secs
                    .map(|s| format!("a node offline for {}", human_duration(s)))
                    .unwrap_or_else(off),
            ),
            (
                "failure_rate",
                self.failure_rate
                    .map(|f| {
                        format!(
                            "{}% of runs failing over {} (at least {} runs)",
                            f.percent,
                            human_duration(f.window_secs),
                            f.min_runs
                        )
                    })
                    .unwrap_or_else(off),
            ),
            (
                "disk",
                self.disk_percent
                    .map(|p| format!("a disk over {p}% full"))
                    .unwrap_or_else(off),
            ),
            (
                "temperature",
                self.temp_c
                    .map(|t| format!("a sensor over {t} °C"))
                    .unwrap_or_else(off),
            ),
            (
                "perf_drop",
                self.perf_drop_percent
                    .map(|p| format!("a benchmark {p}% slower than the last"))
                    .unwrap_or_else(off),
            ),
            (
                "smart",
                if self.smart {
                    "a drive failing SMART, worn out or with media errors".into()
                } else {
                    off()
                },
            ),
            (
                "check_mismatch",
                if self.check_mismatch {
                    "a check run disagreeing with a result".into()
                } else {
                    off()
                },
            ),
            (
                "fan",
                self.temp_c
                    .map(|_| {
                        format!(
                            "a fan standing still for {} with a sensor at {FAN_HOT_C:.0} °C (on with temperature)",
                            human_duration(FAN_STOPPED_SECS)
                        )
                    })
                    .unwrap_or_else(off),
            ),
            (
                "gpu",
                "a GPU cordoned after hardware errors (always on)".into(),
            ),
        ]
    }
}

impl AlertPolicy {
    fn describe_ko(&self) -> Vec<(&'static str, String)> {
        let off = || "꺼짐".to_string();
        vec![
            (
                "node_offline",
                self.node_offline_secs
                    .map(|s| format!("노드가 {} 동안 오프라인", human_duration(s)))
                    .unwrap_or_else(off),
            ),
            (
                "failure_rate",
                self.failure_rate
                    .map(|f| {
                        format!(
                            "{} 동안 실행의 {}% 실패 (최소 {}회)",
                            human_duration(f.window_secs),
                            f.percent,
                            f.min_runs
                        )
                    })
                    .unwrap_or_else(off),
            ),
            (
                "disk",
                self.disk_percent
                    .map(|p| format!("디스크 사용량 {p}% 초과"))
                    .unwrap_or_else(off),
            ),
            (
                "temperature",
                self.temp_c
                    .map(|t| format!("센서 온도 {t} °C 초과"))
                    .unwrap_or_else(off),
            ),
            (
                "perf_drop",
                self.perf_drop_percent
                    .map(|p| format!("벤치마크가 지난번보다 {p}% 느림"))
                    .unwrap_or_else(off),
            ),
            (
                "smart",
                if self.smart {
                    "드라이브 SMART 실패, 수명 다함, 미디어 오류".into()
                } else {
                    off()
                },
            ),
            (
                "check_mismatch",
                if self.check_mismatch {
                    "검증 실행이 결과와 다름".into()
                } else {
                    off()
                },
            ),
            (
                "fan",
                self.temp_c
                    .map(|_| {
                        format!(
                            "센서 {FAN_HOT_C:.0} °C 이상에서 팬이 {} 동안 멈춤 (온도 규칙을 따름)",
                            human_duration(FAN_STOPPED_SECS)
                        )
                    })
                    .unwrap_or_else(off),
            ),
            ("gpu", "하드웨어 오류로 격리된 GPU (항상 켜짐)".into()),
        ]
    }
}

/// `90s`, `2m`, `1h`, `1d`.
pub fn human_duration(secs: u64) -> String {
    match secs {
        s if s >= 86_400 && s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 60 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// `off`, `none`, `false` or `0` turn a rule off.
pub fn is_off(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "false" | "no" | "0"
    )
}

/// A duration (`2m`), or `off`.
pub fn parse_opt_secs(s: &str) -> Result<Option<u64>> {
    if is_off(s) {
        return Ok(None);
    }
    Ok(Some(parse_duration_ms(s)? / 1000))
}

/// A percentage (`90%` or `90`), or `off`.
pub fn parse_opt_percent(s: &str) -> Result<Option<u8>> {
    if is_off(s) {
        return Ok(None);
    }
    let n: u8 = s
        .trim()
        .trim_end_matches('%')
        .trim()
        .parse()
        .with_context(|| format!("invalid percentage {s:?}"))?;
    ensure!((1..=100).contains(&n), "percentage must be 1 to 100: {s:?}");
    Ok(Some(n))
}

/// `on`/`off` and the like.
pub fn parse_switch(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => bail!("expected on or off, not {s:?}"),
    }
}

/// An alert that is firing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertView {
    /// `node_offline`, `disk`, ...
    pub rule: String,
    /// What it is about: a node's name, or `cluster`.
    pub subject: String,
    pub level: EventLevel,
    pub message: String,
    pub since_unix: u64,
}

/// What a webhook's body looks like.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebhookFormat {
    /// `{"text": ...}`: Slack incoming webhooks, Mattermost, Rocket.Chat,
    /// and Discord's `/slack` endpoints.
    Slack,
    /// `{"content": ...}`: Discord webhooks.
    Discord,
    /// The whole alert as JSON, for your own receiver.
    #[default]
    Json,
    // 1.22 from here.
    /// A Telegram bot's `sendMessage`:
    /// `https://api.telegram.org/bot<TOKEN>/sendMessage?chat_id=<CHAT>`.
    Telegram,
    /// An ntfy topic (`https://ntfy.sh/<topic>` or your own server): the
    /// text as the body, the title, priority and tags as headers. Put
    /// `user:password@` in the URL for a protected topic.
    Ntfy,
    /// Email over SMTP: `smtp://user:password@host:587?from=a@b&to=c@d`
    /// (STARTTLS, required except to a loopback address) or `smtps://`
    /// (TLS from the start, port 465).
    Email,
    // 1.23 from here.
    /// A browser's push subscription (Web Push): the push service's
    /// endpoint with the subscription's keys after `#`,
    /// `https://fcm.googleapis.com/fcm/send/…#p256dh=…&auth=…`. The
    /// dashboard adds one when a phone or browser turns notifications on;
    /// the control plane encrypts each notice for it (RFC 8291) and signs
    /// the request with its VAPID key (RFC 8292).
    WebPush,
}

/// How many webhook formats this build knows: a client sends it with
/// [`AdminOp::AlertsKnown`](crate::msg::AdminOp), and formats past it come
/// back as [`WebhookFormat::Json`].
pub const WEBHOOK_FORMATS: u8 = 7;

impl WebhookFormat {
    /// The format a webhook URL most likely wants.
    pub fn detect(url: &str) -> Self {
        let host = url_host(url).to_ascii_lowercase();
        let path = url.to_ascii_lowercase();
        if path.starts_with("smtp://") || path.starts_with("smtps://") {
            WebhookFormat::Email
        } else if PushTarget::parse(url).is_ok() {
            WebhookFormat::WebPush
        } else if host == "api.telegram.org"
            || path.contains("/sendmessage") && path.contains("/bot")
        {
            WebhookFormat::Telegram
        } else if host == "ntfy.sh" || host.starts_with("ntfy.") {
            WebhookFormat::Ntfy
        } else if host.ends_with("discord.com") || host.ends_with("discordapp.com") {
            if path.trim_end_matches('/').ends_with("/slack") {
                WebhookFormat::Slack
            } else {
                WebhookFormat::Discord
            }
        } else if host.ends_with("slack.com") || path.contains("/hooks/") {
            WebhookFormat::Slack
        } else {
            WebhookFormat::Json
        }
    }
}

impl fmt::Display for WebhookFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WebhookFormat::Slack => "slack",
            WebhookFormat::Discord => "discord",
            WebhookFormat::Json => "json",
            WebhookFormat::Telegram => "telegram",
            WebhookFormat::Ntfy => "ntfy",
            WebhookFormat::Email => "email",
            WebhookFormat::WebPush => "webpush",
        })
    }
}

impl WebhookFormat {
    /// Whether a client older than 1.22 knows it.
    pub fn is_new(self) -> bool {
        matches!(
            self,
            WebhookFormat::Telegram
                | WebhookFormat::Ntfy
                | WebhookFormat::Email
                | WebhookFormat::WebPush
        )
    }

    /// The format as a client that knows the first `known` formats sees
    /// it: one it does not know shows as JSON (1.23).
    pub fn shown_to(self, known: u8) -> Self {
        if (self as u8) < known {
            self
        } else {
            WebhookFormat::Json
        }
    }
}

impl FromStr for WebhookFormat {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "slack" | "mattermost" => WebhookFormat::Slack,
            "discord" => WebhookFormat::Discord,
            "json" => WebhookFormat::Json,
            "telegram" => WebhookFormat::Telegram,
            "ntfy" => WebhookFormat::Ntfy,
            "email" | "smtp" => WebhookFormat::Email,
            "webpush" | "web-push" | "push" => WebhookFormat::WebPush,
            other => bail!(
                "unknown webhook format {other:?} (slack, discord, json, telegram, ntfy, email or webpush)"
            ),
        })
    }
}

/// Where alerts go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookSpec {
    pub name: String,
    pub url: String,
    pub format: WebhookFormat,
}

impl WebhookSpec {
    pub fn validate(&self) -> Result<()> {
        crate::manage::validate_schedule_name(&self.name)
            .map_err(|e| anyhow::anyhow!("{e:#}").context("webhook name"))?;
        let lower = self.url.to_ascii_lowercase();
        if self.format == WebhookFormat::Email {
            MailTarget::parse(&self.url)?;
        } else if self.format == WebhookFormat::WebPush {
            PushTarget::parse(&self.url)?;
        } else {
            ensure!(
                lower.starts_with("https://") || lower.starts_with("http://"),
                "webhook URL must start with https:// or http://"
            );
        }
        if self.format == WebhookFormat::Telegram {
            ensure!(
                query_param(&self.url, "chat_id").is_some(),
                "a Telegram URL names the chat: .../bot<TOKEN>/sendMessage?chat_id=<CHAT>"
            );
        }
        ensure!(!url_host(&self.url).is_empty(), "webhook URL has no host");
        ensure!(self.url.len() <= 2048, "webhook URL is too long");
        Ok(())
    }
}

/// A query parameter of a URL, percent-decoded.
pub fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1.split('#').next()?;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How an email webhook's connection is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailTls {
    /// `smtp://`: STARTTLS, which the server must offer unless it is
    /// this machine ([`MailTarget::loopback`]).
    StartTls,
    /// `smtps://`: TLS from the first byte.
    Implicit,
}

/// Where an email webhook sends: `smtp://user:pass@host:587?from=..&to=..`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTarget {
    pub host: String,
    pub port: u16,
    pub tls: MailTls,
    pub user: Option<String>,
    pub password: Option<String>,
    pub from: String,
    pub to: Vec<String>,
}

impl MailTarget {
    pub fn parse(url: &str) -> Result<Self> {
        let (scheme, rest) = url
            .split_once("://")
            .context("an email webhook is smtp://... or smtps://...")?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "smtp" => MailTls::StartTls,
            "smtps" => MailTls::Implicit,
            other => bail!("an email webhook is smtp:// or smtps://, not {other}://"),
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let (cred, hostport) = match authority.rsplit_once('@') {
            Some((c, h)) => (Some(c), h),
            None => (None, authority),
        };
        let (user, password) = match cred {
            Some(c) => {
                let (u, p) = c.split_once(':').unwrap_or((c, ""));
                (Some(percent_decode(u)), Some(percent_decode(p)))
            }
            None => (None, None),
        };
        let host = url_host(url).to_string();
        ensure!(!host.is_empty(), "the email webhook has no host");
        let port = match hostport.rsplit_once(':') {
            Some((_, p)) if !hostport.ends_with(']') => {
                p.parse().with_context(|| format!("invalid port {p:?}"))?
            }
            _ => match tls {
                MailTls::Implicit => 465,
                _ => 587,
            },
        };
        let from = query_param(url, "from").context("an email webhook needs ?from=ADDRESS")?;
        let to: Vec<String> = query_param(url, "to")
            .context("an email webhook needs &to=ADDRESS[,ADDRESS...]")?
            .split(',')
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        for a in std::iter::once(&from).chain(&to) {
            ensure!(
                a.contains('@') && !a.contains(['\r', '\n', '<', '>']),
                "invalid email address {a:?}"
            );
        }
        ensure!(
            !to.is_empty() && to.len() <= 20,
            "an email webhook has 1 to 20 recipients"
        );
        Ok(Self {
            host,
            port,
            tls,
            user,
            password,
            from,
            to,
        })
    }

    /// The server is this machine: `localhost` or a loopback address.
    pub fn loopback(&self) -> bool {
        self.host == "localhost"
            || self
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }
}

/// The host of a URL (no scheme, credentials, port or path).
pub fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split(']').next().unwrap_or("");
    }
    host.split(':').next().unwrap_or("")
}

/// A Web Push subscription as a webhook URL (1.23): the push service's
/// endpoint, and after `#` the browser's P-256 key (`p256dh`, 65 bytes)
/// and authentication secret (`auth`, 16 bytes), both base64url as the
/// browser's `PushSubscription.toJSON()` gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTarget {
    pub endpoint: String,
    pub p256dh: [u8; 65],
    pub auth: [u8; 16],
}

impl PushTarget {
    pub fn parse(url: &str) -> Result<Self> {
        let (endpoint, keys) = url.split_once('#').context(
            "a Web Push URL carries the subscription's keys: ENDPOINT#p256dh=KEY&auth=SECRET",
        )?;
        let lower = endpoint.to_ascii_lowercase();
        let host = url_host(endpoint);
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            lower.starts_with("https://") || lower.starts_with("http://") && loopback,
            "a push endpoint must be https:// (http:// only on this machine)"
        );
        ensure!(!host.is_empty(), "the push endpoint has no host");
        let key = |name: &str| -> Result<Vec<u8>> {
            let v = keys
                .split('&')
                .find_map(|kv| kv.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
                .with_context(|| format!("the push URL has no {name}"))?;
            let v = v.trim_end_matches('=');
            data_encoding::BASE64URL_NOPAD
                .decode(v.as_bytes())
                .with_context(|| format!("{name} is not base64url"))
        };
        let p256dh: [u8; 65] = key("p256dh")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("p256dh must be a 65-byte P-256 key"))?;
        ensure!(p256dh[0] == 4, "p256dh must be an uncompressed P-256 key");
        let auth: [u8; 16] = key("auth")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("auth must be 16 bytes"))?;
        Ok(Self {
            endpoint: endpoint.to_string(),
            p256dh,
            auth,
        })
    }

    /// The webhook URL of a subscription.
    pub fn url(endpoint: &str, p256dh: &str, auth: &str) -> String {
        format!(
            "{endpoint}#p256dh={}&auth={}",
            p256dh.trim_end_matches('='),
            auth.trim_end_matches('=')
        )
    }

    /// The origin of the endpoint, VAPID's audience: `https://host[:port]`.
    pub fn origin(&self) -> String {
        let (scheme, rest) = self.endpoint.split_once("://").unwrap_or(("https", ""));
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        format!("{}://{authority}", scheme.to_ascii_lowercase())
    }
}

/// A URL with everything after the host hidden: webhook URLs carry their
/// secret in the path.
pub fn redact_url(url: &str) -> String {
    let scheme = url.split_once("://").map_or("https", |(s, _)| s);
    format!("{scheme}://{}/…", url_host(url))
}

/// A webhook and how its deliveries went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookView {
    pub name: String,
    /// The URL with its path hidden.
    pub target: String,
    pub format: WebhookFormat,
    pub sent: u64,
    pub failed: u64,
    pub last_unix: Option<u64>,
    pub last_error: Option<String>,
}

/// Rules, what fires now, and where alerts go.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlertsView {
    pub policy: AlertPolicy,
    pub firing: Vec<AlertView>,
    pub webhooks: Vec<WebhookView>,
}

// ---------------------------------------------------------------------------
// Alert tuning, silences (1.6)
// ---------------------------------------------------------------------------

/// The alert rules, by the names `pumasi alert` and notices use.
pub const ALERT_RULES: &[&str] = &[
    "node_offline",
    "failure_rate",
    "disk",
    "temperature",
    "perf_drop",
    "smart",
    "check_mismatch",
    "fan",
    "gpu",
];

/// Other thresholds for the nodes a selector picks (1.6). `None` keeps
/// the cluster's rule; `Some(None)` turns the rule off for these nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertOverride {
    /// The nodes it is for: `name=imac`, `gpu=nvidia`, `os=windows`.
    pub nodes: Selector,
    pub node_offline_secs: Option<Option<u64>>,
    pub disk_percent: Option<Option<u8>>,
    pub temp_c: Option<Option<u16>>,
}

impl AlertOverride {
    /// Whether it changes nothing (and can go).
    pub fn is_empty(&self) -> bool {
        self.node_offline_secs.is_none() && self.disk_percent.is_none() && self.temp_c.is_none()
    }

    /// `disk 95%, temperature off`.
    pub fn describe(&self, ko: bool) -> String {
        let off = if ko { "꺼짐" } else { "off" };
        let mut parts = Vec::new();
        if let Some(v) = self.node_offline_secs {
            parts.push(format!(
                "node_offline {}",
                v.map_or(off.to_string(), human_duration)
            ));
        }
        if let Some(v) = self.disk_percent {
            parts.push(format!(
                "disk {}",
                v.map_or(off.to_string(), |p| format!("{p}%"))
            ));
        }
        if let Some(v) = self.temp_c {
            parts.push(format!(
                "temperature {}",
                v.map_or(off.to_string(), |t| format!("{t} °C"))
            ));
        }
        parts.join(", ")
    }
}

/// How alerts are sent beyond [`AlertPolicy`], and per-node thresholds
/// (1.6). Kept apart from the policy so that older CLIs keep reading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertTuning {
    /// Send a firing alert's notice again this often while it fires
    /// (`None`: once).
    pub repeat_secs: Option<u64>,
    /// Send a notice when an alert stops firing.
    pub resolved: bool,
    /// Thresholds for some nodes. A node takes the first override whose
    /// selector names it (`name=...`), else the first that matches its
    /// labels, else the cluster's rules.
    pub overrides: Vec<AlertOverride>,
}

impl Default for AlertTuning {
    fn default() -> Self {
        Self {
            repeat_secs: None,
            resolved: true,
            overrides: Vec::new(),
        }
    }
}

impl AlertTuning {
    pub fn validate(&self) -> Result<()> {
        if let Some(r) = self.repeat_secs {
            ensure!(r >= 60, "alerts repeat at most every minute");
        }
        ensure!(self.overrides.len() <= 64, "at most 64 alert overrides");
        for o in &self.overrides {
            o.nodes.validate()?;
            ensure!(!o.nodes.is_empty(), "an alert override needs a selector");
            if let Some(Some(p)) = o.disk_percent {
                ensure!((1..=100).contains(&p), "disk must be 1% to 100%");
            }
        }
        Ok(())
    }

    /// The override for a node with these labels.
    pub fn override_for(&self, labels: &LabelSet) -> Option<&AlertOverride> {
        let by_name = |o: &&AlertOverride| o.nodes.0.iter().any(|t| t.key == "name");
        self.overrides
            .iter()
            .filter(by_name)
            .find(|o| o.nodes.matches(labels))
            .or_else(|| {
                self.overrides
                    .iter()
                    .filter(|o| !by_name(o))
                    .find(|o| o.nodes.matches(labels))
            })
    }
}

/// Firing alerts that send no notices until `until_unix` (1.6). They still
/// show as firing and in the events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Silence {
    /// Eight hex digits.
    pub id: String,
    /// One rule ([`ALERT_RULES`]), or every rule.
    pub rule: Option<String>,
    /// The nodes it covers, or every subject (the cluster and the control
    /// plane included).
    pub nodes: Option<Selector>,
    pub until_unix: u64,
    pub comment: String,
    /// Who made it (the ticket's name).
    pub by: String,
    pub created_unix: u64,
}

/// What `pumasi alert silence` asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilenceSpec {
    pub rule: Option<String>,
    pub nodes: Option<Selector>,
    /// From now.
    pub secs: u64,
    pub comment: String,
}

impl SilenceSpec {
    pub fn validate(&self) -> Result<()> {
        if let Some(r) = &self.rule {
            ensure!(
                ALERT_RULES.contains(&r.as_str()),
                "unknown alert rule {r:?} ({})",
                ALERT_RULES.join(", ")
            );
        }
        if let Some(s) = &self.nodes {
            s.validate()?;
        }
        ensure!(self.secs >= 60, "a silence lasts at least a minute");
        ensure!(self.secs <= 90 * 86_400, "a silence lasts at most 90 days");
        ensure!(self.comment.len() <= 500, "the comment is too long");
        Ok(())
    }
}

impl Silence {
    /// `disk on name=imac`, `every alert`.
    pub fn describe(&self) -> String {
        let rule = self.rule.as_deref().unwrap_or("every alert");
        match &self.nodes {
            Some(s) => format!("{rule} on {s}"),
            None => rule.to_string(),
        }
    }
}

/// Repeat and resolved notices, per-node thresholds and silences (1.6).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertTuningView {
    pub tuning: AlertTuning,
    /// Silences that have not ended.
    pub silences: Vec<Silence>,
    /// Firing alerts a silence keeps quiet now, as (rule, subject).
    pub silenced: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// Network between nodes (1.6)
// ---------------------------------------------------------------------------

/// Bytes an agent sends to another in one probe, to measure the bandwidth.
pub const PROBE_BYTES: u32 = 1 << 20;
/// Most bytes an agent takes in one probe from another.
pub const PROBE_MAX_BYTES: u32 = 4 << 20;
/// Round trips in one probe (the fastest counts).
pub const PROBE_PINGS: u32 = 5;

/// What one agent measured to another (1.6).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// The node probed (its id).
    pub node: String,
    /// The fastest round trip, in microseconds.
    pub rtt_us: Option<u32>,
    /// Bytes sent and how long they took to arrive, in microseconds.
    pub bytes: u64,
    pub micros: u64,
    /// Whether the path is direct (not through a relay).
    pub direct: Option<bool>,
    pub error: Option<String>,
}

impl ProbeResult {
    /// Bytes per second, when the transfer worked.
    pub fn bps(&self) -> Option<u64> {
        (self.error.is_none() && self.bytes > 0 && self.micros > 0)
            .then(|| self.bytes.saturating_mul(1_000_000) / self.micros)
    }
}

/// The last probe from one node to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkView {
    /// Node names.
    pub from: String,
    pub to: String,
    pub rtt_us: Option<u32>,
    pub bps: Option<u64>,
    pub direct: Option<bool>,
    pub unix: u64,
    pub error: Option<String>,
}

/// `pumasi net`: what the nodes measured between each other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetView {
    /// Every node's name, sorted.
    pub nodes: Vec<String>,
    pub links: Vec<LinkView>,
    /// How often the control plane asks for a probe (0: never).
    pub every_secs: u64,
}

impl NetView {
    /// The link from one node to another, by name.
    pub fn link(&self, from: &str, to: &str) -> Option<&LinkView> {
        self.links.iter().find(|l| l.from == from && l.to == to)
    }
}

/// `1.2 ms`, `250 µs`, `85 ms`.
pub fn human_rtt(us: u32) -> String {
    match us {
        u if u < 1000 => format!("{u} µs"),
        u if u < 10_000 => format!("{:.1} ms", u as f64 / 1000.0),
        u => format!("{} ms", u / 1000),
    }
}

/// `940 Mbit/s`, `12 Mbit/s`, `1.2 Gbit/s`.
pub fn human_bps(bps: u64) -> String {
    let bits = bps as f64 * 8.0;
    if bits >= 1e9 {
        format!("{:.1} Gbit/s", bits / 1e9)
    } else if bits >= 1e6 {
        format!("{:.0} Mbit/s", bits / 1e6)
    } else {
        format!("{:.0} kbit/s", bits / 1e3)
    }
}

// ---------------------------------------------------------------------------
// 1.15: CPU power, the network to the file store, messages by key, alert
// settings in cluster.toml, charts pushed by the control plane
// ---------------------------------------------------------------------------

/// What an agent measures beyond [`NodeMetrics`] (1.15, minor 8), sent
/// right after each sample to a control plane that knows it. Kept apart so
/// [`NodeMetrics`] keeps its layout for older peers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeMetricsExtra {
    /// The CPU package's power draw, in watts: the SMC or IOReport on
    /// Macs, RAPL on Linux (Intel, and AMD from Zen on).
    pub cpu_power_w: Option<f32>,
}

/// The `to` of a link an agent measured to the control plane's file store
/// (1.15) in [`NetView::links`]. Node names cannot start with `@`.
pub const STORE_LINK: &str = "@store";

/// An event with its message by key (1.15), for the Korean dashboard.
/// `text` is `None` for events stored by an older control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyedEvent {
    pub event: EventView,
    pub text: Option<crate::text::Text>,
}

/// A firing alert's message by key (1.15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertText {
    pub rule: String,
    pub subject: String,
    pub text: crate::text::Text,
}

/// The answer to [`crate::msg::AdminOp::MetricsWait`] (1.15): the metrics
/// as [`crate::msg::AdminOp::Metrics`] gives them, and what each node
/// measures beyond them, by node id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsPush {
    pub view: MetricsView,
    pub extra: Vec<(String, NodeMetricsExtra)>,
    /// Each node's fans (1.24), by node id; nodes without any are left
    /// out.
    #[serde(default, deserialize_with = "crate::wire::trailing")]
    pub fans: Vec<(String, Vec<Fan>)>,
}

impl MetricsPush {
    /// What node `id` measures beyond [`NodeMetrics`].
    pub fn extra_of(&self, id: &str) -> Option<&NodeMetricsExtra> {
        self.extra.iter().find(|(n, _)| n == id).map(|(_, e)| e)
    }

    /// Node `id`'s fans (1.24).
    pub fn fans_of(&self, id: &str) -> &[Fan] {
        self.fans
            .iter()
            .find(|(n, _)| n == id)
            .map_or(&[], |(_, f)| f.as_slice())
    }
}

// ---------------------------------------------------------------------------
// 1.24: fans
// ---------------------------------------------------------------------------

/// One fan: the SMC on Macs, hwmon on Linux (`applesmc` on Intel Macs
/// running Linux, the board's monitor chip on PCs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fan {
    /// What the machine calls it (`Exhaust`, `CPU fan`), else `fan 1`.
    pub label: String,
    /// Its speed now.
    pub rpm: u32,
    /// The slowest and fastest it is set to run, where the machine says.
    pub min_rpm: Option<u32>,
    pub max_rpm: Option<u32>,
}

/// The hottest sensor at which a fan standing still raises the `fan`
/// alert (1.24), in °C. Apple Silicon laptops keep their fans still well
/// into the 70s, so it sits above that.
pub const FAN_HOT_C: f32 = 80.0;

/// How long a fan stands still while the machine is that hot before the
/// `fan` alert fires, in seconds.
pub const FAN_STOPPED_SECS: u64 = 60;

/// Fans as `pumasi top` shows them: `1798/2010` rpm, `-` for none.
pub fn describe_fans(fans: &[Fan]) -> String {
    if fans.is_empty() {
        return "-".into();
    }
    fans.iter()
        .map(|f| f.rpm.to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// Who a silence from a `cluster.toml` is by ([`Silence::by`]); since
/// 1.17 followed by `/NAME` ([`file_silence_by`]), so the file can be
/// written back with its silences.
pub const FILE_SILENCE_BY: &str = "cluster.toml";

/// [`Silence::by`] of the `cluster.toml` silence `name` (1.17):
/// `cluster.toml/NAME`. The name lives there because silences are stored
/// as they were in 1.15 (no new field, no new storage layout).
pub fn file_silence_by(name: &str) -> String {
    format!("{FILE_SILENCE_BY}/{name}")
}

/// A silence a `cluster.toml` keeps (1.15): `[silences.NAME]`. Its id
/// comes from its name ([`FileSilence::id`]), so applying the file again
/// finds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSilence {
    pub name: String,
    pub rule: Option<String>,
    pub nodes: Option<Selector>,
    pub until_unix: u64,
    pub comment: String,
}

impl FileSilence {
    /// Eight hex digits from the name.
    pub fn id(&self) -> String {
        file_silence_id(&self.name)
    }

    pub fn validate(&self) -> Result<()> {
        crate::manage::validate_schedule_name(&self.name)
            .map_err(|e| anyhow::anyhow!("{e:#}").context("silence name"))?;
        SilenceSpec {
            rule: self.rule.clone(),
            nodes: self.nodes.clone(),
            secs: 60,
            comment: self.comment.clone(),
        }
        .validate()
    }

    /// Whether `s` is this silence, as stored.
    pub fn same_as(&self, s: &Silence) -> bool {
        s.id == self.id()
            && s.rule == self.rule
            && s.nodes == self.nodes
            && s.until_unix == self.until_unix
            && s.comment == self.comment
            && s.by == file_silence_by(&self.name)
    }
}

/// The id of the `cluster.toml` silence `name`.
pub fn file_silence_id(name: &str) -> String {
    use sha2::Digest;
    let h = sha2::Sha256::digest(format!("pumasi/silence/{name}").as_bytes());
    h[..4].iter().map(|b| format!("{b:02x}")).collect()
}

impl Silence {
    /// Whether a `cluster.toml` keeps it (1.15).
    pub fn from_file(&self) -> bool {
        self.by == FILE_SILENCE_BY || self.file_name().is_some()
    }

    /// Its `[silences.NAME]` (1.17), when a `cluster.toml` of 1.17 or later
    /// made it: the name in [`Silence::by`], checked against the id.
    pub fn file_name(&self) -> Option<&str> {
        let name = self.by.strip_prefix(FILE_SILENCE_BY)?.strip_prefix('/')?;
        (file_silence_id(name) == self.id).then_some(name)
    }

    /// What it covers, by key (1.15).
    pub fn text(&self) -> crate::text::Text {
        use crate::text::Text;
        match (&self.rule, &self.nodes) {
            (None, None) => Text::new("silence.all", [""; 0]),
            (None, Some(s)) => Text::new("silence.all_on", [s.to_string()]),
            (Some(r), None) => Text::new("silence.rule", [r]),
            (Some(r), Some(s)) => Text::new("silence.rule_on", [r.clone(), s.to_string()]),
        }
    }
}

// ---------------------------------------------------------------------------
// Prometheus text format
// ---------------------------------------------------------------------------

/// Checks text in the Prometheus exposition format (version 0.0.4) the
/// way a scraper reads it: `# HELP` and `# TYPE` lines before their
/// samples, valid metric and label names, quoted and escaped label values,
/// numeric values, no family split in two and no sample twice. Returns the
/// number of samples.
pub fn lint_exposition(text: &str) -> Result<usize> {
    use std::collections::{HashMap, HashSet};
    let valid_name = |n: &str, colon: bool| {
        let mut c = n.chars();
        c.next()
            .is_some_and(|f| f.is_ascii_alphabetic() || f == '_' || (colon && f == ':'))
            && c.all(|x| x.is_ascii_alphanumeric() || x == '_' || (colon && x == ':'))
    };
    let mut types: HashMap<String, String> = HashMap::new();
    let mut done: HashSet<String> = HashSet::new();
    let mut current: Option<String> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut samples = 0;
    ensure!(
        text.is_empty() || text.ends_with('\n'),
        "the text must end with a newline"
    );
    for (no, line) in text.lines().enumerate() {
        let no = no + 1;
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let mut parts = rest.trim_start().splitn(3, ' ');
            let word = parts.next().unwrap_or("");
            if word != "HELP" && word != "TYPE" {
                continue;
            }
            let name = parts.next().unwrap_or("");
            ensure!(
                valid_name(name, true),
                "line {no}: bad metric name {name:?}"
            );
            if current.as_deref() != Some(name) {
                ensure!(
                    !done.contains(name),
                    "line {no}: family {name} split in two"
                );
                if let Some(c) = current.take() {
                    done.insert(c);
                }
                current = Some(name.to_string());
            }
            if word == "TYPE" {
                let t = parts.next().unwrap_or("").trim();
                ensure!(
                    matches!(t, "counter" | "gauge" | "histogram" | "summary" | "untyped"),
                    "line {no}: unknown type {t:?}"
                );
                ensure!(
                    types.insert(name.to_string(), t.to_string()).is_none(),
                    "line {no}: second TYPE for {name}"
                );
            }
            continue;
        }
        // name{labels} value [timestamp]
        let (name, rest) = match line.find(['{', ' ']) {
            Some(i) => line.split_at(i),
            None => bail!("line {no}: no value"),
        };
        ensure!(
            valid_name(name, true),
            "line {no}: bad metric name {name:?}"
        );
        let family = ["_total", "_bucket", "_sum", "_count", "_created"]
            .iter()
            .find_map(|s| name.strip_suffix(s).filter(|f| types.contains_key(*f)))
            .unwrap_or(name);
        if current.as_deref() != Some(family) {
            ensure!(
                !done.contains(family),
                "line {no}: family {family} split in two"
            );
            if let Some(c) = current.take() {
                done.insert(c);
            }
            current = Some(family.to_string());
        }
        let (labels, value_part) = if let Some(body) = rest.strip_prefix('{') {
            let mut labels = Vec::new();
            let mut chars = body.char_indices().peekable();
            let mut end = None;
            loop {
                while chars.peek().is_some_and(|(_, c)| *c == ' ' || *c == ',') {
                    chars.next();
                }
                match chars.peek() {
                    Some((i, '}')) => {
                        end = Some(*i);
                        break;
                    }
                    None => break,
                    _ => {}
                }
                let mut key = String::new();
                while let Some((_, c)) = chars.peek() {
                    if *c == '=' {
                        break;
                    }
                    key.push(*c);
                    chars.next();
                }
                ensure!(
                    valid_name(&key, false) && !key.starts_with("__"),
                    "line {no}: bad label name {key:?}"
                );
                ensure!(
                    chars.next().map(|(_, c)| c) == Some('='),
                    "line {no}: expected ="
                );
                ensure!(
                    chars.next().map(|(_, c)| c) == Some('"'),
                    "line {no}: label value must be quoted"
                );
                let mut value = String::new();
                loop {
                    match chars.next() {
                        Some((_, '\\')) => match chars.next() {
                            Some((_, 'n')) => value.push('\n'),
                            Some((_, '\\')) => value.push('\\'),
                            Some((_, '"')) => value.push('"'),
                            other => bail!("line {no}: bad escape {other:?}"),
                        },
                        Some((_, '"')) => break,
                        Some((_, c)) => value.push(c),
                        None => bail!("line {no}: unterminated label value"),
                    }
                }
                ensure!(
                    !labels.iter().any(|(k, _): &(String, String)| *k == key),
                    "line {no}: label {key} twice"
                );
                labels.push((key, value));
            }
            let end = end.with_context(|| format!("line {no}: unterminated labels"))?;
            (labels, &body[end + 1..])
        } else {
            (Vec::new(), rest)
        };
        let mut fields = value_part.split_whitespace();
        let value = fields
            .next()
            .with_context(|| format!("line {no}: no value"))?;
        ensure!(
            matches!(value, "NaN" | "+Inf" | "-Inf") || value.parse::<f64>().is_ok(),
            "line {no}: bad value {value:?}"
        );
        if let Some(ts) = fields.next() {
            ensure!(ts.parse::<i64>().is_ok(), "line {no}: bad timestamp {ts:?}");
        }
        ensure!(fields.next().is_none(), "line {no}: trailing text");
        let mut sorted = labels.clone();
        sorted.sort();
        let key = format!("{name}{sorted:?}");
        ensure!(seen.insert(key), "line {no}: duplicate sample {name}");
        samples += 1;
    }
    Ok(samples)
}

/// Escapes a label value for the exposition format.
pub fn escape_label(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_formats_from_urls() {
        use WebhookFormat::*;
        assert_eq!(
            WebhookFormat::detect("https://hooks.slack.com/services/T0/B0/xyz"),
            Slack
        );
        assert_eq!(
            WebhookFormat::detect("https://discord.com/api/webhooks/1/abc"),
            Discord
        );
        assert_eq!(
            WebhookFormat::detect("https://discord.com/api/webhooks/1/abc/slack"),
            Slack
        );
        assert_eq!(
            WebhookFormat::detect("https://chat.example.org/hooks/abc"),
            Slack,
            "Mattermost"
        );
        assert_eq!(WebhookFormat::detect("http://127.0.0.1:9000/alert"), Json);
        // 1.22.
        assert_eq!(
            WebhookFormat::detect("https://api.telegram.org/bot1:abc/sendMessage?chat_id=5"),
            Telegram
        );
        assert_eq!(
            WebhookFormat::detect("http://127.0.0.1:9/bot1:abc/sendMessage?chat_id=5"),
            Telegram
        );
        assert_eq!(WebhookFormat::detect("https://ntfy.sh/pumasi-home"), Ntfy);
        assert_eq!(
            WebhookFormat::detect("smtp://u:p@mail.example.com?from=a@b.c&to=d@e.f"),
            Email
        );
        for f in [Telegram, Ntfy, Email] {
            assert!(f.is_new());
            assert_eq!(f.to_string().parse::<WebhookFormat>().unwrap(), f);
        }
        let spec = |url: &str, format| WebhookSpec {
            name: "w".into(),
            url: url.into(),
            format,
        };
        assert!(
            spec("https://api.telegram.org/bot1:abc/sendMessage", Telegram)
                .validate()
                .is_err()
        );
        spec(
            "https://api.telegram.org/bot1:abc/sendMessage?chat_id=-100",
            Telegram,
        )
        .validate()
        .unwrap();
        spec("smtp://127.0.0.1:2525?from=a@b.c&to=d@e.f", Email)
            .validate()
            .unwrap();
        assert!(
            spec("https://x.org/?from=a@b.c&to=d@e.f", Email)
                .validate()
                .is_err()
        );
        assert!(spec("smtp://h?from=a@b.c", Email).validate().is_err());
        let m = MailTarget::parse(
            "smtp://me%40x.org:p%26ss@mail.example.com?from=pumasi@x.org&to=a@x.org,%20b@x.org",
        )
        .unwrap();
        assert_eq!(m.host, "mail.example.com");
        assert_eq!(m.port, 587);
        assert_eq!(m.tls, MailTls::StartTls);
        assert_eq!(m.user.as_deref(), Some("me@x.org"));
        assert_eq!(m.password.as_deref(), Some("p&ss"));
        assert_eq!(m.to, ["a@x.org", "b@x.org"]);
        assert!(!m.loopback());
        let m = MailTarget::parse("smtps://[::1]?from=a@b&to=c@d").unwrap();
        assert_eq!((m.port, m.tls), (465, MailTls::Implicit));
        assert!(m.loopback());
        assert_eq!(
            redact_url("smtp://me:secret@mail.example.com:587?from=a@b&to=c@d"),
            "smtp://mail.example.com/…"
        );
        assert_eq!(
            redact_url("https://user:pw@hooks.slack.com:443/services/secret"),
            "https://hooks.slack.com/…"
        );
        assert_eq!(url_host("http://[::1]:8080/x"), "::1");
    }

    #[test]
    fn rule_values() {
        assert_eq!(parse_opt_secs("2m").unwrap(), Some(120));
        assert_eq!(parse_opt_secs("off").unwrap(), None);
        assert_eq!(parse_opt_percent("90%").unwrap(), Some(90));
        assert_eq!(parse_opt_percent("off").unwrap(), None);
        assert!(parse_opt_percent("150%").is_err());
        assert!(parse_switch("on").unwrap());
        assert!(AlertPolicy::default().validate().is_ok());
        assert_eq!(human_duration(120), "2m");
        assert_eq!(human_duration(90), "90s");
    }

    #[test]
    fn hottest_includes_gpus() {
        let m = NodeMetrics {
            temp_c: Some(60.0),
            gpus: vec![GpuMetrics {
                temp_c: Some(81.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(m.hottest(), Some(81.0));
        assert_eq!(NodeMetrics::default().hottest(), None);
    }

    #[test]
    fn lints_the_exposition_format() {
        let good = "# HELP a_total Things.\n# TYPE a_total counter\na_total{x=\"1\",y=\"a\\\"b\"} 3\na_total{x=\"2\"} 4 1700000000000\n# TYPE b gauge\nb NaN\n";
        assert_eq!(lint_exposition(good).unwrap(), 3);
        let bad = [
            "a{x=1} 1\n",
            "a{x=\"1\"} one\n",
            "1a 1\n",
            "a 1\nb 1\na 2\n",
            "a{x=\"1\"} 1\na{x=\"1\"} 2\n",
            "a 1",
            "# TYPE a countr\na 1\n",
            "a{__x=\"1\"} 1\n",
        ];
        for b in bad {
            assert!(lint_exposition(b).is_err(), "{b:?} passed");
        }
    }

    #[test]
    fn file_silences_carry_their_names() {
        let f = FileSilence {
            name: "move".into(),
            rule: None,
            nodes: None,
            until_unix: 100,
            comment: String::new(),
        };
        let mut s = Silence {
            id: f.id(),
            rule: None,
            nodes: None,
            until_unix: 100,
            comment: String::new(),
            by: file_silence_by("move"),
            created_unix: 1,
        };
        assert_eq!(s.by, "cluster.toml/move");
        assert!(f.same_as(&s));
        assert_eq!(s.file_name(), Some("move"));
        assert!(s.from_file());
        // 1.15 and 1.16 stored no name: still the file's, written again
        // (with the name) the next time the file is applied.
        s.by = FILE_SILENCE_BY.into();
        assert!(s.from_file() && s.file_name().is_none() && !f.same_as(&s));
        // A name that does not give the id is not believed.
        s.by = file_silence_by("other");
        assert!(s.file_name().is_none() && !s.from_file());
        s.by = "owner".into();
        assert!(!s.from_file());
    }
}
