//! Result checks in the browser (1.23): what `pumasi honeypot` and
//! `pumasi score` show and change. Honeypots made from finished jobs
//! (added from a job's page or here) and removed, the honeypot and
//! challenge policy, earnings held after a failed honeypot and their
//! release, the latest honeypot runs, and each node's score with its
//! trend (one point an hour, kept by the control plane).

use axum::{
    Form,
    extract::{Path, Query},
    http::HeaderMap,
    response::Response,
};
use maud::{Markup, html};
use pumasi_proto::{
    job::{JobId, parse_duration_ms},
    msg::{AdminOp, AdminResponse},
    verify::{HoneypotResult, ScoreSeries, VerifyPolicy, VerifyPolicyPatch, VerifyView},
};
use serde::Deserialize;

use super::{Ctx, Nav, hx, table};
use crate::{charts, fmt};

#[derive(Deserialize)]
pub struct ChecksQuery {
    days: Option<u32>,
}

/// The days the score trend can show.
const TREND_DAYS: [u32; 4] = [1, 7, 30, 90];

async fn view(ctx: &Ctx) -> anyhow::Result<VerifyView> {
    match ctx.call(AdminOp::Verify).await? {
        AdminResponse::Verify(v) => Ok(*v),
        _ => anyhow::bail!("unexpected response"),
    }
}

/// Every node's hourly scores; empty from a control plane older than 1.23.
async fn history(ctx: &Ctx, days: u32) -> Vec<ScoreSeries> {
    match ctx.call(AdminOp::ScoreHistory { days }).await {
        Ok(AdminResponse::ScoreHistory(h)) => h,
        _ => Vec::new(),
    }
}

