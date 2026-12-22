use crate::{App, Error, Reply, Result};
use axum::{Json, extract::State};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const CONFIG: Error = Error(500, "registry_error");
const GIT: Error = Error(502, "git_error");
#[derive(Serialize, Debug)]
pub struct Repo {
    pub id: String,
    pub path: PathBuf,
    pub forge: String,
    #[serde(rename = "defaultBranch")]
    pub default_branch: String,
    #[serde(skip)]
    pub remote: String,
    #[serde(skip)]
    personal: bool,
}
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub branch: Option<String>,
    pub path: PathBuf,
    pub head_sha: String,
    pub dirty: bool,
}

pub fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn registry(home: &Path) -> Result<Vec<Repo>> {
    let mut ids = HashSet::new();
    let mut result = Vec::new();
    for (personal, name) in [
        (false, ".config/agents/work-repos.yaml"),
        (true, ".config/tern-companion/personal.yaml"),
    ] {
        let data = match fs::read_to_string(home.join(name)) {
            Ok(s) => s,
            Err(e) if personal && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(CONFIG),
        };
        let docs = yaml_rust::YamlLoader::load_from_str(&data).map_err(|_| CONFIG)?;
        if docs.len() != 1 || docs[0]["version"].as_i64() != Some(1) {
            return Err(CONFIG);
        }
        for row in docs[0]["repos"].as_vec().ok_or(CONFIG)? {
            let r = Repo {
                id: row["id"].as_str().ok_or(CONFIG)?.into(),
                path: row["path"].as_str().ok_or(CONFIG)?.into(),
                forge: row["forge"].as_str().ok_or(CONFIG)?.into(),
                default_branch: row["default_branch"].as_str().ok_or(CONFIG)?.into(),
                remote: row["remote"].as_str().unwrap_or_default().into(),
                personal,
            };
            if !identifier(&r.id)
                || !ids.insert(r.id.clone())
                || !r.path.is_absolute()
                || r.default_branch.is_empty()
            {
                return Err(CONFIG);
            }
            if personal
                && (r.path.parent() != Some(home.join("dev/qol/workflow").as_path())
                    || r.path.is_symlink())
            {
                return Err(CONFIG);
            }
            result.push(r);
        }
    }
    Ok(result)
}

/// Best-effort repository catalog for prompt enhancement context.
pub fn list_repos(home: &Path) -> Vec<Repo> {
    registry(home).unwrap_or_default()
}

impl Repo {
    pub fn gitlab(home: &Path, id: &str) -> Result<Self> {
        let repo = registry(home)?
            .into_iter()
            .find(|r| !r.personal && r.id == id && r.forge == "gitlab")
            .ok_or(Error(403, "repo_not_allowlisted"))?;
        repo.coordinates()?;
        Ok(repo)
    }
    pub fn coordinates(&self) -> Result<(&str, &str)> {
        let url = self.remote.strip_suffix(".git").unwrap_or(&self.remote);
        let (host, path) = url
            .strip_prefix("https://")
            .and_then(|u| u.split_once('/'))
            .or_else(|| url.strip_prefix("git@").and_then(|u| u.split_once(':')))
            .ok_or(CONFIG)?;
        if !identifier(host)
            || host.starts_with('-')
            || !path.contains('/')
            || !path.split('/').all(identifier)
        {
            return Err(CONFIG);
        }
        Ok((host, path))
    }
}

// A child cannot inherit the pairing or API capability. Bound time and captured stdout;
// never send git/glab stderr (which may contain secrets) to the phone.
pub async fn command(
    bin: &str,
    cwd: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    let failure = || {
        if bin == "glab" {
            Error(502, "gitlab_error")
        } else {
            GIT
        }
    };
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd)
        .args(args)
        .kill_on_drop(true)
        .env_remove("TERN_COMPANION_TOKEN")
        .env_remove("TERN_PAIRING_TOKEN")
        .env_remove("TERN_COMPANION_PAIRING_CODE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GLAB_PROMPT_DISABLED", "1")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(k);
    }
    let task = async {
        let mut child = cmd.spawn().map_err(|_| failure())?;
        if let Some(data) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&data)
                .await
                .map_err(|_| failure())?;
        }
        let mut out = Vec::new();
        const LIMIT: u64 = 32 * 1024 * 1024;
        child
            .stdout
            .take()
            .unwrap()
            .take(LIMIT + 1)
            .read_to_end(&mut out)
            .await
            .map_err(|_| failure())?;
        if out.len() as u64 > LIMIT || !child.wait().await.map_err(|_| failure())?.success() {
            return Err(failure());
        }
        Ok(out)
    };
    tokio::time::timeout(Duration::from_secs(if bin == "wt" { 10 } else { 45 }), task)
        .await
        .map_err(|_| Error(504, "upstream_timeout"))?
}

fn parse_wt(bytes: &[u8]) -> Option<Vec<Worktree>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let mut result = Vec::new();
    for item in value["items"].as_array()? {
        let Some(w) = item.get("worktree") else {
            continue;
        };
        let fields = [
            "staged",
            "modified",
            "untracked",
            "renamed",
            "deleted",
            "conflicted",
        ];
        let mut dirty = false;
        for f in fields {
            dirty |= w["changes"][f].as_bool()?;
        }
        result.push(Worktree {
            path: w["path"].as_str()?.into(),
            branch: item["branch"].as_str().map(str::to_owned),
            head_sha: item["head"]["sha"].as_str()?.into(),
            dirty,
        });
    }
    (!result.is_empty()).then_some(result)
}

