use std::{env, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

mod auth;
mod control;
mod gitlab;
mod handoff;
mod ingest;
mod projects;
mod rewrite;
mod ring;
mod system;
#[cfg(test)]
mod tests;
mod voice_profile;
mod workspace;

const STT: &str = "http://127.0.0.1:7391";
type Result<T, E = Error> = std::result::Result<T, E>;
type Reply = Result<Json<Value>>;
#[derive(Debug, PartialEq, Clone, Copy)]
struct Error(u16, &'static str);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"ok":false,"error":self.1})),
        )
            .into_response()
    }
}

struct Service {
    home: PathBuf,
    token: String,
    stt_url: String,
    pairing: std::sync::Mutex<auth::Pairing>,
    devices: auth::Devices,
    gitlab: Arc<dyn gitlab::GitLabExecutor>,
    system: Arc<dyn system::SystemExecutor>,
    http: reqwest::Client,
    mutations: tokio::sync::Mutex<()>,
    system_mutations: tokio::sync::Mutex<()>,
    inventory: projects::Inventory,
    ring: ring::Ring,
    handoff: handoff::HandoffStore,
    affinity: workspace::AffinityStore,
}
type App = Arc<Service>;

impl Service {
    fn new(
        home: PathBuf,
        token: String,
        pairing: auth::Pairing,
        gitlab: Arc<dyn gitlab::GitLabExecutor>,
        system: Arc<dyn system::SystemExecutor>,
    ) -> Result<App> {
        Self::new_with_stt(home, token, STT.to_owned(), pairing, gitlab, system)
    }

    fn new_with_stt(
        home: PathBuf,
        token: String,
        stt_url: String,
        pairing: auth::Pairing,
        gitlab: Arc<dyn gitlab::GitLabExecutor>,
        system: Arc<dyn system::SystemExecutor>,
    ) -> Result<App> {
        let devices = auth::Devices::open(home.join(".local/share/tern-companion/devices.json"))?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(40))
            .build()
            .map_err(|_| Error(503, "stt_unavailable"))?;
        let handoff = if cfg!(test) {
            handoff::HandoffStore::with_attachment_root(home.join(".run/tern-companion-handoff"))
        } else {
            handoff::HandoffStore::default()
        };
        Ok(Arc::new(Self {
            home,
            token,
            stt_url,
            pairing: std::sync::Mutex::new(pairing),
            devices,
            gitlab,
            system,
            http,
            mutations: tokio::sync::Mutex::new(()),
            system_mutations: tokio::sync::Mutex::new(()),
            inventory: projects::Inventory::default(),
            ring: ring::Ring::default(),
            handoff,
            affinity: workspace::AffinityStore::default(),
        }))
    }
}

fn matches_secret(headers: &HeaderMap, name: &str, expected: &str) -> bool {
    headers
        .get(name)
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(expected.as_bytes())))
}

