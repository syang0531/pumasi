//! Jobs: the list, submitting one (job.toml and its files from the
//! browser), a job's tasks, cancelling, live task output, and downloading
//! outputs and receipts.

use std::{convert::Infallible, time::Duration};

use anyhow::Context as _;
use axum::{
    body::Body,
    extract::{Multipart, Path, Query},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use maud::{Markup, html};
use pumasi_proto::{
    job::{JobFile, JobId},
    monitor::LogChunk,
    msg::{AdminOp, AdminResponse, JobState, JobSummary, JobView, TaskState, Verification},
    receipt::ReceiptRow,
    store::StoreTarget,
};
use serde::Deserialize;

use super::{Ctx, Nav, hx, status, table};
use crate::{
    St,
    fmt::{self, format_size},
    i18n::Lang,
    uploads::{self, TempDir, TempFileStream},
    zip::ZipWriter,
};

/// Shared input files above this go through the file store (as with
/// `pumasi run`).
pub(crate) const INLINE_INPUT_BYTES: u64 = 16 << 20;

#[derive(Deserialize)]
pub struct ListQuery {
    state: Option<String>,
}

pub async fn list(ctx: Ctx, Query(q): Query<ListQuery>) -> Response {
    match render_list(&ctx, q.state.as_deref().unwrap_or("all")).await {
        Ok(r) => r,
        Err(e) => ctx.fail(e, false),
    }
}

fn state_filter(f: &str, j: &JobSummary) -> bool {
    match f {
        "active" => !j.state.is_terminal(),
        "succeeded" => j.state == JobState::Succeeded,
        "failed" => j.state == JobState::Failed,
        "cancelled" => j.state == JobState::Cancelled,
        _ => true,
    }
}

async fn render_list(ctx: &Ctx, filter: &str) -> anyhow::Result<Response> {
    let l = ctx.l;
    let s = status(ctx).await?;
    let mut jobs: Vec<&JobSummary> = s.jobs.iter().filter(|j| state_filter(filter, j)).collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.submitted_unix));
    let rows = jobs
        .iter()
        .map(|j| {
            let done = j.succeeded + j.failed;
            html! {
                tr data-job=(j.id) {
                    td { a href={"/jobs/" (j.id)} { code { (j.id) } } }
                    td { (j.name) }
                    td { (fmt::job_state(l, j.state)) }
                    td { (fmt::meter(fmt::percent(done as u64, j.tasks as u64), format!("{done}/{}", j.tasks))) }
                    td { (j.running) }
                    td { (j.failed) }
                    td { (j.account) }
                    td { (j.priority) }
                    td { (fmt::cu(j.cost)) }
                    td { (fmt::time(j.submitted_unix)) }
                }
            }
        })
        .collect();
    let top = html! {
        div class="page-head" {
            h1 { (l.t("Jobs", "작업")) }
            @if ctx.me.can_submit() {
                a class="button" href="/jobs/new" { (l.t("Submit a job", "작업 제출")) }
            }
        }
        nav class="tabs" {
            @for (f, label) in [("all", l.t("All", "전체")), ("active", l.t("Active", "진행 중")), ("succeeded", l.t("Succeeded", "성공")),
                                ("failed", l.t("Failed", "실패")), ("cancelled", l.t("Cancelled", "취소"))] {
                a href={"/jobs?state=" (f)} class=[(f == filter).then_some("active")] { (label) }
            }
        }
    };
    let live = table(
        &[
            l.t("Job", "작업"),
            l.t("Name", "이름"),
            l.t("State", "상태"),
            l.t("Progress", "진행"),
            l.t("Running", "실행 중"),
            l.t("Failed", "실패"),
            l.t("Account", "계정"),
            l.t("Priority", "우선순위"),
            l.t("Cost", "비용"),
            l.t("Submitted", "제출"),
        ],
        rows,
        l.t("No jobs here.", "해당하는 작업이 없습니다."),
    );
    Ok(ctx.page(
        l.t("Jobs", "작업"),
        Nav::Jobs,
        top,
        Some(("3s", live)),
        html! {},
    ))
}

const EXAMPLE: &str = r#"# Same format as `pumasi run job.toml`. Files the job lists
# (module, stdin, files) come from the files you attach below.
"#;

const EXAMPLE_KO: &str = r#"# `pumasi run job.toml`과 같은 형식입니다. 작업이 가리키는 파일
# (module, stdin, files)은 아래에 첨부한 파일에서 가져옵니다.
"#;

const EXAMPLE_BODY: &str = r#"name = "hello"
image = "busybox:1.36"
command = ["sh", "-c", "echo hello from task {shard} > /output/hello.txt; cat /output/hello.txt"]
shards = 2

[resources]
memory_mb = 64
timeout = "5m"
"#;