pub async fn page(ctx: Ctx, Query(q): Query<ChecksQuery>) -> Response {
    let l = ctx.l;
    let days = q.days.filter(|d| TREND_DAYS.contains(d)).unwrap_or(7);
    let v = match view(&ctx).await {
        Ok(v) => v,
        Err(e) => return ctx.fail(e, false),
    };
    let hist = history(&ctx, days).await;
    let admin = ctx.me.is_admin();
    let top = html! {
        div class="page-head" { h1 { (l.t("Result checks", "결과 검사")) } }
        p class="dim" { (l.t(
            "Honeypots are tasks whose answer is known, slipped into providers' queues; a wrong answer strikes the node and holds its account's earnings. Your own machines never get them. Scores (0 to 1000) come from uptime, checks and honeypots, and finished runs; placement prefers higher.",
            "함정 작업은 답을 아는 태스크로, 제공자의 대기열에 섞어 보냅니다. 틀리면 그 노드에 경고가 쌓이고 계정의 수입이 보류됩니다. 소유자의 기기에는 보내지 않습니다. 점수(0~1000)는 가동 시간, 검증과 함정 결과, 끝낸 실행으로 정하며 배치는 높은 점수를 먼저 고릅니다."
        )) }
    };
    let live = html! {
        @if !v.held.is_empty() {
            section #held {
                h2 { (l.t("Held earnings", "보류된 수입")) }
                (table(&[l.t("Account", "계정"), l.t("Held until", "보류 기한"), ""],
                    v.held.iter().map(|(account, until)| html! {
                        tr data-held=(account) {
                            td { (account) }
                            td { (fmt::time(*until)) }
                            td { @if admin {
                                button hx-post={"/checks/held/" (super::encode(account)) "/release"} hx-target="#flash"
                                    hx-confirm=(l.t("Release this account's held earnings? They still wait out the usual hold period.",
                                                    "이 계정의 보류된 수입을 풀까요? 평소 보류 기간은 그대로 기다립니다."))
                                    { (l.t("Release", "풀기")) }
                            } }
                        }
                    }).collect(), ""))
            }
        }
        section #scores {
            h2 { (l.t("Scores", "점수")) }
            nav class="tabs" {
                @for d in TREND_DAYS {
                    a href={"/checks?days=" (d)} class=[(d == days).then_some("active")] {
                        @if d == 1 { (l.t("24 hours", "24시간")) } @else { (d) (l.t(" days", "일")) }
                    }
                }
            }
            (trend(&ctx, &hist, days))
            (table(
                &[l.t("Node", "노드"), l.t("Score", "점수"), l.t("Trust", "신뢰"), l.t("Uptime", "가동"),
                  l.t("Checks", "검증"), l.t("Completion", "완료"), l.t("Honeypots", "함정"), l.t("Strikes", "경고"), l.t("Held", "보류")],
                v.scores.iter().map(|s| html! {
                    tr data-score=(s.name) {
                        td { a href={"/nodes/" (s.node)} { (s.name) } }
                        td class="num" { strong { (s.score) } }
                        td { (s.level.to_string()) }
                        td class="num" { (s.uptime_permille / 10) "%" }
                        td class="num" { (s.checks_permille / 10) "%" }
                        td class="num" { (s.completion_permille / 10) "%" }
                        td class="num" { (s.honeypots_passed) " / " span class=[(s.honeypots_failed > 0).then_some("bad")] { (s.honeypots_failed) } }
                        td class="num" { (s.strikes) }
                        td { @if let Some(t) = s.held_until { (fmt::time(t)) } }
                    }
                }).collect(),
                l.t("No nodes yet.", "아직 노드가 없습니다.")))
        }
        section #honeypots {
            h2 { (l.t("Account honeypots", "계정 함정 작업")) }
            p class="dim" { (l.t(
                "Copies of your accounts' finished tasks. One of your own machines runs each again first; only those whose answer did not change are sent. Built-in honeypots (WASM, and Docker and microVM with the image below) need nothing here.",
                "계정의 끝난 태스크를 복사한 것입니다. 소유자의 기기가 먼저 한 번 더 실행해 답이 바뀌지 않은 것만 보냅니다. 기본 함정(WASM, 아래 이미지의 Docker·microVM)은 여기서 할 일이 없습니다."
            )) }
            (table(
                &["#", l.t("Account", "계정"), l.t("Job", "작업"), l.t("From", "원본"), l.t("State", "상태"),
                  l.t("Sent", "보냄"), l.t("Passed", "통과"), l.t("Failed", "실패"), l.t("Added", "추가"), ""],
                v.honeypots.iter().map(|h| html! {
                    tr data-honeypot=(h.id) {
                        td { (h.id) }
                        td { (h.account) }
                        td { (h.name) " " span class="dim" { (format!("{:?}", h.executor).to_lowercase()) } }
                        td { a href={"/jobs/" (h.source)} { code { (fmt::short(&h.source.to_string())) } } " #" (h.task) }
                        td {
                            @if let Some(p) = &h.problem { span class="bad" title=(p) { (l.t("not used: ", "안 씀: ")) (p) } }
                            @else if h.confirmed { span class="ok" { (l.t("confirmed", "확인됨")) } }
                            @else { span class="dim" { (l.t("confirming…", "확인 중…")) } }
                        }
                        td class="num" { (h.sent) }
                        td class="num" { (h.passed) }
                        td class="num" { (h.failed) }
                        td { (fmt::ago(l, h.added_unix)) }
                        td { @if admin {
                            button class="link danger" hx-post={"/checks/honeypots/" (h.id) "/remove"} hx-target="#flash"
                                hx-confirm=(l.t("Stop using this honeypot?", "이 함정 작업을 그만 쓸까요?")) { (l.t("Remove", "지우기")) }
                        } }
                    }
                }).collect(),
                l.t("None yet: make one from a finished job.", "아직 없습니다. 끝난 작업에서 만드세요.")))
        }
        section #honeypot-runs {
            h2 { (l.t("Latest honeypot runs", "최근 함정 실행")) }
            (table(
                &[l.t("Sent", "보냄"), l.t("Node", "노드"), l.t("Honeypot", "함정"), l.t("Result", "결과")],
                v.runs.iter().take(30).map(|r| html! {
                    tr {
                        td { (fmt::time(r.sent_unix)) }
                        td { (r.node_name) }
                        td { @match r.honeypot { Some(id) => { "#" (id) } None => { (l.t("built-in", "기본")) " " span class="dim" { (format!("{:?}", r.executor).to_lowercase()) }
                            @if v.gpu_runs.contains(&r.job) { " " span class="chip" data-gpu-honeypot { "GPU" } } } } }
                        td { @match &r.result {
                            None => { span class="dim" { (l.t("running", "실행 중")) } }
                            Some(HoneypotResult::Passed) => { span class="ok" { (l.t("passed", "통과")) } }
                            Some(HoneypotResult::Failed) => { span class="bad" { (l.t("FAILED", "실패")) } }
                            Some(HoneypotResult::Inconclusive(why)) => { span class="dim" { (l.t("inconclusive: ", "판정 불가: ")) (why) } }
                        } }
                    }
                }).collect(),
                l.t("No honeypot has been sent yet.", "아직 보낸 함정 작업이 없습니다.")))
        }
    };
    let bottom = html! {
        div class="cols" {
            @if ctx.me.is_admin() || ctx.me.account().is_some() {
                section {
                    h2 { (l.t("Make honeypots", "함정 작업 만들기")) }
                    form #honeypot-form class="stack" hx-post="/checks/honeypots" hx-target="#flash" {
                        label { (l.t("Finished job", "끝난 작업")) " " input name="job" required placeholder="0123456789abcdef" size="18"; }
                        label { (l.t("Task (empty: every succeeded task, up to 16)", "태스크 (비우면 성공한 태스크 모두, 최대 16개)")) " " input name="task" type="number" min="0" size="5"; }
                        p class="dim" { (l.t("The tasks must not use the file store. A job's page has the same button.", "태스크가 파일 저장소를 쓰면 안 됩니다. 작업 화면에도 같은 버튼이 있습니다.")) }
                        button { (l.t("Make honeypots", "함정 작업 만들기")) }
                    }
                }
            }
            @if admin {
                section {
                    h2 { (l.t("Send a honeypot now", "지금 함정 작업 보내기")) }
                    form #honeypot-send class="stack" hx-post="/checks/send" hx-target="#flash" {
                        label { (l.t("Node (name or id)", "노드 (이름 또는 ID)")) " " input name="node" required size="18"; }
                        label { (l.t("Runs as", "실행 방식")) " " select name="executor" {
                            option value="wasm" selected { "wasm" }
                            option value="docker" { "docker" }
                            option value="microvm" { "microvm" }
                        } }
                        label class="check" { input type="checkbox" name="gpu" value="on"; " " (l.t("A GPU honeypot (wasm: WGSL over WebGPU, any GPU; docker: CUDA, NVIDIA)", "GPU 함정 (wasm: WebGPU의 WGSL, 모든 GPU; docker: CUDA, NVIDIA)")) }
                        p class="dim" { (l.t("Any node, your own machines too. The result shows above when it ends.", "소유자 기기를 포함해 어느 노드에나 보냅니다. 끝나면 위 목록에 결과가 나옵니다.")) }
                        button { (l.t("Send", "보내기")) }
                    }
                }
            }
            section {
                h2 { (l.t("Policy", "정책")) }
                @if admin { (policy_form(&ctx, &v.policy)) } @else { (policy_facts(&ctx, &v.policy)) }
            }
        }
    };
    ctx.page(
        l.t("Result checks", "결과 검사"),
        Nav::Checks,
        top,
        Some(("10s", live)),
        bottom,
    )
}