async fn access(State(app): State<App>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if headers.contains_key(header::ORIGIN) {
        return Error(403, "forbidden").into_response();
    }
    let claim =
        req.method() == axum::http::Method::POST && req.uri().path() == "/v1/auth/pair-claim";
    let public = req.uri().path() == "/v1/health" || claim;
    let audio = req.uri().path() == "/v1/stt";
    if !public && !matches_secret(headers, "authorization", &format!("Bearer {}", app.token)) {
        return Error(401, "unauthorized").into_response();
    }
    let mut response = next.run(req).await;
    if response.status().is_client_error()
        && !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
    {
        response = match response.status().as_u16() {
            404 => Error(404, "not_found"),
            405 => Error(405, "method_not_allowed"),
            413 if audio => Error(413, "audio_too_large"),
            413 => Error(413, "request_too_large"),
            _ => Error(400, "invalid_request"),
        }
        .into_response();
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn health(
    State((app, gateway, enhancer)): State<(
        App,
        Option<Arc<rewrite::Gateway>>,
        Option<Arc<rewrite::Enhancer>>,
    )>,
) -> Json<Value> {
    let status = async {
        let r = app
            .http
            .get(format!("{}/health", app.stt_url))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        r.json::<Value>().await.ok()
    };
    let stt = tokio::time::timeout(Duration::from_secs(2), status)
        .await
        .ok()
        .flatten()
        .unwrap_or(json!({"ok":false}));
    let enhancer_route = if gateway.is_some() {
        "gateway"
    } else if enhancer.is_some() {
        "omp"
    } else {
        "deterministic"
    };
    Json(json!({
        "ok": true,
        "stt": stt,
        "enhancerRoute": enhancer_route,
        "ringAvailable": true,
        "handoffAvailable": true,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioQuery {
    format: Option<String>,
    repo: Option<String>,
    epoch: Option<u64>,
}
async fn stt(
    State(app): State<App>,
    Query(q): Query<AudioQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    if headers.contains_key(header::CONTENT_ENCODING) {
        return Err(Error(415, "unsupported_media_type"));
    }
    let suffix = match q.format.as_deref() {
        None => "",
        Some("pcm16le") => "?format=pcm16le",
        _ => return Err(Error(400, "invalid_format")),
    };
    let repo = match q.repo.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(r) if r.len() <= 128 && !r.chars().any(char::is_control) => Some(r.to_owned()),
        _ => return Err(Error(400, "invalid_repo")),
    };
    let mut req = app.http.post(format!("{}/v1/stt{suffix}", app.stt_url));
    if let Some(t) = headers.get(header::CONTENT_TYPE) {
        req = req.header(header::CONTENT_TYPE, t);
    }
    let upstream = |e: reqwest::Error| {
        if e.is_timeout() {
            Error(503, "stt_busy")
        } else {
            Error(503, "stt_unavailable")
        }
    };
    let r = req.body(body).send().await.map_err(upstream)?;
    let status = r.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Error(429, "stt_busy"));
    }
    let body = r.json::<Value>().await.map_err(upstream)?;
    let mut normalized = stt_result(status, body)?;
    if status.is_success() {
        if normalized["noSpeech"] != true {
            if let Some(entry) =
                apply_stt_postfix(&app.home, &mut normalized, repo.as_deref(), q.epoch)
            {
                voice_profile::append_history(&app.home, entry);
            }
        } else if let Some(ep) = q.epoch {
            normalized["epoch"] = json!(ep);
        }
    }
    Ok((status, Json(normalized)).into_response())
}

fn apply_stt_postfix(
    home: &std::path::Path,
    normalized: &mut Value,
    repo: Option<&str>,
    epoch: Option<u64>,
) -> Option<voice_profile::HistoryEntry> {
    let raw_text = normalized["text"].as_str()?.to_owned();
    let profile = voice_profile::load_or_init_profile(home);
    let (fixed_text, matched_rules) = voice_profile::fix_with_profile(&raw_text, &profile, repo);
    let changed = fixed_text != raw_text;
    let latency_ms = normalized["inferenceMs"].as_u64().unwrap_or(0);
    if changed {
        normalized["text"] = json!(fixed_text);
        normalized["rawText"] = json!(raw_text);
        normalized["matchedRules"] = json!(matched_rules);
    }
    let entry = voice_profile::make_history_entry(
        "stt",
        None,
        &raw_text,
        changed.then_some(fixed_text.as_str()),
        None,
        repo,
        None,
        matched_rules,
        latency_ms,
        changed,
    );
    normalized["historyId"] = json!(entry.id);
    if let Some(ep) = epoch {
        normalized["epoch"] = json!(ep);
    }
    Some(entry)
}

fn stt_result(status: StatusCode, mut body: Value) -> Result<Value> {
    if status.is_success() {
        let text = body["text"].as_str().ok_or(Error(503, "stt_unavailable"))?;
        // Also tolerate the previous worker during a rolling upgrade.
        let empty = text.trim().is_empty() || body["noSpeech"] == true;
        body["noSpeech"] = json!(empty);
        if empty {
            body["text"] = json!("");
        }
    }
    Ok(body)
}

#[cfg(test)]
fn router(app: App, gateway: Option<Arc<rewrite::Gateway>>) -> Router {
    router_with_enhancer(app, gateway, None)
}

fn router_with_enhancer(
    app: App,
    gateway: Option<Arc<rewrite::Gateway>>,
    enhancer: Option<Arc<rewrite::Enhancer>>,
) -> Router {
    Router::new()
        .route(
            "/v1/health",
            get(health).with_state((app.clone(), gateway.clone(), enhancer.clone())),
        )
        .route("/v1/projects", get(projects::list))
        .route("/v1/projects/{id}", get(projects::one))
        .route(
            "/v1/stt",
            post(stt).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/v1/rewrite",
            post(rewrite::handle)
                .with_state((app.clone(), gateway.clone(), enhancer.clone()))
                .layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/v1/voice/profile",
            get(voice_profile::get_profile)
                .put(voice_profile::put_profile)
                .layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/v1/voice/glossary",
            post(voice_profile::mutate_glossary).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/v1/voice/history", get(voice_profile::get_history))
        .route(
            "/v1/voice/feedback",
            post(voice_profile::post_feedback).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/v1/voice/test",
            post(voice_profile::test_enhance)
                .with_state((app.clone(), gateway, enhancer))
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/v1/ring/push",
            post(ring::push).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/v1/ring/recent", get(ring::recent))
        .route(
            "/v1/ring/query",
            post(ring::query).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/v1/ring/purge", post(ring::purge))
        .route(
            "/v1/handoff",
            post(handoff::create).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/v1/handoff/{id}/attachments",
            post(handoff::upload_attachment)
                .layer(DefaultBodyLimit::max(handoff::MAX_ATTACHMENT_BYTES)),
        )
        .route(
            "/v1/handoff/{id}/attachments/{idx}",
            get(handoff::download_attachment),
        )
        .route("/v1/handoff/pending", get(handoff::pending))
        .route("/v1/handoff/poll", get(handoff::pending))
        .route("/v1/handoff/{id}/ack", post(handoff::ack))
        .route("/v1/workspace/targets", get(workspace::targets))
        .route(
            "/v1/workspace/affinity",
            post(workspace::set_affinity).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/v1/agent/glance",
            get(handoff::get_glance)
                .post(handoff::update_glance)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/v1/agent/glance/takeover",
            post(handoff::takeover).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/v1/agent/glance/ack-takeover", post(handoff::ack_takeover))
        .route("/v1/auth/register-device", post(auth::register))
        .route(
            "/v1/auth/pair-claim",
            post(auth::claim).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/v1/auth/challenge", post(auth::issue))
        .route(
            "/v1/auth/verify-device",
            post(auth::verify_device).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/v1/gitlab/mrs", get(gitlab::mrs))
        .route("/v1/gitlab/mrs/{repo}/{iid}/diff", get(gitlab::diff))
        .route("/v1/gitlab/push-mr", post(gitlab::push))
        .route("/v1/gitlab/mrs/{repo}/{iid}/merge", post(gitlab::merge))
        .route("/v1/gitlab/tags", post(gitlab::tag))
        .route("/v1/gitlab/pipelines/{repo}/{id}", get(gitlab::pipeline))
        .route("/v1/gitlab/jobs/{repo}/{id}/play", post(gitlab::play))
        .route("/v1/system/stats", get(system::stats))
        .route(
            "/v1/system/screen",
            post(system::screen).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/system/noise-mode",
            post(system::noise_mode).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/system/shutdown",
            post(system::shutdown).layer(DefaultBodyLimit::max(4096)),
        )
        .layer(middleware::from_fn_with_state(app.clone(), access))
        .with_state(app)
}

#[tokio::main(worker_threads = 2)]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let home = PathBuf::from(env::var("HOME")?);
    let token = env::var("TERN_COMPANION_TOKEN")?;
    let pairing = env::var("TERN_PAIRING_TOKEN").ok();
    if !home.is_absolute()
        || pairing.as_ref() == Some(&token)
        || std::iter::once(&token)
            .chain(&pairing)
            .any(|s| s.len() < 32 || !s.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err("Invalid HOME or missing/distinct 32+ byte companion secrets required".into());
    }
    let mut args = env::args().skip(1);
    let (control, code) = match (args.next().as_deref(), args.next()) {
        (None, None) => (false, None),
        (Some("--pair"), None) => (false, Some(env::var("TERN_COMPANION_PAIRING_CODE")?)),
        (Some("--control"), None) if pairing.is_none() => (true, None),
        _ => return Err("Usage: tern-companion [--pair | --control]".into()),
    };
    let pairing = auth::Pairing::new(pairing, code.as_deref()).map_err(|e| e.1)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:7390").await?;
    let app = Service::new(
        home,
        token,
        pairing,
        Arc::new(gitlab::Glab),
        Arc::new(system::HostSystem::new()),
    )
    .map_err(|e| e.1)?;
    if code.is_some() {
        auth::schedule_expiry(app.clone());
    }
    app.handoff.cleanup_stale_attachment_root();
    {
        let sweeper = app.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                sweeper.handoff.prune_expired(std::time::Instant::now());
            }
        });
    }
    let gateway = rewrite::Gateway::from_env()?.map(Arc::new);
    let enhancer = rewrite::Enhancer::detect(&app.home).map(Arc::new);
    let (_ingest_path, ingest_listener) = ingest::bind().await?;
    let ingest_app = ingest::router(app.clone(), gateway.clone(), enhancer.clone());
    let http = axum::serve(listener, router_with_enhancer(app.clone(), gateway, enhancer));
    let ingest_srv = axum::serve(ingest_listener, ingest_app);
    if control {
        let socket = control::bind(&app).await?;
        tokio::select! {
            result = http => result?,
            result = ingest_srv => result?,
            result = control::serve(app, socket) => result?,
        }
    } else {
        println!("tern-companion listening on 127.0.0.1:7390");
        tokio::select! {
            result = http => result?,
            result = ingest_srv => result?,
        }
    }
    Ok(())
}