pub async fn new(ctx: Ctx) -> Response {
    let l = ctx.l;
    let account = ctx.me.account().map(str::to_string);
    let body = html! {
        div class="page-head" { h1 { (l.t("Submit a job", "작업 제출")) } }
        form #submit-form class="stack" hx-post="/jobs" hx-encoding="multipart/form-data" hx-target="#flash"
            hx-indicator="#submit-busy" hx-disabled-elt="find button[type=submit]" {
            label for="job" { "job.toml" }
            p class="dim" { (l.t(
                "Leave it empty to use the job.toml (or the only .toml) among the attached files.",
                "비워 두면 첨부한 파일 중 job.toml(또는 하나뿐인 .toml)을 씁니다."
            )) }
            textarea #job name="job" rows="14" spellcheck="false" { (l.t(EXAMPLE, EXAMPLE_KO)) (EXAMPLE_BODY) }
            div class="row" {
                div {
                    label for="files" { (l.t("Files", "파일")) }
                    input #files type="file" name="files" multiple;
                }
                div {
                    label for="folder" { (l.t("Or a folder", "또는 폴더")) }
                    input #folder type="file" name="files" webkitdirectory multiple;
                }
            }
            div class="row" {
                div {
                    label for="account" { (l.t("Account", "계정")) }
                    @if let Some(a) = &account {
                        input #account name="account" value=(a) readonly;
                    } @else {
                        input #account name="account" placeholder=(l.t("default: the owner", "기본: 소유자"));
                    }
                }
                div {
                    label for="priority" { (l.t("Priority", "우선순위")) }
                    input #priority name="priority" type="number" min="-1000" max="1000" placeholder="0";
                }
            }
            // 1.23: retries without editing the job file.
            div class="row" {
                div {
                    label for="retries" { (l.t("Retries", "재시도")) }
                    input #retries name="retries" type="number" min="0" max=(pumasi_proto::attempt::MAX_RETRIES) placeholder=(l.t("from the job file", "작업 파일대로"));
                }
                div {
                    label for="retry_on" { (l.t("Retry on", "재시도 조건")) }
                    input #retry_on name="retry_on" placeholder="exit, oom, timeout, error, exit:75";
                }
            }
            div class="row" {
                button type="submit" { (l.t("Submit", "제출")) }
                span #submit-busy class="busy" { (l.t("Uploading and submitting…", "업로드하고 제출하는 중…")) }
            }
        }
    };
    ctx.page(
        l.t("Submit a job", "작업 제출"),
        Nav::Jobs,
        body,
        None,
        html! {},
    )
}

pub async fn submit(ctx: Ctx, headers: HeaderMap, form: Multipart) -> Response {
    match do_submit(&ctx, form).await {
        Ok(id) => {
            let to = format!("/jobs/{id}");
            if hx(&headers) {
                ([("hx-redirect", to)], StatusCode::OK).into_response()
            } else {
                Redirect::to(&to).into_response()
            }
        }
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

/// Writes the form's job.toml and files to a temporary directory and
/// submits from there, as `pumasi run` would, except that the job file may
/// only name files in that directory: it comes from whoever holds a
/// ticket, and this process runs on the admin's machine.
pub(crate) async fn submit_upload(
    st: &St,
    secret: pumasi_proto::Secret,
    up: uploads::Upload,
) -> anyhow::Result<JobId> {
    let (sub, upload) = load_upload(&up).await?;
    let client = st.backend.client(secret).await?;
    let id = client
        .submit(sub, &upload, |m| tracing::debug!("submit: {m}"))
        .await?;
    drop(up);
    Ok(id)
}

/// Checks an uploaded job as a submission would be checked, without
/// creating it (`POST /api/v1/jobs?validate=1`): nothing goes to the file
/// store, only the size of what would.
pub(crate) async fn check_upload(
    st: &St,
    secret: pumasi_proto::Secret,
    up: uploads::Upload,
) -> anyhow::Result<pumasi_proto::msg::JobCheck> {
    let (sub, upload) = load_upload(&up).await?;
    let upload_bytes = upload
        .iter()
        .map(|(_, path)| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0))
        .sum();
    let res = st
        .backend
        .call(secret, AdminOp::check_job(sub, upload_bytes))
        .await?;
    drop(up);
    match res {
        AdminResponse::JobCheck(c) => Ok(*c),
        _ => anyhow::bail!("unexpected response"),
    }
}

/// The submission an upload holds, and the input files too large to go
/// with it (they go through the file store).
pub(crate) async fn load_upload(
    up: &uploads::Upload,
) -> anyhow::Result<(
    pumasi_proto::job::JobSubmission,
    Vec<(String, std::path::PathBuf)>,
)> {
    let mut job_path = up.dir.path().join("job.toml");
    if let Some(text) = up.field("job") {
        tokio::fs::write(&job_path, text).await?;
    } else if !job_path.exists() {
        // One attached .toml under another name is the job file.
        let mut tomls: Vec<String> = std::fs::read_dir(up.dir.path())?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.to_ascii_lowercase().ends_with(".toml"))
            .collect();
        tomls.sort();
        match tomls.as_slice() {
            [one] => job_path = up.dir.path().join(one),
            [] => {
                anyhow::bail!("no job file: send it in the `job` field, or attach it as job.toml")
            }
            many => anyhow::bail!(
                "no job.toml, and several .toml files attached ({}): name the job file job.toml",
                many.join(", ")
            ),
        }
    }
    let (mut sub, upload) = JobFile::load_split_confined(&job_path, INLINE_INPUT_BYTES)?;
    if let Some(a) = up.field("account") {
        sub.account = Some(a.to_string());
    }
    if let Some(p) = up.field("priority") {
        sub.priority = p.parse().context("priority must be a whole number")?;
    }
    // The form's retries (1.23) take the place of the job file's; its
    // retry_delay and checkpoint_every stay.
    if let Some(r) = up.field("retries") {
        let n: u32 = r
            .parse()
            .map_err(|_| anyhow::anyhow!("retries: a whole number"))?;
        let on: Vec<String> = up
            .field("retry_on")
            .unwrap_or("")
            .split([',', ' '])
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let delay = sub
            .run
            .retry
            .as_ref()
            .map(|p| pumasi_proto::job::format_duration_ms(p.delay_ms));
        let run = pumasi_proto::attempt::JobRun::from_file(
            Some(n),
            &on,
            delay.as_deref().filter(|_| n > 0),
            None,
        )?;
        sub.run.retry = run.retry;
    } else if up.field("retry_on").is_some() {
        anyhow::bail!("retry on needs retries");
    }
    if let Some(after) = up.field("after") {
        for a in after.split([',', ' ']).filter(|s| !s.is_empty()) {
            sub.after.push(a.parse()?);
        }
    }
    sub.validate()?;
    Ok((sub, upload))
}

async fn do_submit(ctx: &Ctx, form: Multipart) -> anyhow::Result<JobId> {
    let up = uploads::receive(form, "job").await?;
    submit_upload(&ctx.st, ctx.me.secret, up).await
}