/// The score trend: one line per node, 0 to 1000.
fn trend(ctx: &Ctx, hist: &[ScoreSeries], days: u32) -> Markup {
    let now = fmt::now_unix();
    let series: Vec<charts::Series> = hist
        .iter()
        .map(|s| charts::Series {
            label: s.name.clone(),
            points: s.points.iter().map(|&(t, v)| (t, v as f64)).collect(),
        })
        .collect();
    html! {
        div #score-trend data-points=(hist.iter().map(|s| s.points.len()).sum::<usize>()) {
            (charts::line_chart(
                ctx.t("Score each hour", "시간별 점수"),
                &series,
                Some(1000.0),
                3600,
                (now.saturating_sub(days as u64 * 86_400), now),
                &|v| format!("{v:.0}"),
            ))
        }
    }
}

fn policy_facts(ctx: &Ctx, p: &VerifyPolicy) -> Markup {
    let l = ctx.l;
    let pct = |v: u32| format!("{:.1}%", v as f64 / 10.0);
    html! {
        dl class="facts" {
            dt { (l.t("Honeypots", "함정 작업")) } dd { @if p.honeypots { (l.t("on", "켜짐")) } @else { (l.t("off", "꺼짐")) } }
            dt { (l.t("After each task, new / provider / trusted / struck", "태스크마다 확률, 신규 / 제공자 / 신뢰 / 경고")) }
            dd { (pct(p.new_permille)) " / " (pct(p.provider_permille)) " / " (pct(p.trusted_permille)) " / " (pct(p.struck_permille)) }
            dt { (l.t("Built-in image", "기본 이미지")) } dd { @if p.image.is_empty() { "—" } @else { code { (p.image) } } }
            dt { (l.t("Hold after a failure", "실패 뒤 보류")) } dd { (fmt::human_duration(p.hold_secs)) }
            dt { (l.t("Time providers again every", "제공자 재측정 주기")) } dd { @if p.retime_secs == 0 { (l.t("only when their profile changes", "프로필이 바뀔 때만")) } @else { (fmt::human_duration(p.retime_secs)) } }
        }
    }
}

