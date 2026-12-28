use super::*;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use base64::{Engine, engine::general_purpose::STANDARD};
use gitlab::{
    GitLabExecutor,
    Verb::{self, *},
};
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use projects::Repo;
use std::{collections::VecDeque, fs, os::unix::fs::PermissionsExt, sync::Mutex};
use tower::ServiceExt;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DEV: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const AUTH: &str = "Bearer private";
const REGISTRY: &str = "version: 1\nrepos:\n  - id: demo\n    remote: 'https://git.example/group/sub/project.git'\n    default_branch: dev\n    path: /nonexistent/companion-test\n    forge: gitlab # only this entry can publish\n    linear: true\n  - {id: other, path: /no/github, forge: github, default_branch: main}\n";
const MR: &str = "/v1/gitlab/mrs/demo/42/merge";
const JOB: &str = "/v1/gitlab/jobs/demo/91/play";
const TAG: &str = "/v1/gitlab/tags";

#[derive(Default)]
struct Mock {
    steps: Mutex<VecDeque<(Verb, String, Value, Value)>>,
    pushes: Mutex<Vec<(String, String)>>,
}
impl Mock {
    fn expect(&self, verb: Verb, path: &str, body: Value, answer: Value) {
        self.steps
            .lock()
            .unwrap()
            .push_back((verb, path.to_owned(), body, answer))
    }
    fn read(&self, path: &str, answer: Value) {
        self.expect(Get, path, Value::Null, answer)
    }
    fn list(&self, path: &str, answer: Value) {
        self.expect(List, path, Value::Null, answer)
    }
    fn done(&self) {
        assert!(self.steps.lock().unwrap().is_empty());
    }
}
#[async_trait]
impl GitLabExecutor for Mock {
    async fn api(&self, r: &Repo, verb: Verb, endpoint: &str, body: Value) -> Result<Value> {
        assert_eq!(
            r.coordinates().unwrap(),
            ("git.example", "group/sub/project")
        );
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected {verb:?} {endpoint}"));
        assert_eq!((verb, endpoint, body), (step.0, step.1.as_str(), step.2));
        Ok(step.3)
    }
    async fn push(&self, r: &Repo, cwd: &std::path::Path, branch: &str, sha: &str) -> Result<()> {
        assert_eq!(cwd, r.path);
        assert_eq!(r.id, "demo");
        self.pushes
            .lock()
            .unwrap()
            .push((branch.into(), sha.into()));
        Ok(())
    }
}
struct MockSystem {
    hostname: String,
    screen_on: Mutex<bool>,
    noise_mode: Mutex<String>,
    power_profile: Mutex<Option<String>>,
    events: Mutex<Vec<String>>,
    power_actions: Mutex<Vec<system::PowerAction>>,
}