pub(crate) async fn job_view(ctx: &Ctx, id: JobId) -> anyhow::Result<JobView> {
    match ctx
        .call(AdminOp::Job {
            id,
            with_output: false,
        })
        .await?
    {
        AdminResponse::Job(v) => Ok(*v),
        _ => anyhow::bail!("unexpected response"),
    }
}

/// Where each task ran and how long its parts took (1.4). Empty when the
/// control plane is older and does not answer: the page then shows the
/// total only.
async fn task_details(ctx: &Ctx, id: JobId) -> Vec<pumasi_proto::msg::TaskDetail> {
    match ctx.call(AdminOp::TaskDetails { id }).await {
        Ok(AdminResponse::TaskDetails(d)) => d,
        _ => Vec::new(),
    }
}

/// What each task of an `executor = "image"` job ran as (1.5): docker or
/// microvm. Empty for other jobs and for an older control plane.
async fn task_executors(
    ctx: &Ctx,
    v: &pumasi_proto::msg::JobView,
) -> Vec<Option<pumasi_proto::job::Executor>> {
    if v.executor != pumasi_proto::job::Executor::Image {
        return Vec::new();
    }
    match ctx.call(AdminOp::TaskExecutors { id: v.summary.id }).await {
        Ok(AdminResponse::TaskExecutors(e)) => e,
        _ => Vec::new(),
    }
}

/// `fetch 1.2 s · pull 40.0 s · upload 3.1 s`: the parts of a run that
/// are not its billed time, when there were any.
fn other_times(l: Lang, d: &pumasi_proto::msg::TaskDetail) -> String {
    [
        (l.t("fetch", "가져오기"), d.fetch_ms),
        (l.t("pull", "이미지 풀"), d.pull_ms),
        (l.t("upload", "업로드"), d.upload_ms),
    ]
    .into_iter()
    .filter(|(_, ms)| *ms > 0)
    .map(|(what, ms)| format!("{what} {}", fmt::ms(ms)))
    .collect::<Vec<_>>()
    .join(" · ")
}

fn parse_id(s: &str) -> anyhow::Result<JobId> {
    s.parse().map_err(|_| anyhow::anyhow!("no such job: {s}"))
}

pub async fn detail(ctx: Ctx, Path(id): Path<String>) -> Response {
    match render_detail(&ctx, &id).await {
        Ok(r) => r,
        Err(e) => ctx.fail(e, false),
    }
}

fn verification(l: Lang, v: &Verification) -> Markup {
    match v {
        Verification::NotChecked => html! { span class="dim" { "—" } },
        Verification::Pending => html! { span class="badge info" { (l.t("checking", "검증 중")) } },
        Verification::Passed => html! { span class="badge ok" { (l.t("passed", "통과")) } },
        Verification::Mismatch { bad } => {
            html! { span class="badge bad" title=(bad.join(", ")) { (l.t("mismatch", "불일치")) } }
        }
        Verification::Inconclusive => {
            html! { span class="badge warn" { (l.t("inconclusive", "판정 불가")) } }
        }
        Verification::Skipped(r) => {
            html! { span class="dim" title=(r) { (l.t("skipped", "건너뜀")) } }
        }
    }
}

/// Node ids to names, for tasks (which name their node by id).
async fn node_names(ctx: &Ctx) -> Vec<(String, String)> {
    match status(ctx).await {
        Ok(s) => s.nodes.into_iter().map(|n| (n.id, n.info.name)).collect(),
        Err(_) => Vec::new(),
    }
}

fn name_of(names: &[(String, String)], id: &str) -> String {
    names
        .iter()
        .find(|(i, _)| i == id)
        .map(|(_, n)| n.clone())
        .unwrap_or_else(|| fmt::short(id).to_string())
}

fn task_state(l: Lang, state: &TaskState, names: &[(String, String)]) -> Markup {
    match state {
        TaskState::Running { node } => fmt::task_state(
            l,
            &TaskState::Running {
                node: name_of(names, node),
            },
        ),
        s => fmt::task_state(l, s),
    }
}

fn has_outputs(v: &JobView) -> bool {
    v.tasks
        .iter()
        .any(|t| !t.output_files.is_empty() || t.stored.is_some())
}

