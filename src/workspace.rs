//! Zero-YAML dynamic workspace target discovery (`GET /v1/workspace/targets`)
//! and Telegram chat-to-directory affinity (`POST /v1/workspace/affinity`).
//!
//! Never weakens or modifies `projects.rs` / `work-repos.yaml` GitLab release-gate allowlists.
use crate::{App, Error, Reply, Result, voice_profile};
use axum::{Json, extract::State};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

const AFFINITY_REL: &str = ".local/state/tern-companion/chat_affinity.json";
const FISH_HISTORY_REL: &str = ".local/share/fish/fish_history";
const MAX_QUICK_DIRS: usize = 32;
const MAX_AFFINITY_ENTRIES: usize = 512;
const TERN_INSPECT_TIMEOUT: Duration = Duration::from_secs(2);
const TERN_INSPECT_MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTab {
    pub tab_id: String,
    pub pane_id: String,
    pub cwd: String,
    pub title: String,
    pub working: bool,
    pub is_agent: bool,
    pub agent_kind: Option<String>,
    pub split_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickDir {
    pub path: String,
    pub label: String,
    pub kind: String,
    pub mru_score: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceTargets {
    pub ok: bool,
    pub open_tabs: Vec<OpenTab>,
    pub quick_dirs: Vec<QuickDir>,
    pub chat_affinity: BTreeMap<String, String>,
}

fn deserialize_string_or_i64<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Value::deserialize(deserializer)?;
    match v {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(serde::de::Error::custom("expected string or integer")),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAffinityRequest {
    #[serde(alias = "tgChatId", deserialize_with = "deserialize_string_or_i64")]
    pub tg_chat_id: String,
    pub cwd: String,
}

#[derive(Default)]
pub struct AffinityStore {
    lock: Mutex<()>,
}

impl AffinityStore {
    pub fn load(&self, home: &Path) -> BTreeMap<String, String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        read_affinity_file(&home.join(AFFINITY_REL))
    }

    pub fn set(&self, home: &Path, tg_chat_id: &str, cwd: &str) -> Result<(String, String)> {
        let chat_id = tg_chat_id.trim();
        if chat_id.is_empty()
            || chat_id.len() > 128
            || chat_id.chars().any(char::is_control)
        {
            return Err(Error(400, "invalid_request"));
        }
        let raw_cwd = cwd.trim();
        if raw_cwd.is_empty()
            || raw_cwd.len() > 1024
            || raw_cwd.chars().any(char::is_control)
        {
            return Err(Error(400, "invalid_request"));
        }
        let expanded = expand_tilde(home, raw_cwd);
        if !expanded.is_absolute() {
            return Err(Error(400, "invalid_request"));
        }
        let cwd_str = expanded.to_string_lossy().into_owned();

        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = home.join(AFFINITY_REL);
        let mut map = read_affinity_file(&path);
        if !map.contains_key(chat_id) && map.len() >= MAX_AFFINITY_ENTRIES
            && let Some(first_key) = map.keys().next().cloned()
        {
            map.remove(&first_key);
        }
        map.insert(chat_id.to_owned(), cwd_str.clone());
        let data = serde_json::to_vec_pretty(&map).map_err(|_| Error(500, "workspace_store_error"))?;
        write_private_atomic(&path, &data)?;
        Ok((chat_id.to_owned(), cwd_str))
    }
}

fn read_affinity_file(path: &Path) -> BTreeMap<String, String> {
    let Ok(meta) = path.symlink_metadata() else {
        return BTreeMap::new();
    };
    if !meta.is_file() {
        return BTreeMap::new();
    }
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_private_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or(Error(500, "workspace_store_error"))?;
    fs::create_dir_all(parent).map_err(|_| Error(500, "workspace_store_error"))?;
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    let mut tmp =
        tempfile::NamedTempFile::new_in(parent).map_err(|_| Error(500, "workspace_store_error"))?;
    tmp.write_all(data)
        .map_err(|_| Error(500, "workspace_store_error"))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| Error(500, "workspace_store_error"))?;
    tmp.persist(path)
        .map_err(|_| Error(500, "workspace_store_error"))?;
    Ok(())
}

fn expand_tilde(home: &Path, raw: &str) -> PathBuf {
    if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn value_id_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn detect_agent_kind(block: &Value, pane: Option<&Value>) -> (bool, Option<String>) {
    // 1. Prefer explicit `agent_kind` emitted by tern-daemon (Track 4A).
    for src in [pane, Some(block)].into_iter().flatten() {
        if let Some(kind) = src
            .get("agent_kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (true, Some(kind.to_owned()));
        }
    }

    // 2. OMP session file is authoritative when present.
    if pane
        .and_then(|p| p.get("omp_session_file"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return (true, Some("omp".to_owned()));
    }

    // 3. Fallback: inspect program / args / command tokens.
    let mut tokens = Vec::new();
    for src in [pane, Some(block)].into_iter().flatten() {
        if let Some(p) = src.get("program").and_then(Value::as_str) {
            tokens.push(p.to_lowercase());
        }
        if let Some(c) = src.get("command").and_then(Value::as_str) {
            tokens.push(c.to_lowercase());
        }
        if let Some(arr) = src.get("args").and_then(Value::as_array) {
            for a in arr.iter().filter_map(Value::as_str) {
                tokens.push(a.to_lowercase());
            }
        }
    }
    let joined = tokens.join(" ");
    if joined.contains("tern-acpchat")
        || tokens
            .iter()
            .any(|t| t == "agy" || t.ends_with("/agy") || t == "acp")
    {
        return (true, Some("agy".to_owned()));
    }
    if tokens
        .iter()
        .any(|t| t == "omp" || t.ends_with("/omp"))
    {
        return (true, Some("omp".to_owned()));
    }

    let explicit_flag = pane
        .and_then(|p| p.get("is_agent"))
        .and_then(Value::as_bool)
        .or_else(|| block.get("is_agent").and_then(Value::as_bool))
        .unwrap_or(false);
    (explicit_flag, None)
}

/// Parses `tern inspect --json` stdout into normalized `OpenTab` entries.
pub fn parse_tern_inspect(bytes: &[u8]) -> Vec<OpenTab> {
    let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    let mut pane_map: HashMap<String, &Value> = HashMap::new();
    if let Some(panes) = doc.get("panes").and_then(Value::as_array) {
        for p in panes {
            if let Some(id) = p.get("pane").and_then(value_id_string) {
                pane_map.insert(id, p);
            }
        }
    }

    let mut out = Vec::new();
    let Some(sessions) = doc.get("sessions").and_then(Value::as_array) else {
        return out;
    };
    for session in sessions {
        let Some(tabs) = session.get("tabs").and_then(Value::as_array) else {
            continue;
        };
        for tab in tabs {
            let tab_id = tab
                .get("id")
                .and_then(value_id_string)
                .unwrap_or_default();
            let Some(blocks) = tab.get("blocks").and_then(Value::as_array) else {
                continue;
            };
            let live_blocks: Vec<&Value> = blocks
                .iter()
                .filter(|b| b.get("exited").is_none_or(Value::is_null))
                .collect();
            let tab_split_count = tab
                .get("split_count")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or_else(|| live_blocks.len().max(1));

            for block in live_blocks {
                let Some(pane_id) = block.get("id").and_then(value_id_string) else {
                    continue;
                };
                let pane = pane_map.get(&pane_id).copied();
                let working = pane
                    .and_then(|p| p.get("working"))
                    .and_then(Value::as_bool)
                    .or_else(|| block.get("working").and_then(Value::as_bool))
                    .unwrap_or(false);
                let cwd = pane
                    .and_then(|p| p.get("cwd"))
                    .and_then(Value::as_str)
                    .or_else(|| block.get("cwd").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned();
                let title = pane
                    .and_then(|p| p.get("title"))
                    .and_then(Value::as_str)
                    .or_else(|| block.get("title").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned();
                let split_count = pane
                    .and_then(|p| p.get("split_count"))
                    .and_then(Value::as_u64)
                    .or_else(|| block.get("split_count").and_then(Value::as_u64))
                    .map(|n| n as usize)
                    .unwrap_or(tab_split_count);
                let (is_agent, agent_kind) = detect_agent_kind(block, pane);

                out.push(OpenTab {
                    tab_id: tab_id.clone(),
                    pane_id,
                    cwd,
                    title,
                    working,
                    is_agent,
                    agent_kind,
                    split_count,
                });
            }
        }
    }
    out
}

fn resolve_tern_binary(home: &Path) -> PathBuf {
    if let Some(explicit) = env::var_os("TERN_BIN")
        && !explicit.is_empty()
    {
        return PathBuf::from(explicit);
    }
    let fork_bin = home.join(".local/opt/tern-fork/tern");
    if fork_bin.is_file() {
        return fork_bin;
    }
    PathBuf::from("tern")
}

pub async fn inspect_open_tabs(home: &Path) -> Vec<OpenTab> {
    let bin = resolve_tern_binary(home);
    let mut cmd = Command::new(&bin);
    cmd.args(["inspect", "--json"])
        .kill_on_drop(true)
        .env_remove("TERN_COMPANION_TOKEN")
        .env_remove("TERN_PAIRING_TOKEN")
        .env_remove("TERN_COMPANION_PAIRING_CODE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let task = async {
        let mut child = cmd.spawn().ok()?;
        let mut out = Vec::new();
        let stdout = child.stdout.take()?;
        stdout
            .take(TERN_INSPECT_MAX_BYTES + 1)
            .read_to_end(&mut out)
            .await
            .ok()?;
        if out.len() as u64 > TERN_INSPECT_MAX_BYTES {
            return None;
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        Some(parse_tern_inspect(&out))
    };

    tokio::time::timeout(TERN_INSPECT_TIMEOUT, task)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn contains_forbidden_shell_syntax(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '$' | '(' | ')' | '`' | ';' | '|' | '&' | '*' | '?' | '>' | '<' | '\\' | '\0' | '\n' | '\r'
        )
    })
}

fn has_blocked_path_component(home: &Path, path: &Path) -> bool {
    let s = path.to_string_lossy();
    let canon_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let in_tmp_outside_home =
        (s == "/tmp" || s.starts_with("/tmp/")) && !path.starts_with(home) && !path.starts_with(&canon_home);
    if in_tmp_outside_home
        || s.starts_with("/proc")
        || s.starts_with("/sys")
        || s.starts_with("/dev")
    {
        return true;
    }
    path.components().any(|comp| match comp {
        Component::ParentDir => true,
        Component::Normal(name) => matches!(
            name.to_str(),
            Some(".worktrees" | ".git" | ".ssh" | ".gnupg" | ".aws" | "tdata")
        ),
        _ => false,
    })
}

/// Strictly parses a single Fish history `- cmd:` value for literal `cd <path>`.
/// Rejects any shell metacharacters, globs, pipes, command substitutions, or `.worktrees/`.
pub fn parse_fish_cd_cmd(home: &Path, raw_cmd: &str) -> Option<PathBuf> {
    let cmd = raw_cmd.trim();
    if contains_forbidden_shell_syntax(cmd) || cmd.contains(".worktrees/") || cmd.ends_with(".worktrees") {
        return None;
    }
    let rest = cmd
        .strip_prefix("cd ")
        .or_else(|| cmd.strip_prefix("cd\t"))?
        .trim();
    if rest.is_empty() {
        return None;
    }
    let arg = if let Some(inner) = rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains('\'') {
            return None;
        }
        inner
    } else if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.contains('"') {
            return None;
        }
        inner
    } else {
        if rest.chars().any(char::is_whitespace) {
            return None;
        }
        rest
    };

    if arg.is_empty()
        || arg == "~"
        || arg == "."
        || arg == ".."
        || arg.starts_with('-')
    {
        return None;
    }

    let candidate = if let Some(rel) = arg.strip_prefix("~/") {
        home.join(rel)
    } else if arg.starts_with('/') {
        PathBuf::from(arg)
    } else {
        home.join(arg)
    };

    if has_blocked_path_component(home, &candidate) {
        return None;
    }
    if !candidate.is_dir() {
        return None;
    }
    let canonical = fs::canonicalize(&candidate).ok()?;
    if has_blocked_path_component(home, &canonical) {
        return None;
    }
    Some(canonical)
}

#[derive(Clone, Debug)]
pub struct MruStat {
    pub last_when: u64,
    pub last_order: usize,
    pub hits: u32,
}

/// Parses `~/.local/share/fish/fish_history` into verified canonical `cd` directories with MRU stats.
pub fn parse_fish_history_dirs(home: &Path, raw_history: &str) -> HashMap<PathBuf, MruStat> {
    let canon_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut entries: Vec<(String, u64, usize)> = Vec::new();
    let mut cur_cmd: Option<String> = None;
    let mut cur_when: u64 = 0;

    for line in raw_history.lines() {
        if let Some(cmd) = line.strip_prefix("- cmd: ") {
            if let Some(prev) = cur_cmd.take() {
                let order = entries.len();
                entries.push((prev, cur_when, order));
            }
            cur_cmd = Some(cmd.to_owned());
            cur_when = 0;
        } else if let Some(when_str) = line.trim_start().strip_prefix("when:")
            && cur_cmd.is_some()
        {
            cur_when = when_str.trim().parse::<u64>().unwrap_or(0);
        }
    }
    if let Some(prev) = cur_cmd.take() {
        let order = entries.len();
        entries.push((prev, cur_when, order));
    }

    let mut stats: HashMap<PathBuf, MruStat> = HashMap::new();
    for (cmd, when, order) in entries {
        let Some(dir) = parse_fish_cd_cmd(home, &cmd) else {
            continue;
        };
        if dir == canon_home {
            continue;
        }
        stats
            .entry(dir)
            .and_modify(|s| {
                if when >= s.last_when {
                    s.last_when = when;
                }
                if order >= s.last_order {
                    s.last_order = order;
                }
                s.hits = s.hits.saturating_add(1);
            })
            .or_insert(MruStat {
                last_when: when,
                last_order: order,
                hits: 1,
            });
    }
    stats
}

fn dir_label(home: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(home) {
        let rel_str = rel.to_string_lossy();
        if !rel_str.is_empty() && rel_str.chars().count() <= 32 {
            return format!("~/{rel_str}");
        }
    }
    path.file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

pub fn build_quick_dirs(home: &Path) -> Vec<QuickDir> {
    let canon_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut out = vec![QuickDir {
        path: home.display().to_string(),
        label: "~".to_owned(),
        kind: "home".to_owned(),
        mru_score: 100,
    }];

    let fish_stats = fs::read_to_string(home.join(FISH_HISTORY_REL))
        .map(|raw| parse_fish_history_dirs(home, &raw))
        .unwrap_or_default();

    // Rank Fish MRU paths by recency (when, then order, then frequency).
    let mut fish_ranked: Vec<(PathBuf, MruStat)> = fish_stats.into_iter().collect();
    fish_ranked.sort_by(|a, b| {
        b.1.last_when
            .cmp(&a.1.last_when)
            .then_with(|| b.1.last_order.cmp(&a.1.last_order))
            .then_with(|| b.1.hits.cmp(&a.1.hits))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut merged: HashMap<PathBuf, QuickDir> = HashMap::new();
    let total_fish = fish_ranked.len();
    for (rank, (path, stat)) in fish_ranked.into_iter().enumerate() {
        let recency_band = if total_fish <= 1 {
            90
        } else {
            let decay = ((rank * 40) / total_fish.saturating_sub(1).max(1)).min(40) as u32;
            90u32.saturating_sub(decay)
        };
        let freq_bonus = stat.hits.saturating_sub(1).min(5);
        let score = (recency_band + freq_bonus).min(95);
        merged.insert(
            path.clone(),
            QuickDir {
                label: dir_label(&canon_home, &path),
                path: path.display().to_string(),
                kind: "mru".to_owned(),
                mru_score: score,
            },
        );
    }

    // Merge discovered repos from voice_profile::discover_catalog (excluding .worktrees/*).
    let catalog = voice_profile::discover_catalog(home);
    for repo in catalog.repos {
        let raw_path = PathBuf::from(&repo.path);
        if has_blocked_path_component(home, &raw_path) || !raw_path.is_dir() {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&raw_path) else {
            continue;
        };
        if canon == canon_home || has_blocked_path_component(home, &canon) {
            continue;
        }
        let kind = if repo.source == "work" {
            "work".to_owned()
        } else {
            "repo".to_owned()
        };
        let default_score = if repo.source == "work" { 40 } else { 25 };
        merged
            .entry(canon.clone())
            .and_modify(|existing| {
                existing.label = repo.id.clone();
                existing.kind = kind.clone();
                existing.mru_score = existing.mru_score.max(default_score);
            })
            .or_insert(QuickDir {
                path: canon.display().to_string(),
                label: repo.id,
                kind,
                mru_score: default_score,
            });
    }

    let mut rest: Vec<QuickDir> = merged.into_values().collect();
    rest.sort_by(|a, b| {
        b.mru_score
            .cmp(&a.mru_score)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.path.cmp(&b.path))
    });
    rest.truncate(MAX_QUICK_DIRS.saturating_sub(1));
    out.extend(rest);
    out
}

// --- HTTP Handlers ---

pub async fn targets(State(app): State<App>) -> Reply {
    let open_tabs = inspect_open_tabs(&app.home).await;
    let home = app.home.clone();
    let quick_dirs = tokio::task::spawn_blocking(move || build_quick_dirs(&home))
        .await
        .unwrap_or_else(|_| {
            vec![QuickDir {
                path: app.home.display().to_string(),
                label: "~".to_owned(),
                kind: "home".to_owned(),
                mru_score: 100,
            }]
        });
    let chat_affinity = app.affinity.load(&app.home);
    let payload = WorkspaceTargets {
        ok: true,
        open_tabs,
        quick_dirs,
        chat_affinity,
    };
    let val = serde_json::to_value(payload).map_err(|_| Error(500, "internal_error"))?;
    Ok(Json(val))
}

pub async fn set_affinity(
    State(app): State<App>,
    Json(req): Json<SetAffinityRequest>,
) -> Reply {
    let (tg_chat_id, cwd) = app.affinity.set(&app.home, &req.tg_chat_id, &req.cwd)?;
    Ok(Json(json!({
        "ok": true,
        "tg_chat_id": tg_chat_id,
        "cwd": cwd,
    })))
}
