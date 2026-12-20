//! Host-only GitLab broker. Policy and Android projections are independent of glab transport.
use crate::{
    App, Error, Reply, Result,
    auth::{Signed, valid_sha},
    projects::{self, Repo},
};
use async_trait::async_trait;
use axum::{
    Json,
    extract::{Path, Query, State},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path as FsPath, sync::Arc, time::Duration};

const BAD: Error = Error(502, "invalid_upstream_response");
const STALE: Error = Error(409, "stale_head_sha");
const REF: Error = Error(403, "ref_not_allowed");
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Verb {
    Get,
    List,
    Post,
    Put,
}
#[async_trait]
pub trait GitLabExecutor: Send + Sync {
    async fn api(&self, repo: &Repo, verb: Verb, endpoint: &str, body: Value) -> Result<Value>;
    async fn push(&self, repo: &Repo, cwd: &FsPath, branch: &str, sha: &str) -> Result<()>;
}
pub struct Glab;
fn encode(v: &str) -> String {
    utf8_percent_encode(v, NON_ALPHANUMERIC).to_string()
}
#[async_trait]
impl GitLabExecutor for Glab {
    async fn push(&self, repo: &Repo, cwd: &FsPath, branch: &str, sha: &str) -> Result<()> {
        projects::push_branch(repo, cwd, branch, sha).await
    }
    async fn api(&self, repo: &Repo, verb: Verb, endpoint: &str, body: Value) -> Result<Value> {
        let (host, path) = repo.coordinates()?;
        let route = format!("projects/{}/{endpoint}", encode(path));
        let method = match verb {
            Verb::Get | Verb::List => "GET",
            Verb::Put => "PUT",
            Verb::Post => "POST",
        };
        let mut args = vec!["api", "--hostname", host, "-X", method, &route];
        if verb == Verb::List {
            args.push("--paginate");
        }
        let mut input = None;
        if !body.is_null() {
            args.extend(["--input", "-", "-H", "Content-Type: application/json"]);
            input = Some(serde_json::to_vec(&body).map_err(|_| BAD)?);
        }
        let bytes = projects::command("glab", FsPath::new("/"), &args, input).await?;
        serde_json::from_slice(&bytes).map_err(|_| BAD)
    }
}
struct Broker {
    repo: Repo,
    executor: Arc<dyn GitLabExecutor>,
}
impl Broker {
    fn new(app: &App, id: &str) -> Result<Self> {
        Ok(Self {
            repo: Repo::gitlab(&app.home, id)?,
            executor: app.gitlab.clone(),
        })
    }
    async fn get(&self, endpoint: &str) -> Result<Value> {
        self.executor
            .api(&self.repo, Verb::Get, endpoint, Value::Null)
            .await
    }
    async fn list(&self, endpoint: &str) -> Result<Vec<Value>> {
        match self
            .executor
            .api(&self.repo, Verb::List, endpoint, Value::Null)
            .await?
        {
            Value::Array(rows) => Ok(rows),
            _ => Err(BAD),
        }
    }
    async fn post(&self, endpoint: &str, body: Value) -> Result<Value> {
        self.executor
            .api(&self.repo, Verb::Post, endpoint, body)
            .await
    }
    async fn head(&self) -> Result<String> {
        let v = self
            .get(&format!(
                "repository/branches/{}",
                encode(&self.repo.default_branch)
            ))
            .await?;
        Ok(sha(&v["commit"]["id"])?.to_owned())
    }
    async fn mr(&self, iid: u64) -> Result<Value> {
        let v = self.get(&format!("merge_requests/{iid}")).await?;
        if v["iid"] != iid {
            return Err(BAD);
        }
        Ok(v)
    }
    async fn tag_pipeline(&self, name: &str, commit: &str) -> Result<Value> {
        let path = format!(
            "pipelines?scope=tags&ref={}&sha={commit}&order_by=id&sort=desc&per_page=1",
            encode(name)
        );
        for attempt in 0..3 {
            if attempt != 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let v = self.get(&path).await?;
            if let Some(p) = v.as_array().ok_or(BAD)?.first() {
                if p["sha"] != commit || p["ref"] != name {
                    return Err(BAD);
                }
                return summary(p);
            }
        }
        Ok(Value::Null)
    }
}
fn sha(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| valid_sha(s)).ok_or(BAD)
}
fn number(id: u64) -> Result<()> {
    if id == 0 {
        Err(Error(400, "invalid_request"))
    } else {
        Ok(())
    }
}
fn summary(p: &Value) -> Result<Value> {
    Ok(json!({
        "id": p["id"].as_u64().ok_or(BAD)?,
        "sha": sha(&p["sha"])?,
        "status": p["status"].as_str().ok_or(BAD)?,
        "refName": p["ref"].as_str().unwrap_or_default(),
        "webUrl": p["web_url"].as_str().unwrap_or_default()
    }))
}
fn draft(m: &Value) -> Result<bool> {
    let modern = m["draft"].as_bool();
    let legacy = m["work_in_progress"].as_bool();
    Ok(modern.or(legacy).ok_or(BAD)? || legacy == Some(true))
}
fn mr_summary(repo: &str, m: &Value) -> Result<Value> {
    let p = if m["head_pipeline"].is_object() {
        &m["head_pipeline"]
    } else {
        &m["pipeline"]
    };
    let pipeline = if p.is_null() {
        Value::Null
    } else {
        summary(p)?
    };
    Ok(json!({
        "repo": repo,
        "iid": m["iid"].as_u64().ok_or(BAD)?,
        "title": m["title"].as_str().ok_or(BAD)?,
        "state": m["state"].as_str().ok_or(BAD)?,
        "draft": draft(m)?,
        "author": m["author"]["username"].as_str().unwrap_or_default(),
        "sourceBranch": m["source_branch"].as_str().ok_or(BAD)?,
        "targetBranch": m["target_branch"].as_str().ok_or(BAD)?,
        "headSha": sha(&m["sha"])?,
        "webUrl": m["web_url"].as_str().unwrap_or_default(),
        "updatedAt": m["updated_at"].as_str().unwrap_or_default(),
        "pipeline": pipeline
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    repo: String,
    state: Option<String>,
}
pub async fn mrs(State(app): State<App>, Query(q): Query<Filter>) -> Reply {
    let b = Broker::new(&app, &q.repo)?;
    let state = q.state.as_deref().unwrap_or("opened");
    if !matches!(state, "opened" | "merged" | "closed" | "all") {
        return Err(Error(400, "invalid_state"));
    }
    let rows = b
        .list(&format!("merge_requests?state={state}&per_page=100"))
        .await?;
    let result = rows
        .iter()
        .map(|m| mr_summary(&q.repo, m))
        .collect::<Result<Vec<_>>>()?;
    Ok(Json(json!({"ok":true,"mrs":result})))
}

pub async fn diff(State(app): State<App>, Path((repo, iid)): Path<(String, u64)>) -> Reply {
    number(iid)?;
    let b = Broker::new(&app, &repo)?;
    let before = b.mr(iid).await?;
    let head = sha(&before["sha"])?;
    let base = sha(&before["diff_refs"]["base_sha"])?;
    if before["diff_refs"]["head_sha"] != head {
        return Err(STALE);
    }
    let rows = b
        .list(&format!("merge_requests/{iid}/diffs?per_page=100"))
        .await?;
    let after = b.mr(iid).await?;
    if after["sha"] != head || after["diff_refs"] != before["diff_refs"] {
        return Err(STALE);
    }
    let mut truncated = rows.len() > 64
        || before["changes_count"]
            .as_str()
            .is_some_and(|s| s.parse::<usize>() != Ok(rows.len()));
    let mut files = Vec::new();
    for row in rows.iter().take(64) {
        let text = row["diff"].as_str().unwrap_or_default();
        let end = text.floor_char_boundary(text.len().min(64 * 1024));
        truncated |= end < text.len()
            || row["too_large"] == true
            || row["collapsed"] == true
            || row["diff"].is_null();
        files.push(json!({
            "oldPath": row["old_path"].as_str().ok_or(BAD)?,
            "newPath": row["new_path"].as_str().ok_or(BAD)?,
            "newFile": row["new_file"]==true, "deletedFile": row["deleted_file"]==true,
            "renamedFile": row["renamed_file"]==true, "diff": &text[..end]
        }));
    }
    Ok(Json(
        json!({"ok":true,"repo":repo,"iid":iid,"headSha":head,"baseSha":base,"truncated":truncated,"files":files}),
    ))
}

fn safe_ref(s: &str) -> bool {
    s.len() <= 192
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !s.contains("..")
        && s.split('/').all(|part| {
            projects::identifier(part)
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
        })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Push {
    repo: String,
    branch: String,
    #[serde(flatten)]
    signed: Signed,
}
fn push_broker(app: &App, repo: &str, branch: &str) -> Result<Broker> {
    let b = Broker::new(app, repo)?;
    if b.repo.default_branch != "dev" {
        return Err(REF);
    }
    if !safe_ref(branch) || matches!(branch, "dev" | "main" | "master" | "HEAD") {
        return Err(Error(400, "invalid_branch"));
    }
    Ok(b)
}

pub async fn preflight(app: &App, target: &str, sha: &str) -> Result<()> {
    let (repo, branch) = target
        .split_once(":branch:")
        .ok_or(Error(400, "invalid_target"))?;
    let b = push_broker(app, repo, branch)?;
    projects::prepare_push(&b.repo, branch, sha).await?;
    Ok(())
}

pub async fn push(State(app): State<App>, Json(p): Json<Push>) -> Reply {
    let b = push_broker(&app, &p.repo, &p.branch)?;
    let _guard = app
        .mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    app.devices.verify(
        &p.signed,
        "gitlab:push_mr",
        &format!("{}:branch:{}", p.repo, p.branch),
    )?;
    let head = &p.signed.expected_head_sha;
    let cwd = projects::prepare_push(&b.repo, &p.branch, head).await?;
    b.executor.push(&b.repo, &cwd, &p.branch, head).await?;
    app.inventory.invalidate(&p.repo).await;
    let rows = b
        .list(&format!(
            "merge_requests?state=opened&source_branch={}&target_branch=dev&per_page=100",
            encode(&p.branch)
        ))
        .await?;
    let same_repo = |m: &&Value| {
        m["source_project_id"].as_u64().is_some()
            && m["source_project_id"] == m["target_project_id"]
    };
    let mut current = rows.iter().filter(same_repo);
    let existing = current.next();
    if current.next().is_some() {
        return Err(Error(409, "mr_not_mergeable"));
    }
    let created;
    let mr = if let Some(row) = existing {
        row
    } else {
        created = b
            .post(
                "merge_requests",
                json!({"source_branch":p.branch,"target_branch":"dev","title":p.branch}),
            )
            .await?;
        &created
    };
    if mr["source_branch"] != p.branch
        || mr["target_branch"] != "dev"
        || mr["state"] != "opened"
        || !same_repo(&mr)
    {
        return Err(BAD);
    }
    if mr["sha"] != head.as_str() {
        return Err(STALE);
    }
    Ok(Json(
        json!({"ok":true,"repo":p.repo,"branch":p.branch,"headSha":head,"created":existing.is_none(),"mr":mr_summary(&p.repo,mr)?}),
    ))
}

fn suggest(tags: &[Value]) -> Option<String> {
    let (version, prefix) = tags
        .iter()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            let prefix = ["release-", "v", ""]
                .into_iter()
                .find(|p| name.starts_with(p))?;
            let mut parts = name[prefix.len()..].split('.');
            let version = (
                parts.next()?.parse::<u64>().ok()?,
                parts.next()?.parse::<u64>().ok()?,
                parts.next()?.parse::<u64>().ok()?,
            );
            parts.next().is_none().then_some((version, prefix))
        })
        .max_by_key(|(v, _)| *v)?;
    Some(format!(
        "{prefix}{}.{}.{}",
        version.0,
        version.1,
        version.2.checked_add(1)?
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    #[serde(flatten)]
    signed: Signed,
}
pub async fn merge(
    State(app): State<App>,
    Path((repo, iid)): Path<(String, u64)>,
    Json(req): Json<Action>,
) -> Reply {
    number(iid)?;
    let b = Broker::new(&app, &repo)?;
    if b.repo.default_branch != "dev" {
        return Err(REF);
    }
    let _guard = app
        .mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    app.devices
        .verify(&req.signed, "gitlab:merge_mr", &format!("{repo}!{iid}"))?;
    let head = req.signed.expected_head_sha.as_str();
    let mr = b.mr(iid).await?;
    if mr["target_branch"] != b.repo.default_branch {
        return Err(REF);
    }
    if mr["state"] != "opened" || draft(&mr)? || mr["has_conflicts"] == true {
        return Err(Error(409, "mr_not_mergeable"));
    }
    if mr["sha"] != head {
        return Err(STALE);
    }
    let pipeline = &mr["head_pipeline"];
    if !pipeline.is_object() {
        return Err(Error(409, "pipeline_not_green"));
    }
    if pipeline["sha"] != head {
        return Err(STALE);
    }
    if pipeline["status"] != "success" {
        return Err(Error(409, "pipeline_not_green"));
    }
    let merged = b
        .executor
        .api(
            &b.repo,
            Verb::Put,
            &format!("merge_requests/{iid}/merge"),
            json!({"sha":head}),
        )
        .await?;
    app.inventory.invalidate(&repo).await;
    if merged["state"] != "merged" || merged["target_branch"] != "dev" || merged["iid"] != iid {
        return Err(Error(409, "operation_pending"));
    }
    let dev = b.head().await?;
    let suggested = b
        .list("repository/tags?per_page=100")
        .await
        .ok()
        .and_then(|tags| suggest(&tags));
    Ok(Json(
        json!({"ok":true,"merged":true,"devHeadSha":dev,"mergeCommitSha":merged["merge_commit_sha"],"suggestedNextTag":suggested}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tag {
    repo: String,
    tag_name: String,
    #[serde(rename = "ref")]
    ref_name: String,
    #[serde(flatten)]
    signed: Signed,
}
pub async fn tag(State(app): State<App>, Json(t): Json<Tag>) -> Reply {
    let b = Broker::new(&app, &t.repo)?;
    if !safe_ref(&t.tag_name) || t.tag_name.contains('/') || t.tag_name.len() > 64 {
        return Err(Error(400, "invalid_tag"));
    }
    if t.ref_name != b.repo.default_branch {
        return Err(REF);
    }
    let _guard = app
        .mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    app.devices.verify(
        &t.signed,
        "gitlab:create_tag",
        &format!("{}:{}", t.repo, t.tag_name),
    )?;
    let head = &t.signed.expected_head_sha;
    if b.head().await? != *head {
        return Err(STALE);
    }
    let created = b
        .post("repository/tags", json!({"tag_name":t.tag_name,"ref":head}))
        .await?;
    app.inventory.invalidate(&t.repo).await;
    if created["name"] != t.tag_name || created["commit"]["id"] != head.as_str() {
        return Err(BAD);
    }
    // CI may be asynchronous. A missing pipeline must never turn a successful tag into a retry.
    let pipeline = b
        .tag_pipeline(&t.tag_name, head)
        .await
        .unwrap_or(Value::Null);
    Ok(Json(
        json!({"ok":true,"repo":t.repo,"tagName":t.tag_name,"refName":t.ref_name,"commitSha":head,"pipeline":pipeline}),
    ))
}
fn playable(v: &Value) -> bool {
    v["status"] == "manual"
        && v["playable"] != false
        && v["archived"] != true
        && v["erased_at"].is_null()
}
pub async fn pipeline(State(app): State<App>, Path((repo, id)): Path<(String, u64)>) -> Reply {
    number(id)?;
    let b = Broker::new(&app, &repo)?;
    let raw = b.get(&format!("pipelines/{id}")).await?;
    if raw["id"] != id {
        return Err(BAD);
    }
    let mut result = summary(&raw)?;
    let mut jobs = Vec::new();
    for j in b
        .list(&format!(
            "pipelines/{id}/jobs?include_retried=true&per_page=100"
        ))
        .await?
    {
        jobs.push(json!({
            "id": j["id"].as_u64().ok_or(BAD)?,
            "name": j["name"].as_str().ok_or(BAD)?,
            "stage": j["stage"].as_str().ok_or(BAD)?,
            "status": j["status"].as_str().ok_or(BAD)?,
            "manual": j["when"]=="manual" || j["status"]=="manual",
            "playable": playable(&j), "webUrl": j["web_url"].as_str().unwrap_or_default()
        }));
    }
    result["ok"] = json!(true);
    result["repo"] = json!(repo);
    result["jobs"] = Value::Array(jobs);
    Ok(Json(result))
}
pub async fn play(
    State(app): State<App>,
    Path((repo, id)): Path<(String, u64)>,
    Json(req): Json<Action>,
) -> Reply {
    number(id)?;
    let b = Broker::new(&app, &repo)?;
    let _guard = app
        .mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    app.devices
        .verify(&req.signed, "gitlab:play_job", &format!("{repo}#{id}"))?;
    let j = b.get(&format!("jobs/{id}")).await?;
    if j["id"] != id {
        return Err(BAD);
    }
    let head = req.signed.expected_head_sha.as_str();
    if j["commit"]["id"] != head {
        return Err(STALE);
    }
    if !playable(&j) {
        return Err(Error(409, "job_not_playable"));
    }
    let job = b.post(&format!("jobs/{id}/play"), Value::Null).await?;
    if job["commit"]["id"] != head || job["id"] != id {
        return Err(BAD);
    }
    Ok(Json(json!({
        "ok": true, "repo": repo, "jobId": id,
        "name": job["name"].as_str().ok_or(BAD)?,
        "status": job["status"].as_str().ok_or(BAD)?,
        "commitSha": head, "webUrl": job["web_url"].as_str().unwrap_or_default()
    })))
}