async fn render_detail(ctx: &Ctx, id: &str) -> anyhow::Result<Response> {
    let l = ctx.l;
    let id = parse_id(id)?;
    let v = job_view(ctx, id).await?;
    let names = node_names(ctx).await;
    let details = task_details(ctx, id).await;
    let ran = task_executors(ctx, &v).await;
    // 1.9: placement, runs saving a checkpoint, and the checkpoints.
    let place = match ctx.call(AdminOp::Placement { id }).await {
        Ok(AdminResponse::Placement(p)) => Some(*p),
        _ => None,
    };
    // 1.21: attempts, what the runs used, and a suspension.
    let runs = match ctx.call(AdminOp::JobRuns { id }).await {
        Ok(AdminResponse::JobRuns(r)) => Some(*r),
        _ => None,
    };
    let suspended = runs.as_ref().and_then(|r| r.suspended.as_ref());
    let s = &v.summary;
    let terminal = s.state.is_terminal();
    let top = html! {
        div class="page-head" {
            h1 { (s.name) " " code class="dim" { (s.id) } }
            div class="actions" {
                @if ctx.me.can_submit() && !terminal {
                    button class="danger" hx-post={"/jobs/" (s.id) "/cancel"} hx-target="#flash"
                        hx-confirm=(l.t("Cancel this job?", "이 작업을 취소할까요?")) { (l.t("Cancel", "취소")) }
                }
                @if ctx.me.can_submit() && !terminal && runs.is_some() {
                    @if suspended.is_some() {
                        button #resume hx-post={"/jobs/" (s.id) "/resume"} hx-target="#flash" { (l.t("Resume", "재개")) }
                    } @else {
                        button class="secondary" #suspend hx-post={"/jobs/" (s.id) "/suspend"} hx-target="#flash"
                            hx-confirm=(l.t("Suspend this job? Its running tasks go back to the queue.", "이 작업을 일시 정지할까요? 실행 중인 태스크는 대기열로 돌아갑니다.")) { (l.t("Suspend", "일시 정지")) }
                    }
                }
                @if ctx.me.can_submit() && terminal && s.failed > 0 && runs.is_some() {
                    button class="secondary" #rerun-failed hx-post={"/jobs/" (s.id) "/rerun"} hx-target="#flash" { (l.t("Rerun failed tasks", "실패한 태스크 다시 실행")) }
                }
                // 1.23: honeypots from this job's succeeded tasks.
                @if ctx.me.can_submit() && terminal && s.succeeded > 0 {
                    button class="secondary" #make-honeypots hx-post="/checks/honeypots" hx-vals=(format!(r#"{{"job": "{}"}}"#, s.id)) hx-target="#flash"
                        hx-confirm=(l.t("Make honeypots of this job's succeeded tasks (up to 16)? Copies of them are sent to providers once one of your machines has run them again with the same answer.",
                                        "이 작업의 성공한 태스크(최대 16개)로 함정 작업을 만들까요? 소유자의 기기가 한 번 더 실행해 같은 답이 나오면 제공자에게 보냅니다."))
                        { (l.t("Make honeypots", "함정 작업 만들기")) }
                }
                a class="button secondary" href={"/jobs/" (s.id) "/receipts.json"} download { (l.t("Receipts", "영수증")) }
            }
        }
    };
    let rows = v
        .tasks
        .iter()
        .map(|t| {
            let d = details.iter().find(|d| d.index == t.index);
            html! {
                tr data-task=(t.index) {
                    td { a href={"/jobs/" (s.id) "/tasks/" (t.index)} { "#" (t.index) } }
                    td { (task_state(l, &t.state, &names)) }
                    td { (t.attempts) @if t.preempted > 0 { " " span class="dim" { "(" (t.preempted) " " (l.t("moved", "이동")) ")" } } }
                    td {
                        @if let Some(n) = &t.node { a href={"/nodes/" (n)} { (name_of(&names, n)) } }
                        @if let Some(Some(e)) = ran.get(t.index as usize) { " " span class="chip" data-ran-as=(e.to_string()) { (e.to_string()) } }
                    }
                    td class="queued" { @if let Some(d) = d { @if t.node.is_some() { (fmt::ms(d.queued_ms)) } } }
                    td class="run" {
                        @if t.wall_ms > 0 { (fmt::ms(t.wall_ms)) }
                        @if let Some(d) = d {
                            @let other = other_times(l, d);
                            @if !other.is_empty() { br; span class="dim" { (other) } }
                        }
                    }
                    td { (fmt::cu(t.cost)) }
                    td { (verification(l, &t.verification)) }
                    td class="files" {
                        @for (path, size) in &t.output_files {
                            a href={"/jobs/" (s.id) "/tasks/" (t.index) "/files/" (super::encode(path))} download { (path) }
                            " " span class="dim" { (format_size(*size)) } br;
                        }
                        @if let Some(st) = &t.stored {
                            span class="dim" { (st.files) " " (l.t("files in the store", "개 파일(저장소)")) " · " (format_size(st.size)) }
                        }
                    }
                    td { a href={"/jobs/" (s.id) "/tasks/" (t.index)} { (l.t("output", "출력")) } }
                }
            }
        })
        .collect();
    let done = s.succeeded + s.failed;
    // The heading refreshes with the rest, so the cancel button goes away
    // once the job ends.
    let live = html! {
        (top)
        section class="tiles" {
            div class="tile" { div class="tile-label" { (l.t("State", "상태")) } div class="tile-value" #job-state { (fmt::job_state(l, s.state)) } }
            (super::tile(l.t("Tasks done", "완료한 태스크"), format!("{done} / {}", s.tasks), Some(format!("{} {}", s.running, l.t("running", "실행 중")))))
            (super::tile(l.t("Failed", "실패"), s.failed.to_string(), None))
            (super::tile(l.t("Cost", "비용"), fmt::cu(s.cost), None))
        }
        @if let Some(sus) = suspended {
            div class="flash info" #suspended {
                (l.t("Suspended by", "일시 정지한 사람:")) " " (sus.by) " · " (fmt::time(sus.since_unix))
            }
        }
        @if let Some(p) = &v.preparing { div class="flash info" { (p) } }
        @if let Some(w) = &v.waiting { div class="flash info" { (w) } }
        @if let Some(p) = &place {
            @if let Some(w) = &p.waiting { div class="flash info" #placement-waiting { (w) } }
            @if !p.stopping.is_empty() {
                div class="flash info" #stopping {
                    (l.t("Saving a checkpoint before moving: task", "옮기기 전에 체크포인트 저장 중: 태스크"))
                    @for i in &p.stopping { " #" (i) }
                }
            }
        }
        @if has_outputs(&v) {
            p { a class="button" #download-all href={"/jobs/" (s.id) "/outputs.zip"} download { (l.t("Download all outputs (.zip)", "출력 모두 받기 (.zip)")) } }
        }
        (table(&[l.t("Task", "태스크"), l.t("State", "상태"), l.t("Attempts", "시도"), l.t("Node", "노드"), l.t("Queued", "대기"), l.t("Run", "실행"),
                 l.t("Cost", "비용"), l.t("Check", "검증"), l.t("Output files", "출력 파일"), ""],
            rows, l.t("No tasks.", "태스크가 없습니다.")))
        @if let Some(r) = runs.as_ref().filter(|r| r.tasks.iter().any(|t| !t.attempts.is_empty())) {
            (attempts_section(l, r, &names))
        }
        @if let Some(p) = place.as_ref().filter(|p| !p.checkpoints.is_empty()) {
            h2 { (l.t("Checkpoints", "체크포인트")) }
            (table(&[l.t("Task", "태스크"), l.t("Files", "파일"), l.t("Size", "크기"), l.t("Saved", "저장"), l.t("Node", "노드"), l.t("Resumed", "재개")],
                p.checkpoints.iter().map(|c| html! {
                    tr data-checkpoint=(c.index) {
                        td { "#" (c.index) }
                        td { (c.files) }
                        td { (format_size(c.size)) }
                        td { (fmt::time(c.saved_unix)) }
                        td { (c.node) }
                        td class="resumed" { (c.resumed) }
                    }
                }).collect(), ""))
        }
    };
    let bottom = html! {
        section {
            h2 { (l.t("Details", "세부 정보")) }
            dl class="facts" {
                dt { (l.t("Executor", "실행기")) } dd { (v.executor.to_string()) @if let Some(i) = &v.image { " · " code { (i) } } }
                dt { (l.t("Account", "계정")) } dd { (s.account) }
                dt { (l.t("Priority", "우선순위")) } dd { (s.priority) }
                dt { (l.t("Submitted", "제출")) } dd { (fmt::time(s.submitted_unix)) }
                dt { (l.t("Limits", "제한")) } dd {
                    (format_size(v.limits.memory_bytes)) " · " (fmt::ms(v.limits.timeout_ms))
                    @if let Some(c) = v.limits.cpu_millis { " · " (format!("{:.2}", c as f64 / 1000.0)) " CPU" }
                }
                @if let Some(g) = &v.gpu { dt { "GPU" } dd { (if g.count == 0 { "all".to_string() } else { g.count.to_string() }) } }
                @if !v.mounts.is_empty() { dt { (l.t("Mounts", "마운트")) } dd { (v.mounts.join(", ")) } }
                @if let Some(d) = &v.output_dataset { dt { (l.t("Output dataset", "출력 데이터셋")) } dd { a href={"/storage/" (d.split('@').next().unwrap_or(d))} { (d) } } }
                @if !v.selector.0.is_empty() { dt { (l.t("Selector", "셀렉터")) } dd { code { (v.selector.to_string()) } } }
                @if !v.after.is_empty() { dt { (l.t("After", "선행 작업")) } dd {
                    @for a in &v.after { a href={"/jobs/" (a)} { code { (a) } } " " }
                } }
                @if let Some(sch) = &v.schedule { dt { (l.t("Schedule", "스케줄")) } dd { (sch) } }
                @if let Some(p) = place.as_ref().filter(|p| !p.placement.is_empty()) {
                    dt { (l.t("Placement", "배치")) } dd #placement { (p.placement.describe()) }
                }
                @if let Some(r) = runs.as_ref().filter(|r| !r.run.is_empty()) {
                    dt { (l.t("Retries", "재시도")) } dd #job-run { (r.run.describe()) }
                }
                dt { (l.t("Deterministic", "결정적 실행")) } dd { (if v.deterministic { l.t("yes", "예") } else { l.t("no", "아니요") }) }
                @if v.network { dt { (l.t("Network", "네트워크")) } dd { (l.t("allowed", "허용")) } }
            }
        }
    };
    let every = if terminal { "30s" } else { "2s" };
    Ok(ctx.page(&s.name, Nav::Jobs, html! {}, Some((every, live)), bottom))
}

/// Each task's attempts with what they used, and hints for tasks that
/// asked for far more than they used (1.21).
fn attempts_section(
    l: Lang,
    r: &pumasi_proto::attempt::JobRunsView,
    names: &[(String, String)],
) -> Markup {
    let opt = |v: Option<u64>, f: fn(u64) -> String| v.map(f).unwrap_or_default();
    let rows: Vec<Markup> = r
        .tasks
        .iter()
        .flat_map(|t| t.attempts.iter().map(move |a| (t, a)))
        .map(|(t, a)| {
            let u = a.usage.unwrap_or_default();
            let node = a.node_name.clone().unwrap_or_else(|| name_of(names, &a.node));
            let end = match &a.end {
                Some(e) => e.to_string(),
                None if a.ended_unix.is_none() => l.t("running", "실행 중").to_string(),
                None => String::new(),
            };
            html! {
                tr data-attempt={(t.index) "-" (a.attempt)} {
                    td { "#" (t.index) }
                    td { (a.attempt)
                        @if a.retried { " " span class="chip" { (l.t("retried", "재시도함")) } }
                        @if a.rerun { " " span class="chip" { (l.t("rerun", "재실행")) } }
                    }
                    td { (node) }
                    td class="end" { (end) @if !a.why.is_empty() { br; span class="dim" { (a.why) } } }
                    td { @if a.wall_ms > 0 { (fmt::ms(a.wall_ms)) } }
                    td class="cpu" { (opt(u.cpu_ms, pumasi_proto::attempt::format_cpu)) }
                    td class="peak" { (opt(u.peak_memory_bytes, format_size)) }
                    td class="disk" { @if u.disk_read_bytes.is_some() || u.disk_write_bytes.is_some() {
                        (format_size(u.disk_read_bytes.unwrap_or(0))) " / " (format_size(u.disk_write_bytes.unwrap_or(0)))
                    } }
                    td class="net" { @if u.net_rx_bytes.is_some() || u.net_tx_bytes.is_some() {
                        (format_size(u.net_rx_bytes.unwrap_or(0))) " / " (format_size(u.net_tx_bytes.unwrap_or(0)))
                    } }
                    td class="energy" { @if let Some(e) = r.energy_of(t.index, a.attempt) { (e.describe()) } }
                    td class="gpu" { @if let Some(g) = r.gpu_of(t.index, a.attempt) { (g.describe()) } }
                }
            }
        })
        .collect();
    let hints: Vec<_> = r
        .tasks
        .iter()
        .filter(|t| !t.overasked.is_empty())
        .take(5)
        .collect();
    // What the runs did on their GPUs (1.25), and runs on part of a GPU
    // that used more than their part.
    let gpu_peak = r
        .gpu
        .iter()
        .filter_map(|(_, _, g)| g.peak_memory_bytes())
        .max();
    let over_share: Vec<(u32, String)> = r
        .tasks
        .iter()
        .filter_map(|t| {
            let a = t.attempts.last()?;
            let g = r.gpu_of(t.index, a.attempt)?;
            Some(
                pumasi_proto::gpuwatch::over_share(g, a.wall_ms)
                    .into_iter()
                    .map(move |n| (t.index, n)),
            )
        })
        .flatten()
        .take(10)
        .collect();
    html! {
        h2 { (l.t("Attempts and usage", "시도와 사용량")) }
        @if !r.total.is_empty() { p class="dim" #job-usage { (l.t("Used in all:", "전체 사용량:")) " " (r.total.describe()) } }
        @if !r.total_energy.is_empty() { p class="dim" #job-energy { (l.t("Energy in all:", "전체 전력량:")) " " (r.total_energy.describe()) } }
        @if let Some(ms) = r.total_gpu_ms() { p class="dim" #job-gpu { (l.t("GPU time in all:", "전체 GPU 시간:")) " " (pumasi_proto::attempt::format_cpu(ms))
            @if let Some(b) = gpu_peak { " · " (l.t("up to", "실행당 최대")) " " (format_size(b)) " " (l.t("GPU memory in a run", "GPU 메모리")) }
        } } @else if let Some(b) = gpu_peak { p class="dim" #job-gpu { (l.t("GPU memory:", "GPU 메모리:")) " " (l.t("up to", "실행당 최대")) " " (format_size(b)) } }
        @for (task, note) in &over_share {
            div class="flash info" data-over-share=(task) { "#" (task) ": " (note) }
        }
        @for t in &hints {
            @for h in &t.overasked {
                div class="flash info" data-overasked=(t.index) { "#" (t.index) ": " (h) }
            }
        }
        @for t in r.tasks.iter().filter(|t| t.retry_unix.is_some()) {
            div class="flash info" data-retry=(t.index) {
                "#" (t.index) ": " (l.t("retry", "재시도")) " " (t.retries) " · " (fmt::time(t.retry_unix.unwrap_or(0)))
            }
        }
        (table(&[l.t("Task", "태스크"), l.t("Attempt", "시도"), l.t("Node", "노드"), l.t("Ended", "종료"), l.t("Run", "실행"),
                 "CPU", l.t("Peak memory", "최대 메모리"), l.t("Disk read / written", "디스크 읽기 / 쓰기"), l.t("Net in / out", "네트워크 수신 / 송신"), l.t("Energy", "전력량"), "GPU"],
            rows, ""))
        @if r.dropped > 0 { p class="dim" { (r.dropped) " " (l.t("older attempts not kept", "개의 이전 시도는 보관하지 않음")) } }
    }
}

pub async fn suspend(ctx: Ctx, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        ctx.call(AdminOp::Suspend { id }).await
    }
    .await;
    match res {
        Ok(_) => ctx.done(ctx.t("Suspended.", "일시 정지했습니다.")),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn resume(ctx: Ctx, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        ctx.call(AdminOp::Resume { id }).await
    }
    .await;
    match res {
        Ok(_) => ctx.done(ctx.t("Resumed.", "재개했습니다.")),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn rerun_failed(ctx: Ctx, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        ctx.call(AdminOp::Rerun {
            id,
            which: pumasi_proto::attempt::RerunWhich::Failed,
        })
        .await
    }
    .await;
    match res {
        Ok(_) => ctx.done(ctx.t(
            "Running the failed tasks again.",
            "실패한 태스크를 다시 실행합니다.",
        )),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn cancel(ctx: Ctx, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        ctx.call(AdminOp::Cancel { id }).await
    }
    .await;
    match res {
        Ok(_) => ctx.done(ctx.t("Cancelled.", "취소했습니다.")),
        Err(e) => ctx.fail(e, hx(&headers)),
    }
}

pub async fn receipts(ctx: Ctx, Path(id): Path<String>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        let r = ctx.st.backend.receipts(ctx.me.secret, id).await?;
        let rows: Vec<ReceiptRow> = r.iter().map(ReceiptRow::from).collect();
        Ok::<_, anyhow::Error>((id, serde_json::to_vec_pretty(&rows)?))
    }
    .await;
    match res {
        Ok((id, json)) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    attachment(&format!("receipts-{id}.json")),
                ),
            ],
            json,
        )
            .into_response(),
        Err(e) => ctx.fail(e, false),
    }
}

/// `Content-Disposition: attachment` with a UTF-8 file name.
pub fn attachment(name: &str) -> HeaderValue {
    let base = name.rsplit('/').next().unwrap_or(name);
    let ascii: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        super::encode(base).replace('/', "%2F")
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

pub async fn file(ctx: Ctx, Path((id, index, path)): Path<(String, u32, String)>) -> Response {
    let res = async {
        let id = parse_id(&id)?;
        match ctx.call(AdminOp::TaskFiles { id, index }).await? {
            AdminResponse::Files(files) => files
                .into_iter()
                .find(|f| f.path == path)
                .ok_or_else(|| anyhow::anyhow!("no such file: {path}")),
            _ => anyhow::bail!("unexpected response"),
        }
    }
    .await;
    match res {
        Ok(f) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                ),
                (header::CONTENT_DISPOSITION, attachment(&f.path)),
            ],
            f.data,
        )
            .into_response(),
        Err(e) => ctx.fail(e, false),
    }
}

