//! RAM-only Phone/AyuGram <-> PC Handoff queue, RAM-only tmpfs binary attachments,
//! server-side 15-minute idempotency dedup, and live Desktop Ghost Co-Pilot Glance state.
use crate::{App, Error, Reply, Result, voice_profile::now_ms};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    env, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path as FsPath, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

pub const MAX_ITEMS: usize = 32;
pub const TTL: Duration = Duration::from_secs(15 * 60);
pub const MAX_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ATTACHMENTS_PER_ITEM: usize = 16;
const MAX_DEDUP_ENTRIES: usize = 256;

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

fn default_target() -> Target {
    Target::Desktop
}

fn default_kind() -> Kind {
    Kind::OpenAndAnalyze
}

fn deserialize_opt_string_or_i64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(serde::de::Error::custom("expected string or integer")),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffOrigin {
    #[serde(
        default,
        alias = "tgChatId",
        deserialize_with = "deserialize_opt_string_or_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub tg_chat_id: Option<String>,
    #[serde(default, alias = "tgMsgIds")]
    pub tg_msg_ids: Vec<i64>,
    #[serde(default, alias = "tgLink", skip_serializing_if = "Option::is_none")]
    pub tg_link: Option<String>,
    #[serde(default, alias = "peerName", skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
    #[serde(default)]
    pub tainted: bool,
    #[serde(default, alias = "bundleId", skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub index: usize,
    pub name: String,
    pub mime: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateHandoffRequest {
    #[serde(default = "default_target")]
    pub target: Target,
    #[serde(default = "default_kind")]
    pub kind: Kind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default, alias = "sourceDevice")]
    pub source_device: Option<String>,
    #[serde(default, alias = "idempotencyKey")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default, alias = "targetMode")]
    pub target_mode: Option<String>,
    #[serde(default, alias = "targetPaneId")]
    pub target_pane_id: Option<String>,
    #[serde(default, alias = "targetCwd")]
    pub target_cwd: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, alias = "autoSubmit")]
    pub auto_submit: Option<bool>,
    #[serde(default)]
    pub origin: Option<HandoffOrigin>,
    #[serde(default, alias = "lockedNumbers")]
    pub locked_numbers: Vec<String>,
}