fn parse_git(bytes: &[u8]) -> Result<Vec<Worktree>> {
    let mut result = Vec::new();
    for block in std::str::from_utf8(bytes)
        .map_err(|_| GIT)?
        .split("\0\0")
        .filter(|b| !b.is_empty())
    {
        let field = |key: &str| block.split('\0').find_map(|s| s.strip_prefix(key));
        if field("bare").is_some() || field("prunable").is_some() {
            continue;
        }
        result.push(Worktree {
            path: field("worktree ").ok_or(GIT)?.into(),
            branch: field("branch refs/heads/").map(str::to_owned),
            head_sha: field("HEAD ").ok_or(GIT)?.into(),
            dirty: true,
        });
    }
    Ok(result)
}

async fn dirty(path: &Path) -> Result<bool> {
    Ok(!command(
        "git",
        path,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        None,
    )
    .await?
    .is_empty())
}
async fn git_trees(repo: &Repo) -> Result<Vec<Worktree>> {
    if !repo.path.join(".git").exists() {
        return Err(GIT);
    }
    parse_git(
        &command(
            "git",
            &repo.path,
            &["worktree", "list", "--porcelain", "-z"],
            None,
        )
        .await?,
    )
}
async fn inventory(repo: &Repo) -> Result<Vec<Worktree>> {
    if !repo.path.join(".git").exists() {
        return Err(GIT);
    }
    if let Ok(bytes) = command("wt", &repo.path, &["list", "--format=json"], None).await
        && let Some(trees) = parse_wt(&bytes)
    {
        return Ok(trees);
    }
    let mut trees = git_trees(repo).await?;
    for t in &mut trees {
        t.dirty = dirty(&t.path).await?;
    }
    Ok(trees)
}

struct Snapshot {
    path: PathBuf,
    at: Instant,
    fetched_at: u64,
    trees: Result<Vec<Worktree>>,
}

type Slot = Arc<tokio::sync::Mutex<Option<Snapshot>>>;

#[derive(Default)]
pub struct Inventory(tokio::sync::Mutex<HashMap<String, Slot>>);

impl Inventory {
    pub async fn invalidate(&self, id: &str) {
        // Detach any scan already in flight: it cannot repopulate the new slot.
        self.0.lock().await.remove(id);
    }

    async fn project(&self, repo: &Repo) -> (Value, u64) {
        let slot = self
            .0
            .lock()
            .await
            .entry(repo.id.clone())
            .or_default()
            .clone();
        let mut cached = slot.lock().await;
        if cached
            .as_ref()
            .is_none_or(|s| s.path != repo.path || s.at.elapsed() >= Duration::from_secs(4))
        {
            let trees = inventory(repo).await;
            *cached = Some(Snapshot {
                path: repo.path.clone(),
                at: Instant::now(),
                fetched_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                trees,
            });
        }
        let snapshot = cached.as_ref().unwrap();
        let mut item = json!(repo);
        match &snapshot.trees {
            Ok(trees) => item["worktrees"] = json!(trees),
            Err(e) => {
                item["worktrees"] = json!([]);
                item["inventoryError"] = json!(e.1);
            }
        }
        (item, snapshot.fetched_at)
    }
}

pub async fn list(State(app): State<App>) -> Reply {
    let mut projects = Vec::new();
    for r in registry(&app.home)? {
        projects.push(app.inventory.project(&r).await.0);
    }
    Ok(Json(json!({"ok":true,"projects":projects})))
}

pub async fn one(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Reply {
    let repo = registry(&app.home)?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or(Error(404, "not_found"))?;
    let (project, fetched_at) = app.inventory.project(&repo).await;
    Ok(Json(
        json!({"ok":true,"project":project,"fetchedAt":fetched_at}),
    ))
}

pub async fn prepare_push(repo: &Repo, branch: &str, sha: &str) -> Result<PathBuf> {
    let trees = git_trees(repo).await?;
    let mut found = trees.iter().filter(|t| t.branch.as_deref() == Some(branch));
    let tree = found.next().ok_or(Error(404, "worktree_not_found"))?;
    if found.next().is_some() {
        return Err(Error(409, "ambiguous_worktree"));
    }
    if tree.head_sha != sha {
        return Err(Error(409, "stale_head_sha"));
    }
    if dirty(&tree.path).await? {
        return Err(Error(409, "dirty_worktree"));
    }
    let urls = command(
        "git",
        &tree.path,
        &["remote", "get-url", "--push", "--all", "origin"],
        None,
    )
    .await?;
    if std::str::from_utf8(&urls).map_err(|_| GIT)?.trim_end() != repo.remote {
        return Err(Error(409, "remote_mismatch"));
    }
    Ok(tree.path.clone())
}

pub async fn push_branch(repo: &Repo, cwd: &Path, branch: &str, sha: &str) -> Result<()> {
    // Pin the reviewed object instead of resolving HEAD again during push.
    let refspec = format!("{sha}:refs/heads/{branch}");
    command(
        "git",
        cwd,
        &[
            "push",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            &repo.remote,
            &refspec,
        ],
        None,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn porcelain_keeps_spaces_detached_and_skips_prunable() {
        let w=parse_git(b"worktree /a b\0HEAD 123\0branch refs/heads/a\0\0worktree /b\0HEAD 456\0detached\0\0worktree /gone\0HEAD 789\0prunable missing\0\0").unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].path, Path::new("/a b"));
        assert_eq!(w[0].branch.as_deref(), Some("a"));
        assert!(w[1].branch.is_none());
    }
    #[test]
    fn wt_schema_two_never_assumes_clean_on_unknown_schema() {
        let w=parse_wt(br#"{"items":[{"branch":"dev","head":{"sha":"abc"},"worktree":{"path":"/repo","changes":{"staged":false,"untracked":true,"modified":false,"renamed":false,"deleted":false,"conflicted":false}}}]}"#).unwrap();
        assert!(w[0].dirty);
        assert!(parse_wt(br#"{"items":[{}]}"#).is_none());
    }
}