/// Every task's output files (inline and stored) as one zip, built in a
/// temporary directory and streamed.
pub async fn outputs_zip(ctx: Ctx, Path(id): Path<String>) -> Response {
    match build_outputs_zip(&ctx.st, ctx.me.secret, &id).await {
        Ok((dir, zip, name)) => zip_response(dir, &zip, &name).await,
        Err(e) => ctx.fail(e, false),
    }
}

pub(crate) async fn zip_response(dir: TempDir, zip: &std::path::Path, name: &str) -> Response {
    let len = std::fs::metadata(zip).map(|m| m.len()).unwrap_or(0);
    match TempFileStream::open(dir, zip).await {
        Ok(stream) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/zip"),
                ),
                (header::CONTENT_DISPOSITION, attachment(name)),
                (header::CONTENT_LENGTH, HeaderValue::from(len)),
            ],
            Body::from_stream(stream),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

pub(crate) async fn build_outputs_zip(
    st: &St,
    secret: pumasi_proto::Secret,
    id: &str,
) -> anyhow::Result<(TempDir, std::path::PathBuf, String)> {
    let id = parse_id(id)?;
    let client = st.backend.client(secret).await?;
    let AdminResponse::Job(v) = client
        .call(AdminOp::Job {
            id,
            with_output: false,
        })
        .await?
    else {
        anyhow::bail!("unexpected response");
    };
    anyhow::ensure!(has_outputs(&v), "this job has no output files (yet)");
    let dir = TempDir::new("out")?;
    let mut inline = Vec::new();
    for t in v.tasks.iter().filter(|t| !t.output_files.is_empty()) {
        if let AdminResponse::Files(files) = client
            .call(AdminOp::TaskFiles { id, index: t.index })
            .await?
        {
            for f in files {
                inline.push((format!("task-{}/{}", t.index, f.path), f.data));
            }
        }
    }
    let stored_dir = dir.path().join("stored");
    if v.tasks.iter().any(|t| t.stored.is_some()) {
        client
            .store_get(StoreTarget::Job { id }, &stored_dir, |m| {
                tracing::debug!("outputs of {id}: {m}")
            })
            .await?;
    }
    let zip_path = dir.path().join("outputs.zip");
    let zp = zip_path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let file = std::io::BufWriter::new(std::fs::File::create(&zp)?);
        let mut z = ZipWriter::new(file, fmt::now_unix());
        for (name, data) in &inline {
            z.add(name, &mut data.as_slice())?;
        }
        if stored_dir.exists() {
            for (rel, full) in uploads::walk(&stored_dir)? {
                if rel.starts_with(pumasi_cluster::transfer::PARTIAL_DIR) {
                    continue;
                }
                z.add(&rel, &mut std::fs::File::open(&full)?)?;
            }
        }
        z.finish()?;
        Ok(())
    })
    .await??;
    Ok((dir, zip_path, format!("pumasi-{id}-outputs.zip")))
}