impl Default for MockSystem {
    fn default() -> Self {
        Self {
            hostname: "owl".into(),
            screen_on: Mutex::new(true),
            noise_mode: Mutex::new("whisper".into()),
            power_profile: Mutex::new(Some("performance".into())),
            events: Mutex::new(Vec::new()),
            power_actions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl system::SystemExecutor for MockSystem {
    async fn stats(&self, _home: &std::path::Path) -> Result<system::SystemStats> {
        Ok(system::SystemStats {
            hostname: self.hostname.clone(),
            uptime_secs: 4200,
            cpu_pct: 12.5,
            cpu_temp_c: Some(51.2),
            gpu_temp_c: Some(44.0),
            gpu_power_w: Some(25.4),
            gpu_util_pct: Some(15),
            gpu_fan_pct: Some(30),
            nvme_temp_c: Some(41.5),
            ram_used_mib: 12000,
            ram_total_mib: 32000,
            ram_pct: 38,
            zram_used_mib: 1024,
            power_profile: self.power_profile.lock().unwrap().clone(),
            screen_on: *self.screen_on.lock().unwrap(),
            noise_mode: self.noise_mode.lock().unwrap().clone(),
            fans: vec![
                system::FanInfo {
                    channel: 1,
                    role: "aio".into(),
                    rpm: 1120,
                    pwm_pct: 40,
                    enable: 5,
                },
                system::FanInfo {
                    channel: 5,
                    role: "pump".into(),
                    rpm: 2650,
                    pwm_pct: 100,
                    enable: 5,
                },
            ],
            active_agents: 2,
        })
    }
    async fn set_noise_mode(&self, _home: &std::path::Path, mode: &str) -> Result<()> {
        self.events.lock().unwrap().push(format!("mode:{mode}"));
        *self.noise_mode.lock().unwrap() = mode.to_owned();
        let screen_on = *self.screen_on.lock().unwrap();
        if !screen_on {
            *self.power_profile.lock().unwrap() = Some(
                match mode {
                    "whisper" => "power-saver",
                    "quiet" => "balanced",
                    _ => "performance",
                }
                .into(),
            );
        }
        Ok(())
    }
    async fn set_screen(&self, _home: &std::path::Path, state: &str) -> Result<()> {
        self.events.lock().unwrap().push(format!("screen:{state}"));
        let mut on = self.screen_on.lock().unwrap();
        *on = match state {
            "off" => false,
            "on" => true,
            "toggle" => !*on,
            _ => unreachable!(),
        };
        Ok(())
    }
    async fn power_profile(&self) -> Option<String> {
        self.power_profile.lock().unwrap().clone()
    }
    async fn screen_on(&self, _home: &std::path::Path) -> bool {
        *self.screen_on.lock().unwrap()
    }
    fn hostname(&self) -> String {
        self.hostname.clone()
    }
    fn read_noise_mode(&self, _home: &std::path::Path) -> String {
        self.noise_mode.lock().unwrap().clone()
    }
    async fn schedule_power(&self, action: system::PowerAction) -> Result<()> {
        self.power_actions.lock().unwrap().push(action);
        Ok(())
    }
}

struct Fixture {
    home: tempfile::TempDir,
    route: Router,
    mock: Arc<Mock>,
    system: Arc<MockSystem>,
    key: SigningKey,
}
#[test]
fn stt_silence_is_explicit_and_never_inserts_noise_into_the_draft() {
    for input in [
        json!({"text":"  "}),
        json!({"text":"noise","noSpeech":true}),
    ] {
        assert_eq!(
            stt_result(StatusCode::OK, input).unwrap(),
            json!({"text":"","noSpeech":true})
        );
    }
    assert_eq!(
        stt_result(StatusCode::OK, json!({"text":"Не."})).unwrap(),
        json!({"text":"Не.","noSpeech":false})
    );
    let busy = json!({"ok":false,"error":"stt_busy"});
    assert_eq!(
        stt_result(StatusCode::SERVICE_UNAVAILABLE, busy.clone()).unwrap(),
        busy
    );
}

#[test]
fn stt_postfix_rewrites_observed_glossary_terms_and_preserves_raw_text() {
    let home = tempfile::TempDir::new().unwrap();
    let profile = voice_profile::default_profile();
    let raw = "про ВТ клин Ап, про ванпасворд, в Апел Дижн нет 1СМТ, пересобрать АПК";
    let (fixed, matched) = voice_profile::fix_with_profile(raw, &profile, None);
    for expected in ["wt cleanup", "1Password", "appeal-decision", "AGENTS.md", "APK"] {
        assert!(
            fixed.contains(expected),
            "expected '{expected}' in '{fixed}' (matched={matched:?})"
        );
    }

    let mut payload = stt_result(
        StatusCode::OK,
        json!({"text":"проверь p2nd и ВТ клин Ап","inferenceMs":123}),
    )
    .unwrap();
    let entry = apply_stt_postfix(home.path(), &mut payload, None, Some(7)).unwrap();
    assert_eq!(payload["text"], "проверь p2p-frontend и wt cleanup");
    assert_eq!(payload["rawText"], "проверь p2nd и ВТ клин Ап");
    assert_eq!(payload["noSpeech"], false);
    assert_eq!(payload["inferenceMs"], 123);
    assert_eq!(payload["historyId"], entry.id);
    assert_eq!(payload["epoch"], 7);
    assert!(entry.changed);
    assert_eq!(entry.raw, "проверь p2nd и ВТ клин Ап");
    assert_eq!(
        entry.deterministic_fix.as_deref(),
        Some("проверь p2p-frontend и wt cleanup")
    );
    assert!(!entry.matched_rules.is_empty());

    let mut unchanged = stt_result(StatusCode::OK, json!({"text":"чистый текст"})).unwrap();
    let entry2 = apply_stt_postfix(home.path(), &mut unchanged, None, None).unwrap();
    assert_eq!(unchanged["text"], "чистый текст");
    assert_eq!(unchanged["historyId"], entry2.id);
    assert!(unchanged.get("epoch").is_none());
    assert!(unchanged.get("rawText").is_none());
    assert!(unchanged.get("matchedRules").is_none());
    assert!(!entry2.changed);
}

fn registration(key: &SigningKey) -> Value {
    json!({"deviceId":"phone","publicKeySpkiB64":STANDARD.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes())})
}
impl Fixture {
    async fn new() -> Self {
        Self::with_gateway(None).await
    }
    async fn with_gateway(gateway: Option<Arc<rewrite::Gateway>>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        let mock = Arc::new(Mock::default());
        let system = Arc::new(MockSystem::default());
        let app = Service::new(
            home.path().into(),
            "private".into(),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            mock.clone(),
            system.clone(),
        )
        .unwrap();
        let fixture = Self {
            home,
            route: router(app, gateway),
            mock,
            system,
            key: SigningKey::from_slice(&[7; 32]).unwrap(),
        };
        fixture
            .call("/v1/auth/register-device", registration(&fixture.key), 200)
            .await;
        fixture
    }
    fn checkout(&self) -> (PathBuf, String) {
        let path = self.home.path().join("checkout");
        fs::create_dir(&path).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&path)
                .env_clear()
                .env("HOME", self.home.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "DEV-topic"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://git.example/group/sub/project.git",
        ]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.org",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ]);
        let sha = git(&["rev-parse", "HEAD"]);
        fs::write(
            self.home.path().join(".config/agents/work-repos.yaml"),
            REGISTRY.replace("/nonexistent/companion-test", path.to_str().unwrap()),
        )
        .unwrap();
        (path, sha)
    }

    async fn call(&self, path: &str, body: Value, status: u16) -> Value {
        let out = self.request(path, body, status).await;
        assert_eq!(out["ok"], status == 200);
        out
    }
    async fn request(&self, path: &str, body: Value, status: u16) -> Value {
        let request = Request::builder()
            .uri(path)
            .header("Authorization", AUTH)
            .header("X-Pairing-Token", "pair");
        let req = if body.is_null() {
            request.body(Body::empty()).unwrap()
        } else {
            request
                .method("POST")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let r = self.route.clone().oneshot(req).await.unwrap();
        let code = r.status();
        let out: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 8 * 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(code.as_u16(), status, "{path} {out}");
        out
    }
    async fn signed(&self, action: &str, target: &str, sha: &str) -> Value {
        let c = self
            .call(
                "/v1/auth/challenge",
                json!({"deviceId":"phone","action":action,"targetId":target,"expectedHeadSha":sha}),
                200,
            )
            .await;
        let payload = format!("{}|{action}|{target}|{sha}", c["nonce"].as_str().unwrap());
        assert_eq!(c["canonicalPayload"], payload);
        assert!(c["expiresAt"].as_u64().unwrap() > 0);
        let signature: Signature = self.key.sign(payload.as_bytes());
        json!({"deviceId":"phone","expectedHeadSha":sha,"nonce":c["nonce"],"signatureDerB64":STANDARD.encode(signature.to_der().as_bytes())})
    }
    async fn merge_request(&self) -> Value {
        self.signed("gitlab:merge_mr", "demo!42", SHA).await
    }
    async fn tag_request(&self) -> Value {
        let mut t = self
            .signed("gitlab:create_tag", "demo:release-1.0.1", DEV)
            .await;
        t["repo"] = json!("demo");
        t["ref"] = json!("dev");
        t["tagName"] = json!("release-1.0.1");
        t
    }
}
mod rewrite_api {
    use super::*;
    use tokio::net::TcpListener;

    const PATH: &str = "/v1/rewrite";

    async fn serve(route: Router) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
        (port, server)
    }

    #[tokio::test]
    async fn offline_edits_over_authenticated_http_preserve_literals_and_do_not_force_changes() {
        let f = Fixture::new().await;
        let (port, server) = serve(f.route).await;
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for (mode, input, expected) in [
            (
                "fix",
                "Эм, ну, поправь промт для Гиган, uh, не трогай API.",
                "поправь промпт для GigaAM, не трогай API.",
            ),
            (
                "fix",
                "Промт: `это промт` и /tmp/промт\n```sh\necho промт\n```\n",
                "Промпт: `это промт` и /tmp/промт\n```sh\necho промт\n```\n",
            ),
            (
                "fix",
                "Не меняй https://a/промт и промт.txt, --промт, my_промт",
                "Не меняй https://a/промт и промт.txt, --промт, my_промт",
            ),
            (
                "fix",
                "Ну и как бы ты это сделал?",
                "Ну и как бы ты это сделал?",
            ),
            (
                "rephrase",
                "Можешь проверить промт для Гиган?",
                "Проверь промпт для GigaAM.",
            ),
            (
                "rephrase",
                "Could you please keep --dry-run?",
                "Please keep --dry-run.",
            ),
            ("rephrase", "Можешь не менять v1?", "Можешь не менять v1?"),
        ] {
            let response = client
                .post(&url)
                .header("Authorization", AUTH)
                .json(&json!({"text":input,"mode":mode}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            let body = response.json::<Value>().await.unwrap();
            assert!(body["latencyMs"].is_u64());
            assert!(
                body["historyId"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
            assert_eq!(
                body,
                json!({
                    "text": expected,
                    "changed": input != expected,
                    "latencyMs": body["latencyMs"],
                    "route": "deterministic",
                    "historyId": body["historyId"],
                })
            );
        }
        let denied = client
            .post(&url)
            .json(&json!({"mode":"fix","text":"private"}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 401);
        let browser = client
            .post(&url)
            .header("Authorization", AUTH)
            .header("Origin", "https://example.org")
            .send()
            .await
            .unwrap();
        assert_eq!(browser.status(), 403);
        server.abort();
    }

    #[tokio::test]
    async fn invalid_requests_never_pass_options_to_the_backend() {
        let f = Fixture::new().await;
        for body in [
            json!({"mode":"fix","text":"x","model":"attacker"}),
            json!({"mode":"send","text":"x"}),
            json!({"text":"x"}),
            json!({"mode":"fix","text":null}),
        ] {
            assert_eq!(f.call(PATH, body, 400).await["error"], "invalid_request");
        }
        for text in [" \t\n", "a\0b"] {
            assert_eq!(
                f.call(PATH, json!({"mode":"fix","text":text}), 400).await["error"],
                "invalid_text"
            );
        }
        for len in [16385, 32769] {
            assert_eq!(
                f.call(PATH, json!({"mode":"fix","text":"a".repeat(len)}), 413)
                    .await["error"],
                "request_too_large"
            );
        }
    }

    #[tokio::test]
    async fn only_rephrase_uses_the_configured_model_and_rejects_drift_or_truncation() {
        let backend = Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer model-only");
                assert_eq!(body["model"], "test-model");
                assert_eq!(body["messages"][0]["role"], "system");
                assert_eq!(body["messages"][1]["role"], "user");
                assert_eq!(body["stream"], false);
                assert!(body.get("tools").is_none());
                let (output, reason) = match body["messages"][1]["content"].as_str().unwrap() {
                    "Пожалуйста, не меняй промпт 42" => {
                        ("Прошу, не меняй промпт 42", "stop")
                    }
                    "не меняй тег" => ("меняй тег", "stop"),
                    "НЕ делай push" => ("делай push", "stop"),
                    "не меняй тег 10" => ("не меняй тег 11", "stop"),
                    "print /tmp/a" => ("print /tmp/b", "stop"),
                    "long" => ("half", "length"),
                    "busy" => return StatusCode::TOO_MANY_REQUESTS.into_response(),
                    "error" => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [(header::CONNECTION, "close")],
                            "private provider info",
                        )
                            .into_response();
                    }
                    _ => panic!("unexpected model call"),
                };
                Json(json!({"choices":[{"message":{"content":output},"finish_reason":reason}]}))
                    .into_response()
            }),
        );
        let (port, server) = serve(backend).await;
        let gateway = rewrite::Gateway::new(port, "test-model".into(), Some("model-only".into()));
        let f = Fixture::with_gateway(Some(Arc::new(gateway))).await;
        let request = |text: &str| json!({"mode":"rephrase","text":text});
        let result = f
            .request(PATH, request("Пожалуйста, не меняй промт 42"), 200)
            .await;
        assert_eq!(result["text"], "Прошу, не меняй промпт 42");
        for text in [
            "не меняй тег",
            "НЕ делай push",
            "не меняй тег 10",
            "print /tmp/a",
            "long",
        ] {
            assert_eq!(
                f.call(PATH, request(text), 502).await["error"],
                "rewrite_invalid_response"
            );
        }
        assert_eq!(
            f.call(PATH, request("busy"), 429).await["error"],
            "rewrite_busy"
        );
        assert_eq!(
            f.call(PATH, request("error"), 503).await,
            json!({"ok":false,"error":"rewrite_unavailable"})
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(
            f.call(PATH, request("x"), 503).await["error"],
            "rewrite_unavailable"
        );
        let edit = f
            .request(PATH, json!({"text":"Гиган","mode":"fix"}), 200)
            .await;
        assert_eq!(edit["text"], "GigaAM");
    }

    #[tokio::test]
    async fn enhance_uses_omp_cli_and_enforces_path_preservation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("omp-stub");
        fs::write(
            &stub,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *DROP_PATH*) printf 'Разбери файл без пути.\\n' ;;\n\
               *) printf '```\\nРазбери MD-файл /home/q/42-appeal.md по апелляциям. Пока ничего не реализуй.\\n```\\n' ;;\n\
             esac\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        let app = Service::new(
            home.path().into(),
            "private".into(),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();
        let enhancer = Arc::new(rewrite::Enhancer::new(stub, "@smol".into()));
        let f = Fixture {
            home,
            route: router_with_enhancer(app, None, Some(enhancer)),
            mock: Arc::new(Mock::default()),
            system: Arc::new(MockSystem::default()),
            key: SigningKey::from_slice(&[7; 32]).unwrap(),
        };

        let ok = f
            .request(
                PATH,
                json!({"mode":"enhance","text":"/home/q/42-appeal.md разбери ндшник"}),
                200,
            )
            .await;
        assert_eq!(
            ok["text"],
            "Разбери MD-файл /home/q/42-appeal.md по апелляциям. Пока ничего не реализуй."
        );
        assert_eq!(ok["changed"], true);

        let dropped = f
            .call(
                PATH,
                json!({"mode":"enhance","text":"/home/q/42-appeal.md DROP_PATH"}),
                502,
            )
            .await;
        assert_eq!(dropped["error"], "rewrite_invalid_response");
    }

    #[tokio::test]
    async fn enhancer_isolates_system_prompt_guards_negations_and_exposes_voice_api() {
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("args.txt");
        let stub = dir.path().join("omp-stub");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" > '{}'\n\
                 case \"$*\" in\n\
                   *DROP_NEG*) printf 'Запушь изменения в dev.\\n' ;;\n\
                   *EXEC_REPLY*) printf 'Конечно, я всё уже исправил.\\n' ;;\n\
                   *DROP_IMG*) printf 'Посмотри дизайн.\\n' ;;\n\
                   *) printf 'Пофикси p2p-frontend и запусти рой агентов. Пока не пушь.\\n' ;;\n\
                 esac\n",
                captured.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        let app = Service::new(
            home.path().into(),
            "private".into(),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();
        let enhancer = Arc::new(rewrite::Enhancer::new(stub, "@smol".into()));
        let f = Fixture {
            home,
            route: router_with_enhancer(app, None, Some(enhancer)),
            mock: Arc::new(Mock::default()),
            system: Arc::new(MockSystem::default()),
            key: SigningKey::from_slice(&[7; 32]).unwrap(),
        };

        // 1. Profile auto-creates with default glossary and catalog.
        let prof = f
            .route
            .clone()
            .oneshot(
                Request::get("/v1/voice/profile")
                    .header("Authorization", AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prof.status(), 200);
        let prof_json: Value =
            serde_json::from_slice(&to_bytes(prof.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(prof_json["ok"], true);
        assert!(!prof_json["profile"]["glossary"].as_array().unwrap().is_empty());

        // 2. Deterministic dry-run fixes p2nd + роль-агентов and resolves repo from context.
        let det = f
            .call(
                "/v1/voice/test",
                json!({
                    "text": "разбери p2nd и запусти роль-агентов, пока не пушь",
                    "context": {"repo": "p2p-frontend", "harness": "agy"},
                    "skipLlm": true
                }),
                200,
            )
            .await;
        assert_eq!(det["resolvedRepo"], "p2p-frontend");
        assert!(det["enhanced"].as_str().unwrap().contains("p2p-frontend"));
        assert!(det["enhanced"].as_str().unwrap().contains("рой агентов"));
        assert!(det["systemPromptChars"].as_u64().unwrap() > 400);

        // 3. Live enhance passes isolation flags to omp and logs history.
        let ok = f
            .request(
                PATH,
                json!({
                    "mode": "enhance",
                    "text": "пофикси p2nd и роль-агентов, пока не пушь",
                    "context": {"repo": "p2p-frontend", "harness": "agy"}
                }),
                200,
            )
            .await;
        assert_eq!(ok["changed"], true);
        let args = fs::read_to_string(&captured).unwrap();
        for flag in [
            "--system-prompt",
            "--no-context-files",
            "--no-lsp",
            "--no-title",
            "--thinking",
        ] {
            assert!(args.contains(flag), "missing flag {flag} in {args}");
        }

        // 4. Guardrails block dropped negation, execution replies, and dropped [Image #N].
        assert_eq!(
            f.call(
                PATH,
                json!({"mode":"enhance","text":"DROP_NEG пока не пушь"}),
                502
            )
            .await["error"],
            "rewrite_invalid_response"
        );
        assert_eq!(
            f.call(PATH, json!({"mode":"enhance","text":"EXEC_REPLY"}), 502)
                .await["error"],
            "rewrite_invalid_response"
        );
        assert_eq!(
            f.call(
                PATH,
                json!({"mode":"enhance","text":"DROP_IMG [Image #1] посмотри"}),
                502
            )
            .await["error"],
            "rewrite_invalid_response"
        );

        // 5. History recorded the successful enhance run & glossary upsert works.
        let hist = f
            .route
            .clone()
            .oneshot(
                Request::get("/v1/voice/history?limit=10")
                    .header("Authorization", AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let hist_json: Value =
            serde_json::from_slice(&to_bytes(hist.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(hist_json["entries"].as_array().unwrap().len(), 1);
        assert_eq!(hist_json["entries"][0]["resolvedRepo"], "p2p-frontend");

        let upserted = f
            .call(
                "/v1/voice/glossary",
                json!({
                    "op": "upsert",
                    "entry": {
                        "canonical": "Worktrunk",
                        "aliases": ["ворктрунк"],
                        "repos": [],
                        "deterministic": true
                    }
                }),
                200,
            )
            .await;
        assert_eq!(upserted["ok"], true);
    }

    #[tokio::test]
    async fn enhance_prefers_gateway_injects_rich_context_and_falls_back_to_omp() {
        let dir = tempfile::tempdir().unwrap();
        let captured_sys = dir.path().join("sys-prompt.txt");
        let stub = dir.path().join("omp-stub");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   if [ \"$1\" = \"--system-prompt\" ]; then\n\
                     cp \"$2\" '{}'\n\
                     shift 2\n\
                     continue\n\
                   fi\n\
                   shift\n\
                 done\n\
                 printf 'Fallback OMP enhanced prompt. Пока не пушь.\\n'\n",
                captured_sys.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let captured_gw_system = Arc::new(Mutex::new(String::new()));
        let gw_cap = captured_gw_system.clone();
        let gw_backend = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let gw_cap = gw_cap.clone();
                async move {
                    *gw_cap.lock().unwrap() = body["messages"][0]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    Json(json!({
                        "choices": [{
                            "message": {"content": "Проверь ошибку сборки из пропавшего тоста в ветке feat/skydive. Пока не пушь."},
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let (gw_port, gw_server) = serve(gw_backend).await;

        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        let app = Service::new(
            home.path().into(),
            "private".into(),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();
        let gateway = Arc::new(rewrite::Gateway::new(gw_port, "local-fast".into(), None));
        let enhancer = Arc::new(rewrite::Enhancer::new(stub, "@smol".into()));
        let f = Fixture {
            home,
            route: router_with_enhancer(app, Some(gateway), Some(enhancer)),
            mock: Arc::new(Mock::default()),
            system: Arc::new(MockSystem::default()),
            key: SigningKey::from_slice(&[7; 32]).unwrap(),
        };

        // Health reports gateway route + ring/handoff availability
        let health_res = f
            .route
            .clone()
            .oneshot(Request::get("/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health_res.status(), 200);
        let health_json: Value = serde_json::from_slice(
            &to_bytes(health_res.into_body(), 64 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(health_json["ok"], true);
        assert_eq!(health_json["enhancerRoute"], "gateway");
        assert_eq!(health_json["ringAvailable"], true);
        assert_eq!(health_json["handoffAvailable"], true);

        // Enhance prefers live gateway and injects branch/recentSummary/mode/vanishedContext/files/skills/styleHint
        let via_gw = f
            .request(
                PATH,
                json!({
                    "mode": "enhance",
                    "text": "посмотри что пропало слева, пока не пушь",
                    "context": {
                        "repo": "tern-companion",
                        "branch": "feat/skydive-companion",
                        "harness": "agy",
                        "mode": "code_prompt",
                        "recentSummary": "Updated /v1/rewrite handler",
                        "vanishedContext": "Toast: cargo check failed in src/ring.rs:42",
                        "files": ["src/rewrite.rs", "src/ring.rs"],
                        "skills": ["repository-testing"],
                        "styleHint": "ultra-compact bullet points"
                    }
                }),
                200,
            )
            .await;
        assert_eq!(via_gw["route"], "gateway");
        assert!(via_gw["historyId"].as_str().is_some_and(|s| !s.is_empty()));
        let sys_prompt = captured_gw_system.lock().unwrap().clone();
        for needle in [
            "branch: feat/skydive-companion",
            "recent: Updated /v1/rewrite handler",
            "mode: code_prompt",
            "vanishedContext",
            "cargo check failed in src/ring.rs:42",
            "files: src/rewrite.rs, src/ring.rs",
            "skills: repository-testing",
            "styleHint: ultra-compact bullet points",
        ] {
            assert!(
                sys_prompt.contains(needle),
                "expected '{needle}' in system prompt:\n{sys_prompt}"
            );
        }

        // Verify historyId is persisted and addressable via /v1/voice/feedback
        let hist_id = via_gw["historyId"].as_str().unwrap().to_owned();
        f.call(
            "/v1/voice/feedback",
            json!({"id": hist_id, "userFinal": "Проверь ошибку сборки. Не пушь."}),
            200,
        )
        .await;

        // Shut down gateway -> enhance gracefully falls back to omp and reports route="omp"
        gw_server.abort();
        let _ = gw_server.await;
        let via_omp = f
            .request(
                PATH,
                json!({
                    "mode": "enhance",
                    "text": "посмотри что пропало слева, пока не пушь",
                    "context": {
                        "branch": "feat/skydive-companion",
                        "mode": "command_note",
                        "vanishedContext": "Build warning: unused variable"
                    }
                }),
                200,
            )
            .await;
        assert_eq!(via_omp["route"], "omp");
        assert!(via_omp["historyId"].as_str().is_some_and(|s| !s.is_empty()));
        let omp_sys = fs::read_to_string(&captured_sys).unwrap();
        assert!(omp_sys.contains("mode: command_note"));
        assert!(omp_sys.contains("Build warning: unused variable"));
    }

    #[tokio::test]
    async fn ru_chat_mode_skips_dev_glossary_and_uses_dedicated_chat_prompt() {
        let captured_system = Arc::new(Mutex::new(String::new()));
        let captured_user = Arc::new(Mutex::new(String::new()));
        let cap_sys = captured_system.clone();
        let cap_usr = captured_user.clone();
        let gw_backend = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let cap_sys = cap_sys.clone();
                let cap_usr = cap_usr.clone();
                async move {
                    *cap_sys.lock().unwrap() = body["messages"][0]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    *cap_usr.lock().unwrap() = body["messages"][1]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    Json(json!({
                        "choices": [{
                            "message": {"content": "По АПК в этом году урожай нормальный получился."},
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let (gw_port, gw_server) = serve(gw_backend).await;

        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        // Even if a user profile has deterministic АПК->APK and p2nd->p2p-frontend,
        // RuChat must skip dev deterministic glossary completely.
        let mut profile = voice_profile::default_profile();
        profile.glossary.push(voice_profile::GlossaryEntry {
            canonical: "APK".into(),
            aliases: vec!["АПК".into()],
            repos: vec![],
            note: None,
            deterministic: true,
        });
        voice_profile::save_profile(home.path(), &profile).unwrap();

        let app = Service::new(
            home.path().into(),
            "private".into(),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();
        let gateway = Arc::new(rewrite::Gateway::new(gw_port, "local-fast".into(), None));
        let f = Fixture {
            home,
            route: router_with_enhancer(app, Some(gateway), None),
            mock: Arc::new(Mock::default()),
            system: Arc::new(MockSystem::default()),
            key: SigningKey::from_slice(&[7; 32]).unwrap(),
        };

        // 1. /v1/voice/test skipLlm in ru_chat keeps АПК & p2nd untouched, strips base fillers
        let dry = f
            .call(
                "/v1/voice/test",
                json!({
                    "text": "Ну, по АПК в этом году, эм, урожай p2nd",
                    "context": {"mode": "ru_chat", "repo": "demo"},
                    "skipLlm": true
                }),
                200,
            )
            .await;
        assert_eq!(dry["deterministicFix"], "по АПК в этом году, урожай p2nd");
        assert!(dry["matchedRules"].as_array().unwrap().is_empty());
        assert!(dry["resolvedRepo"].is_null());
        assert!(dry["systemPromptChars"].as_u64().unwrap() < 1200);

        // 2. Live /v1/rewrite in ru_chat sends clean chat prompt (no repos/skills/glossary/coding role)
        let ok = f
            .request(
                PATH,
                json!({
                    "mode": "enhance",
                    "text": "Короче, по АПК в этом году урожай нормальный получился",
                    "context": {"mode": "ru_chat", "repo": "demo"}
                }),
                200,
            )
            .await;
        assert_eq!(ok["text"], "По АПК в этом году урожай нормальный получился.");
        assert_eq!(captured_user.lock().unwrap().as_str(), "по АПК в этом году урожай нормальный получился");
        let sys = captured_system.lock().unwrap().clone();
        assert!(sys.contains("повседневных сообщений"));
        assert!(sys.chars().count() < 1200, "ru_chat prompt too long: {}", sys.chars().count());
        for forbidden in [
            "ИИ-агентов разработки",
            "Известные репозитории",
            "Установленные скиллы",
            "Персональный словарь STT",
            "Примеры стиля",
            "p2p-frontend",
        ] {
            assert!(
                !sys.contains(forbidden),
                "unexpected dev leakage '{forbidden}' in ru_chat system prompt:\n{sys}"
            );
        }

        // 3. Dev mode (code_prompt) covers STT + keyboard telegraph (Alt+E) and forbids unasked additions
        let dev_prompt = voice_profile::build_enhance_system_prompt(
            &voice_profile::default_profile(),
            &voice_profile::Catalog {
                repos: vec![],
                skills: vec![],
            },
            Some(&rewrite::RewriteContext {
                mode: Some(rewrite::EnhanceMode::CodePrompt),
                ..Default::default()
            }),
            None,
            &[],
        );
        assert!(dev_prompt.contains("Alt+E"));
        assert!(dev_prompt.contains("Не добавляй новых требований, вопросов или команд"));

        gw_server.abort();
    }

    #[tokio::test]
    async fn guardrails_preserve_relative_paths_filenames_multi_negations_and_reject_preambles() {
        let gw_backend = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let input = body["messages"][1]["content"].as_str().unwrap_or_default();
                let out = match input {
                    // Relative path & filename tests
                    s if s.contains("KEEP_FILES") => {
                        "Исправь баг в src/rewrite.rs, payments/webhook.ts:84 и FloatingAssistantService.java (см. Cargo.toml)."
                    }
                    s if s.contains("DROP_REL_PATH") => {
                        "Исправь баг в rewrite и FloatingAssistantService.java."
                    }
                    s if s.contains("DROP_JAVA_FILE") => {
                        "Исправь баг в src/rewrite.rs и сервисе."
                    }
                    s if s.contains("DROP_LINE_PATH") => {
                        "Исправь баг в webhook."
                    }
                    s if s.contains("CASUAL_SLASH") => {
                        "Улучши интерфейс и дизайн."
                    }
                    // Multi-guard negation tests
                    s if s.contains("KEEP_BOTH_GUARDS") => {
                        "Исправь баг в src/rewrite.rs. Тесты не трогай и не пушь."
                    }
                    s if s.contains("DROP_PUSH_KEEP_TOUCH") => {
                        "Исправь баг в src/rewrite.rs. Тесты не трогай."
                    }
                    s if s.contains("FLIP_PUSH_KEEP_TOUCH") => {
                        "Исправь баг в src/rewrite.rs. Тесты не трогай, потом запушь."
                    }
                    s if s.contains("DROP_TOUCH_KEEP_PUSH") => {
                        "Исправь баг в src/rewrite.rs. Не пушь."
                    }
                    s if s.contains("DROP_COMMIT_GUARD") => {
                        "Проверь diff и не пушь."
                    }
                    s if s.contains("DROP_DELETE_GUARD") => {
                        "Обнови ветку и оставь всё аккуратно."
                    }
                    s if s.contains("DROP_READONLY_GUARD") => {
                        "Изучи модуль и исправь проблемы."
                    }
                    s if s.contains("KEEP_ALL_CATEGORIES") => {
                        "Только анализ, без коммитов, без пуша, ничего не удаляй и не редактируй."
                    }
                    // Expanded preamble rejections
                    s if s.contains("PREAMBLE_VOT") => "Вот улучшенный промпт: проверь сборку.",
                    s if s.contains("PREAMBLE_ULUCH") => "Улучшенный промпт: проверь сборку.",
                    s if s.contains("PREAMBLE_VAR") => "Исправленный вариант: проверь сборку.",
                    s if s.contains("PREAMBLE_TXT") => "Исправленный текст: проверь сборку.",
                    s if s.contains("PREAMBLE_KON") => "Конечно! Проверь сборку.",
                    s if s.contains("PREAMBLE_HOR") => "Хорошо! Проверь сборку.",
                    s if s.contains("PREAMBLE_GOT") => "Готово! Проверь сборку.",
                    s if s.contains("PREAMBLE_SURE") => "Sure! Check the build.",
                    s if s.contains("PREAMBLE_HEREIS") => "Here is the improved prompt: check build.",
                    s if s.contains("PREAMBLE_HERES") => "Here's the edited message: check build.",
                    _ => "Проверь сборку.",
                };
                Json(json!({
                    "choices": [{
                        "message": {"content": out},
                        "finish_reason": "stop"
                    }]
                }))
            }),
        );
        let (gw_port, gw_server) = serve(gw_backend).await;
        let gateway = Arc::new(rewrite::Gateway::new(gw_port, "local-fast".into(), None));
        let f = Fixture::with_gateway(Some(gateway)).await;

        // Preserving relative paths & code filenames succeeds
        let ok_files = f
            .request(
                PATH,
                json!({
                    "mode": "enhance",
                    "text": "KEEP_FILES фикс в src/rewrite.rs, payments/webhook.ts:84, `FloatingAssistantService.java` и (Cargo.toml)."
                }),
                200,
            )
            .await;
        assert!(ok_files["text"].as_str().unwrap().contains("FloatingAssistantService.java"));

        // Casual non-code slash ("UI/UX") and non-code domain ("recent.design") are not falsely blocked
        f.request(
            PATH,
            json!({"mode": "enhance", "text": "CASUAL_SLASH проверь UI/UX на recent.design"}),
            200,
        )
        .await;

        // Dropping relative path, .java filename, or path:line fails with 502
        for text in [
            "DROP_REL_PATH фикс в src/rewrite.rs и FloatingAssistantService.java",
            "DROP_JAVA_FILE фикс в src/rewrite.rs и FloatingAssistantService.java",
            "DROP_LINE_PATH проверь payments/webhook.ts:84.",
        ] {
            assert_eq!(
                f.call(PATH, json!({"mode": "enhance", "text": text}), 502)
                    .await["error"],
                "rewrite_invalid_response",
                "expected 502 for: {text}"
            );
        }

        // Multi-guard negation: keeping both passes; dropping or flipping either fails with 502
        f.request(
            PATH,
            json!({"mode": "enhance", "text": "KEEP_BOTH_GUARDS src/rewrite.rs тесты не трогай и не пушь"}),
            200,
        )
        .await;
        for text in [
            "DROP_PUSH_KEEP_TOUCH src/rewrite.rs тесты не трогай и не пушь",
            "FLIP_PUSH_KEEP_TOUCH src/rewrite.rs тесты не трогай и не пушь",
            "DROP_TOUCH_KEEP_PUSH src/rewrite.rs тесты не трогай и не пушь",
            "DROP_COMMIT_GUARD без коммитов и не пушь",
            "DROP_DELETE_GUARD не удаляй ветку",
            "DROP_READONLY_GUARD только разбор модуля",
        ] {
            assert_eq!(
                f.call(PATH, json!({"mode": "enhance", "text": text}), 502)
                    .await["error"],
                "rewrite_invalid_response",
                "expected 502 for negation drop: {text}"
            );
        }
        f.request(
            PATH,
            json!({"mode": "enhance", "text": "KEEP_ALL_CATEGORIES только разбор, не коммить, не пушь, не удаляй и не трогай код"}),
            200,
        )
        .await;

        // Expanded preambles / execution replies are all rejected with 502
        for marker in [
            "PREAMBLE_VOT",
            "PREAMBLE_ULUCH",
            "PREAMBLE_VAR",
            "PREAMBLE_TXT",
            "PREAMBLE_KON",
            "PREAMBLE_HOR",
            "PREAMBLE_GOT",
            "PREAMBLE_SURE",
            "PREAMBLE_HEREIS",
            "PREAMBLE_HERES",
        ] {
            assert_eq!(
                f.call(PATH, json!({"mode": "enhance", "text": marker}), 502)
                    .await["error"],
                "rewrite_invalid_response",
                "expected 502 for preamble case {marker}"
            );
        }

        gw_server.abort();
    }

    #[tokio::test]
    async fn stt_endpoint_accepts_repo_and_epoch_applies_repo_glossary_and_returns_history_id() {
        let stt_backend = Router::new()
            .route("/health", get(|| async { Json(json!({"ok": true, "loaded": true})) }))
            .route(
                "/v1/stt",
                post(|| async {
                    Json(json!({
                        "text": "проверь репоспецифик терм",
                        "inferenceMs": 88,
                        "noSpeech": false
                    }))
                }),
            );
        let (stt_port, stt_server) = serve(stt_backend).await;

        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();

        // Add a deterministic repo-scoped glossary rule for repo "demo"
        let mut profile = voice_profile::default_profile();
        profile.glossary.push(voice_profile::GlossaryEntry {
            canonical: "RepoScopedTerm".into(),
            aliases: vec!["репоспецифик терм".into()],
            repos: vec!["demo".into()],
            note: None,
            deterministic: true,
        });
        voice_profile::save_profile(home.path(), &profile).unwrap();

        let app = Service::new_with_stt(
            home.path().into(),
            "private".into(),
            format!("http://127.0.0.1:{stt_port}"),
            auth::Pairing::new(Some("pair".into()), None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();
        let route = router_with_enhancer(app, None, None);

        // Call /v1/stt?repo=demo&epoch=42
        let req = Request::post("/v1/stt?repo=demo&epoch=42")
            .header("Authorization", AUTH)
            .header("Content-Type", "audio/wav")
            .body(Body::from(vec![0u8; 32]))
            .unwrap();
        let resp = route.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["text"], "проверь RepoScopedTerm");
        assert_eq!(body["rawText"], "проверь репоспецифик терм");
        assert_eq!(body["epoch"], 42);
        let history_id = body["historyId"].as_str().expect("historyId missing");
        assert!(!history_id.is_empty());

        // Verify history entry saved with resolvedRepo = "demo" and matching id
        let hist_resp = route
            .clone()
            .oneshot(
                Request::get("/v1/voice/history?limit=5")
                    .header("Authorization", AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let hist_json: Value =
            serde_json::from_slice(&to_bytes(hist_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(hist_json["entries"][0]["id"], history_id);
        assert_eq!(hist_json["entries"][0]["resolvedRepo"], "demo");

        // Health with no gateway/enhancer reports deterministic + live mock stt
        let health_resp = route
            .oneshot(Request::get("/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let health_json: Value = serde_json::from_slice(
            &to_bytes(health_resp.into_body(), 64 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(health_json["stt"]["loaded"], true);
        assert_eq!(health_json["enhancerRoute"], "deterministic");

        stt_server.abort();
    }
}
mod pairing {
    use super::*;
    use std::time::Instant;

    const CODE: &str = "002915";

    fn enable(f: &mut Fixture, age: u64) {
        let session = auth::Pairing::at(
            Some("pair".into()),
            Some(CODE),
            Instant::now() - Duration::from_secs(age),
        )
        .unwrap();
        let app = Service::new(
            f.home.path().into(),
            "private".into(),
            session,
            f.mock.clone(),
            f.system.clone(),
        )
        .unwrap();
        f.route = router(app, None);
    }

    fn body(code: &str, key: &SigningKey) -> Value {
        let mut r = registration(key);
        r["code"] = json!(code);
        r
    }

    async fn claim(f: &Fixture, body: Value) -> (u16, Value) {
        let req = Request::post("/v1/auth/pair-claim")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let r = f.route.clone().oneshot(req).await.unwrap();
        assert_eq!(r.headers()["cache-control"], "no-store");
        let status = r.status().as_u16();
        let reply: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 4096).await.unwrap()).unwrap();
        if status != 200 {
            assert!(reply.get("bearerToken").is_none());
        }
        (status, reply)
    }

    #[tokio::test]
    async fn private_control_only_opens_one_grant_and_never_clobbers_foreign_files() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut f = Fixture::new().await;
        let dir = f.home.path().join(".config/tern-companion");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("control.sock");
        let app = Service::new(
            f.home.path().into(),
            "private".into(),
            auth::Pairing::new(None, None).unwrap(),
            f.mock.clone(),
            f.system.clone(),
        )
        .unwrap();
        f.route = router(app.clone(), None);
        fs::write(&path, "owner").unwrap();
        assert!(control::bind(&app).await.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "owner");
        fs::remove_file(&path).unwrap();
        drop(control::bind(&app).await.unwrap());
        let socket = control::bind(&app).await.unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let service = tokio::spawn(control::serve(app, socket));
        let mut bad = tokio::net::UnixStream::connect(&path).await.unwrap();
        bad.write_all(b"PAIR 12345x\n").await.unwrap();
        bad.shutdown().await.unwrap();
        assert_eq!(bad.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(
            claim(&f, body(CODE, &f.key)).await.1["error"],
            "pairing_disabled"
        );
        let mut old = tokio::net::UnixStream::connect(&path).await.unwrap();
        old.write_all(b"PAIR 002915\n").await.unwrap();
        old.shutdown().await.unwrap();
        let mut reply = String::new();
        old.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "OK\n");
        let output = tokio::process::Command::new("scripts/pair-open.py")
            .env("HOME", f.home.path())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let code = stdout
            .lines()
            .nth(1)
            .unwrap()
            .strip_prefix("Pair link: tern://cockpit-pair?code=")
            .unwrap();
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|c| c.is_ascii_digit()));
        assert!(
            stdout
                == format!(
                    "Pair code: {}-{}\nPair link: tern://cockpit-pair?code={code}\n",
                    &code[..3],
                    &code[3..]
                )
        );
        assert!(!dir.join("pairing-code").exists());
        if code != CODE {
            assert_eq!(
                claim(&f, body(CODE, &f.key)).await.1["error"],
                "invalid_pairing_code"
            );
        }
        let (status, response) = claim(&f, body(code, &f.key)).await;
        assert_eq!(status, 200);
        assert_eq!(response["bearerToken"], "private");
        assert_eq!(
            claim(&f, body(code, &f.key)).await.1["error"],
            "pairing_disabled"
        );
        service.abort();
    }

    #[tokio::test]
    async fn normalized_code_claims_once_without_bearer_and_closes_legacy_grant() {
        let mut f = Fixture::new().await;
        enable(&mut f, 0);
        let dir = f.home.path().join(".config/tern-companion");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("pairing-code");
        fs::write(&file, CODE).unwrap();
        let mut req = body(" 0 02-915 ", &f.key);
        req["deviceId"] = json!("poco");
        let result = claim(&f, req.clone()).await;
        assert_eq!(
            result,
            (
                200,
                json!({"ok":true,"deviceId":"poco","bearerToken":"private"})
            )
        );
        assert!(!file.exists());
        let keys: Value = serde_json::from_slice(
            &fs::read(
                f.home
                    .path()
                    .join(".local/share/tern-companion/devices.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(keys["poco"], req["publicKeySpkiB64"]);
        assert_eq!(
            claim(&f, req).await,
            (403, json!({"ok":false,"error":"pairing_disabled"}))
        );
        f.call("/v1/auth/register-device", registration(&f.key), 403)
            .await;
    }

    #[tokio::test]
    async fn fifth_wrong_attempt_burns_grant_across_device_ids() {
        let mut f = Fixture::new().await;
        enable(&mut f, 0);
        for (n, wrong) in ["102915", "0029150", "00291", "002_915", "000000"]
            .iter()
            .enumerate()
        {
            let mut r = body(wrong, &f.key);
            r["deviceId"] = json!(format!("phone{n}"));
            let (status, result) = claim(&f, r).await;
            assert_eq!(status, 403);
            assert_eq!(
                result["error"],
                if n == 4 {
                    "pairing_locked"
                } else {
                    "invalid_pairing_code"
                }
            );
        }
        assert_eq!(
            claim(&f, body(CODE, &f.key)).await.1["error"],
            "pairing_disabled"
        );
    }

    #[tokio::test]
    async fn disabled_expired_and_legacy_first_never_return_bearer() {
        let mut f = Fixture::new().await;
        let req = body(CODE, &f.key);
        assert_eq!(claim(&f, req.clone()).await.0, 403);
        enable(&mut f, 600);
        assert_eq!(claim(&f, req.clone()).await.1["error"], "pairing_disabled");
        enable(&mut f, 0);
        f.call("/v1/auth/register-device", registration(&f.key), 200)
            .await;
        assert_eq!(claim(&f, req.clone()).await.0, 403);
        enable(&mut f, 590);
        assert_eq!(claim(&f, req).await.0, 200);
    }

    #[tokio::test]
    async fn strict_schema_validates_key_and_device_before_persistence() {
        let mut f = Fixture::new().await;
        enable(&mut f, 0);
        for (field, v, code) in [
            ("admin", json!(true), "invalid_request"),
            ("code", json!(2915), "invalid_request"),
            ("deviceId", json!("../x"), "invalid_device"),
            ("publicKeySpkiB64", json!("AA=="), "invalid_public_key"),
        ] {
            let mut req = body(CODE, &f.key);
            req[field] = v;
            let (status, result) = claim(&f, req).await;
            assert_eq!(status, 400);
            assert_eq!(result["error"], code);
        }
        assert_eq!(claim(&f, body(CODE, &f.key)).await.0, 200);
    }

    #[tokio::test]
    async fn explicit_rebind_revokes_old_key_and_pending_challenges() {
        let mut f = Fixture::new().await;
        enable(&mut f, 0);
        let old = f.merge_request().await;
        let replacement = SigningKey::from_slice(&[11; 32]).unwrap();
        assert_eq!(claim(&f, body(CODE, &replacement)).await.0, 200);
        assert_eq!(
            f.call(MR, old, 409).await["error"],
            "challenge_not_found_or_replayed"
        );
        f.call(MR, f.merge_request().await, 401).await;
        f.key = replacement;
        let repo = Service::new(
            f.home.path().into(),
            "private".into(),
            auth::Pairing::new(None, None).unwrap(),
            f.mock.clone(),
            f.system.clone(),
        )
        .unwrap();
        f.route = router(repo, None);
        let mut closed = mr();
        closed["state"] = json!("closed");
        f.mock.read("merge_requests/42", closed);
        assert_eq!(
            f.call(MR, f.merge_request().await, 409).await["error"],
            "mr_not_mergeable"
        );
        f.mock.done();
    }

    #[tokio::test]
    async fn concurrent_claims_have_exactly_one_winner() {
        let mut f = Fixture::new().await;
        enable(&mut f, 0);
        let (a, b) = tokio::join!(claim(&f, body(CODE, &f.key)), claim(&f, body(CODE, &f.key)));
        let mut statuses = [a.0, b.0];
        statuses.sort();
        assert_eq!(statuses, [200, 403]);
    }
}

fn mr() -> Value {
    json!({"iid":42,"state":"opened","source_branch":"DEV-topic","target_branch":"dev","draft":false,"title":"Title","source_project_id":4,"target_project_id":4,"sha":SHA,"head_pipeline":{"id":12,"sha":SHA,"status":"success"},"diff_refs":{"base_sha":DEV,"head_sha":SHA}})
}
fn job() -> Value {
    json!({"id":91,"name":"deploy","stage":"production","status":"manual","commit":{"id":SHA}})
}

#[tokio::test]
async fn registry_parsing_and_personal_repos_are_not_write_grants() {
    let f = Fixture::new().await;
    let personal = f.home.path().join(".config/tern-companion");
    fs::create_dir(&personal).unwrap();
    fs::write(personal.join("personal.yaml"),format!("version: 1\nrepos:\n  - id: mine\n    path: {}/dev/qol/workflow/mine\n    remote: https://git.example/a/b.git\n    forge: gitlab\n    default_branch: dev\n",f.home.path().display())).unwrap();
    let result = f.call("/v1/projects", Value::Null, 200).await;
    assert_eq!(result["projects"].as_array().unwrap().len(), 3);
    assert_eq!(result["projects"][0]["defaultBranch"], "dev");
    assert_eq!(result["projects"][0]["inventoryError"], "git_error");
    for id in ["mine", "other", "unknown"] {
        f.call(&format!("/v1/gitlab/mrs?repo={id}"), Value::Null, 403)
            .await;
    }
    fs::write(personal.join("personal.yaml"), "version: 1\nrepos: [broken").unwrap();
    f.call("/v1/gitlab/mrs?repo=demo", Value::Null, 500).await;
}
#[tokio::test]
async fn enrollment_is_guarded_immutable_private_and_persistent() {
    let f = Fixture::new().await;
    let path = f
        .home
        .path()
        .join(".local/share/tern-companion/devices.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let key = SigningKey::from_slice(&[9; 32]).unwrap();
    let mut second = registration(&key);
    second["deviceId"] = json!("another-phone");
    assert_eq!(
        f.call("/v1/auth/register-device", second, 403).await["error"],
        "pairing_disabled"
    );
    let reopened = Service::new(
        f.home.path().into(),
        "private".into(),
        auth::Pairing::new(Some("pair".into()), None).unwrap(),
        f.mock.clone(),
        f.system.clone(),
    )
    .unwrap();
    let f = Fixture {
        route: router(reopened, None),
        ..f
    };
    f.call("/v1/auth/register-device", registration(&key), 409)
        .await;
    f.call(
        "/v1/auth/register-device",
        json!({"deviceId":"phone","publicKeySpkiB64":"AA=="}),
        400,
    )
    .await;
    // Invalid requests do not consume the fresh grant. A successful rebind does.
    f.call("/v1/auth/register-device", registration(&f.key), 200)
        .await;
    f.call("/v1/auth/register-device", registration(&f.key), 403)
        .await;
    let reopened = Service::new(
        f.home.path().into(),
        "private".into(),
        auth::Pairing::new(None, None).unwrap(),
        f.mock.clone(),
        f.system.clone(),
    )
    .unwrap();
    let f = Fixture {
        route: router(reopened, None),
        ..f
    };
    f.call("/v1/auth/register-device", registration(&key), 403)
        .await;
    f.merge_request().await;
    for (uri, auth, code) in [
        ("/v1/projects", "wrong", 401),
        ("/v1/auth/register-device", AUTH, 403),
    ] {
        let req = Request::builder()
            .uri(uri)
            .method(if code == 401 { "GET" } else { "POST" })
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(Body::from(registration(&key).to_string()))
            .unwrap();
        assert_eq!(
            f.route
                .clone()
                .oneshot(req)
                .await
                .unwrap()
                .status()
                .as_u16(),
            code
        );
    }
}
#[tokio::test]
async fn tampering_device_action_target_sha_or_signature_fails_before_gitlab() {
    let f = Fixture::new().await;
    for (field, value, status) in [
        ("deviceId", "other", 403),
        ("expectedHeadSha", DEV, 403),
        ("signatureDerB64", "AA==", 401),
    ] {
        let original = f.merge_request().await;
        let mut s = original.clone();
        s[field] = json!(value);
        f.call(MR, s, status).await;
        f.call(MR, original, 409).await;
    }
    let mut invalid = f.merge_request().await;
    let sig: Signature = f.key.sign(b"not this payload");
    invalid["signatureDerB64"] = json!(STANDARD.encode(sig.to_der().as_bytes()));
    f.call(MR, invalid, 401).await;
    f.call(MR, f.signed("gitlab:play_job", "demo!42", SHA).await, 403)
        .await;
    f.call(MR, f.signed("gitlab:merge_mr", "demo!43", SHA).await, 403)
        .await;
    f.call("/v1/auth/challenge",json!({"deviceId":"phone","action":"gitlab:merge_mr","targetId":"demo!42","expectedHeadSha":"deadbee"}),400).await;
}
#[tokio::test]
async fn scoped_inventory_shares_list_cache_until_merge() {
    let f = Fixture::new().await;
    f.call("/v1/projects/missing", Value::Null, 404).await;
    let (path, sha) = f.checkout();
    let url = "/v1/projects/demo";
    let (one, list) = tokio::join!(
        f.call(url, Value::Null, 200),
        f.call("/v1/projects", Value::Null, 200)
    );
    assert!(one["fetchedAt"].as_u64().unwrap() > 0);
    assert_eq!(one["project"], list["projects"][0]);
    assert_eq!(one["project"]["worktrees"][0]["headSha"], sha);
    assert_eq!(one["project"]["worktrees"][0]["dirty"], false);
    fs::write(path.join("new"), "payload").unwrap();
    assert_eq!(f.call(url, Value::Null, 200).await, one);
    f.mock.read("merge_requests/42", mr());
    f.mock.expect(
        Put,
        "merge_requests/42/merge",
        json!({"sha":SHA}),
        json!({"iid":42,"state":"merged","target_branch":"dev","merge_commit_sha":SHA}),
    );
    f.mock
        .read("repository/branches/dev", json!({"commit":{"id":DEV}}));
    f.mock.list("repository/tags?per_page=100", json!([]));
    f.call(MR, f.merge_request().await, 200).await;
    assert_eq!(
        f.call(url, Value::Null, 200).await["project"]["worktrees"][0]["dirty"],
        true
    );
    f.mock.done();
}

#[tokio::test]
async fn merge_proves_target_green_head_reads_dev_and_rejects_replay() {
    let f = Fixture::new().await;
    f.mock.read("merge_requests/42", mr());
    f.mock.expect(
        Put,
        "merge_requests/42/merge",
        json!({"sha":SHA}),
        json!({"iid":42,"state":"merged","target_branch":"dev","merge_commit_sha":SHA}),
    );
    f.mock
        .read("repository/branches/dev", json!({"commit":{"id":DEV}}));
    f.mock.list(
        "repository/tags?per_page=100",
        json!([{"name":"release-1.3.8"},{"name":"v1.2.9"}]),
    );
    let body = f.merge_request().await;
    let result = f.call(MR, body.clone(), 200).await;
    assert_eq!(result["devHeadSha"], DEV);
    assert_eq!(result["suggestedNextTag"], "release-1.3.9");
    assert_eq!(
        f.call(MR, body, 409).await["error"],
        "challenge_not_found_or_replayed"
    );
    f.mock.done();
}
#[tokio::test]
async fn merge_rejects_wrong_target_draft_closed_stale_or_non_green() {
    let f = Fixture::new().await;
    for (field, value, status, code) in [
        ("target_branch", json!("main"), 403, "ref_not_allowed"),
        ("draft", json!(true), 409, "mr_not_mergeable"),
        ("state", json!("closed"), 409, "mr_not_mergeable"),
        ("sha", json!(DEV), 409, "stale_head_sha"),
        ("head_pipeline", Value::Null, 409, "pipeline_not_green"),
        (
            "head_pipeline",
            json!({"sha":SHA,"status":"failed"}),
            409,
            "pipeline_not_green",
        ),
        (
            "head_pipeline",
            json!({"sha":DEV,"status":"success"}),
            409,
            "stale_head_sha",
        ),
    ] {
        let mut item = mr();
        item[field] = value;
        f.mock.read("merge_requests/42", item);
        assert_eq!(
            f.call(MR, f.merge_request().await, status).await["error"],
            code
        );
    }
    f.mock.done();
}
#[tokio::test]
async fn tags_pin_verified_dev_sha_and_fetch_only_matching_ci() {
    let f = Fixture::new().await;
    let mut t = f.tag_request().await;
    t["ref"] = json!("main");
    f.call(TAG, t, 403).await;
    f.mock
        .read("repository/branches/dev", json!({"commit":{"id":SHA}}));
    f.call(TAG, f.tag_request().await, 409).await;
    f.mock
        .read("repository/branches/dev", json!({"commit":{"id":DEV}}));
    f.mock.expect(
        Post,
        "repository/tags",
        json!({"tag_name":"release-1.0.1","ref":DEV}),
        json!({"name":"release-1.0.1","commit":{"id":DEV}}),
    );
    f.mock.read(&format!("pipelines?scope=tags&ref=release%2D1%2E0%2E1&sha={DEV}&order_by=id&sort=desc&per_page=1"),json!([{"id":555,"ref":"release-1.0.1","sha":DEV,"status":"running"}]));
    assert_eq!(
        f.call(TAG, f.tag_request().await, 200).await["pipeline"]["id"],
        555
    );
    f.mock.done();
}
#[tokio::test]
async fn pipeline_all_jobs_and_play_guards() {
    let f = Fixture::new().await;
    f.mock.read(
        "pipelines/12",
        json!({"id":12,"ref":"dev","sha":SHA,"status":"manual"}),
    );
    let mut jobs = vec![job(); 112];
    jobs[0]["playable"] = json!(false);
    f.mock.list(
        "pipelines/12/jobs?include_retried=true&per_page=100",
        Value::Array(jobs),
    );
    let p = f
        .call("/v1/gitlab/pipelines/demo/12", Value::Null, 200)
        .await;
    assert_eq!(p["jobs"].as_array().unwrap().len(), 112);
    assert_eq!(p["jobs"][0]["playable"], false);
    assert_eq!(p["jobs"][1]["manual"], true);
    for (field, value) in [
        ("status", json!("running")),
        ("playable", json!(false)),
        ("commit", json!({"id":DEV})),
    ] {
        let mut j = job();
        j[field] = value;
        f.mock.read("jobs/91", j);
        f.call(JOB, f.signed("gitlab:play_job", "demo#91", SHA).await, 409)
            .await;
    }
    f.mock.read("jobs/91", job());
    let mut started = job();
    started["status"] = json!("pending");
    f.mock.expect(Post, "jobs/91/play", Value::Null, started);
    assert_eq!(
        f.call(JOB, f.signed("gitlab:play_job", "demo#91", SHA).await, 200)
            .await["status"],
        "pending"
    );
    f.mock.done();
}
#[tokio::test]
async fn push_challenge_checks_live_checkout_and_push_rechecks_after_signing() {
    let f = Fixture::new().await;
    let (path, sha) = f.checkout();
    let target = "demo:branch:DEV-topic";
    let challenge = |target: &str, head: &str| json!({"deviceId":"phone","action":"gitlab:push_mr","targetId":target,"expectedHeadSha":head});
    let url = "/v1/auth/challenge";
    for (id, head, status, error) in [
        ("demo", &sha, 400, "invalid_target"),
        ("other:branch:topic", &sha, 403, "repo_not_allowlisted"),
        ("demo:branch:dev", &sha, 400, "invalid_branch"),
        ("demo:branch:missing", &sha, 404, "worktree_not_found"),
        (target, &DEV.to_owned(), 409, "stale_head_sha"),
    ] {
        let result = f.call(url, challenge(id, head), status).await;
        assert_eq!(result, json!({"ok":false,"error":error}));
    }
    let mut req = f.signed("gitlab:push_mr", target, &sha).await;
    req["repo"] = json!("demo");
    req["branch"] = json!("DEV-topic");
    fs::write(path.join("untracked"), "new").unwrap();
    let dirty = json!({"ok":false,"error":"dirty_worktree"});
    assert_eq!(f.call(url, challenge(target, &sha), 409).await, dirty);
    assert_eq!(f.call("/v1/gitlab/push-mr", req, 409).await, dirty);
    assert!(f.mock.pushes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn push_pins_branch_and_sha_creates_or_reuses_same_project_mr() {
    let f = Fixture::new().await;
    let (_, sha) = f.checkout();
    let mut published = mr();
    published["sha"] = json!(sha);
    for branch in ["--force", "dev", "a;touch x", "../bad", "a:b"] {
        let mut req = f.merge_request().await;
        req["repo"] = json!("demo");
        req["branch"] = json!(branch);
        f.call("/v1/gitlab/push-mr", req, 400).await;
    }
    for create in [true, false] {
        f.mock.list(
            "merge_requests?state=opened&source_branch=DEV%2Dtopic&target_branch=dev&per_page=100",
            if create {
                json!([])
            } else {
                json!([published])
            },
        );
        if create {
            f.mock.expect(
                Post,
                "merge_requests",
                json!({"source_branch":"DEV-topic","target_branch":"dev","title":"DEV-topic"}),
                published.clone(),
            );
        }
        let mut req = f
            .signed("gitlab:push_mr", "demo:branch:DEV-topic", &sha)
            .await;
        req["repo"] = json!("demo");
        req["branch"] = json!("DEV-topic");
        assert_eq!(
            f.call("/v1/gitlab/push-mr", req, 200).await["created"],
            create
        );
    }
    assert_eq!(
        *f.mock.pushes.lock().unwrap(),
        vec![("DEV-topic".to_string(), sha); 2]
    );
    f.mock.done();
}
#[tokio::test]
async fn lists_mrs_and_never_labels_changed_diff_with_old_sha() {
    let f = Fixture::new().await;
    f.call("/v1/gitlab/mrs?repo=demo&state=bad", Value::Null, 400)
        .await;
    f.mock
        .list("merge_requests?state=opened&per_page=100", json!([mr()]));
    assert_eq!(
        f.call("/v1/gitlab/mrs?repo=demo&state=opened", Value::Null, 200)
            .await["mrs"][0]["headSha"],
        SHA
    );
    for changed in [false, true] {
        f.mock.read("merge_requests/42", mr());
        f.mock.list(
            "merge_requests/42/diffs?per_page=100",
            json!([{"new_path":"a","old_path":"a","diff":"т".repeat(33000)}]),
        );
        let mut after = mr();
        if changed {
            after["sha"] = json!(DEV)
        }
        f.mock.read("merge_requests/42", after);
        let diff = f
            .call(
                "/v1/gitlab/mrs/demo/42/diff",
                Value::Null,
                if changed { 409 } else { 200 },
            )
            .await;
        if !changed {
            assert_eq!(diff["truncated"], true);
            assert_eq!(diff["files"][0]["diff"].as_str().unwrap().len(), 65536);
        }
    }
    f.mock.done();
}

mod system_api {
    use super::*;

    const ZERO_SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    #[tokio::test]
    async fn stats_requires_bearer_and_returns_typed_host_telemetry() {
        let f = Fixture::new().await;
        let unauth = Request::get("/v1/system/stats").body(Body::empty()).unwrap();
        assert_eq!(
            f.route.clone().oneshot(unauth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let browser = Request::get("/v1/system/stats")
            .header("Authorization", AUTH)
            .header("Origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            f.route.clone().oneshot(browser).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        let stats = f.call("/v1/system/stats", Value::Null, 200).await;
        assert_eq!(stats["hostname"], "owl");
        assert_eq!(stats["uptimeSecs"], 4200);
        assert_eq!(stats["cpuPct"], 12.5);
        assert_eq!(stats["gpuUtilPct"], 15);
        assert_eq!(stats["ramUsedMib"], 12000);
        assert_eq!(stats["ramTotalMib"], 32000);
        assert_eq!(stats["ramPct"], 38);
        assert_eq!(stats["zramUsedMib"], 1024);
        assert_eq!(stats["powerProfile"], "performance");
        assert_eq!(stats["screenOn"], true);
        assert_eq!(stats["noiseMode"], "whisper");
        assert_eq!(stats["activeAgents"], 2);
        assert_eq!(stats["fans"].as_array().unwrap().len(), 2);
        assert_eq!(stats["fans"][0]["channel"], 1);
        assert_eq!(stats["fans"][0]["role"], "aio");
        assert_eq!(stats["fans"][0]["pwmPct"], 40);
        assert_eq!(stats["fans"][1]["role"], "pump");
    }

    #[tokio::test]
    async fn screen_and_noise_mode_validate_strictly_and_sequence_operations() {
        let f = Fixture::new().await;
        for (path, body, err) in [
            ("/v1/system/screen", json!({"state":"sleep"}), "invalid_state"),
            (
                "/v1/system/screen",
                json!({"state":"off","noiseMode":"turbo"}),
                "invalid_mode",
            ),
            (
                "/v1/system/screen",
                json!({"state":"off","extra":1}),
                "invalid_request",
            ),
            (
                "/v1/system/noise-mode",
                json!({"mode":"silent"}),
                "invalid_mode",
            ),
            (
                "/v1/system/noise-mode",
                json!({"mode":"quiet","extra":true}),
                "invalid_request",
            ),
        ] {
            assert_eq!(f.call(path, body, 400).await["error"], err);
        }
        assert!(f.system.events.lock().unwrap().is_empty());

        let off = f
            .call(
                "/v1/system/screen",
                json!({"state":"off","noiseMode":"quiet"}),
                200,
            )
            .await;
        assert_eq!(
            off,
            json!({"ok":true,"requested":"off","screenOn":false,"noiseMode":"quiet"})
        );
        assert_eq!(
            *f.system.events.lock().unwrap(),
            vec!["mode:quiet", "screen:off"]
        );

        let mode = f
            .call("/v1/system/noise-mode", json!({"mode":"whisper"}), 200)
            .await;
        assert_eq!(
            mode,
            json!({"ok":true,"noiseMode":"whisper","powerProfile":"power-saver"})
        );

        let toggled = f
            .call("/v1/system/screen", json!({"state":"toggle"}), 200)
            .await;
        assert_eq!(
            toggled,
            json!({"ok":true,"requested":"toggle","screenOn":true,"noiseMode":"whisper"})
        );

        let on = f
            .call("/v1/system/screen", json!({"state":"on"}), 200)
            .await;
        assert_eq!(on["screenOn"], true);
    }

    #[tokio::test]
    async fn device_check_requires_the_enrolled_key_and_cannot_authorize_power() {
        let f = Fixture::new().await;
        let url = "/v1/auth/verify-device";
        let check = f.signed("device_check", "phone", ZERO_SHA).await;
        let unauth = Request::post(url)
            .header("Content-Type", "application/json")
            .body(Body::from(check.to_string()))
            .unwrap();
        assert_eq!(
            f.route.clone().oneshot(unauth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            f.call(url, check.clone(), 200).await,
            json!({"ok":true,"deviceId":"phone"})
        );
        assert_eq!(
            f.call(url, check, 409).await["error"],
            "challenge_not_found_or_replayed"
        );

        // A phone with a new local key can still pass a local fingerprint
        // prompt. It must not pass the host check until explicitly re-paired.
        let mut stale = f.signed("device_check", "phone", ZERO_SHA).await;
        let payload = format!(
            "{}|device_check|phone|{ZERO_SHA}",
            stale["nonce"].as_str().unwrap()
        );
        let other = SigningKey::from_slice(&[42; 32]).unwrap();
        let sig: Signature = other.sign(payload.as_bytes());
        stale["signatureDerB64"] = json!(STANDARD.encode(sig.to_der().as_bytes()));
        assert_eq!(f.call(url, stale, 401).await["error"], "invalid_signature");

        let wrong_device = f.signed("device_check", "other", ZERO_SHA).await;
        assert_eq!(
            f.call(url, wrong_device, 403).await["error"],
            "challenge_binding_mismatch"
        );
        for action in ["poweroff", "reboot"] {
            let power = f
                .signed(&format!("system_{action}"), "phone", ZERO_SHA)
                .await;
            assert_eq!(
                f.call(url, power, 403).await["error"],
                "challenge_binding_mismatch"
            );
            let mut probe = f.signed("device_check", "owl", ZERO_SHA).await;
            probe["action"] = json!(action);
            assert_eq!(
                f.call("/v1/system/shutdown", probe, 403).await["error"],
                "challenge_binding_mismatch"
            );
        }
        assert!(f.system.power_actions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn shutdown_enforces_strict_p256_binding_and_never_loosens_gitlab() {
        let f = Fixture::new().await;
        let url = "/v1/system/shutdown";

        // Missing bearer -> 401
        let unauth = Request::post(url)
            .header("Content-Type", "application/json")
            .body(Body::from(json!({"action":"poweroff"}).to_string()))
            .unwrap();
        assert_eq!(
            f.route.clone().oneshot(unauth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // Missing signature fields -> 400
        assert_eq!(
            f.call(url, json!({"action":"poweroff"}), 400).await["error"],
            "invalid_request"
        );

        // Invalid action -> 400
        let mut bad_action = f.signed("system_poweroff", "owl", ZERO_SHA).await;
        bad_action["action"] = json!("hibernate");
        assert_eq!(f.call(url, bad_action, 400).await["error"], "invalid_action");

        // Unknown / forged nonce -> 409
        assert_eq!(
            f.call(
                url,
                json!({
                    "action": "poweroff",
                    "deviceId": "phone",
                    "nonce": "deadbeef",
                    "expectedHeadSha": ZERO_SHA,
                    "signatureDerB64": "AA=="
                }),
                409
            )
            .await["error"],
            "challenge_not_found_or_replayed"
        );

        // Invalid signature on real challenge -> 401
        let mut bad_sig = f.signed("system_poweroff", "owl", ZERO_SHA).await;
        bad_sig["action"] = json!("poweroff");
        bad_sig["signatureDerB64"] = json!("AA==");
        assert_eq!(f.call(url, bad_sig, 401).await["error"], "invalid_signature");

        // Cross-action / wrong-host binding mismatch -> 403
        let mut wrong_action = f.signed("system_reboot", "owl", ZERO_SHA).await;
        wrong_action["action"] = json!("poweroff");
        assert_eq!(
            f.call(url, wrong_action, 403).await["error"],
            "challenge_binding_mismatch"
        );

        let mut wrong_host = f.signed("system_poweroff", "other-host", ZERO_SHA).await;
        wrong_host["action"] = json!("poweroff");
        assert_eq!(
            f.call(url, wrong_host, 403).await["error"],
            "challenge_binding_mismatch"
        );

        let mut gitlab_sig = f.signed("gitlab:merge_mr", "owl", ZERO_SHA).await;
        gitlab_sig["action"] = json!("poweroff");
        assert_eq!(
            f.call(url, gitlab_sig, 403).await["error"],
            "challenge_binding_mismatch"
        );

        // System challenge MUST NOT work on GitLab endpoints
        f.call(MR, f.signed("system_poweroff", "demo!42", SHA).await, 403)
            .await;

        // Nothing executed so far
        assert!(f.system.power_actions.lock().unwrap().is_empty());

        // Valid signed poweroff succeeds and rejects replay
        let mut ok_off = f.signed("system_poweroff", "owl", ZERO_SHA).await;
        ok_off["action"] = json!("poweroff");
        assert_eq!(
            f.call(url, ok_off.clone(), 200).await,
            json!({"ok":true,"action":"poweroff","delaySecs":2})
        );
        assert_eq!(
            f.call(url, ok_off, 409).await["error"],
            "challenge_not_found_or_replayed"
        );

        // Valid signed reboot succeeds
        let mut ok_reboot = f.signed("system_reboot", "owl", ZERO_SHA).await;
        ok_reboot["action"] = json!("reboot");
        assert_eq!(
            f.call(url, ok_reboot, 200).await,
            json!({"ok":true,"action":"reboot","delaySecs":2})
        );
        assert_eq!(
            *f.system.power_actions.lock().unwrap(),
            vec![system::PowerAction::Poweroff, system::PowerAction::Reboot]
        );
    }
}

mod ring_api {
    use super::*;
    use std::time::Instant;

    #[test]
    fn ring_enforces_60s_ttl_dedup_byte_bound_and_privacy_filter() {
        let r = ring::Ring::default();
        let t0 = Instant::now();

        // Fail-closed privacy exclusions across source, title, and text
        for (source, title, text) in [
            ("nvim", ".env.production", "PORT=3000"),
            ("firefox", "Bitwarden Vault", "Login"),
            ("desktop", "1Password", "Unlock"),
            ("desktop", "KeePassXC", "Database"),
            ("terminal", "shell", "running ssh-add ~/.ssh/id_ed25519"),
            ("terminal", "gpg-agent", "sign commit"),
            ("android", "FLAG_SECURE", "hidden"),
            ("browser", "My Banking App", "Balance"),
            ("toast", "Auth", "Bearer eyJhbGciOi..."),
            ("curl", "Debug", "https://api.example?token=xyz"),
            ("editor", "Config", "client_secret = abc"),
            ("dialog", "Enter password", "please confirm"),
        ] {
            let res = r
                .push_at(
                    ring::PushRequest {
                        slot: ring::Slot::Left,
                        source: source.into(),
                        title: title.into(),
                        text: text.into(),
                        vanished: false,
                        epoch: None,
                    },
                    t0,
                )
                .unwrap();
            assert_eq!(
                res,
                ring::PushOutcome::SkippedPrivacy,
                "expected privacy skip for ({source}, {title}, {text})"
            );
        }
        assert!(r.recent_at(20, t0).is_empty());

        // Deduplication updates timestamp & vanished without duplicating entries
        let first = r
            .push_at(
                ring::PushRequest {
                    slot: ring::Slot::Left,
                    source: "hyprland".into(),
                    title: "cargo check".into(),
                    text: "error[E0308]: mismatched types".into(),
                    vanished: false,
                    epoch: Some(1),
                },
                t0,
            )
            .unwrap();
        let first_id = match first {
            ring::PushOutcome::Stored { id, count } => {
                assert_eq!(count, 1);
                id
            }
            _ => panic!("expected stored"),
        };

        let second = r
            .push_at(
                ring::PushRequest {
                    slot: ring::Slot::Left,
                    source: "hyprland".into(),
                    title: "cargo check".into(),
                    text: "error[E0308]: mismatched types".into(),
                    vanished: true,
                    epoch: Some(2),
                },
                t0 + Duration::from_secs(10),
            )
            .unwrap();
        match second {
            ring::PushOutcome::Stored { id, count } => {
                assert_eq!(id, first_id);
                assert_eq!(count, 1);
            }
            _ => panic!("expected deduped stored"),
        }
        let recent_mid = r.recent_at(10, t0 + Duration::from_secs(15));
        assert_eq!(recent_mid.len(), 1);
        assert_eq!(recent_mid[0].vanished, true);
        assert_eq!(recent_mid[0].epoch, Some(2));
        assert_eq!(recent_mid[0].age_sec, 5);

        // Expires strictly after 60s TTL (refreshed at t0+10s -> gone at t0+70s)
        assert!(r.recent_at(10, t0 + Duration::from_secs(70)).is_empty());
        assert_eq!(r.total_bytes(), 0);

        // 16 MiB bound evicts oldest entries cleanly
        let chunk = "x".repeat(4 * 1024 * 1024);
        for i in 0..5 {
            r.push_at(
                ring::PushRequest {
                    slot: ring::Slot::Center,
                    source: "capture".into(),
                    title: format!("frame-{i}"),
                    text: chunk.clone(),
                    vanished: false,
                    epoch: Some(i as u64),
                },
                t0 + Duration::from_secs(71 + i as u64),
            )
            .unwrap();
        }
        assert!(r.total_bytes() <= ring::MAX_BYTES);
        let kept = r.recent_at(10, t0 + Duration::from_secs(80));
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].title, "frame-4");
    }

    #[tokio::test]
    async fn ring_http_push_recent_spatial_query_privacy_and_purge() {
        let f = Fixture::new().await;

        // Requires Bearer auth & rejects Origin
        let unauth = Request::get("/v1/ring/recent").body(Body::empty()).unwrap();
        assert_eq!(
            f.route.clone().oneshot(unauth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let browser = Request::post("/v1/ring/purge")
            .header("Authorization", AUTH)
            .header("Origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            f.route.clone().oneshot(browser).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Privacy filter over HTTP
        let skipped = f
            .call(
                "/v1/ring/push",
                json!({
                    "slot": "left",
                    "source": "alacritty",
                    "title": ".env",
                    "text": "API_KEY=12345"
                }),
                200,
            )
            .await;
        assert_eq!(skipped, json!({"ok": true, "skipped": "privacy"}));

        // Push entries across left (vanished + non-vanished), right, and phone
        let p1 = f
            .call(
                "/v1/ring/push",
                json!({
                    "slot": "left",
                    "source": "dunst",
                    "title": "Build failed",
                    "text": "panic in src/ring.rs:88",
                    "vanished": true,
                    "epoch": 10
                }),
                200,
            )
            .await;
        assert_eq!(p1["count"], 1);
        assert!(p1["id"].as_str().is_some_and(|s| !s.is_empty()));

        f.call(
            "/v1/ring/push",
            json!({
                "slot": "left",
                "source": "kitty",
                "title": "Terminal",
                "text": "git status clean",
                "vanished": false,
                "epoch": 11
            }),
            200,
        )
        .await;

        f.call(
            "/v1/ring/push",
            json!({
                "slot": "right",
                "source": "browser",
                "title": "GitLab MR !42",
                "text": "Pipeline green on dev",
                "vanished": false
            }),
            200,
        )
        .await;

        f.call(
            "/v1/ring/push",
            json!({
                "slot": "phone",
                "source": "tern-android",
                "title": "Shared article",
                "text": "https://example.org/rust-tips",
                "vanished": true
            }),
            200,
        )
        .await;

        // Recent returns ttlSec=60 and entries newest-first
        let recent = f.call("/v1/ring/recent?limit=2", Value::Null, 200).await;
        assert_eq!(recent["ttlSec"], 60);
        assert_eq!(recent["entries"].as_array().unwrap().len(), 2);
        assert_eq!(recent["entries"][0]["slot"], "phone");

        // RU spatial query ("что только что пропало слева?") prioritizes vanished entry on left
        let q_left = f
            .call(
                "/v1/ring/query",
                json!({"query": "что только что пропало слева?"}),
                200,
            )
            .await;
        assert_eq!(q_left["detectedSlot"], "left");
        assert_eq!(q_left["best"]["title"], "Build failed");
        assert_eq!(q_left["best"]["vanished"], true);
        assert_eq!(q_left["matches"].as_array().unwrap().len(), 2);

        // EN spatial query ("what is on the right monitor") selects right slot
        let q_right = f
            .call(
                "/v1/ring/query",
                json!({"query": "what is on the right monitor?"}),
                200,
            )
            .await;
        assert_eq!(q_right["detectedSlot"], "right");
        assert_eq!(q_right["best"]["title"], "GitLab MR !42");

        // RU phone query ("что на телефоне") selects phone slot
        let q_phone = f
            .call(
                "/v1/ring/query",
                json!({"query": "что было на телефоне"}),
                200,
            )
            .await;
        assert_eq!(q_phone["detectedSlot"], "phone");
        assert_eq!(q_phone["best"]["title"], "Shared article");

        // Substring false-positive guard: "copyright" must not detect right slot
        assert_eq!(ring::detect_slot("copyright notice"), None);

        // Purge wipes RAM unconditionally
        let purged = f.call("/v1/ring/purge", json!({}), 200).await;
        assert_eq!(purged, json!({"ok": true, "purged": 4}));
        let after = f.call("/v1/ring/recent?limit=20", Value::Null, 200).await;
        assert!(after["entries"].as_array().unwrap().is_empty());
    }
}

mod handoff_api {
    use super::*;
    use std::time::Instant;

    #[test]
    fn handoff_queue_enforces_15m_ttl_and_32_item_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let store = handoff::HandoffStore::with_attachment_root(tmp.path().join("handoff"));
        let t0 = Instant::now();

        let created = store
            .enqueue_at(
                handoff::CreateHandoffRequest {
                    target: handoff::Target::Desktop,
                    kind: handoff::Kind::Note,
                    title: "old".into(),
                    text: "expires".into(),
                    source_device: Some("poco".into()),
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        let id0 = created.item.id;
        assert!(!created.deduplicated);
        assert_eq!(store.pending_at(handoff::Target::Desktop, t0).len(), 1);
        assert!(
            store
                .pending_at(handoff::Target::Desktop, t0 + Duration::from_secs(15 * 60))
                .is_empty()
        );
        assert_eq!(
            store
                .ack_at(&id0, t0 + Duration::from_secs(15 * 60))
                .unwrap_err(),
            Error(404, "not_found")
        );

        let t1 = t0 + Duration::from_secs(16 * 60);
        for i in 0..40 {
            store
                .enqueue_at(
                    handoff::CreateHandoffRequest {
                        target: handoff::Target::Phone,
                        kind: handoff::Kind::Recall,
                        title: format!("item-{i}"),
                        text: "body".into(),
                        ..Default::default()
                    },
                    t1 + Duration::from_secs(i),
                )
                .unwrap();
        }
        let pending = store.pending_at(handoff::Target::Phone, t1 + Duration::from_secs(80));
        assert_eq!(pending.len(), handoff::MAX_ITEMS);
        assert_eq!(pending[0].title, "item-8");
        assert_eq!(pending.last().unwrap().title, "item-39");
    }

    #[tokio::test]
    async fn handoff_push_pending_ack_and_ghost_copilot_glance_takeover_flow() {
        let f = Fixture::new().await;

        // Auth guard on handoff and glance
        for uri in ["/v1/handoff/pending?target=desktop", "/v1/agent/glance"] {
            let unauth = Request::get(uri).body(Body::empty()).unwrap();
            assert_eq!(
                f.route.clone().oneshot(unauth).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }

        // Create handoff items for desktop and phone
        let d_item = f
            .call(
                "/v1/handoff",
                json!({
                    "target": "desktop",
                    "kind": "open_and_analyze",
                    "title": "Check PR diff",
                    "text": "Review auth middleware",
                    "url": "https://git.example/group/sub/project/-/merge_requests/42",
                    "prompt": "Разбери diff и проверь инварианты",
                    "repo": "demo",
                    "sourceDevice": "poco-f6"
                }),
                200,
            )
            .await;
        let d_id = d_item["id"].as_str().unwrap().to_owned();

        let _p_item = f
            .call(
                "/v1/handoff",
                json!({
                    "target": "phone",
                    "kind": "url",
                    "title": "Deploy preview",
                    "text": "Open on phone",
                    "url": "https://preview.example/42"
                }),
                200,
            )
            .await;

        // Rejects dangerous javascript: URL
        assert_eq!(
            f.call(
                "/v1/handoff",
                json!({
                    "target": "desktop",
                    "kind": "url",
                    "title": "bad",
                    "text": "",
                    "url": "javascript:alert(1)"
                }),
                400,
            )
            .await["error"],
            "invalid_url"
        );

        // Pending isolates by target
        let desk_pending = f
            .call("/v1/handoff/pending?target=desktop", Value::Null, 200)
            .await;
        assert_eq!(desk_pending["items"].as_array().unwrap().len(), 1);
        assert_eq!(desk_pending["items"][0]["id"], d_id);
        assert_eq!(desk_pending["items"][0]["kind"], "open_and_analyze");
        assert_eq!(desk_pending["items"][0]["sourceDevice"], "poco-f6");

        let phone_pending = f
            .call("/v1/handoff/pending?target=phone", Value::Null, 200)
            .await;
        assert_eq!(phone_pending["items"].as_array().unwrap().len(), 1);
        assert_eq!(phone_pending["items"][0]["title"], "Deploy preview");

        // Ack removes item from pending; unknown id returns 404
        f.call(&format!("/v1/handoff/{d_id}/ack"), json!({}), 200)
            .await;
        let desk_after = f
            .call("/v1/handoff/pending?target=desktop", Value::Null, 200)
            .await;
        assert!(desk_after["items"].as_array().unwrap().is_empty());
        assert_eq!(
            f.call("/v1/handoff/deadbeef/ack", json!({}), 404).await["error"],
            "not_found"
        );

        // Ghost Co-Pilot Glance: initial state -> desktop update -> phone takeover/nudge -> heartbeat preserves -> ack clears
        let initial = f.call("/v1/agent/glance", Value::Null, 200).await;
        assert_eq!(initial["glance"]["active"], false);
        assert_eq!(initial["glance"]["takeoverRequested"], false);

        let active = f
            .call(
                "/v1/agent/glance",
                json!({
                    "active": true,
                    "title": "Fixing auth tests",
                    "step": "Running cargo test",
                    "targetPane": "tern:pane-2",
                    "previewText": "test result: ok",
                    "control": "agent"
                }),
                200,
            )
            .await;
        assert_eq!(active["glance"]["active"], true);
        assert_eq!(active["glance"]["control"], "agent");
        assert_eq!(active["glance"]["targetPane"], "tern:pane-2");

        // Phone requests takeover + nudge
        let taken = f
            .call(
                "/v1/agent/glance/takeover",
                json!({
                    "control": "human",
                    "nudge": "Стой, не пушь пока, проверь тесты"
                }),
                200,
            )
            .await;
        assert_eq!(taken["glance"]["control"], "human");
        assert_eq!(taken["glance"]["takeoverRequested"], true);
        assert_eq!(
            taken["glance"]["nudge"],
            "Стой, не пушь пока, проверь тесты"
        );

        // Concurrent desktop glance heartbeat preserves pending takeoverRequested + nudge
        let heartbeat = f
            .call(
                "/v1/agent/glance",
                json!({
                    "active": true,
                    "title": "Fixing auth tests",
                    "step": "Waiting for user",
                    "targetPane": "tern:pane-2",
                    "control": "human"
                }),
                200,
            )
            .await;
        assert_eq!(heartbeat["glance"]["takeoverRequested"], true);
        assert_eq!(
            heartbeat["glance"]["nudge"],
            "Стой, не пушь пока, проверь тесты"
        );

        // GET /v1/agent/glance reflects pending takeover
        let polled = f.call("/v1/agent/glance", Value::Null, 200).await;
        assert_eq!(polled["glance"]["takeoverRequested"], true);
        assert_eq!(polled["glance"]["nudge"], "Стой, не пушь пока, проверь тесты");

        // Desktop acks takeover -> clears one-shot flag & nudge
        let acked = f
            .call("/v1/agent/glance/ack-takeover", json!({}), 200)
            .await;
        assert_eq!(acked["glance"]["takeoverRequested"], false);
        assert!(acked["glance"]["nudge"].is_null());
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            handoff::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            handoff::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            handoff::sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[tokio::test]
    async fn handoff_idempotency_dedup_multimodal_fields_and_poll_compat() {
        let f = Fixture::new().await;

        let payload = json!({
            "idempotency_key": "ayu-bundle-001",
            "source": "ayugram",
            "target_mode": "split",
            "target_pane_id": "2847563317310",
            "target_cwd": "/home/q/dev/work/psc/frontend/p2p-frontend",
            "agent": "agy",
            "auto_submit": false,
            "text": "Order 184 639: 150 000 != 185 000",
            "locked_numbers": ["184 639", "150 000"],
            "origin": {
                "tg_chat_id": -1001234567890i64,
                "tg_msg_ids": [101, 102, 103],
                "tg_link": "tg://privatepost?channel=1234567890&post=101",
                "peer_name": "Tech Malaky",
                "tainted": true,
                "bundle_id": "bundle-uuid-1"
            }
        });

        let first = f.call("/v1/handoff", payload.clone(), 200).await;
        assert_eq!(first["deduplicated"], false);
        assert_eq!(first["target"], "desktop");
        assert_eq!(first["kind"], "open_and_analyze");
        assert_eq!(first["agent"], "agy");
        assert_eq!(first["auto_submit"], false);
        assert_eq!(first["source"], "ayugram");
        assert_eq!(first["target_mode"], "split");
        assert_eq!(first["origin"]["tg_chat_id"], "-1001234567890");
        assert_eq!(first["origin"]["tainted"], true);
        assert_eq!(first["locked_numbers"], json!(["184 639", "150 000"]));
        let id = first["id"].as_str().unwrap().to_owned();

        // Duplicate idempotency_key returns existing HandoffItem with deduplicated=true.
        let dup = f.call("/v1/handoff", payload.clone(), 200).await;
        assert_eq!(dup["deduplicated"], true);
        assert_eq!(dup["id"], id);

        // Non-destructive peek on /v1/handoff/pending (no ?target=) and backwards-compat /v1/handoff/poll.
        let p1 = f.call("/v1/handoff/pending", Value::Null, 200).await;
        assert_eq!(p1["items"].as_array().unwrap().len(), 1);
        let p2 = f.call("/v1/handoff/poll", Value::Null, 200).await;
        assert_eq!(p2["items"].as_array().unwrap().len(), 1);
        assert_eq!(p2["items"][0]["id"], id);

        // After ACK, replaying the same idempotency_key within 15m TTL still deduplicates without re-queuing.
        f.call(&format!("/v1/handoff/{id}/ack"), json!({}), 200)
            .await;
        let after_ack = f.call("/v1/handoff/pending", Value::Null, 200).await;
        assert!(after_ack["items"].as_array().unwrap().is_empty());

        let replay = f.call("/v1/handoff", payload, 200).await;
        assert_eq!(replay["deduplicated"], true);
        assert_eq!(replay["id"], id);
        let still_empty = f.call("/v1/handoff/pending", Value::Null, 200).await;
        assert!(still_empty["items"].as_array().unwrap().is_empty());

        // Reject invalid enum values for source / target_mode / agent.
        for bad in [
            json!({"text": "x", "source": "irc"}),
            json!({"text": "x", "target_mode": "destroy"}),
            json!({"text": "x", "agent": "bash"}),
        ] {
            assert_eq!(f.call("/v1/handoff", bad, 400).await["error"], "invalid_request");
        }
    }

    #[tokio::test]
    async fn handoff_binary_attachments_bidi_strip_limit_and_ack_ttl_cleanup() {
        let f = Fixture::new().await;
        let created = f
            .call(
                "/v1/handoff",
                json!({
                    "source": "android",
                    "text": "3 screenshots attached",
                    "idempotency_key": "att-test-1"
                }),
                200,
            )
            .await;
        let id = created["id"].as_str().unwrap().to_owned();

        // Upload attachment with raw UTF-8 BiDi RLO + path traversal in X-Filename.
        let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        let raw_evil_header =
            header::HeaderValue::from_bytes("../../etc/shot\u{202E}gnp.png".as_bytes()).unwrap();
        let upload_req = Request::builder()
            .method("POST")
            .uri(format!("/v1/handoff/{id}/attachments"))
            .header("Authorization", AUTH)
            .header("Content-Type", "image/png")
            .header("X-Filename", raw_evil_header)
            .body(Body::from(png_bytes.clone()))
            .unwrap();
        let upload_res = f.route.clone().oneshot(upload_req).await.unwrap();
        assert_eq!(upload_res.status(), StatusCode::CREATED);
        let meta: Value = serde_json::from_slice(
            &to_bytes(upload_res.into_body(), 64 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(meta["ok"], true);
        assert_eq!(meta["index"], 0);
        assert_eq!(meta["mime"], "image/png");
        assert_eq!(meta["bytes"], png_bytes.len());
        assert_eq!(meta["sha256"], handoff::sha256_hex(&png_bytes));
        let clean_name = meta["name"].as_str().unwrap();
        assert!(!clean_name.contains('\u{202E}'));
        assert!(!clean_name.contains(".."));
        assert!(!clean_name.contains('/'));
        assert_eq!(clean_name, "shotgnp.png");

        // Percent-encoded BiDi + traversal header is also neutralized.
        let pct_clean = handoff::sanitize_filename(
            Some("..%2F..%2Fshot%E2%80%AEgnp.png"),
            "image/png",
            2,
        );
        assert_eq!(pct_clean, "shotgnp.png");

        // Second upload with traversal-only filename falls back safely.
        let jpg_bytes = b"\xff\xd8\xff\xe0jpegdata".to_vec();
        let upload2 = Request::builder()
            .method("POST")
            .uri(format!("/v1/handoff/{id}/attachments"))
            .header("Authorization", AUTH)
            .header("Content-Type", "image/jpeg")
            .header("X-Filename", "../../../..")
            .body(Body::from(jpg_bytes.clone()))
            .unwrap();
        let res2 = f.route.clone().oneshot(upload2).await.unwrap();
        assert_eq!(res2.status(), StatusCode::CREATED);
        let meta2: Value =
            serde_json::from_slice(&to_bytes(res2.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(meta2["index"], 1);
        assert_eq!(meta2["name"], "attachment-1.jpg");

        // Check tmpfs dir mode 0700 and file mode 0600.
        let att_dir = f.home.path().join(".run/tern-companion-handoff").join(&id);
        assert!(att_dir.is_dir());
        assert_eq!(fs::metadata(&att_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(att_dir.join("0.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Pending lists attachments metadata.
        let pending = f.call("/v1/handoff/pending", Value::Null, 200).await;
        assert_eq!(pending["items"][0]["attachments"].as_array().unwrap().len(), 2);

        // Download streams exact raw bytes + Content-Type.
        let dl_req = Request::builder()
            .method("GET")
            .uri(format!("/v1/handoff/{id}/attachments/0"))
            .header("Authorization", AUTH)
            .body(Body::empty())
            .unwrap();
        let dl_res = f.route.clone().oneshot(dl_req).await.unwrap();
        assert_eq!(dl_res.status(), StatusCode::OK);
        assert_eq!(dl_res.headers()[header::CONTENT_TYPE], "image/png");
        let downloaded = to_bytes(dl_res.into_body(), 64 * 1024).await.unwrap();
        assert_eq!(downloaded.as_ref(), png_bytes.as_slice());

        // > 8 MiB upload is rejected with 413 request_too_large.
        let oversized = vec![0u8; handoff::MAX_ATTACHMENT_BYTES + 1];
        let over_req = Request::builder()
            .method("POST")
            .uri(format!("/v1/handoff/{id}/attachments"))
            .header("Authorization", AUTH)
            .header("Content-Type", "application/octet-stream")
            .body(Body::from(oversized))
            .unwrap();
        let over_res = f.route.clone().oneshot(over_req).await.unwrap();
        assert_eq!(over_res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // ACK removes item AND deletes tmpfs attachment dir.
        f.call(&format!("/v1/handoff/{id}/ack"), json!({}), 200)
            .await;
        assert!(!att_dir.exists());

        let dl_after = Request::builder()
            .method("GET")
            .uri(format!("/v1/handoff/{id}/attachments/0"))
            .header("Authorization", AUTH)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            f.route.clone().oneshot(dl_after).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // TTL expiry also deletes tmpfs attachment dir.
        let tmp = tempfile::tempdir().unwrap();
        let store = handoff::HandoffStore::with_attachment_root(tmp.path().join("ttl-test"));
        let t0 = Instant::now();
        let item = store
            .enqueue_at(
                handoff::CreateHandoffRequest {
                    text: "expires with attachment".into(),
                    idempotency_key: Some("ttl-key".into()),
                    ..Default::default()
                },
                t0,
            )
            .unwrap()
            .item;
        store
            .upload_attachment_at(&item.id, Some("image/png"), Some("a.png"), b"1234", t0)
            .unwrap();
        let ttl_dir = store.attachment_dir(&item.id);
        assert!(ttl_dir.is_dir());
        store.prune_expired(t0 + handoff::TTL);
        assert!(!ttl_dir.exists());
        // After 15m TTL, the same idempotency key creates a fresh item again.
        let recreated = store
            .enqueue_at(
                handoff::CreateHandoffRequest {
                    text: "fresh after ttl".into(),
                    idempotency_key: Some("ttl-key".into()),
                    ..Default::default()
                },
                t0 + handoff::TTL + Duration::from_secs(1),
            )
            .unwrap();
        assert!(!recreated.deduplicated);
        assert_ne!(recreated.item.id, item.id);
    }
}

mod decimal_digit_guard {
    use super::*;

    #[tokio::test]
    async fn enhance_route_enforces_decimal_digit_integrity_and_falls_back_in_test_enhance() {
        let gw_backend = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let input = body["messages"][1]["content"].as_str().unwrap_or_default();
                let out = match input {
                    s if s.contains("OK_THOUSAND") => {
                        "Проверь заказ 184639 на сумму 150000 ₽."
                    }
                    s if s.contains("MUTATE_NUM") => {
                        "Проверь заказ 184 639 на сумму 185 000 ₽."
                    }
                    s if s.contains("REORDER_NUM") => {
                        "Проверь сумму 150 000 по заказу 184 639."
                    }
                    s if s.contains("DROP_NUM") => {
                        "Проверь заказ 184 639."
                    }
                    s if s.contains("во-первых") => {
                        "/swarm Раскури с Астрой, пройдись по моим правилам OMP и Antigravity — найди рассинхрон.\n\n1. Найди проблемные пайплайны.\n2. Проанализируйте контрревью и сессии, где они уже использовались: дало ли это качество или нет?\n3. Найдите способ оптимизации моего флоу в рабочем репозитории.\n4. Найдите мои основные проблемы: где больше всего замедления и прочие проблемы."
                    }
                    s if s.contains("LIST_NUM_DRIFT") => {
                        "1. Проверь заказ 184 639.\n2. Проверь сумму 150 001 ₽."
                    }
                    _ => "ok",
                };
                Json(json!({
                    "choices": [{
                        "message": {"content": out},
                        "finish_reason": "stop"
                    }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, gw_backend).await.unwrap() });

        let gw = Arc::new(rewrite::Gateway::new(port, "local-fast".into(), None));
        let f = Fixture::with_gateway(Some(gw)).await;

        let ok = f
            .request(
                "/v1/rewrite",
                json!({"mode": "enhance", "text": "OK_THOUSAND заказ 184 639 на сумму 150 000 ₽"}),
                200,
            )
            .await;
        assert_eq!(ok["text"], "Проверь заказ 184639 на сумму 150000 ₽.");

        // Ordinal prose enhanced into a sequential Markdown numbered list passes.
        let owner_prompt = "/swarm Здаров, Раскури с Астрой, пройдись по моим правилам ОМП и антигравити найди рассинхрон - это во-первых, во-вторых, найди проблемные пайплайны, в-третьих проанализируйте контрревью, проанализируйте сессии, где они использовались уже, какой итог дало ли это качество или нет? Найдите способ оптимизации моего флоу в рабочем репозитории. Найдите мои основные проблемы, где у меня больше всего замедления и прочие проблемы.";
        let numbered_ok = f
            .request(
                "/v1/rewrite",
                json!({"mode": "enhance", "text": owner_prompt, "context": {"mode": "code_prompt"}}),
                200,
            )
            .await;
        assert!(numbered_ok["text"].as_str().unwrap().starts_with("/swarm "));
        assert!(numbered_ok["text"].as_str().unwrap().contains("1. Найди проблемные пайплайны."));

        for bad in [
            "MUTATE_NUM заказ 184 639 на сумму 150 000 ₽",
            "REORDER_NUM заказ 184 639 на сумму 150 000 ₽",
            "DROP_NUM заказ 184 639 на сумму 150 000 ₽",
            "LIST_NUM_DRIFT заказ 184 639 на сумму 150 000 ₽",
        ] {
            assert_eq!(
                f.call("/v1/rewrite", json!({"mode": "enhance", "text": bad}), 502)
                    .await["error"],
                "rewrite_invalid_response"
            );
        }

        // /v1/voice/test falls back cleanly to deterministicFix with guardrailError set.
        let fallback = f
            .request(
                "/v1/voice/test",
                json!({
                    "text": "MUTATE_NUM заказ 184 639 на сумму 150 000 ₽",
                    "skipLlm": false
                }),
                200,
            )
            .await;
        assert_eq!(fallback["ok"], false);
        assert_eq!(fallback["guardrailError"], "rewrite_invalid_response");
        assert!(fallback["enhanced"].as_str().unwrap().contains("150 000"));

        server.abort();
    }
}

mod workspace_api {
    use super::*;

    #[test]
    fn fish_history_cd_parser_rejects_shell_injection_and_worktrees() {
        let home = tempfile::tempdir().unwrap();
        let good_rel = home.path().join("dev/alpha");
        let good_abs = home.path().join("dev/beta");
        let worktree = home.path().join("dev/alpha/.worktrees/feat-x");
        let dot_git = home.path().join("dev/alpha/.git/hooks");
        let dot_ssh = home.path().join(".ssh");
        fs::create_dir_all(&good_rel).unwrap();
        fs::create_dir_all(&good_abs).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&dot_git).unwrap();
        fs::create_dir_all(&dot_ssh).unwrap();

        let history = format!(
            "- cmd: cd dev/alpha\n  when: 1700000100\n\
             - cmd: cd {abs}\n  when: 1700000200\n\
             - cmd: cd $(whoami)\n  when: 1700000900\n\
             - cmd: cd $HOME/dev/alpha\n  when: 1700000901\n\
             - cmd: cd `id`\n  when: 1700000902\n\
             - cmd: cd dev/alpha; rm -rf /\n  when: 1700000903\n\
             - cmd: cd dev/alpha | cat\n  when: 1700000904\n\
             - cmd: cd dev/alpha && echo hi\n  when: 1700000905\n\
             - cmd: cd dev/*\n  when: 1700000906\n\
             - cmd: cd dev/alph?\n  when: 1700000907\n\
             - cmd: cd dev/alpha/.worktrees/feat-x\n  when: 1700000908\n\
             - cmd: cd dev/alpha/.git/hooks\n  when: 1700000909\n\
             - cmd: cd ~/.ssh\n  when: 1700000910\n\
             - cmd: cd dev/does-not-exist\n  when: 1700000911\n\
             - cmd: cd -\n  when: 1700000912\n\
             - cmd: cd ..\n  when: 1700000913\n",
            abs = good_abs.display()
        );
        let parsed = workspace::parse_fish_history_dirs(home.path(), &history);
        let canon_rel = fs::canonicalize(&good_rel).unwrap();
        let canon_abs = fs::canonicalize(&good_abs).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains_key(&canon_rel));
        assert!(parsed.contains_key(&canon_abs));

        // Direct command checks for every forbidden token.
        for evil in [
            "cd $(pwd)",
            "cd $HOME",
            "cd `pwd`",
            "cd dev/alpha;ls",
            "cd dev/alpha|wc",
            "cd dev/alpha&",
            "cd dev/*",
            "cd dev/a?",
            "cd dev/alpha/.worktrees/feat-x",
            "cd dev/alpha\\nrm",
        ] {
            assert!(
                workspace::parse_fish_cd_cmd(home.path(), evil).is_none(),
                "expected rejection for: {evil}"
            );
        }
    }

    #[test]
    fn parses_tern_inspect_json_with_splits_and_agent_kind() {
        let sample = br#"{
          "sessions": [{
            "id": 1,
            "name": "Default",
            "tabs": [
              {
                "id": 100,
                "blocks": [
                  {"id": 1001, "title": "Left", "cwd": "/home/q", "program": "/bin/fish", "args": ["-l"], "exited": null},
                  {"id": 1002, "title": "Right", "cwd": "/home/q", "program": "omp", "args": [], "exited": null},
                  {"id": 1003, "title": "Dead", "cwd": "/home/q", "program": "/bin/fish", "args": [], "exited": 0}
                ]
              }
            ]
          }],
          "panes": [
            {"pane": 1001, "cwd": "/home/q", "title": "Ayugrama Fork", "working": true, "agent_kind": "agy"},
            {"pane": 1002, "cwd": "/home/q", "title": "OMP Run", "working": false, "omp_session_file": "/tmp/omp.jsonl"}
          ]
        }"#;
        let tabs = workspace::parse_tern_inspect(sample);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].tab_id, "100");
        assert_eq!(tabs[0].pane_id, "1001");
        assert_eq!(tabs[0].split_count, 2);
        assert!(tabs[0].working);
        assert!(tabs[0].is_agent);
        assert_eq!(tabs[0].agent_kind.as_deref(), Some("agy"));

        assert_eq!(tabs[1].pane_id, "1002");
        assert_eq!(tabs[1].split_count, 2);
        assert!(!tabs[1].working);
        assert!(tabs[1].is_agent);
        assert_eq!(tabs[1].agent_kind.as_deref(), Some("omp"));

        assert!(workspace::parse_tern_inspect(b"not-json").is_empty());
    }

    #[tokio::test]
    async fn workspace_targets_pins_home_first_merges_mru_catalog_and_persists_affinity() {
        let f = Fixture::new().await;
        let fish_dir = f.home.path().join(".local/share/fish");
        fs::create_dir_all(&fish_dir).unwrap();
        let mru_dir = f.home.path().join("dev/recent-dir");
        let repo_dir = f.home.path().join("dev/qol/workflow/my-tool");
        let wt_dir = repo_dir.join(".worktrees/feat-branch");
        fs::create_dir_all(&mru_dir).unwrap();
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();

        // Install a mock `tern` binary at `$HOME/.local/opt/tern-fork/tern` to verify
        // real subprocess invocation + secret env stripping + open_tabs parsing.
        let tern_dir = f.home.path().join(".local/opt/tern-fork");
        fs::create_dir_all(&tern_dir).unwrap();
        let mock_tern = tern_dir.join("tern");
        fs::write(
            &mock_tern,
            r#"#!/bin/sh
if [ -n "$TERN_COMPANION_TOKEN" ]; then exit 99; fi
printf '%s\n' '{"sessions":[{"id":1,"name":"Default","tabs":[{"id":77,"blocks":[{"id":801,"title":"Ayu","cwd":"/home/q","program":"/bin/fish","args":["-l"],"exited":null},{"id":802,"title":"P2P","cwd":"/home/q/dev/work/psc/frontend/p2p-frontend","program":"/bin/fish","args":["-l"],"exited":null}]}]}],"panes":[{"pane":801,"cwd":"/home/q","title":"Ayu","working":true,"agent_kind":"agy"},{"pane":802,"cwd":"/home/q/dev/work/psc/frontend/p2p-frontend","title":"P2P","working":false,"agent_kind":"agy"}]}'
"#,
        )
        .unwrap();
        fs::set_permissions(&mock_tern, fs::Permissions::from_mode(0o755)).unwrap();

        fs::write(
            fish_dir.join("fish_history"),
            format!(
                "- cmd: cd dev/recent-dir\n  when: 1790000001\n\
                 - cmd: cd dev/qol/workflow/my-tool/.worktrees/feat-branch\n  when: 1790000099\n\
                 - cmd: cd $(evil)\n  when: 1790000100\n"
            ),
        )
        .unwrap();

        // Set chat affinity via POST /v1/workspace/affinity.
        let set = f
            .call(
                "/v1/workspace/affinity",
                json!({
                    "tg_chat_id": "-100998877",
                    "cwd": "~/dev/qol/workflow/my-tool"
                }),
                200,
            )
            .await;
        assert_eq!(set["tg_chat_id"], "-100998877");
        let expected_cwd = repo_dir.display().to_string();
        assert_eq!(set["cwd"], expected_cwd);

        let affinity_path = f
            .home
            .path()
            .join(".local/state/tern-companion/chat_affinity.json");
        assert_eq!(
            fs::metadata(&affinity_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let res = f.call("/v1/workspace/targets", Value::Null, 200).await;
        let open_tabs = res["open_tabs"].as_array().unwrap();
        assert_eq!(open_tabs.len(), 2);
        assert_eq!(open_tabs[0]["tab_id"], "77");
        assert_eq!(open_tabs[0]["pane_id"], "801");
        assert_eq!(open_tabs[0]["working"], true);
        assert_eq!(open_tabs[0]["is_agent"], true);
        assert_eq!(open_tabs[0]["agent_kind"], "agy");
        assert_eq!(open_tabs[0]["split_count"], 2);
        assert_eq!(open_tabs[1]["pane_id"], "802");
        assert_eq!(open_tabs[1]["working"], false);

        let dirs = res["quick_dirs"].as_array().unwrap();
        assert!(!dirs.is_empty());
        assert_eq!(dirs[0]["label"], "~");
        assert_eq!(dirs[0]["kind"], "home");
        assert_eq!(dirs[0]["mru_score"], 100);
        assert_eq!(dirs[0]["path"], f.home.path().display().to_string());

        // Contains both Fish MRU dir and discovered catalog repo, zero .worktrees.
        let paths: Vec<&str> = dirs
            .iter()
            .filter_map(|d| d["path"].as_str())
            .collect();
        assert!(paths.iter().any(|p| p.ends_with("/dev/recent-dir")));
        assert!(paths.iter().any(|p| p.ends_with("/dev/qol/workflow/my-tool")));
        assert!(!paths.iter().any(|p| p.contains(".worktrees")));
        assert_eq!(res["chat_affinity"]["-100998877"], expected_cwd);

        // Verify work-repos.yaml GitLab allowlist is completely untouched (`other` still blocked).
        assert_eq!(
            f.call("/v1/gitlab/mrs/other/1/diff", Value::Null, 403).await["error"],
            "repo_not_allowlisted"
        );
    }
}

mod ingest_socket_api {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    async fn unix_http_request(
        sock: &std::path::Path,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut stream = UnixStream::connect(sock).await.unwrap();
        let mut raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        raw.push_str("\r\n");
        stream.write_all(raw.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("valid HTTP response");
        let head = std::str::from_utf8(&buf[..split]).unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, buf[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn ingest_socket_enforces_0600_stale_unlink_peercred_and_least_privilege_routes() {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/agents");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("work-repos.yaml"), REGISTRY).unwrap();
        let app = Service::new(
            home.path().into(),
            "private-master-secret".into(),
            auth::Pairing::new(None, None).unwrap(),
            Arc::new(Mock::default()),
            Arc::new(MockSystem::default()),
        )
        .unwrap();

        let run_dir = home.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let sock_path = run_dir.join("tern-companion-ingest.sock");

        // Pre-create a stale (unconnected) socket file to verify unlink-on-startup.
        {
            let _stale = tokio::net::UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());

        let uid = ingest::current_uid().unwrap();
        let listener = ingest::bind_at(&sock_path, uid).await.unwrap();
        assert_eq!(
            fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let router = ingest::router(app.clone(), None, None);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        // 1. Least-privilege allowed routes work WITHOUT Bearer token.
        let (st, body) = unix_http_request(&sock_path, "GET", "/v1/health", &[], b"").await;
        assert_eq!(st, 200);
        let health: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(health["ok"], true);

        let (st, body) =
            unix_http_request(&sock_path, "GET", "/v1/workspace/targets", &[], b"").await;
        assert_eq!(st, 200);
        let targets: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(targets["quick_dirs"][0]["label"], "~");

        let handoff_body = serde_json::to_vec(&json!({
            "idempotency_key": "sock-ingest-1",
            "source": "ayugram",
            "text": "Ingest socket handoff"
        }))
        .unwrap();
        let (st, body) = unix_http_request(
            &sock_path,
            "POST",
            "/v1/handoff",
            &[("Content-Type", "application/json")],
            &handoff_body,
        )
        .await;
        assert_eq!(st, 200);
        let created: Value = serde_json::from_slice(&body).unwrap();
        let id = created["id"].as_str().unwrap().to_owned();

        let (st, body) = unix_http_request(
            &sock_path,
            "POST",
            &format!("/v1/handoff/{id}/attachments"),
            &[("Content-Type", "image/png"), ("X-Filename", "shot.png")],
            b"\x89PNG\r\n\x1a\nraw",
        )
        .await;
        assert_eq!(st, 201);
        let att: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(att["index"], 0);

        let ring_body = serde_json::to_vec(&json!({
            "slot": "left",
            "source": "ayugram",
            "title": "Tech Malaky",
            "text": "Order 184 639"
        }))
        .unwrap();
        let (st, _) = unix_http_request(
            &sock_path,
            "POST",
            "/v1/ring/push",
            &[("Content-Type", "application/json")],
            &ring_body,
        )
        .await;
        assert_eq!(st, 200);

        // 2. Origin header rejected with 403.
        let (st, _) = unix_http_request(
            &sock_path,
            "GET",
            "/v1/health",
            &[("Origin", "https://evil.example")],
            b"",
        )
        .await;
        assert_eq!(st, 403);

        // 3. Privileged / read-back routes MUST return 404 on ingest socket!
        for (method, path) in [
            ("GET", "/v1/gitlab/mrs"),
            ("POST", "/v1/gitlab/mrs/demo/42/merge"),
            ("GET", "/v1/system/stats"),
            ("POST", "/v1/system/shutdown"),
            ("GET", "/v1/voice/profile"),
            ("GET", "/v1/handoff/pending"),
            ("GET", &format!("/v1/handoff/{id}/attachments/0")),
            ("POST", &format!("/v1/handoff/{id}/ack")),
            ("GET", "/v1/ring/recent"),
            ("GET", "/v1/projects"),
        ] {
            let (st, _) = unix_http_request(&sock_path, method, path, &[], b"").await;
            assert_eq!(st, 404, "expected 404 on ingest socket for {method} {path}");
        }
        server.abort();

        // 4. SO_PEERCRED UID mismatch drops connection before HTTP parsing (zero bytes read).
        let foreign_sock = run_dir.join("foreign-uid.sock");
        let foreign_listener = ingest::bind_at(&foreign_sock, uid.wrapping_add(1))
            .await
            .unwrap();
        let foreign_router = ingest::router(app, None, None);
        let foreign_server =
            tokio::spawn(async move { axum::serve(foreign_listener, foreign_router).await.unwrap() });

        let mut stream = UnixStream::connect(&foreign_sock).await.unwrap();
        let _ = stream
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let mut resp = Vec::new();
        let read_res = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp))
            .await
            .expect("peercred reject should close promptly");
        match read_res {
            Ok(n) => assert_eq!(n, 0, "mismatched UID must receive zero HTTP bytes"),
            Err(_) => {} // ConnectionReset / BrokenPipe is also expected on immediate drop
        }
        foreign_server.abort();
    }
}
