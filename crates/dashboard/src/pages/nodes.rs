//! Nodes: the list with live metrics, and one node's charts, benchmark,
//! GPUs, labels and the admin's buttons (cordon, drain, benchmark).

use axum::{
    Form,
    extract::{Path, Query},
    http::HeaderMap,
    response::Response,
};
use maud::{Markup, html};
use pumasi_proto::{
    economy::{MICRO_PER_CU, format_cu},
    energy::{EnergyView, format_wh, format_won},
    manage::NodeEdit,
    monitor::{
        Fan, MetricsView, NetView, NodeMetricsExtra, NodeMetricsView, STORE_LINK, human_bps,
        human_rtt,
    },
    msg::{AdminOp, AdminResponse, NodeView},
    power::{NodePowerView, format_mac},
    verify::ProviderScore,
};
use serde::Deserialize;

use super::{Ctx, Nav, hx, status, table};
use crate::{
    charts::{Series, line_chart},
    fmt::{self, format_size, meter, percent},
    i18n::Lang,
};

async fn metrics(ctx: &Ctx, node: Option<String>, since_secs: u64) -> MetricsView {
    match ctx.call(AdminOp::Metrics { node, since_secs }).await {
        Ok(AdminResponse::Metrics(m)) => *m,
        _ => MetricsView::default(),
    }
}

/// What each node does about sleep and whether it is asleep (1.5). Empty
/// for a control plane older than 1.5.
async fn power(ctx: &Ctx) -> Vec<NodePowerView> {
    match ctx.call(AdminOp::NodePower).await {
        Ok(AdminResponse::NodePower(p)) => p,
        _ => Vec::new(),
    }
}

/// Each node's score and the disk and memory the cluster timed (1.20).
async fn scores(ctx: &Ctx) -> Vec<ProviderScore> {
    match ctx.call(AdminOp::Verify).await {
        Ok(AdminResponse::Verify(v)) => v.scores,
        _ => Vec::new(),
    }
}

pub async fn list(ctx: Ctx) -> Response {
    match render_list(&ctx).await {
        Ok(r) => r,
        Err(e) => ctx.fail(e, false),
    }
}

async fn render_list(ctx: &Ctx) -> anyhow::Result<Response> {
    let l = ctx.l;
    let s = status(ctx).await?;
    let m = metrics(ctx, None, 0).await;
    let power = power(ctx).await;
    let scores = scores(ctx).await;
    let mut nodes = s.nodes.clone();
    nodes.sort_by(|a, b| b.online.cmp(&a.online).then(a.info.name.cmp(&b.info.name)));
    let rows = nodes
        .iter()
        .map(|n| {
            let mv = m.nodes.iter().find(|x| x.id == n.id);
            let asleep = power
                .iter()
                .any(|p| p.id == n.id && p.asleep_since_unix.is_some());
            row(l, n, mv, asleep, scores.iter().find(|s| s.node == n.id))
        })
        .collect();
    let live = table(
        &[
            l.t("Name", "이름"),
            l.t("State", "상태"),
            l.t("System", "시스템"),
            l.t("Role", "역할"),
            l.t("Tasks", "태스크"),
            "CPU",
            l.t("Memory", "메모리"),
            l.t("Disk", "디스크"),
            l.t("Temp", "온도"),
            "GPU",
            l.t("CPU score", "CPU 점수"),
            l.t("Score", "신뢰 점수"),
            l.t("Labels", "라벨"),
        ],
        rows,
        l.t(
            "No nodes yet. Invite one from the Invites page or run `pumasi token` and `pumasi agent join`.",
            "아직 노드가 없습니다. 초대 화면에서 티켓을 만들거나 `pumasi token`과 `pumasi agent join`을 쓰세요.",
        ),
    );
    let conf = match ctx.call(AdminOp::Confidential).await {
        Ok(AdminResponse::Confidential(v)) => confidential(ctx, &v),
        _ => html! {},
    };
    let net = match ctx.call(AdminOp::Net).await {
        Ok(AdminResponse::Net(v)) => net_matrix(l, &v),
        _ => html! {},
    };
    let energy = match ctx.call(AdminOp::Energy { days: 7 }).await {
        Ok(AdminResponse::Energy(v)) => energy_days(l, &v),
        _ => html! {},
    };
    Ok(ctx.page(
        l.t("Nodes", "노드"),
        Nav::Nodes,
        html! { div class="page-head" { h1 { (l.t("Nodes", "노드")) } } },
        Some(("5s", live)),
        html! { (super::upgrade::placeholder(ctx)) (energy) (net) (conf) },
    ))
}

