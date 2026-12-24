//! Pure RAM-only Phone <-> PC Handoff queue and live Desktop Ghost Co-Pilot Glance state.
//! Bounded to 64 items with a 30-minute TTL and zero disk persistence.
use crate::{App, Error, Reply, Result, voice_profile::now_ms};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const MAX_ITEMS: usize = 64;
pub const TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Desktop,
    Phone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    OpenAndAnalyze,
    Recall,
    Note,
    Url,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Control {
    Agent,
    Human,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateHandoffRequest {
    pub target: Target,
    pub kind: Kind,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub source_device: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingQuery {
    pub target: Target,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffItemView {
    pub id: String,
    pub target: Target,
    pub kind: Kind,
    pub title: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_device: Option<String>,
    pub created_at_ms: u64,
    pub age_sec: u64,
}

#[derive(Clone, Debug)]
struct HandoffItem {
    id: String,
    target: Target,
    kind: Kind,
    title: String,
    text: String,
    url: Option<String>,
    prompt: Option<String>,
    repo: Option<String>,
    source_device: Option<String>,
    created_at_ms: u64,
    created_at: Instant,
    acked: bool,
}

impl HandoffItem {
    fn view(&self, now: Instant) -> HandoffItemView {
        HandoffItemView {
            id: self.id.clone(),
            target: self.target,
            kind: self.kind,
            title: self.title.clone(),
            text: self.text.clone(),
            url: self.url.clone(),
            prompt: self.prompt.clone(),
            repo: self.repo.clone(),
            source_device: self.source_device.clone(),
            created_at_ms: self.created_at_ms,
            age_sec: now.saturating_duration_since(self.created_at).as_secs(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlanceState {
    pub active: bool,
    pub title: String,
    pub step: String,
    pub target_pane: Option<String>,
    pub preview_text: Option<String>,
    pub control: Control,
    pub takeover_requested: bool,
    pub nudge: Option<String>,
    pub updated_at_ms: u64,
}

impl Default for GlanceState {
    fn default() -> Self {
        Self {
            active: false,
            title: String::new(),
            step: String::new(),
            target_pane: None,
            preview_text: None,
            control: Control::Human,
            takeover_requested: false,
            nudge: None,
            updated_at_ms: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateGlanceRequest {
    pub active: bool,
    pub title: String,
    pub step: String,
    #[serde(default)]
    pub target_pane: Option<String>,
    #[serde(default)]
    pub preview_text: Option<String>,
    pub control: Control,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TakeoverRequest {
    #[serde(default)]
    pub control: Option<Control>,
    #[serde(default)]
    pub nudge: Option<String>,
}

#[derive(Default)]
pub struct HandoffStore {
    queue: Mutex<VecDeque<HandoffItem>>,
    glance: Mutex<GlanceState>,
}

fn new_id() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    hex::encode(buf)
}

fn has_nul(opt: Option<&str>) -> bool {
    opt.is_some_and(|s| s.contains('\0'))
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn prune_queue(q: &mut VecDeque<HandoffItem>, now: Instant) {
    q.retain(|item| now.saturating_duration_since(item.created_at) < TTL);
}

impl HandoffStore {
    pub fn enqueue_at(&self, req: CreateHandoffRequest, now: Instant) -> Result<String> {
        if req.title.contains('\0')
            || req.text.contains('\0')
            || has_nul(req.url.as_deref())
            || has_nul(req.prompt.as_deref())
            || has_nul(req.repo.as_deref())
            || has_nul(req.source_device.as_deref())
        {
            return Err(Error(400, "invalid_request"));
        }
        let url = clean_opt(req.url);
        if let Some(u) = url.as_deref() {
            let lower = u.to_lowercase();
            if u.chars().any(char::is_control)
                || lower.starts_with("javascript:")
                || lower.starts_with("data:")
            {
                return Err(Error(400, "invalid_url"));
            }
        }
        if req.title.trim().is_empty() && req.text.trim().is_empty() && url.is_none() {
            return Err(Error(400, "invalid_request"));
        }

        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        prune_queue(&mut queue, now);

        while queue.len() >= MAX_ITEMS {
            if let Some(acked_pos) = queue.iter().position(|item| item.acked) {
                queue.remove(acked_pos);
            } else {
                queue.pop_front();
            }
        }

        let id = new_id();
        queue.push_back(HandoffItem {
            id: id.clone(),
            target: req.target,
            kind: req.kind,
            title: req.title,
            text: req.text,
            url,
            prompt: clean_opt(req.prompt),
            repo: clean_opt(req.repo),
            source_device: clean_opt(req.source_device),
            created_at_ms: now_ms(),
            created_at: now,
            acked: false,
        });
        Ok(id)
    }

    pub fn pending_at(&self, target: Target, now: Instant) -> Vec<HandoffItemView> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        prune_queue(&mut queue, now);
        queue
            .iter()
            .filter(|item| !item.acked && item.target == target)
            .map(|item| item.view(now))
            .collect()
    }

    pub fn ack_at(&self, id: &str, now: Instant) -> Result<()> {
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error(400, "invalid_request"));
        }
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        prune_queue(&mut queue, now);
        let Some(item) = queue.iter_mut().find(|item| item.id == id) else {
            return Err(Error(404, "not_found"));
        };
        item.acked = true;
        Ok(())
    }

    pub fn update_glance(&self, req: UpdateGlanceRequest) -> Result<GlanceState> {
        if req.title.contains('\0')
            || req.step.contains('\0')
            || has_nul(req.target_pane.as_deref())
            || has_nul(req.preview_text.as_deref())
        {
            return Err(Error(400, "invalid_request"));
        }
        let mut glance = self.glance.lock().unwrap_or_else(|e| e.into_inner());
        glance.active = req.active;
        glance.title = req.title;
        glance.step = req.step;
        glance.target_pane = clean_opt(req.target_pane);
        glance.preview_text = clean_opt(req.preview_text);
        glance.control = req.control;
        glance.updated_at_ms = now_ms();
        Ok(glance.clone())
    }

    pub fn get_glance(&self) -> GlanceState {
        self.glance.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn takeover(&self, req: TakeoverRequest) -> Result<GlanceState> {
        if has_nul(req.nudge.as_deref()) {
            return Err(Error(400, "invalid_request"));
        }
        let nudge = clean_opt(req.nudge);
        let mut glance = self.glance.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(control) = req.control {
            glance.control = control;
        } else if nudge.is_none() {
            glance.control = Control::Human;
        }
        if let Some(text) = nudge {
            glance.nudge = Some(text);
        }
        glance.takeover_requested = true;
        glance.updated_at_ms = now_ms();
        Ok(glance.clone())
    }

    pub fn ack_takeover(&self) -> GlanceState {
        let mut glance = self.glance.lock().unwrap_or_else(|e| e.into_inner());
        glance.takeover_requested = false;
        glance.nudge = None;
        glance.updated_at_ms = now_ms();
        glance.clone()
    }
}

// --- HTTP Handlers ---

pub async fn create(State(app): State<App>, Json(req): Json<CreateHandoffRequest>) -> Reply {
    let id = app.handoff.enqueue_at(req, Instant::now())?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub async fn pending(State(app): State<App>, Query(q): Query<PendingQuery>) -> Reply {
    let items = app.handoff.pending_at(q.target, Instant::now());
    Ok(Json(json!({ "ok": true, "items": items })))
}

pub async fn ack(State(app): State<App>, Path(id): Path<String>) -> Reply {
    app.handoff.ack_at(&id, Instant::now())?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn update_glance(
    State(app): State<App>,
    Json(req): Json<UpdateGlanceRequest>,
) -> Reply {
    let glance = app.handoff.update_glance(req)?;
    Ok(Json(json!({ "ok": true, "glance": glance })))
}

pub async fn get_glance(State(app): State<App>) -> Reply {
    let glance = app.handoff.get_glance();
    Ok(Json(json!({ "ok": true, "glance": glance })))
}

pub async fn takeover(State(app): State<App>, Json(req): Json<TakeoverRequest>) -> Reply {
    let glance = app.handoff.takeover(req)?;
    Ok(Json(json!({ "ok": true, "glance": glance })))
}

pub async fn ack_takeover(State(app): State<App>) -> Reply {
    let glance = app.handoff.ack_takeover();
    Ok(Json(json!({ "ok": true, "glance": glance })))
}