#[derive(Deserialize)]
pub struct TaskQuery {
    attempt: Option<u32>,
}

pub async fn task(ctx: Ctx, Path((id, index)): Path<(String, u32)>) -> Response {
    match render_task(&ctx, &id, index).await {
        Ok(r) => r,
        Err(e) => ctx.fail(e, false),
    }
}

async fn render_task(ctx: &Ctx, id: &str, index: u32) -> anyhow::Result<Response> {
    let l = ctx.l;
    let id = parse_id(id)?;
    let v = job_view(ctx, id).await?;
    let t = v
        .tasks
        .iter()
        .find(|t| t.index == index)
        .ok_or_else(|| anyhow::anyhow!("no such task: {index}"))?
        .clone();
    let names = node_names(ctx).await;
    let ran = task_executors(ctx, &v).await;
    let detail = task_details(ctx, id)
        .await
        .into_iter()
        .find(|d| d.index == index);
    let title = format!("{} #{index}", v.summary.name);
    let top = html! {
        div class="page-head" {
            h1 { a href={"/jobs/" (id)} { (v.summary.name) } " · " (l.t("task", "태스크")) " #" (index) }
        }
    };
    let live = html! {
        section { dl class="facts" {
            dt { (l.t("State", "상태")) } dd { (task_state(l, &t.state, &names)) }
            dt { (l.t("Attempts", "시도")) } dd { (t.attempts) }
            @if let Some(n) = &t.node { dt { (l.t("Node", "노드")) } dd { a href={"/nodes/" (n)} { (name_of(&names, n)) } } }
            @if let Some(Some(e)) = ran.get(index as usize) { dt { (l.t("Ran as", "실행 방식")) } dd data-ran-as=(e.to_string()) { (e.to_string()) } }
            @if let Some(d) = &detail {
                dt { (l.t("Queued", "대기")) } dd data-time="queued" { (fmt::ms(d.queued_ms)) }
                dt { (l.t("Fetching inputs", "입력 가져오기")) } dd data-time="fetch" { (fmt::ms(d.fetch_ms)) }
                dt { (l.t("Pulling the image", "이미지 풀")) } dd data-time="pull" { (fmt::ms(d.pull_ms)) }
                dt { (l.t("Run (billed)", "실행(과금)")) } dd data-time="run" { (fmt::ms(t.wall_ms)) }
                dt { (l.t("Storing outputs", "출력 저장")) } dd data-time="upload" { (fmt::ms(d.upload_ms)) }
            } @else if t.wall_ms > 0 {
                dt { (l.t("Run (billed)", "실행(과금)")) } dd data-time="run" { (fmt::ms(t.wall_ms)) }
            }
            dt { (l.t("Cost", "비용")) } dd { (fmt::cu(t.cost)) }
            dt { (l.t("Output files", "출력 파일")) } dd class="files" {
                @if t.output_files.is_empty() && t.stored.is_none() { span class="dim" { "—" } }
                @for (path, size) in &t.output_files {
                    a href={"/jobs/" (id) "/tasks/" (index) "/files/" (super::encode(path))} download { (path) }
                    " " span class="dim" { (format_size(*size)) } br;
                }
                @if let Some(st) = &t.stored {
                    a href={"/jobs/" (id) "/outputs.zip"} download { (st.files) " " (l.t("files in the store", "개 파일(저장소)")) } " · " (format_size(st.size))
                }
            }
        } }
    };
    let finished = matches!(
        t.state,
        TaskState::Succeeded | TaskState::Failed(_) | TaskState::Cancelled
    );
    let bottom = html! {
        section class="logs" data-log-stream={"/jobs/" (id) "/tasks/" (index) "/stream"} data-finished=(finished) {
            div class="log-head" {
                h2 { (l.t("Output", "출력")) }
                span class="dim" data-log-status { (l.t("connecting…", "연결 중…")) }
            }
            h3 { "stdout" }
            pre class="log" data-log="stdout" {}
            h3 { "stderr" }
            pre class="log err" data-log="stderr" {}
        }
    };
    let every = if finished { "60s" } else { "3s" };
    Ok(ctx.page(&title, Nav::Jobs, top, Some((every, live)), bottom))
}