/// Round trips between nodes as a matrix (row: from, column: to), with
/// the bandwidth under each (1.6).
fn net_matrix(l: Lang, v: &NetView) -> Markup {
    let nodes: Vec<&String> = v
        .nodes
        .iter()
        .filter(|n| v.links.iter().any(|x| x.from == **n || x.to == **n))
        .collect();
    // 1.15: what each agent measured to the control plane's store.
    let store = v.links.iter().any(|x| x.to == STORE_LINK);
    let cell = |a: &str, b: &str| -> Markup {
        html! {
            @match v.link(a, b) {
                Some(x) if x.error.is_some() => {
                    td class="bad" title=(x.error.clone().unwrap_or_default()) { (l.t("failed", "실패")) }
                }
                Some(x) => {
                    td title=(format!("{} · {}", fmt::ago(l, x.unix), match x.direct { Some(false) => "relay", _ => "direct" })) {
                        (x.rtt_us.map(human_rtt).unwrap_or_default())
                        @if let Some(b) = x.bps { br; span class="dim" { (human_bps(b)) } }
                    }
                }
                None => { td {} }
            }
        }
    };
    html! {
        section class="card" id="net" {
            h2 { (l.t("Network between nodes", "노드 사이 네트워크")) }
            @if nodes.is_empty() && !store {
                p class="empty" { (l.t(
                    "Nothing measured yet. Agents of 1.6 or later measure each other now and then.",
                    "아직 잰 것이 없습니다. 1.6 이상의 에이전트가 가끔 서로를 잽니다.")) }
            } @else {
                p class="dim" { (l.t("Round trip and bandwidth, row to column; the last column is the control plane's file store.",
                    "왕복 시간과 대역폭 (행에서 열로). 마지막 열은 컨트롤 플레인의 파일 저장소입니다.")) }
                div class="table-wrap" {
                    table class="matrix" {
                        thead { tr {
                            th {}
                            @for n in &nodes { th { (n) } }
                            @if store { th data-store="true" { (l.t("store", "저장소")) } }
                        } }
                        tbody {
                            @for a in &nodes {
                                tr {
                                    th { (a) }
                                    @for b in &nodes {
                                        @if a == b { td class="dim" { "-" } }
                                        @else { (cell(a, b)) }
                                    }
                                    @if store { (cell(a, STORE_LINK)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The confidential tier: which nodes start TEE VMs, and the launch
/// measurements their guests attested with (an admin trusts them here).
fn confidential(ctx: &Ctx, v: &pumasi_proto::confidential::ConfidentialView) -> Markup {
    let l = ctx.l;
    let tee_nodes: Vec<_> = v
        .nodes
        .iter()
        .filter(|n| !n.tees.is_empty() || n.unavailable.is_some() || n.trusted_by_admin)
        .collect();
    if tee_nodes.is_empty() && v.measurements.is_empty() && !v.test_tee {
        return html! {};
    }
    let admin = ctx.me.is_admin();
    html! {
        section class="card" {
            h2 { (l.t("Confidential tier", "기밀 등급")) }
            @if v.test_tee {
                p class="warn" { (l.t(
                    "The control plane accepts the test TEE (--insecure-test-tee): nothing confidential is protected.",
                    "컨트롤 플레인이 테스트용 TEE(--insecure-test-tee)를 받습니다. 기밀 작업이 보호되지 않습니다.")) }
            }
            @if !tee_nodes.is_empty() {
                (table(&[l.t("Node", "노드"), "TEE", l.t("Trusted host", "신뢰 호스트"), ""],
                    tee_nodes.iter().map(|n| html! {
                        tr {
                            td { a href={"/nodes/" (n.id)} { (n.name) } }
                            td {
                                @if n.tees.is_empty() { span class="dim" { (n.unavailable.as_deref().unwrap_or("—")) } }
                                @else { (n.tees.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ")) }
                            }
                            td { @if n.trusted_host { (l.t("yes", "예")) } @else { (l.t("no", "아니오")) } }
                            td {
                                @if admin && n.trusted_by_admin {
                                    button hx-post={"/nodes/" (n.id) "/untrust"} hx-target="#flash" { (l.t("Untrust", "신뢰 해제")) }
                                }
                            }
                        }
                    }).collect(), ""))
            }
            h3 { (l.t("Launch measurements", "부팅 측정값")) }
            p class="dim" { (l.t(
                "Keys go only to guests whose measurement is trusted. Trust a measurement only for a guest you expect: this agent version's firmware, kernel and guest init.",
                "측정값을 신뢰한 게스트에만 키를 줍니다. 예상한 게스트(이 에이전트 버전의 펌웨어·커널·게스트 init)의 측정값만 신뢰하세요.")) }
            (table(&[l.t("Measurement", "측정값"), "TEE", l.t("Trusted", "신뢰"), l.t("Seen", "횟수"), l.t("Node", "노드"), l.t("Details", "내용"), ""],
                v.measurements.iter().map(|m| html! {
                    tr {
                        td { code title=(m.id) { (&m.id[..m.id.len().min(16)]) } }
                        td { (m.tee.to_string()) }
                        td { @if m.trusted { (l.t("yes", "예")) } @else { (l.t("no", "아니오")) } }
                        td { (m.seen) }
                        td { (m.node) }
                        td { span class="dim" { @if m.note.is_empty() { "agent " (m.agent_version) ", " (m.vcpus) " vCPU; " (m.detail) } @else { (m.note) } } }
                        td {
                            @if admin {
                                @if m.trusted {
                                    button hx-post={"/nodes/" (m.id) "/untrust-measurement"} hx-target="#flash" { (l.t("Untrust", "신뢰 해제")) }
                                } @else {
                                    button class="warn" hx-post={"/nodes/" (m.id) "/trust-measurement"} hx-target="#flash"
                                        hx-confirm=(l.t("Trust this launch measurement? Guests that attest with it get the keys of confidential jobs.",
                                                        "이 부팅 측정값을 신뢰할까요? 이 값으로 증명한 게스트가 기밀 작업의 키를 받습니다."))
                                        { (l.t("Trust", "신뢰")) }
                                }
                            }
                        }
                    }
                }).collect(),
                l.t("None seen yet: they appear once a confidential task attests.", "아직 없습니다. 기밀 태스크가 증명하면 나타납니다.")))
        }
    }
}

fn row(
    l: Lang,
    n: &NodeView,
    mv: Option<&NodeMetricsView>,
    asleep: bool,
    score: Option<&ProviderScore>,
) -> Markup {
    let latest = mv.and_then(|m| m.latest.as_ref());
    html! {
        tr data-node=(n.info.name) {
            td { a href={"/nodes/" (n.id)} { strong { (n.info.name) } } br; code class="dim" { (fmt::short(&n.id)) } }
            td { (fmt::node_state(l, n, asleep)) }
            td { (n.info.os) "/" (n.info.arch) br; span class="dim" { (n.info.cpus) " CPU · " (format_size(n.info.memory_bytes)) } }
            td { (n.role.to_string()) br; span class="dim" { (n.account) } }
            td { (n.running) " / " (n.info.slots) }
            td { @if let Some(x) = latest { (meter(x.cpu_percent, format!("{:.0}%", x.cpu_percent))) } @else { "—" } }
            td { @if let Some(x) = latest {
                (meter(percent(x.memory_used, x.memory_total), format!("{} / {}", format_size(x.memory_used), format_size(x.memory_total))))
            } @else { "—" } }
            td { @if let Some(x) = latest {
                (meter(x.disk_percent().unwrap_or(0.0), format!("{:.0}%", x.disk_percent().unwrap_or(0.0))))
            } @else { "—" } }
            td { @if let Some(t) = latest.and_then(|x| x.hottest()) { (format!("{t:.0} °C")) } @else { "—" } }
            td {
                @if n.gpus.is_empty() { "—" } @else {
                    (n.gpus.iter().filter(|g| g.busy.is_some()).count()) " / " (n.gpus.len())
                    @if let Some(x) = latest { @if !x.gpus.is_empty() {
                        br; span class="dim" { (format!("{:.0}%", x.gpus.iter().map(|g| g.util_percent).sum::<f32>() / x.gpus.len() as f32)) }
                    } }
                }
            }
            td { (n.cpu_score) }
            td data-score=[score.map(|s| s.score)] {
                @if let Some(s) = score { (s.score) br; span class="dim" { (s.level.to_string()) } } @else { "—" }
            }
            td class="labels" {
                @for (k, v) in &n.config.labels { span class="chip" { (k) "=" (v) } " " }
                @for t in &n.config.taints { span class="chip taint" { (t.to_string()) } " " }
            }
        }
    }
}

#[derive(Deserialize)]
pub struct RangeQuery {
    range: Option<String>,
}

fn range_secs(r: &str) -> u64 {
    match r {
        "24h" => 86_400,
        "7d" => 7 * 86_400,
        _ => 3600,
    }
}

pub async fn detail(ctx: Ctx, Path(node): Path<String>, Query(q): Query<RangeQuery>) -> Response {
    match render_detail(&ctx, &node, q.range.as_deref().unwrap_or("1h")).await {
        Ok(r) => r,
        Err(e) => ctx.fail(e, false),
    }
}

async fn render_detail(ctx: &Ctx, id: &str, range: &str) -> anyhow::Result<Response> {
    let l = ctx.l;
    let s = status(ctx).await?;
    let n = s
        .nodes
        .iter()
        .find(|n| n.id == id || n.info.name == id)
        .ok_or_else(|| anyhow::anyhow!("no such node: {id}"))?
        .clone();
    let since = range_secs(range);
    let m = metrics(ctx, Some(n.id.clone()), since).await;
    let mv = m.nodes.iter().find(|x| x.id == n.id).cloned();
    let pw = power(ctx).await.into_iter().find(|p| p.id == n.id);
    let score = scores(ctx).await.into_iter().find(|s| s.node == n.id);
    let asleep = pw.as_ref().is_some_and(|p| p.asleep_since_unix.is_some());
    // Offered for any offline node that opted in: a machine that lost
    // power or slept without saying so wakes the same way.
    let wakeable = !n.online
        && pw
            .as_ref()
            .and_then(|p| p.report.as_ref())
            .is_some_and(|r| r.wake_on_lan);

    let top = html! {
        div class="page-head" {
            h1 { (n.info.name) " " (fmt::node_state(l, &n, asleep)) }
            @if ctx.me.is_admin() {
                div class="actions" {
                    @if n.config.cordoned {
                        button hx-post={"/nodes/" (n.id) "/uncordon"} hx-target="#flash" { (l.t("Uncordon", "차단 해제")) }
                    } @else {
                        button hx-post={"/nodes/" (n.id) "/cordon"} hx-target="#flash" { (l.t("Cordon", "차단")) }
                    }
                    button class="warn" hx-post={"/nodes/" (n.id) "/drain"} hx-target="#flash"
                        hx-confirm=(l.t("Drain this node? Its running tasks move to other nodes and it takes no new ones.",
                                        "이 노드를 비울까요? 실행 중인 태스크는 다른 노드로 옮기고 새 태스크를 받지 않습니다."))
                        { (l.t("Drain", "비우기(drain)")) }
                    @if n.online {
                        button hx-post={"/nodes/" (n.id) "/benchmark"} hx-target="#flash" { (l.t("Benchmark again", "벤치마크 다시")) }
                    }
                    @if wakeable {
                        button data-action="wake" hx-post={"/nodes/" (n.id) "/wake"} hx-target="#flash"
                            title=(l.t("Send this machine's Wake-on-LAN magic packet from a machine on its LAN",
                                       "같은 LAN에 있는 기기에서 이 기기의 Wake-on-LAN 매직 패킷을 보냅니다"))
                            { (l.t("Wake", "깨우기")) }
                    }
                    @if n.role != pumasi_proto::msg::Role::Owner {
                        button hx-post={"/nodes/" (n.id) "/trust"} hx-target="#flash"
                            title=(l.t("Run tier = \"trusted\" jobs here", "tier = \"trusted\" 작업을 여기서 실행"))
                            { (l.t("Trust host", "신뢰 호스트로")) }
                    }
                    @if !n.online {
                        button class="danger" hx-post={"/nodes/" (n.id) "/remove"} hx-target="#flash"
                            hx-confirm=(l.t("Remove this node from the cluster? It needs a new ticket to join again.",
                                            "이 노드를 클러스터에서 제거할까요? 다시 들어오려면 새 티켓이 필요합니다."))
                            { (l.t("Remove", "제거")) }
                    }
                }
            }
        }
        nav class="tabs" {
            @for (r, label) in [("1h", l.t("1 hour", "1시간")), ("24h", l.t("24 hours", "24시간")), ("7d", l.t("7 days", "7일"))] {
                a href={"/nodes/" (n.id) "?range=" (r)} class=[(r == range).then_some("active")] { (label) }
            }
        }
    };
    let live = html! {
        (top)
        (info(l, &n, pw.as_ref()))
    };
    // The charts follow new samples as they arrive (server-sent events,
    // 1.7) instead of reloading with the rest.
    let stream = format!("/nodes/{}/charts?range={range}", n.id);
    let settings = match ctx.call(AdminOp::NodeSettings { node: n.id.clone() }).await {
        Ok(AdminResponse::NodeSettings(v)) => Some(*v),
        _ => None,
    };
    // 1.22: the node's electricity and temperature limit, and its days.
    let energy = match ctx.call(AdminOp::Energy { days: 7 }).await {
        Ok(AdminResponse::Energy(mut v)) => {
            v.nodes.retain(|x| x.id == n.id);
            v.days.retain(|d| d.node == n.id);
            Some(*v)
        }
        _ => None,
    };
    let bottom = html! {
        div #charts data-sse=(stream) {
            (charts_block(l, mv.as_ref(), None, &[], since, "page"))
        }
        div class="cols" {
            (perf(l, &n, ctx.me.is_admin()))
            (labels(ctx, &n))
        }
        @if let Some(sc) = &score { (score_block(l, sc)) }
        (availability(ctx, &n, settings.as_ref()))
        @if let Some(v) = &energy { (energy_settings(ctx, &n, v)) }
    };
    Ok(ctx.page(
        &n.info.name,
        Nav::Nodes,
        html! {},
        Some(("10s", live)),
        bottom,
    ))
}

/// Each node's last days: energy, its cost at the node's price, the CU
/// its runs were worth and earned, and won per CU (1.22).
fn energy_days(l: Lang, v: &EnergyView) -> Markup {
    if v.days.is_empty() && v.nodes.iter().all(|n| n.settings.is_empty()) {
        return html! {};
    }
    let rows: Vec<Markup> = v
        .days
        .iter()
        .map(|d| {
            html! {
                tr data-energy-day={(d.node) "-" (d.day)} {
                    td { (d.day) }
                    td { a href={"/nodes/" (d.node)} { (d.name) } }
                    td class="num" { (format_wh(d.mwh)) }
                    td class="num" { (format!("{:.1}", d.measured_secs as f64 / 3600.0)) }
                    td class="num cost" { (d.cost_mwon.map(format_won).unwrap_or_else(|| "-".into())) }
                    td class="num" { (format!("{:.2}", d.worth_ucu as f64 / MICRO_PER_CU as f64)) }
                    td class="num" { (format_cu(d.earned_mcu)) }
                    td class="num" { (d.won_per_cu().map(|w| format!("{w:.1}")).unwrap_or_else(|| "-".into())) }
                    td class="num" { (d.runs) }
                }
            }
        })
        .collect();
    html! {
        section #energy {
            h2 { (l.t("Electricity and earnings", "전기와 수익")) }
            p class="dim" { (l.t(
                "Measured CPU package and GPU power by day (control plane's local time), its cost at each node's price, what its runs were worth in CU at the cluster's rates and what other accounts paid. Set a price on the node's page or with pumasi node set NODE --electricity-price 120.",
                "날짜별(컨트롤 플레인 현지 시각) CPU 패키지·GPU 전력 측정값과 노드별 전기요금으로 계산한 비용, 클러스터 단가로 본 실행의 CU 가치와 다른 계정이 낸 CU입니다. 요금은 노드 화면이나 pumasi node set NODE --electricity-price 120으로 정합니다.")) " (" (v.utc_offset) ")" }
            (table(&[l.t("Day", "날짜"), l.t("Node", "노드"), l.t("Energy", "전력량"), l.t("Hours", "측정 시간"),
                     l.t("Cost", "비용"), l.t("Worth (CU)", "가치(CU)"), l.t("Earned (CU)", "수입(CU)"), l.t("Won/CU", "원/CU"), l.t("Runs", "실행")],
                rows,
                l.t("No measured power yet: nodes report it from 1.22, and Linux CPUs need RAPL access (sudo pumasi service rapl).",
                    "아직 측정된 전력이 없습니다. 노드는 1.22부터 보고하며, 리눅스 CPU는 RAPL 접근이 필요합니다(sudo pumasi service rapl).")))
        }
    }
}

/// A node's electricity price, cheap hours and temperature limit (1.22).
fn energy_settings(ctx: &Ctx, n: &NodeView, v: &EnergyView) -> Markup {
    let l = ctx.l;
    let e = v
        .nodes
        .first()
        .map(|x| x.settings.clone())
        .unwrap_or_default();
    let hot = v.nodes.first().and_then(|x| x.hot_since_unix);
    let cheap = e
        .cheap
        .map(|c| format!("{:02}-{:02}@{}", c.from, c.to, c.price))
        .unwrap_or_default();
    html! {
        section #node-energy {
            h2 { (l.t("Electricity and temperature", "전기요금과 온도")) }
            p { strong data-energy=(e.describe()) { (e.describe()) } }
            @if let Some(since) = hot {
                p class="flash warn" data-hot="true" { (l.t("Paused for its temperature since", "온도 때문에 멈춤:")) " " (fmt::time(since)) }
            }
            @if ctx.me.is_admin() {
                form #energy-form class="stack settings" hx-post={"/nodes/" (n.id) "/energy"} hx-target="#flash" {
                    div class="grid2" {
                    label { (l.t("Price (won/kWh)", "요금(원/kWh)")) " "
                        input name="price" inputmode="decimal" placeholder=(l.t("none", "없음")) value=[e.price]; }
                    label { (l.t("Cheap hours @ price", "저렴한 시간대 @ 요금")) " "
                        input name="cheap" placeholder="23-07@80" value=(cheap); }
                    label { (l.t("Pause over (°C)", "멈춤 온도(°C)")) " "
                        input type="number" name="max_temperature" min="40" max="120" placeholder=(l.t("off", "끔")) value=[e.max_temp_c]; }
                    }
                    button type="submit" { (l.t("Save", "저장")) }
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
pub struct EnergyForm {
    price: Option<String>,
    cheap: Option<String>,
    max_temperature: Option<String>,
}

impl EnergyForm {
    pub fn settings(&self) -> anyhow::Result<pumasi_proto::energy::NodeEnergy> {
        use pumasi_proto::energy::{CheapHours, NodeEnergy, parse_cheap, parse_price, parse_temp};
        let text = |v: &Option<String>| {
            let t = v.as_deref().unwrap_or("").trim().to_string();
            if t.is_empty() { "off".to_string() } else { t }
        };
        let e = NodeEnergy {
            price: parse_price(&text(&self.price))?,
            cheap: parse_cheap(&text(&self.cheap))?.map(|(from, to, price)| CheapHours {
                from,
                to,
                price,
            }),
            max_temp_c: parse_temp(&text(&self.max_temperature))?,
        };
        e.validate()?;
        Ok(e)
    }
}

/// Saves a node's electricity price and temperature limit (1.22).
pub async fn energy(
    ctx: Ctx,
    headers: HeaderMap,
    Path(node): Path<String>,
    Form(f): Form<EnergyForm>,
) -> Response {
    let res = async {
        let settings = f.settings()?;
        let desc = settings.describe();
        ctx.call(AdminOp::SetNodeEnergy { node, settings }).await?;
        anyhow::Ok(desc)
    }
    .await;
    match res {
        Ok(desc) => {
            let mut r = ctx.done(format!("{} {desc}", ctx.t("Saved:", "저장했습니다:")));
            r.headers_mut()
                .insert("hx-refresh", axum::http::HeaderValue::from_static("true"));
            r
        }
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

/// `stays awake while tasks run · says goodbye before sleeping`.
fn sleep_line(l: Lang, r: &pumasi_proto::power::PowerReport) -> String {
    let mut parts = vec![if r.stays_awake {
        l.t(
            "stays awake while tasks run",
            "태스크 실행 중에는 잠들지 않음",
        )
    } else {
        l.t(
            "may sleep while tasks run",
            "태스크 실행 중에도 잠들 수 있음",
        )
    }];
    if r.sleep_notice {
        parts.push(l.t("says so before it sleeps", "잠들기 전에 알림"));
    }
    if r.on_pause == pumasi_proto::power::OnPause::Requeue {
        parts.push(l.t(
            "its tasks move when it pauses",
            "일시 중지하면 태스크를 옮김",
        ));
    }
    parts.join(" · ")
}

fn info(l: Lang, n: &NodeView, pw: Option<&NodePowerView>) -> Markup {
    html! {
        section { dl class="facts" {
            dt { "ID" } dd { code { (n.id) } }
            dt { (l.t("System", "시스템")) } dd { (n.info.os) "/" (n.info.arch) ", " (n.info.cpus) " CPU, " (format_size(n.info.memory_bytes)) }
            dt { (l.t("Agent", "에이전트")) } dd { (n.info.agent_version) }
            dt { (l.t("Role", "역할")) } dd { (n.role.to_string()) " · " (n.account) }
            dt { (l.t("Executors", "실행기")) } dd { (n.executors.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", ")) }
            dt { (l.t("Tasks", "태스크")) } dd { (n.running) " / " (n.info.slots) " · " (n.completed) " " (l.t("done", "완료")) }
            dt { (l.t("Last seen", "마지막 연결")) } dd { (fmt::ago(l, n.last_seen_unix)) }
            @if let Some(rtt) = n.rtt_us {
                dt { "RTT" } dd { (format!("{:.1} ms", rtt as f64 / 1000.0)) @if n.relayed { " (relay)" } }
            }
            dt { (l.t("Checks", "검증")) } dd { (n.checks_passed) " " (l.t("passed", "통과")) ", " (n.strikes) " " (l.t("failed", "실패")) }
            @if let Some(p) = &n.paused { dt { (l.t("Paused", "일시 중지")) } dd { (p) } }
            @if let Some(p) = pw {
                @if let Some(t) = p.asleep_since_unix {
                    dt { (l.t("Asleep", "잠듦")) } dd data-asleep="true" { (fmt::ago(l, t)) }
                }
                @if let Some(r) = &p.report {
                    dt { (l.t("Sleep", "절전")) } dd {
                        (sleep_line(l, r))
                        @for note in &r.notes { br; span class="dim" { (note) } }
                    }
                    dt { "Wake-on-LAN" } dd data-wol=(r.wake_on_lan) {
                        @if !r.wake_on_lan {
                            span class="dim" { (l.t(
                                "off (on that machine: pumasi service set -- --wake-on-lan)",
                                "꺼짐 (그 기기에서: pumasi service set -- --wake-on-lan)")) }
                        } @else if r.lan.is_empty() {
                            span class="dim" { (l.t("on, but the agent found no LAN network card", "켜짐, 하지만 LAN 네트워크 카드를 찾지 못함")) }
                        } @else {
                            @for (i, c) in r.lan.iter().enumerate() {
                                @if i > 0 { br; }
                                code { (format_mac(&c.mac)) } " " (c.name) " " span class="dim" { (c.cidr()) }
                                @if c.wireless { " " span class="badge warn" title=(l.t(
                                    "Most Wi-Fi cards do not wake from a magic packet: use a wired connection.",
                                    "대부분의 Wi-Fi 카드는 매직 패킷으로 깨어나지 않습니다. 유선 연결을 쓰세요.")) { "Wi-Fi" } }
                            }
                            @if !n.online && !p.can_wake {
                                br; span class="dim" { (l.t(
                                    "No machine of the cluster is online on its LAN now.",
                                    "지금 같은 LAN에 온라인인 클러스터 기기가 없습니다.")) }
                            }
                        }
                    }
                    @if let Some(t) = p.last_wake_unix {
                        dt { (l.t("Last wake", "마지막 깨우기")) } dd {
                            (fmt::ago(l, t))
                            @if let Some(by) = &p.last_wake_by { " · " (by) }
                        }
                    }
                }
            }
        } }
    }
}

fn charts_or_empty(l: Lang, mv: Option<&NodeMetricsView>, since: u64) -> Markup {
    match mv {
        Some(mv) => charts(l, mv, since),
        None => html! {
            p class="empty" { (l.t("No metrics from this node (agents before protocol 10 send none).", "이 노드의 지표가 없습니다(프로토콜 10 이전 에이전트는 보내지 않습니다).")) }
        },
    }
}

/// A node's charts as server-sent events: new ones whenever a sample
/// arrives (agents send one every few seconds), drawn on the server as
/// before. From 1.15 the control plane pushes each sample (a long-poll
/// that it answers when one arrives); an older one is asked every 2 s.
pub async fn chart_stream(
    ctx: Ctx,
    Path(node): Path<String>,
    Query(q): Query<RangeQuery>,
) -> Response {
    use axum::response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    };
    let since = range_secs(q.range.as_deref().unwrap_or("1h"));
    struct S {
        ctx: Ctx,
        node: String,
        since: u64,
        last: Option<(u64, usize)>,
        /// Whether the control plane pushes (until a call says otherwise).
        push: bool,
        first: bool,
    }
    let state = S {
        ctx,
        node,
        since,
        last: None,
        push: true,
        first: true,
    };
    let events = n0_future::stream::unfold(state, |mut s| async move {
        loop {
            let (mv, extra, fans) = if s.push {
                let after = if s.first {
                    0
                } else {
                    s.last.map_or(0, |l| l.0)
                };
                let op = AdminOp::MetricsWait {
                    node: Some(s.node.clone()),
                    since_secs: s.since,
                    after_unix: after,
                    wait_secs: 25,
                };
                match s.ctx.call(op).await {
                    Ok(AdminResponse::MetricsPush(p)) => {
                        let extra = p.extra_of(&s.node).cloned();
                        let fans = p.fans_of(&s.node).to_vec();
                        let mv = p.view.nodes.into_iter().find(|x| x.id == s.node);
                        (mv, extra, fans)
                    }
                    // An older control plane does not know the call: ask
                    // every 2 s from now on.
                    _ => {
                        s.push = false;
                        continue;
                    }
                }
            } else {
                if !s.first {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                let m = metrics(&s.ctx, Some(s.node.clone()), s.since).await;
                (
                    m.nodes.into_iter().find(|x| x.id == s.node),
                    None,
                    Vec::new(),
                )
            };
            s.first = false;
            let key = mv.as_ref().map(|v| (v.latest_unix, v.series.len()));
            if key.is_some() && key == s.last {
                continue;
            }
            s.last = key;
            let source = if s.push { "push" } else { "poll" };
            let html = charts_block(s.ctx.l, mv.as_ref(), extra.as_ref(), &fans, s.since, source)
                .into_string()
                .replace(['\n', '\r'], " ");
            let ev = Event::default().event("charts").data(html);
            return Some((Ok::<_, std::convert::Infallible>(ev), s));
        }
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// The charts with what came with the last sample (1.15: CPU package
/// power), marked with how they came (`push`, `poll` or `page`) and the
/// time of the newest sample.
fn charts_block(
    l: Lang,
    mv: Option<&NodeMetricsView>,
    extra: Option<&NodeMetricsExtra>,
    fans: &[Fan],
    since: u64,
    source: &str,
) -> Markup {
    let latest = mv.map_or(0, |m| m.latest_unix);
    html! {
        div data-source=(source) data-latest=(latest) {
            @if let Some(w) = extra.and_then(|e| e.cpu_power_w) {
                p class="dim" data-cpu-power=(format!("{w:.1}")) {
                    (l.t("CPU package power", "CPU 패키지 전력")) ": " strong { (format!("{w:.1} W")) }
                }
            }
            // The fans (1.24); a stopped one stands out.
            @if !fans.is_empty() {
                p class="dim" data-fans=(fans.len()) {
                    (l.t("Fans", "팬")) ": "
                    @for (i, f) in fans.iter().enumerate() {
                        @if i > 0 { ", " }
                        span data-fan=(f.label) data-rpm=(f.rpm) {
                            (f.label) " "
                            @if f.rpm == 0 {
                                strong class="warn" { (l.t("stopped", "멈춤")) }
                            } @else {
                                strong { (f.rpm) " rpm" }
                            }
                            @if let (Some(a), Some(b)) = (f.min_rpm, f.max_rpm) {
                                " (" (a) "–" (b) ")"
                            }
                        }
                    }
                }
            }
            (charts_or_empty(l, mv, since))
        }
    }
}

/// When the node takes tasks (1.7): its agent's settings, and a form
/// that changes them in its `agent.toml`.
fn availability(ctx: &Ctx, n: &NodeView, v: Option<&pumasi_proto::ui::NodeSettingsView>) -> Markup {
    let l = ctx.l;
    let report = v.and_then(|v| v.report.as_ref());
    let s = report.map(|r| r.settings.clone()).unwrap_or_default();
    let editable = ctx.me.is_admin() && report.is_some_and(|r| r.file.is_some()) && n.online;
    html! {
        section #availability {
            h2 { (l.t("When it takes tasks", "작업을 받는 조건")) }
            @match report {
                None => {
                    p class="dim" { (l.t(
                        "Its agent has not said (it is offline, or older than 1.7). On that machine: pumasi service set agent -- --slots 2 --hours 22:00-07:00 ...",
                        "에이전트가 알려 주지 않았습니다(오프라인이거나 1.7 이전 버전). 그 기기에서: pumasi service set agent -- --slots 2 --hours 22:00-07:00 ...")) }
                }
                Some(r) => {
                    p { strong data-settings=(r.settings.describe()) { (r.settings.describe()) } }
                    @if r.restarting {
                        p class="flash" data-restarting="true" { (l.t(
                            "New settings are written; the agent restarts with them once its running tasks end, and takes no new ones meanwhile.",
                            "새 설정을 저장했습니다. 에이전트는 실행 중인 태스크가 끝나면 새 설정으로 재시작하고, 그때까지 새 태스크를 받지 않습니다.")) }
                    }
                    @match &r.file {
                        Some(f) => { p class="dim" { (l.t("Kept in", "저장 위치:")) " " code { (f) } " " (l.t("on that machine.", "(그 기기)")) } }
                        None => { p class="dim" { (l.t(
                            "Its agent was started by hand with options on the command line, so it cannot change them from here: install it as a service (pumasi service install agent).",
                            "에이전트를 명령줄 옵션으로 직접 실행해서 여기서 바꿀 수 없습니다. 서비스로 설치하세요(pumasi service install agent).")) } }
                    }
                }
            }
            @if editable {
                form #node-settings class="stack settings" hx-post={"/nodes/" (n.id) "/settings"} hx-target="#flash"
                    hx-confirm=(l.t("Change this node's settings? Its agent restarts with them once its running tasks end.",
                                    "이 노드의 설정을 바꿀까요? 에이전트가 실행 중인 태스크를 마친 뒤 새 설정으로 재시작합니다.")) {
                    div class="grid2" {
                    label { (l.t("Slots", "슬롯")) " "
                        input type="number" name="slots" min="1" max="1024" placeholder=(l.t("default", "기본"))
                            value=[s.slots]; }
                    label { (l.t("CPU share (%)", "CPU 비율(%)")) " "
                        input type="number" name="max_cpu_percent" min="1" max="100" placeholder="100"
                            value=[s.max_cpu_percent]; }
                    label { (l.t("Hours (local)", "시간대(현지)")) " "
                        input name="hours" placeholder=(l.t("any time, or 22:00-07:00", "항상, 또는 22:00-07:00")) value=(s.hours); }
                    label { (l.t("Idle minutes", "유휴 시간(분)")) " "
                        input type="number" name="idle_minutes" min="1" max="1440" placeholder=(l.t("off", "끔"))
                            value=[s.idle_minutes]; }
                    }
                    label class="check" {
                        input type="checkbox" name="only_on_ac" value="on" checked[s.only_on_ac];
                        " " (l.t("Only on AC power", "전원 연결 시에만"))
                    }
                    button type="submit" { (l.t("Save settings", "설정 저장")) }
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
pub struct SettingsForm {
    slots: Option<String>,
    max_cpu_percent: Option<String>,
    hours: Option<String>,
    idle_minutes: Option<String>,
    only_on_ac: Option<String>,
}

fn opt_num<T: std::str::FromStr>(v: &Option<String>, what: &str) -> anyhow::Result<Option<T>> {
    match v.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(t) => t
            .parse()
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{what} must be a whole number")),
    }
}

impl SettingsForm {
    pub fn settings(&self) -> anyhow::Result<pumasi_proto::ui::NodeSettings> {
        let s = pumasi_proto::ui::NodeSettings {
            slots: opt_num(&self.slots, "slots")?,
            max_cpu_percent: opt_num(&self.max_cpu_percent, "the CPU share")?,
            only_on_ac: self.only_on_ac.is_some(),
            idle_minutes: opt_num(&self.idle_minutes, "idle minutes")?,
            hours: self.hours.clone().unwrap_or_default().trim().to_string(),
        };
        s.validate()?;
        Ok(s)
    }
}

/// Saves a node's settings (1.7).
pub async fn settings(
    ctx: Ctx,
    headers: HeaderMap,
    Path(node): Path<String>,
    Form(f): Form<SettingsForm>,
) -> Response {
    let res = async {
        let s = f.settings()?;
        let desc = s.describe();
        match ctx
            .call(AdminOp::SetNodeSettings {
                node,
                settings: Box::new(s),
            })
            .await?
        {
            AdminResponse::NodeSettings(v) => Ok((desc, v.report.is_some_and(|r| r.restarting))),
            _ => anyhow::bail!("unexpected response"),
        }
    }
    .await;
    match res {
        Ok((desc, restarting)) => {
            let msg = if restarting {
                format!(
                    "{} {desc}. {}",
                    ctx.t("Saved:", "저장했습니다:"),
                    ctx.t(
                        "The agent restarts with them once its running tasks end.",
                        "에이전트가 실행 중인 태스크를 마친 뒤 재시작합니다."
                    )
                )
            } else {
                format!("{} {desc}", ctx.t("Unchanged:", "바뀐 것 없음:"))
            };
            let mut r = ctx.done(msg);
            r.headers_mut()
                .insert("hx-refresh", axum::http::HeaderValue::from_static("true"));
            r
        }
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

fn charts(l: Lang, mv: &NodeMetricsView, since: u64) -> Markup {
    let to = mv
        .series
        .last()
        .map(|p| p.unix + mv.step_secs as u64)
        .unwrap_or_else(fmt::now_unix)
        .max(mv.latest_unix);
    let from = to.saturating_sub(since);
    let step = mv.step_secs as u64;
    let pts = |f: &dyn Fn(&pumasi_proto::monitor::MetricPoint) -> Option<f64>| -> Vec<(u64, f64)> {
        mv.series
            .iter()
            .filter_map(|p| f(p).map(|v| (p.unix, v)))
            .collect()
    };
    let mem_total = mv.series.iter().map(|p| p.memory_total).max().unwrap_or(0) as f64;
    let has_gpu = mv.series.iter().any(|p| p.gpu_percent.is_some());
    let has_temp = mv.series.iter().any(|p| p.temp_c.is_some());
    let pct = |v: f64| format!("{v:.0}%");
    let bytes = |v: f64| format_size(v as u64);
    let rate = |v: f64| format!("{}/s", format_size(v as u64));
    let mut cpu = vec![Series {
        label: "CPU".into(),
        points: pts(&|p| Some(p.cpu_percent as f64)),
    }];
    if has_gpu {
        cpu.push(Series {
            label: "GPU".into(),
            points: pts(&|p| p.gpu_percent.map(|v| v as f64)),
        });
    }
    html! {
        div class="charts" {
            (line_chart(l.t("CPU use", "CPU 사용률"), &cpu, Some(100.0), step, (from, to), &pct))
            (line_chart(l.t("Memory", "메모리"), &[Series { label: l.t("used", "사용").into(), points: pts(&|p| Some(p.memory_used as f64)) }],
                (mem_total > 0.0).then_some(mem_total), step, (from, to), &bytes))
            (line_chart(l.t("Network", "네트워크"), &[
                Series { label: l.t("in", "수신").into(), points: pts(&|p| Some(p.net_rx_bps as f64)) },
                Series { label: l.t("out", "송신").into(), points: pts(&|p| Some(p.net_tx_bps as f64)) },
            ], None, step, (from, to), &rate))
            (line_chart(l.t("Load and tasks", "부하와 태스크"), &[
                Series { label: l.t("load (1 min)", "부하(1분)").into(), points: pts(&|p| Some(p.load1 as f64)) },
                Series { label: l.t("tasks", "태스크").into(), points: pts(&|p| Some(p.running as f64)) },
            ], None, step, (from, to), &|v| format!("{v:.1}")))
            @if has_temp {
                (line_chart(l.t("Temperature (hottest)", "온도(최고)"), &[Series { label: "°C".into(), points: pts(&|p| p.temp_c.map(|v| v as f64)) }],
                    None, step, (from, to), &|v| format!("{v:.0} °C")))
            }
            @if has_gpu {
                (line_chart(l.t("GPU memory", "GPU 메모리"), &[Series { label: "VRAM".into(), points: pts(&|p| Some(p.gpu_mem_used_mib as f64 * 1048576.0)) }],
                    None, step, (from, to), &bytes))
            }
        }
    }
}

fn perf(l: Lang, n: &NodeView, admin: bool) -> Markup {
    html! {
        section {
            h2 { (l.t("Benchmark", "벤치마크")) }
            @if let Some(p) = &n.perf {
                dl class="facts" {
                    dt { (l.t("Measured", "측정")) } dd { (fmt::time(p.measured_unix)) }
                    dt { "CPU" } dd { (p.cpu.model) }
                    dt { (l.t("CPU score", "CPU 점수")) } dd {
                        (l.t("billed", "과금")) " " strong { (n.cpu_score) } " · "
                        (l.t("single", "단일")) " " (p.cpu.single) " · "
                        (l.t("all", "전체")) " " (p.cpu.multi) " (" (p.cpu.threads) ")"
                    }
                    @if let Some(note) = &n.perf_note { dt {} dd class="dim" { (note) } }
                    dt { (l.t("Memory bandwidth", "메모리 대역폭")) } dd { (p.memory.copy_mb_s) " MB/s" }
                    @if let Some(d) = &p.disk {
                        dt { (l.t("Disk", "디스크")) } dd {
                            (format!("{:?}", d.class).to_lowercase()) " · "
                            (l.t("read", "읽기")) " " (d.seq_read_mb_s) " MB/s · "
                            (l.t("write", "쓰기")) " " (d.seq_write_mb_s) " MB/s · "
                            (d.rand_read_iops) " IOPS"
                        }
                    }
                    @for note in &p.notes { dt {} dd class="dim" { (note) } }
                }
            } @else {
                p class="empty" { (l.t("Not benchmarked yet.", "아직 벤치마크하지 않았습니다.")) }
            }
            @if !n.gpus.is_empty() {
                h3 { "GPU" }
                @for (en, ko) in n.gpu_hints() { p class="dim" { (l.t(en, ko)) } }
                ul class="plain" {
                    @for g in &n.gpus {
                        li {
                            strong { "#" (g.info.index) " " (g.info.name) } " · "
                            (format_size(g.info.vram_mib * 1024 * 1024)) " · "
                            (g.billed_gflops) " GFLOPS"
                            @if let Some(t) = &g.busy { " · " span class="badge info" { (l.t("busy", "사용 중")) } " " a href={"/jobs/" (t.job)} { code { (t.job) } } }
                            @if let Some(note) = &g.note { br; span class="dim" { (note) } }
                            // A GPU cordoned after hardware errors (1.25).
                            @if admin {
                                @let cordoned = g.note.as_deref().is_some_and(|n| n.starts_with("cordoned"));
                                " "
                                @if cordoned {
                                    button class="link" hx-post={"/nodes/" (n.id) "/gpu-uncordon"} hx-vals=(serde_json::json!({"value": g.info.index.to_string()}).to_string()) hx-target="#flash" { (l.t("Clear GPU", "GPU 차단 해제")) }
                                } @else {
                                    button class="link danger" hx-post={"/nodes/" (n.id) "/gpu-cordon"} hx-vals=(serde_json::json!({"value": g.info.index.to_string()}).to_string()) hx-target="#flash" hx-confirm=(l.t("No new runs go to this GPU until it is cleared. Cordon it?", "해제할 때까지 이 GPU에 새 실행이 가지 않습니다. 차단할까요?")) { (l.t("Cordon GPU", "GPU 차단")) }
                                }
                            }
                        }
                    }
                }
            }
            @if !n.webgpu.is_empty() {
                h3 { "WebGPU" }
                p class="dim" { (l.t("Wasm jobs with gpus = 1 run compute shaders here (experimental).", "gpus = 1 인 wasm 작업이 여기서 컴퓨트 셰이더를 실행합니다(실험).")) }
                ul class="plain" {
                    @for w in &n.webgpu {
                        li {
                            strong { "#" (w.adapter.index) " " (w.adapter.name) } " · "
                            (w.adapter.backend) " · " (w.adapter.device_type) " · "
                            (w.billed_gflops) " GFLOPS"
                            @if let Some(g) = w.adapter.gpu { " · GPU #" (g) }
                            @if let Some(t) = &w.busy { " · " span class="badge info" { (l.t("busy", "사용 중")) } " " a href={"/jobs/" (t.job)} { code { (t.job) } } }
                            @if let Some(note) = &w.note { br; span class="dim" { (note) } }
                        }
                    }
                }
            }
        }
    }
}

/// The node's score and what the cluster timed itself (1.20).
fn score_block(l: Lang, s: &ProviderScore) -> Markup {
    let pct = |p: u32| format!("{}%", p / 10);
    html! {
        section data-score=(s.score) {
            h2 { (l.t("Score", "신뢰 점수")) }
            dl class="facts" {
                dt { (l.t("Score", "점수")) } dd {
                    strong { (s.score) } " / 1000 · " (s.level.to_string())
                    br; span class="dim" { (l.t("Placement prefers nodes with higher scores.", "배치는 점수가 높은 노드를 먼저 고릅니다.")) }
                }
                dt { (l.t("Uptime", "가동률")) } dd { (pct(s.uptime_permille)) }
                dt { (l.t("Checks", "검증")) } dd {
                    (pct(s.checks_permille)) " · "
                    (l.t("passed", "통과")) " " (s.checks_passed) " · "
                    (l.t("strikes", "스트라이크")) " " (s.strikes)
                }
                dt { (l.t("Honeypots", "함정 작업")) } dd {
                    (l.t("passed", "통과")) " " (s.honeypots_passed) " · "
                    (l.t("failed", "실패")) " " (s.honeypots_failed)
                }
                dt { (l.t("Runs", "실행")) } dd {
                    (pct(s.completion_permille)) " · "
                    (l.t("done", "완료")) " " (s.runs_done) " · "
                    (l.t("lost", "유실")) " " (s.runs_lost)
                }
                @if let Some(d) = &s.disk {
                    dt { (l.t("Disk (timed)", "디스크(실측)")) } dd {
                        (d.class.to_string()) " · " (d.seq_read_mb_s) " MB/s "
                        (l.t("read", "읽기")) " · " (d.read_us) " µs"
                        @if !d.correct { " · " span class="badge bad" { (l.t("wrong answer", "틀린 답")) } }
                    }
                }
                @if let Some(m) = &s.memory {
                    dt { (l.t("Memory (timed)", "메모리(실측)")) } dd {
                        (m.measured_mb_s) " MB/s · " (l.t("claims", "주장")) " " (m.claimed_mb_s) " MB/s"
                        @if !m.correct { " · " span class="badge bad" { (l.t("wrong answer", "틀린 답")) } }
                    }
                }
                @if let Some(until) = s.held_until {
                    dt { (l.t("Earnings", "수익")) } dd {
                        span class="badge bad" { (l.t("held", "보류")) } " "
                        (l.t("after a failed honeypot, until ", "함정 작업 실패로 다음까지: ")) (fmt::time(until))
                    }
                }
            }
        }
    }
}

fn labels(ctx: &Ctx, n: &NodeView) -> Markup {
    let l = ctx.l;
    let admin = ctx.me.is_admin();
    html! {
        section {
            h2 { (l.t("Name, labels and taints", "이름, 라벨, 테인트")) }
            p class="labels" {
                @for (k, vs) in &n.labels {
                    @let user = n.config.labels.contains_key(k);
                    @for v in vs {
                        span class={"chip" @if !user { " builtin" }} { (k) "=" (v)
                            @if user && admin {
                                button class="chip-x" title=(l.t("Remove", "제거"))
                                    hx-post={"/nodes/" (n.id) "/unlabel"} hx-vals=(serde_json::json!({"key": k}).to_string()) hx-target="#flash" { "×" }
                            }
                        }
                        " "
                    }
                }
                @for t in &n.config.taints {
                    span class="chip taint" { (t.to_string())
                        @if admin {
                            button class="chip-x" title=(l.t("Remove", "제거"))
                                hx-post={"/nodes/" (n.id) "/untaint"} hx-vals=(serde_json::json!({"key": t.key}).to_string()) hx-target="#flash" { "×" }
                        }
                    }
                    " "
                }
            }
            @if admin {
                form class="inline" hx-post={"/nodes/" (n.id) "/rename"} hx-target="#flash" {
                    input name="value" value=(n.info.name) maxlength="64" size="16"
                        aria-label=(l.t("Node name", "노드 이름"))
                        title=(l.t("Leave empty to go back to the name the node's agent reports.",
                                   "비우면 노드 에이전트가 알려 주는 이름으로 돌아갑니다."));
                    button type="submit" { (l.t("Rename", "이름 변경")) }
                }
                form class="inline" hx-post={"/nodes/" (n.id) "/label"} hx-target="#flash" {
                    input name="key" placeholder=(l.t("key", "키")) required size="10";
                    input name="value" placeholder=(l.t("value", "값")) size="10";
                    button type="submit" { (l.t("Add label", "라벨 추가")) }
                }
                form class="inline" hx-post={"/nodes/" (n.id) "/taint"} hx-target="#flash" {
                    input name="key" placeholder="key[=value]" required size="16";
                    button type="submit" { (l.t("Add taint", "테인트 추가")) }
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
pub struct EditForm {
    key: Option<String>,
    value: Option<String>,
}

pub async fn action(
    ctx: Ctx,
    headers: HeaderMap,
    Path((node, action)): Path<(String, String)>,
    Form(f): Form<EditForm>,
) -> Response {
    match do_action(&ctx, &node, &action, f).await {
        // A new name shows outside the live region too (title, labels).
        Ok(msg) if action == "rename" => {
            let mut r = ctx.done(msg);
            r.headers_mut()
                .insert("hx-refresh", axum::http::HeaderValue::from_static("true"));
            r
        }
        Ok(msg) => ctx.done(msg),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

async fn do_action(ctx: &Ctx, node: &str, action: &str, f: EditForm) -> anyhow::Result<String> {
    let l = ctx.l;
    let edit = |e: NodeEdit| AdminOp::EditNode {
        node: node.to_string(),
        edit: Box::new(e),
    };
    let key = || -> anyhow::Result<String> {
        let k = f.key.clone().unwrap_or_default().trim().to_string();
        anyhow::ensure!(!k.is_empty(), "a key is needed");
        Ok(k)
    };
    match action {
        "cordon" | "uncordon" => {
            ctx.call(edit(NodeEdit {
                cordon: Some(action == "cordon"),
                ..Default::default()
            }))
            .await?;
            Ok(if action == "cordon" {
                l.t(
                    "Cordoned: no new tasks; running ones finish.",
                    "차단했습니다. 새 태스크를 받지 않고 실행 중인 것은 마칩니다.",
                )
                .into()
            } else {
                l.t("Uncordoned.", "차단을 풀었습니다.").into()
            })
        }
        "gpu-cordon" | "gpu-uncordon" => {
            let gpu: u32 = f
                .value
                .as_deref()
                .unwrap_or_default()
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("a GPU index is needed"))?;
            let cordon = action == "gpu-cordon";
            ctx.call(AdminOp::GpuCordon {
                node: node.into(),
                gpu,
                cordon,
            })
            .await?;
            Ok(if cordon {
                format!(
                    "{} {gpu}",
                    l.t("No new runs go to GPU", "새 실행을 받지 않는 GPU:")
                )
            } else {
                format!("{} {gpu}", l.t("Cleared GPU", "차단을 푼 GPU:"))
            })
        }
        "wake" => match ctx.call(AdminOp::WakeNode { node: node.into() }).await? {
            AdminResponse::Applied(lines) => Ok(format!(
                "{} {}",
                l.t("Magic packet sent:", "매직 패킷을 보냈습니다:"),
                lines.join("; ")
            )),
            _ => anyhow::bail!("unexpected response"),
        },
        "drain" => match ctx.call(AdminOp::Drain { node: node.into() }).await? {
            AdminResponse::Drained { moved } => Ok(format!(
                "{} {moved}",
                l.t(
                    "Drained. Tasks moved to other nodes:",
                    "비웠습니다. 다른 노드로 옮긴 태스크:"
                )
            )),
            _ => Ok(l.t("Drained.", "비웠습니다.").into()),
        },
        "benchmark" => {
            ctx.call(AdminOp::Benchmark { id: node.into() }).await?;
            Ok(l.t(
                "Asked the node to benchmark itself again.",
                "노드에 벤치마크를 다시 요청했습니다.",
            )
            .into())
        }
        "remove" => {
            ctx.call(AdminOp::RemoveNode { id: node.into() }).await?;
            Ok(l.t("Removed.", "제거했습니다.").into())
        }
        "trust" | "untrust" => {
            ctx.call(AdminOp::TrustNode {
                node: node.into(),
                trusted: action == "trust",
            })
            .await?;
            Ok(if action == "trust" {
                l.t(
                    "It now runs tier = \"trusted\" jobs.",
                    "이제 tier = \"trusted\" 작업을 실행합니다.",
                )
            } else {
                l.t(
                    "It no longer runs tier = \"trusted\" jobs.",
                    "더 이상 tier = \"trusted\" 작업을 실행하지 않습니다.",
                )
            }
            .into())
        }
        // `node` is the measurement's id here.
        "trust-measurement" | "untrust-measurement" => {
            let trusted = action == "trust-measurement";
            ctx.call(AdminOp::TrustMeasurement {
                id: node.into(),
                trusted,
                note: String::new(),
            })
            .await?;
            Ok(if trusted {
                l.t("Measurement trusted.", "측정값을 신뢰합니다.")
            } else {
                l.t(
                    "Measurement no longer trusted.",
                    "측정값 신뢰를 해제했습니다.",
                )
            }
            .into())
        }
        "rename" => {
            let name = f.value.unwrap_or_default().trim().to_string();
            let name = (!name.is_empty()).then_some(name);
            ctx.call(AdminOp::RenameNode {
                node: node.to_string(),
                name: name.clone(),
            })
            .await?;
            Ok(match name {
                Some(n) => format!("{} {n}", l.t("Renamed to", "이름을 바꿨습니다:")),
                None => l
                    .t(
                        "It goes by the name its agent reports again.",
                        "에이전트가 알려 주는 이름으로 되돌렸습니다.",
                    )
                    .into(),
            })
        }
        "label" => {
            let k = key()?;
            let v = f.value.unwrap_or_default().trim().to_string();
            ctx.call(edit(NodeEdit {
                set_labels: [(k.clone(), v)].into(),
                ..Default::default()
            }))
            .await?;
            Ok(format!("{} {k}", l.t("Set label", "라벨 설정:")))
        }
        "unlabel" => {
            let k = key()?;
            ctx.call(edit(NodeEdit {
                remove_labels: vec![k.clone()],
                ..Default::default()
            }))
            .await?;
            Ok(format!("{} {k}", l.t("Removed label", "라벨 제거:")))
        }
        "taint" => {
            let t = key()?.parse()?;
            ctx.call(edit(NodeEdit {
                add_taints: vec![t],
                ..Default::default()
            }))
            .await?;
            Ok(l.t("Added the taint.", "테인트를 추가했습니다.").into())
        }
        "untaint" => {
            let k = key()?;
            ctx.call(edit(NodeEdit {
                remove_taints: vec![k.clone()],
                ..Default::default()
            }))
            .await?;
            Ok(format!("{} {k}", l.t("Removed taint", "테인트 제거:")))
        }
        _ => anyhow::bail!("no such action: {action}"),
    }
}