fn policy_form(ctx: &Ctx, p: &VerifyPolicy) -> Markup {
    let l = ctx.l;
    let pct = |v: u32| format!("{}", v as f64 / 10.0);
    html! {
        form #verify-policy class="stack" hx-post="/checks/policy" hx-target="#flash" {
            label class="check" { input type="checkbox" name="honeypots" value="on" checked[p.honeypots]; " " (l.t("Send honeypots", "함정 작업 보내기")) }
            p class="dim" { (l.t("Chance of a honeypot after each task, in percent:", "태스크마다 함정 작업을 보낼 확률(%):")) }
            div class="row" {
                label { (l.t("new", "신규")) " " input name="new" value=(pct(p.new_permille)) size="5"; }
                label { (l.t("provider", "제공자")) " " input name="provider" value=(pct(p.provider_permille)) size="5"; }
                label { (l.t("trusted", "신뢰")) " " input name="trusted" value=(pct(p.trusted_permille)) size="5"; }
                label { (l.t("struck", "경고")) " " input name="struck" value=(pct(p.struck_permille)) size="5"; }
            }
            label { (l.t("Image of built-in Docker and microVM honeypots (empty: none)", "기본 Docker·microVM 함정 이미지 (비우면 없음)")) " " input name="image" value=(p.image); }
            div class="row" {
                label { (l.t("Hold earnings after a failure for", "실패 뒤 수입 보류")) " " input name="hold" value=(fmt::human_duration(p.hold_secs)) size="6"; }
                label { (l.t("Time providers again every (0: off)", "제공자 재측정 주기 (0: 끔)")) " " input name="retime" value=(if p.retime_secs == 0 { "0".to_string() } else { fmt::human_duration(p.retime_secs) }) size="6"; }
            }
            button { (l.t("Save policy", "정책 저장")) }
        }
    }
}

#[derive(Deserialize)]
pub struct PolicyForm {
    honeypots: Option<String>,
    new: String,
    provider: String,
    trusted: String,
    struck: String,
    image: String,
    hold: String,
    retime: String,
}

/// `12.5` (percent) to 125 per mille.
fn permille(name: &str, v: &str) -> anyhow::Result<u32> {
    let p: f64 = v
        .trim()
        .trim_end_matches('%')
        .parse()
        .map_err(|_| anyhow::anyhow!("{name}: a percentage such as 2 or 12.5"))?;
    anyhow::ensure!((0.0..=100.0).contains(&p), "{name}: 0 to 100 percent");
    Ok((p * 10.0).round() as u32)
}

fn secs(name: &str, v: &str) -> anyhow::Result<u64> {
    let v = v.trim();
    if v == "0" {
        return Ok(0);
    }
    Ok(parse_duration_ms(v).map_err(|e| anyhow::anyhow!("{name}: {e:#}"))? / 1000)
}

pub fn policy_patch(f: &PolicyForm) -> anyhow::Result<VerifyPolicyPatch> {
    Ok(VerifyPolicyPatch {
        honeypots: Some(f.honeypots.is_some()),
        new_permille: Some(permille("new", &f.new)?),
        provider_permille: Some(permille("provider", &f.provider)?),
        trusted_permille: Some(permille("trusted", &f.trusted)?),
        struck_permille: Some(permille("struck", &f.struck)?),
        image: Some(f.image.trim().to_string()),
        hold_secs: Some(secs("hold", &f.hold)?),
        retime_secs: Some(secs("retime", &f.retime)?),
    })
}