impl Default for CreateHandoffRequest {
    fn default() -> Self {
        Self {
            target: Target::Desktop,
            kind: Kind::OpenAndAnalyze,
            title: String::new(),
            text: String::new(),
            url: None,
            prompt: None,
            repo: None,
            source_device: None,
            idempotency_key: None,
            source: None,
            target_mode: None,
            target_pane_id: None,
            target_cwd: None,
            agent: None,
            auto_submit: None,
            origin: None,
            locked_numbers: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingQuery {
    #[serde(default = "default_target")]
    pub target: Target,
}

#[derive(Clone, Debug, Serialize)]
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
    #[serde(rename = "sourceDevice", skip_serializing_if = "Option::is_none")]
    pub source_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_cwd: Option<String>,
    pub agent: String,
    pub auto_submit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<HandoffOrigin>,
    #[serde(default)]
    pub locked_numbers: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentMeta>,
    #[serde(rename = "createdAtMs")]
    pub created_at_ms: u64,
    #[serde(rename = "ageSec")]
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
    idempotency_key: Option<String>,
    source: Option<String>,
    target_mode: Option<String>,
    target_pane_id: Option<String>,
    target_cwd: Option<String>,
    agent: String,
    auto_submit: bool,
    origin: Option<HandoffOrigin>,
    locked_numbers: Vec<String>,
    attachments: Vec<AttachmentMeta>,
    created_at_ms: u64,
    created_at: Instant,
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
            idempotency_key: self.idempotency_key.clone(),
            source: self.source.clone(),
            target_mode: self.target_mode.clone(),
            target_pane_id: self.target_pane_id.clone(),
            target_cwd: self.target_cwd.clone(),
            agent: self.agent.clone(),
            auto_submit: self.auto_submit,
            origin: self.origin.clone(),
            locked_numbers: self.locked_numbers.clone(),
            attachments: self.attachments.clone(),
            created_at_ms: self.created_at_ms,
            age_sec: now.saturating_duration_since(self.created_at).as_secs(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EnqueueOutcome {
    pub item: HandoffItemView,
    pub deduplicated: bool,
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
struct StoreState {
    queue: VecDeque<HandoffItem>,
    /// Tracks recently accepted `idempotency_key` -> (snapshot, created_at) for 15 min
    /// so retried deliveries after ACK never create duplicate Desktop tabs.
    dedup: HashMap<String, (HandoffItemView, Instant)>,
}

pub struct HandoffStore {
    state: Mutex<StoreState>,
    glance: Mutex<GlanceState>,
    attachment_root: PathBuf,
}

pub fn default_attachment_root() -> PathBuf {
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1000);
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    base.join("tern-companion-handoff")
}

impl Default for HandoffStore {
    fn default() -> Self {
        Self::with_attachment_root(default_attachment_root())
    }
}

fn new_id() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    hex::encode(buf)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn has_nul(opt: Option<&str>) -> bool {
    opt.is_some_and(|s| s.contains('\0'))
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn is_bidi_char(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn mime_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "text/plain" => "txt",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

/// Strips Unicode BiDi override/isolate chars, control chars, percent-encoded attacks,
/// and path-traversal components.
pub fn sanitize_filename(raw: Option<&str>, mime: &str, index: usize) -> String {
    let fallback = || format!("attachment-{index}.{}", mime_extension(mime));
    let Some(raw) = raw else {
        return fallback();
    };
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
    let cleaned: String = decoded
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_char(c))
        .collect();
    let basename = cleaned
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('.');
    let mut collapsed = basename.replace("..", "_");
    collapsed = collapsed.trim().to_owned();
    if collapsed.is_empty() || collapsed == "." || collapsed == ".." {
        return fallback();
    }
    if collapsed.chars().count() > 128 {
        collapsed = collapsed.chars().take(128).collect();
    }
    collapsed
}

fn normalize_mime(header_val: Option<&str>) -> Result<String> {
    let Some(raw) = header_val else {
        return Ok("application/octet-stream".to_owned());
    };
    let main = raw.split(';').next().unwrap_or("").trim().to_lowercase();
    if main.is_empty() {
        return Ok("application/octet-stream".to_owned());
    }
    if main.len() > 128
        || !main.contains('/')
        || !main
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+_/".contains(&b))
    {
        return Err(Error(400, "invalid_content_type"));
    }
    Ok(main)
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero extra crate dependencies).
pub fn sha256_hex(data: &[u8]) -> String {
    const H0: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut h = H0;
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    hex::encode(out)
}

fn ensure_private_dir(path: &FsPath) -> Result<()> {
    let uid = fs::metadata("/proc/self")
        .map_err(|_| Error(500, "attachment_store_error"))?
        .uid();
    match path.symlink_metadata() {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return Err(Error(500, "attachment_store_error"));
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .map_err(|_| Error(500, "attachment_store_error"))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|_| Error(500, "attachment_store_error"))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .map_err(|_| Error(500, "attachment_store_error"))?;
        }
        Err(_) => return Err(Error(500, "attachment_store_error")),
    }
    Ok(())
}

impl HandoffStore {
    pub fn with_attachment_root(attachment_root: PathBuf) -> Self {
        Self {
            state: Mutex::new(StoreState::default()),
            glance: Mutex::new(GlanceState::default()),
            attachment_root,
        }
    }

    pub fn attachment_dir(&self, id: &str) -> PathBuf {
        self.attachment_root.join(id)
    }

    /// Sweeps stale RAM-only attachment directories left over from a prior crashed run.
    pub fn cleanup_stale_attachment_root(&self) {
        let Ok(uid) = fs::metadata("/proc/self").map(|m| m.uid()) else {
            return;
        };
        let Ok(meta) = self.attachment_root.symlink_metadata() else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.attachment_root) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(m) = p.symlink_metadata()
                && !m.file_type().is_symlink()
                && m.is_dir()
            {
                let _ = fs::remove_dir_all(p);
            }
        }
    }

    fn remove_attachment_dir(&self, id: &str) {
        if !valid_id(id) {
            return;
        }
        let dir = self.attachment_dir(id);
        if let Ok(meta) = dir.symlink_metadata()
            && !meta.file_type().is_symlink()
            && meta.is_dir()
        {
            let _ = fs::remove_dir_all(dir);
        }
    }

    fn prune_locked(&self, state: &mut StoreState, now: Instant) {
        let mut expired_ids = Vec::new();
        state.queue.retain(|item| {
            let alive = now.saturating_duration_since(item.created_at) < TTL;
            if !alive {
                expired_ids.push(item.id.clone());
            }
            alive
        });
        state
            .dedup
            .retain(|_, (_, created_at)| now.saturating_duration_since(*created_at) < TTL);
        for id in expired_ids {
            self.remove_attachment_dir(&id);
        }
    }

    pub fn prune_expired(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut state, now);
    }