/// Server-sent events with a task's output as it is printed: the
/// dashboard polls the control plane like `pumasi logs -f` (every 250 ms)
/// and forwards what is new.
pub async fn stream(
    ctx: Ctx,
    Path((id, index)): Path<(String, u32)>,
    Query(q): Query<TaskQuery>,
) -> Response {
    let Ok(job) = parse_id(&id) else {
        return (StatusCode::NOT_FOUND, "no such job").into_response();
    };
    let state = LogState {
        st: ctx.st.clone(),
        secret: ctx.me.secret,
        lang: ctx.l,
        job,
        index,
        attempt: q.attempt.unwrap_or(u32::MAX),
        out: 0,
        err: 0,
        out_carry: Vec::new(),
        err_carry: Vec::new(),
        first: true,
        finished: false,
    };
    let events = n0_future::stream::unfold(state, |mut s| async move {
        if s.finished {
            return None;
        }
        let ev = s.next_event().await;
        Some((Ok::<_, Infallible>(ev), s))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

struct LogState {
    st: St,
    secret: pumasi_proto::Secret,
    lang: Lang,
    job: JobId,
    index: u32,
    attempt: u32,
    out: u64,
    err: u64,
    out_carry: Vec<u8>,
    err_carry: Vec<u8>,
    first: bool,
    finished: bool,
}

impl LogState {
    async fn next_event(&mut self) -> Event {
        loop {
            if !self.first {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            self.first = false;
            let res = self
                .st
                .backend
                .call(
                    self.secret,
                    AdminOp::Logs {
                        job: self.job,
                        index: self.index,
                        attempt: if self.attempt == u32::MAX {
                            0
                        } else {
                            self.attempt
                        },
                        stdout_from: self.out,
                        stderr_from: self.err,
                    },
                )
                .await;
            let chunk: LogChunk = match res {
                Ok(AdminResponse::Logs(c)) => *c,
                Ok(_) => {
                    self.finished = true;
                    return Event::default().event("error").data("unexpected response");
                }
                Err(e) => {
                    self.finished = true;
                    return Event::default().event("error").data(format!("{e:#}"));
                }
            };
            let reset = chunk.attempt != self.attempt;
            if reset {
                self.attempt = chunk.attempt;
                self.out = 0;
                self.err = 0;
                self.out_carry.clear();
                self.err_carry.clear();
            }
            self.out = chunk.stdout_from + chunk.stdout.len() as u64;
            self.err = chunk.stderr_from + chunk.stderr.len() as u64;
            self.out_carry.extend_from_slice(&chunk.stdout);
            self.err_carry.extend_from_slice(&chunk.stderr);
            let stdout = take_utf8(&mut self.out_carry, chunk.done);
            let stderr = take_utf8(&mut self.err_carry, chunk.done);
            if chunk.done {
                self.finished = true;
            }
            if reset || chunk.done || !stdout.is_empty() || !stderr.is_empty() {
                let l = self.lang;
                let status = if chunk.done {
                    l.t("finished", "끝남")
                } else if chunk.live {
                    l.t("live", "실시간")
                } else {
                    l.t(
                        "output comes when the task ends (microVM)",
                        "태스크가 끝나면 출력이 옵니다(microVM)",
                    )
                };
                let data = serde_json::json!({
                    "attempt": chunk.attempt,
                    "reset": reset,
                    "stdout": stdout,
                    "stderr": stderr,
                    "done": chunk.done,
                    "status": status,
                });
                return Event::default().event("chunk").data(data.to_string());
            }
        }
    }
}

/// Takes the complete UTF-8 text from `buf`, keeping a character cut at
/// the end for the next chunk (all of it when `done`).
pub fn take_utf8(buf: &mut Vec<u8>, done: bool) -> String {
    let cut = if done { buf.len() } else { complete_len(buf) };
    let s = String::from_utf8_lossy(&buf[..cut]).into_owned();
    buf.drain(..cut);
    s
}

fn complete_len(b: &[u8]) -> usize {
    let n = b.len();
    for back in 1..=n.min(4) {
        let c = b[n - back];
        if c & 0xC0 == 0x80 {
            continue;
        }
        let need = if c >= 0xF0 {
            4
        } else if c >= 0xE0 {
            3
        } else if c >= 0xC0 {
            2
        } else {
            1
        };
        return if need > back { n - back } else { n };
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_split_across_chunks() {
        let text = "출력 ok".as_bytes();
        let mut buf = text[..2].to_vec();
        assert_eq!(take_utf8(&mut buf, false), "");
        buf.extend_from_slice(&text[2..4]);
        assert_eq!(take_utf8(&mut buf, false), "출");
        buf.extend_from_slice(&text[4..]);
        assert_eq!(take_utf8(&mut buf, false), "력 ok");
        assert!(buf.is_empty());
        let mut bad = vec![b'a', 0xE2];
        assert_eq!(take_utf8(&mut bad, true), "a\u{FFFD}");
    }

    #[test]
    fn file_names_in_downloads() {
        assert_eq!(
            attachment("task-0/결과 1.txt").to_str().unwrap(),
            "attachment; filename=\"___1.txt\"; filename*=UTF-8''%EA%B2%B0%EA%B3%BC%201.txt"
        );
    }
}
