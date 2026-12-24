//! Ephemeral 60-second spatial temporal ring buffer.
//! Pure RAM-only, deduplicated, bounded to 16 MiB, zero disk writes, with a
//! fail-closed privacy filter for credentials and sensitive windows.
use crate::{App, Error, Reply, Result};
use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const TTL: Duration = Duration::from_secs(60);
pub const TTL_SECS: u64 = 60;
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 200;
const ENTRY_OVERHEAD_BYTES: usize = 128;

const SENSITIVE_SUBSTRINGS: &[&str] = &[
    ".env",
    "password",
    "bitwarden",
    "1password",
    "keepass",
    "gpg",
    "ssh-add",
    "flag_secure",
    "banking",
    "secret",
    "token=",
    "bearer ",
    "bearer\t",
    "-----begin private key",
    "-----begin openssh private key",
    "-----begin rsa private key",
    "-----begin ec private key",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    Left,
    Center,
    Right,
    Phone,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PushRequest {
    pub slot: Slot,
    pub source: String,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub vanished: bool,
    #[serde(default)]
    pub epoch: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RingEntryView {
    pub id: String,
    pub slot: Slot,
    pub source: String,
    pub title: String,
    pub text: String,
    pub age_sec: u64,
    pub vanished: bool,
    pub epoch: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecentQuery {
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryRequest {
    pub query: String,
    #[serde(default)]
    pub slot: Option<Slot>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    SkippedPrivacy,
    Stored { id: String, count: usize },
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    slot: Slot,
    source: String,
    title: String,
    text: String,
    vanished: bool,
    epoch: Option<u64>,
    created_at: Instant,
    approx_bytes: usize,
}

impl Entry {
    fn view(&self, now: Instant) -> RingEntryView {
        RingEntryView {
            id: self.id.clone(),
            slot: self.slot,
            source: self.source.clone(),
            title: self.title.clone(),
            text: self.text.clone(),
            age_sec: now.saturating_duration_since(self.created_at).as_secs(),
            vanished: self.vanished,
            epoch: self.epoch,
        }
    }
}

#[derive(Default)]
struct RingState {
    entries: VecDeque<Entry>,
    total_bytes: usize,
}

impl RingState {
    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.entries.front() {
            if now.saturating_duration_since(front.created_at) >= TTL {
                if let Some(old) = self.entries.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
                }
            } else {
                break;
            }
        }
        // Also defend against non-monotonic order if entries were refreshed.
        let mut retained_bytes = 0usize;
        self.entries.retain(|e| {
            let alive = now.saturating_duration_since(e.created_at) < TTL;
            if alive {
                retained_bytes += e.approx_bytes;
            }
            alive
        });
        self.total_bytes = retained_bytes;
    }
}

#[derive(Default)]
pub struct Ring {
    state: Mutex<RingState>,
}

fn new_id() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    hex::encode(buf)
}

pub fn is_sensitive(source: &str, title: &str, text: &str) -> bool {
    for field in [source, title, text] {
        let lower = field.to_lowercase();
        if SENSITIVE_SUBSTRINGS.iter().any(|pat| lower.contains(pat)) {
            return true;
        }
    }
    false
}

pub fn detect_slot(query: &str) -> Option<Slot> {
    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let has_word = |exact: &[&str]| words.iter().any(|w| exact.contains(&w.as_str()));
    let has_prefix = |prefixes: &[&str]| {
        words
            .iter()
            .any(|w| prefixes.iter().any(|p| w.starts_with(p)))
    };

    if has_word(&[
        "left", "слева", "левом", "левый", "левая", "левое", "левую", "левого",
    ]) {
        return Some(Slot::Left);
    }
    if has_word(&[
        "right", "справа", "правом", "правый", "правая", "правое", "правую", "правого",
    ]) {
        return Some(Slot::Right);
    }
    if has_word(&["phone", "android"]) || has_prefix(&["телефон", "мобил"]) {
        return Some(Slot::Phone);
    }
    if has_word(&["center", "middle", "центре", "центр"])
        || has_prefix(&["центральн", "середин"])
    {
        return Some(Slot::Center);
    }
    None
}

fn extract_keywords(query: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "что",
        "там",
        "было",
        "был",
        "была",
        "это",
        "вот",
        "только",
        "пропало",
        "исчезло",
        "исчез",
        "пропал",
        "слева",
        "левом",
        "левый",
        "левая",
        "левое",
        "левую",
        "справа",
        "правом",
        "правый",
        "правая",
        "правое",
        "правую",
        "телефон",
        "телефоне",
        "телефона",
        "центре",
        "экране",
        "мониторе",
        "окне",
        "left",
        "right",
        "phone",
        "center",
        "middle",
        "what",
        "was",
        "the",
        "that",
        "from",
        "with",
        "just",
        "vanished",
        "disappeared",
        "screen",
        "monitor",
        "window",
    ];
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.')
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 2 && !STOP.contains(&w.as_str()))
        .collect()
}