    pub fn enqueue_at(&self, req: CreateHandoffRequest, now: Instant) -> Result<EnqueueOutcome> {
        if req.title.contains('\0')
            || req.text.contains('\0')
            || has_nul(req.url.as_deref())
            || has_nul(req.prompt.as_deref())
            || has_nul(req.repo.as_deref())
            || has_nul(req.source_device.as_deref())
            || has_nul(req.idempotency_key.as_deref())
            || has_nul(req.source.as_deref())
            || has_nul(req.target_mode.as_deref())
            || has_nul(req.target_pane_id.as_deref())
            || has_nul(req.target_cwd.as_deref())
            || has_nul(req.agent.as_deref())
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

        let idempotency_key = clean_opt(req.idempotency_key);
        if let Some(k) = idempotency_key.as_deref()
            && (k.len() > 128 || k.chars().any(char::is_control))
        {
            return Err(Error(400, "invalid_request"));
        }

        let source = match clean_opt(req.source) {
            None => None,
            Some(s) if matches!(s.as_str(), "ayugram" | "android" | "desktop") => Some(s),
            Some(_) => return Err(Error(400, "invalid_request")),
        };

        let target_mode = match clean_opt(req.target_mode) {
            None => None,
            Some(m) if matches!(m.as_str(), "auto" | "pane" | "new_tab" | "split") => Some(m),
            Some(_) => return Err(Error(400, "invalid_request")),
        };

        let target_pane_id = clean_opt(req.target_pane_id);
        if let Some(p) = target_pane_id.as_deref()
            && (p.len() > 128 || p.chars().any(char::is_control))
        {
            return Err(Error(400, "invalid_request"));
        }

        let target_cwd = clean_opt(req.target_cwd);
        if let Some(c) = target_cwd.as_deref()
            && (c.len() > 1024 || c.chars().any(char::is_control))
        {
            return Err(Error(400, "invalid_request"));
        }

        let agent = match clean_opt(req.agent) {
            None => "agy".to_owned(),
            Some(a) if matches!(a.as_str(), "agy" | "omp") => a,
            Some(_) => return Err(Error(400, "invalid_request")),
        };
        let auto_submit = req.auto_submit.unwrap_or(false);

        let origin = if let Some(mut o) = req.origin {
            o.tg_chat_id = clean_opt(o.tg_chat_id);
            o.tg_link = clean_opt(o.tg_link);
            o.peer_name = clean_opt(o.peer_name);
            o.bundle_id = clean_opt(o.bundle_id);
            if has_nul(o.tg_chat_id.as_deref())
                || has_nul(o.tg_link.as_deref())
                || has_nul(o.peer_name.as_deref())
                || has_nul(o.bundle_id.as_deref())
            {
                return Err(Error(400, "invalid_request"));
            }
            if let Some(link) = o.tg_link.as_deref() {
                let lower = link.to_lowercase();
                if link.chars().any(char::is_control)
                    || lower.starts_with("javascript:")
                    || lower.starts_with("data:")
                {
                    return Err(Error(400, "invalid_url"));
                }
            }
            Some(o)
        } else {
            None
        };

        if req.locked_numbers.len() > 256 {
            return Err(Error(400, "invalid_request"));
        }
        let mut locked_numbers = Vec::with_capacity(req.locked_numbers.len());
        for num in req.locked_numbers {
            let trimmed = num.trim();
            if trimmed.len() > 64 || trimmed.chars().any(char::is_control) {
                return Err(Error(400, "invalid_request"));
            }
            if !trimmed.is_empty() {
                locked_numbers.push(trimmed.to_owned());
            }
        }

        let prompt = clean_opt(req.prompt);
        if req.title.trim().is_empty()
            && req.text.trim().is_empty()
            && url.is_none()
            && prompt.is_none()
            && origin.is_none()
            && source.is_none()
        {
            return Err(Error(400, "invalid_request"));
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut state, now);

        // Server-side 15-min TTL idempotency dedup.
        if let Some(key) = idempotency_key.as_deref() {
            if let Some(existing) = state
                .queue
                .iter()
                .find(|item| item.idempotency_key.as_deref() == Some(key))
            {
                return Ok(EnqueueOutcome {
                    item: existing.view(now),
                    deduplicated: true,
                });
            }
            if let Some((mut snapshot, created_at)) = state.dedup.get(key).cloned() {
                snapshot.age_sec = now.saturating_duration_since(created_at).as_secs();
                return Ok(EnqueueOutcome {
                    item: snapshot,
                    deduplicated: true,
                });
            }
        }

        while state.queue.len() >= MAX_ITEMS {
            if let Some(evicted) = state.queue.pop_front() {
                self.remove_attachment_dir(&evicted.id);
            }
        }

        let id = new_id();
        let item = HandoffItem {
            id,
            target: req.target,
            kind: req.kind,
            title: req.title,
            text: req.text,
            url,
            prompt,
            repo: clean_opt(req.repo),
            source_device: clean_opt(req.source_device),
            idempotency_key: idempotency_key.clone(),
            source,
            target_mode,
            target_pane_id,
            target_cwd,
            agent,
            auto_submit,
            origin,
            locked_numbers,
            attachments: Vec::new(),
            created_at_ms: now_ms(),
            created_at: now,
        };
        let view = item.view(now);
        if let Some(key) = idempotency_key {
            if state.dedup.len() >= MAX_DEDUP_ENTRIES
                && let Some(oldest_key) = state
                    .dedup
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
            {
                state.dedup.remove(&oldest_key);
            }
            state.dedup.insert(key, (view.clone(), now));
        }
        state.queue.push_back(item);
        Ok(EnqueueOutcome {
            item: view,
            deduplicated: false,
        })
    }