pub async fn save_policy(ctx: Ctx, headers: HeaderMap, Form(f): Form<PolicyForm>) -> Response {
    let res = async {
        let patch = policy_patch(&f)?;
        ctx.call(AdminOp::SetVerifyPolicy(patch)).await?;
        anyhow::Ok(())
    }
    .await;
    match res {
        Ok(()) => ctx.done(ctx.t("Policy saved.", "정책을 저장했습니다.")),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

#[derive(Deserialize)]
pub struct SendForm {
    node: String,
    executor: String,
    gpu: Option<String>,
}

/// A built-in honeypot for one node now (1.25).
pub async fn send(ctx: Ctx, headers: HeaderMap, Form(f): Form<SendForm>) -> Response {
    let executor = match f.executor.as_str() {
        "docker" => pumasi_proto::job::Executor::Docker,
        "microvm" => pumasi_proto::job::Executor::Microvm,
        _ => pumasi_proto::job::Executor::Wasm,
    };
    let gpu = f.gpu.is_some();
    match ctx
        .call(AdminOp::HoneypotSend {
            node: f.node.trim().to_string(),
            executor,
            gpu,
        })
        .await
    {
        Ok(_) => ctx.done(format!(
            "{} {}",
            if gpu {
                ctx.t("GPU honeypot sent to", "GPU 함정 작업을 보냈습니다:")
            } else {
                ctx.t("Honeypot sent to", "함정 작업을 보냈습니다:")
            },
            f.node.trim()
        )),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

#[derive(Deserialize)]
pub struct AddForm {
    job: String,
    task: Option<String>,
}

pub async fn add(ctx: Ctx, headers: HeaderMap, Form(f): Form<AddForm>) -> Response {
    let res = async {
        let job: JobId = f.job.trim().parse()?;
        let task = match f.task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => Some(
                t.parse::<u32>()
                    .map_err(|_| anyhow::anyhow!("task: a whole number"))?,
            ),
            None => None,
        };
        let before = view(&ctx).await.map(|v| v.honeypots.len()).unwrap_or(0);
        let after = match ctx.call(AdminOp::HoneypotAdd { job, task }).await? {
            AdminResponse::Verify(v) => v.honeypots.len(),
            _ => before,
        };
        anyhow::Ok(after.saturating_sub(before))
    }
    .await;
    match res {
        Ok(n) => ctx.done(format!(
            "{} {n}{}",
            ctx.t("Honeypots made:", "만든 함정 작업:"),
            ctx.t(
                ". One of your machines runs them again before they are sent.",
                "개. 소유자의 기기가 한 번 더 실행해 확인한 뒤 보냅니다."
            )
        )),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn remove(ctx: Ctx, headers: HeaderMap, Path(id): Path<u32>) -> Response {
    match ctx.call(AdminOp::HoneypotRemove { id }).await {
        Ok(_) => ctx.done(format!(
            "{} #{id}",
            ctx.t("Honeypot removed:", "함정 작업을 지웠습니다:")
        )),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn release(ctx: Ctx, headers: HeaderMap, Path(account): Path<String>) -> Response {
    match ctx
        .call(AdminOp::HoneypotRelease {
            account: account.clone(),
        })
        .await
    {
        Ok(_) => ctx.done(format!(
            "{} {account}",
            ctx.t("Released the earnings of", "보류된 수입을 풀었습니다:")
        )),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_form_reads_percentages_and_durations() {
        let f = PolicyForm {
            honeypots: Some("on".into()),
            new: "10".into(),
            provider: "2.5%".into(),
            trusted: "0".into(),
            struck: "25".into(),
            image: " busybox:1.36 ".into(),
            hold: "1d".into(),
            retime: "0".into(),
        };
        let p = policy_patch(&f).unwrap();
        assert_eq!(p.new_permille, Some(100));
        assert_eq!(p.provider_permille, Some(25));
        assert_eq!(p.hold_secs, Some(86_400));
        assert_eq!(p.retime_secs, Some(0));
        assert_eq!(p.image.as_deref(), Some("busybox:1.36"));
        let mut bad = f;
        bad.struck = "150".into();
        assert!(policy_patch(&bad).is_err());
    }
}