impl Ring {
    pub fn push_at(&self, req: PushRequest, now: Instant) -> Result<PushOutcome> {
        if req.source.contains('\0') || req.title.contains('\0') || req.text.contains('\0') {
            return Err(Error(400, "invalid_request"));
        }
        if req.title.trim().is_empty() && req.text.trim().is_empty() {
            return Err(Error(400, "invalid_request"));
        }
        if is_sensitive(&req.source, &req.title, &req.text) {
            return Ok(PushOutcome::SkippedPrivacy);
        }

        let entry_bytes =
            req.source.len() + req.title.len() + req.text.len() + ENTRY_OVERHEAD_BYTES;
        if entry_bytes > MAX_BYTES {
            return Err(Error(413, "request_too_large"));
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.prune(now);

        if let Some(pos) = state.entries.iter().position(|e| {
            e.slot == req.slot
                && e.source == req.source
                && e.title == req.title
                && e.text == req.text
        }) {
            let mut existing = state.entries.remove(pos).unwrap();
            existing.created_at = now;
            existing.vanished = existing.vanished || req.vanished;
            existing.epoch = req.epoch.or(existing.epoch);
            let id = existing.id.clone();
            state.entries.push_back(existing);
            return Ok(PushOutcome::Stored {
                id,
                count: state.entries.len(),
            });
        }

        while state.total_bytes + entry_bytes > MAX_BYTES {
            let Some(old) = state.entries.pop_front() else {
                break;
            };
            state.total_bytes = state.total_bytes.saturating_sub(old.approx_bytes);
        }

        let id = new_id();
        state.total_bytes += entry_bytes;
        state.entries.push_back(Entry {
            id: id.clone(),
            slot: req.slot,
            source: req.source,
            title: req.title,
            text: req.text,
            vanished: req.vanished,
            epoch: req.epoch,
            created_at: now,
            approx_bytes: entry_bytes,
        });
        Ok(PushOutcome::Stored {
            id,
            count: state.entries.len(),
        })
    }

    pub fn recent_at(&self, limit: usize, now: Instant) -> Vec<RingEntryView> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.prune(now);
        let cap = limit.min(MAX_LIMIT);
        state
            .entries
            .iter()
            .rev()
            .take(cap)
            .map(|e| e.view(now))
            .collect()
    }

    pub fn query_at(
        &self,
        req: QueryRequest,
        now: Instant,
    ) -> Result<(Option<Slot>, Vec<RingEntryView>)> {
        if req.query.contains('\0') {
            return Err(Error(400, "invalid_request"));
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.prune(now);

        let detected = detect_slot(&req.query);
        let target_slot = req.slot.or(detected);
        let keywords = extract_keywords(&req.query);

        let mut scored: Vec<(usize, bool, Instant, usize, RingEntryView)> = state
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| target_slot.is_none_or(|s| e.slot == s))
            .map(|(idx, e)| {
                let hits = if keywords.is_empty() {
                    0
                } else {
                    let hay = format!("{} {} {}", e.source, e.title, e.text).to_lowercase();
                    keywords.iter().filter(|kw| hay.contains(kw.as_str())).count()
                };
                (hits, e.vanished, e.created_at, idx, e.view(now))
            })
            .collect();

        // Sort descending: keyword hits -> vanished=true -> newest created_at -> newest order.
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
        });

        let matches: Vec<RingEntryView> = scored.into_iter().take(20).map(|t| t.4).collect();
        Ok((target_slot, matches))
    }

    pub fn purge(&self) -> usize {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let count = state.entries.len();
        state.entries.clear();
        state.total_bytes = 0;
        count
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).total_bytes
    }
}

// --- HTTP Handlers ---

pub async fn push(State(app): State<App>, Json(req): Json<PushRequest>) -> Reply {
    match app.ring.push_at(req, Instant::now())? {
        PushOutcome::SkippedPrivacy => Ok(Json(json!({ "ok": true, "skipped": "privacy" }))),
        PushOutcome::Stored { id, count } => {
            Ok(Json(json!({ "ok": true, "id": id, "count": count })))
        }
    }
}

pub async fn recent(State(app): State<App>, Query(q): Query<RecentQuery>) -> Reply {
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let entries = app.ring.recent_at(limit, Instant::now());
    Ok(Json(json!({
        "ok": true,
        "ttlSec": TTL_SECS,
        "entries": entries,
    })))
}

pub async fn query(State(app): State<App>, Json(req): Json<QueryRequest>) -> Reply {
    let (detected_slot, matches) = app.ring.query_at(req, Instant::now())?;
    let best = matches.first().cloned();
    Ok(Json(json!({
        "ok": true,
        "detectedSlot": detected_slot,
        "best": best,
        "matches": matches,
    })))
}

pub async fn purge(State(app): State<App>) -> Reply {
    let purged = app.ring.purge();
    Ok(Json(json!({ "ok": true, "purged": purged })))
}