    pub fn upload_attachment_at(
        &self,
        id: &str,
        content_type: Option<&str>,
        x_filename: Option<&str>,
        data: &[u8],
        now: Instant,
    ) -> Result<AttachmentMeta> {
        if !valid_id(id) || data.is_empty() {
            return Err(Error(400, "invalid_request"));
        }
        if data.len() > MAX_ATTACHMENT_BYTES {
            return Err(Error(413, "request_too_large"));
        }
        let mime = normalize_mime(content_type)?;
        let sha256 = sha256_hex(data);

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut state, now);

        let Some(pos) = state.queue.iter().position(|item| item.id == id) else {
            return Err(Error(404, "not_found"));
        };
        if state.queue[pos].attachments.len() >= MAX_ATTACHMENTS_PER_ITEM {
            return Err(Error(400, "too_many_attachments"));
        }
        let index = state.queue[pos].attachments.len();
        let name = sanitize_filename(x_filename, &mime, index);

        ensure_private_dir(&self.attachment_root)?;
        let item_dir = self.attachment_dir(id);
        ensure_private_dir(&item_dir)?;

        let file_path = item_dir.join(format!("{index}.bin"));
        let mut tmp = tempfile::NamedTempFile::new_in(&item_dir)
            .map_err(|_| Error(500, "attachment_store_error"))?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| Error(500, "attachment_store_error"))?;
        tmp.write_all(data)
            .map_err(|_| Error(500, "attachment_store_error"))?;
        tmp.persist(&file_path)
            .map_err(|_| Error(500, "attachment_store_error"))?;

        let meta = AttachmentMeta {
            index,
            name,
            mime,
            bytes: data.len(),
            sha256,
        };
        state.queue[pos].attachments.push(meta.clone());
        let updated_view = state.queue[pos].view(now);
        let dedup_key = state.queue[pos].idempotency_key.clone();
        let created_at = state.queue[pos].created_at;
        if let Some(key) = dedup_key {
            state.dedup.insert(key, (updated_view, created_at));
        }
        Ok(meta)
    }

    pub fn download_attachment_at(
        &self,
        id: &str,
        index: usize,
        now: Instant,
    ) -> Result<(AttachmentMeta, Vec<u8>)> {
        if !valid_id(id) {
            return Err(Error(400, "invalid_request"));
        }
        let meta = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.prune_locked(&mut state, now);
            let item = state
                .queue
                .iter()
                .find(|item| item.id == id)
                .ok_or(Error(404, "not_found"))?;
            item.attachments
                .iter()
                .find(|a| a.index == index)
                .cloned()
                .ok_or(Error(404, "not_found"))?
        };
        let file_path = self.attachment_dir(id).join(format!("{index}.bin"));
        let fmeta = file_path
            .symlink_metadata()
            .map_err(|_| Error(404, "not_found"))?;
        if fmeta.file_type().is_symlink() || !fmeta.is_file() {
            return Err(Error(404, "not_found"));
        }
        let bytes = fs::read(&file_path).map_err(|_| Error(404, "not_found"))?;
        Ok((meta, bytes))
    }

    pub fn pending_at(&self, target: Target, now: Instant) -> Vec<HandoffItemView> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut state, now);
        state
            .queue
            .iter()
            .filter(|item| item.target == target)
            .map(|item| item.view(now))
            .collect()
    }

    pub fn ack_at(&self, id: &str, now: Instant) -> Result<()> {
        if !valid_id(id) {
            return Err(Error(400, "invalid_request"));
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut state, now);
        let Some(pos) = state.queue.iter().position(|item| item.id == id) else {
            return Err(Error(404, "not_found"));
        };
        let removed = state.queue.remove(pos).unwrap();
        if let Some(key) = removed.idempotency_key.as_deref() {
            let view = removed.view(now);
            state.dedup.insert(key.to_owned(), (view, removed.created_at));
        }
        drop(state);
        self.remove_attachment_dir(&removed.id);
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

#[derive(Serialize)]
struct CreateHandoffResponse {
    ok: bool,
    deduplicated: bool,
    #[serde(flatten)]
    item: HandoffItemView,
}

// --- HTTP Handlers ---

pub async fn create(State(app): State<App>, Json(req): Json<CreateHandoffRequest>) -> Reply {
    let outcome = app.handoff.enqueue_at(req, Instant::now())?;
    let body = serde_json::to_value(CreateHandoffResponse {
        ok: true,
        deduplicated: outcome.deduplicated,
        item: outcome.item,
    })
    .map_err(|_| Error(500, "internal_error"))?;
    Ok(Json(body))
}

pub async fn upload_attachment(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let x_filename = headers
        .get("x-filename")
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok());
    let meta = app
        .handoff
        .upload_attachment_at(&id, content_type, x_filename, &body, Instant::now())?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "ok": true,
            "index": meta.index,
            "name": meta.name,
            "mime": meta.mime,
            "bytes": meta.bytes,
            "sha256": meta.sha256,
        })),
    ))
}

pub async fn download_attachment(
    State(app): State<App>,
    Path((id, idx)): Path<(String, usize)>,
) -> Result<Response> {
    let (meta, bytes) = app
        .handoff
        .download_attachment_at(&id, idx, Instant::now())?;
    let mut resp = Response::new(Body::from(bytes));
    let headers = resp.headers_mut();
    if let Ok(ct) = header::HeaderValue::from_str(&meta.mime) {
        headers.insert(header::CONTENT_TYPE, ct);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(resp)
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
