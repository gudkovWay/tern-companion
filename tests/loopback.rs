//! Opt in with `cargo test --offline --test loopback -- --ignored --nocapture`.
//! Requires both ports free and the host's cached models. Never attach to a running instance.
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};
const TOKEN: &str = "offline-loopback-test-only-not-a-real-token";
const API: &str = "http://127.0.0.1:7390/v1";
const WORKER: &str = "http://127.0.0.1:7391";

async fn start(mut cmd: Command, ready: &str) -> Child {
    let mut child = cmd
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep the pipe open: aiohttp can still be writing the second line of its banner.
    let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains(ready) {
                return;
            }
        }
        panic!("owned server exited before ready: {ready}");
    })
    .await
    .expect("server startup timeout");
    child
}
fn silent_wav(seconds: u32) -> Vec<u8> {
    let len = seconds * 32000;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + len).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(16000u32.to_le_bytes());
    wav.extend(32000u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(len.to_le_bytes());
    wav.resize(44 + len as usize, 0);
    wav
}
#[tokio::test]
#[ignore = "requires host offline GigaAM and Silero caches; opens owned loopback ports"]
async fn real_worker_preload_wav_pcm_vad_idle_and_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join(".config/agents");
    std::fs::create_dir_all(&cfg).unwrap();
    // Only the test worktree, never the owner's configured repositories.
    std::fs::write(cfg.join("work-repos.yaml"), format!(
        "version: 1\nrepos:\n  - id: fixture\n    path: {}\n    default_branch: main\n    forge: local\n",
        env!("CARGO_MANIFEST_DIR")
    )).unwrap();
    let mut rust = Command::new(env!("CARGO_BIN_EXE_tern-companion"));
    rust.env("HOME", dir.path())
        .env("TERN_COMPANION_TOKEN", TOKEN)
        .env("TERN_COMPANION_PAIRING_CODE", "000000")
        .env_remove("TERN_PAIRING_TOKEN");
    let mut companion = start(rust, "listening on 127.0.0.1:7390").await;
    let mut python = Command::new("stt-worker/gigaam_server.py");
    python
        .args(["--preload", "--idle-ttl", "3"])
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let mut worker = start(python, "127.0.0.1:7391").await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let health = || async {
        http.get(format!("{API}/health"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    // A leaked environment setting alone cannot enable pairing on an ordinary start.
    let response = http
        .post(format!("{API}/auth/pair-claim"))
        .json(&serde_json::json!({"code":"000000","deviceId":"phone","publicKeySpkiB64":"AA=="}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "pairing_disabled"
    );
    let initial = health().await;
    println!("preload: {initial}");
    assert_eq!(initial["stt"]["loaded"], true);
    for (url, mime, data, ms) in [
        (format!("{API}/stt"), "audio/pcm", Vec::new(), 0),
        (format!("{WORKER}/v1/stt"), "audio/wav", silent_wav(0), 0),
        (format!("{API}/stt"), "audio/pcm", vec![0; 320], 10),
        (
            format!("{API}/stt"),
            "audio/pcm",
            (0..16000u32)
                .flat_map(|i| ((i.wrapping_mul(2654435761) >> 20) as i16 - 2048).to_le_bytes())
                .collect(),
            1000,
        ),
        (format!("{WORKER}/v1/stt"), "audio/wav", silent_wav(1), 1000),
        (format!("{API}/stt"), "audio/wav", silent_wav(2), 2000),
        (
            format!("{API}/stt?format=pcm16le"),
            "application/octet-stream",
            vec![0; 32000],
            1000,
        ),
        (
            format!("{API}/stt"),
            "audio/pcm;rate=16000;channels=1",
            vec![0; 32000 * 18],
            18000,
        ),
    ] {
        let response = http
            .post(&url)
            .bearer_auth(TOKEN)
            .header("Content-Type", mime)
            .body(data)
            .send()
            .await
            .unwrap();
        let code = response.status();
        let body = response.json::<Value>().await.unwrap();
        println!("{url} {mime}: {code} {body}");
        assert_eq!(code, 200);
        assert_eq!(body["ok"], true);
        assert_eq!(body["durationMs"], ms);
        assert_eq!(body["noSpeech"], true);
        assert_eq!(body["text"], "");
        assert!(body["inferenceMs"].is_u64());
    }
    // Hold a real upload open without running concurrent model inference.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut upload = tokio::net::TcpStream::connect("127.0.0.1:7391")
            .await
            .unwrap();
        upload.write_all(b"POST /v1/stt HTTP/1.1\r\nHost: 127.0.0.1:7391\r\nContent-Type: audio/pcm\r\nContent-Length: 2\r\nExpect: 100-continue\r\n\r\n").await.unwrap();
        let mut ack = [0; 25];
        tokio::time::timeout(Duration::from_secs(3), upload.read_exact(&mut ack))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&ack, b"HTTP/1.1 100 Continue\r\n\r\n");
        let busy = http
            .post(format!("{API}/stt"))
            .bearer_auth(TOKEN)
            .header("Content-Type", "audio/pcm")
            .body(vec![0; 320])
            .send()
            .await
            .unwrap();
        assert_eq!(busy.status(), 429);
        assert_eq!(busy.json::<Value>().await.unwrap()["error"], "stt_busy");
        upload.write_all(&[0, 0]).await.unwrap();
        let mut status = [0; 12];
        tokio::time::timeout(Duration::from_secs(5), upload.read_exact(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");
    }
    for (mime, bytes, code) in [
        ("audio/pcm", vec![0], 400),
        ("audio/wav", vec![0; 24], 400),
        ("audio/pcm;rate=48000", vec![0; 32], 415),
        ("text/plain", vec![0; 10], 415),
    ] {
        let r = http
            .post(format!("{API}/stt"))
            .bearer_auth(TOKEN)
            .header("Content-Type", mime)
            .body(bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), code);
        assert_eq!(r.json::<Value>().await.unwrap()["ok"], false);
    }
    // Exercise expiry itself, not a polling loop.
    tokio::time::sleep(Duration::from_millis(3300)).await;
    let idle = health().await;
    println!("idle: {idle}");
    assert_eq!(idle["stt"]["loaded"], false);
    for url in [format!("{WORKER}/v1/stt"), format!("{API}/stt")] {
        let r = http
            .post(url)
            .bearer_auth(TOKEN)
            .header("Content-Encoding", "gzip")
            .header("Content-Type", "audio/wav")
            .body(silent_wav(1))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 415);
    }
    let reloaded = http
        .post(format!("{API}/stt"))
        .bearer_auth(TOKEN)
        .header("Content-Type", "audio/wav")
        .body(silent_wav(1))
        .send()
        .await
        .unwrap();
    assert_eq!(reloaded.status(), 200);
    assert_eq!(health().await["stt"]["loaded"], true);
    let projects = http
        .get(format!("{API}/projects"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let trees = projects["projects"][0]["worktrees"].as_array().unwrap();
    assert!(trees.iter().any(|t| t["path"] == env!("CARGO_MANIFEST_DIR")
        && t["dirty"].is_boolean()
        && t["headSha"].as_str().is_some_and(|head| head.len() >= 40)));
    worker.kill().await.unwrap();
    assert_eq!(health().await["stt"]["ok"], false);
    assert_eq!(
        http.post(format!("{API}/stt"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    companion.kill().await.unwrap();
}

#[tokio::test]
#[ignore = "requires offline GigaAM and Silero caches"]
async fn bench_scores_omitted_negation_and_background_without_echoing_text() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("samples.jsonl");
    std::fs::write(dir.path().join("empty.wav"), silent_wav(1)).unwrap();
    std::fs::write(&manifest, "{\"wav\":\"empty.wav\",\"text\":\"Не отправляй\"}\n{\"wav\":\"empty.wav\",\"text\":\"\"}\n").unwrap();
    let output = Command::new("scripts/bench-stt.py")
        .arg(manifest)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let scores: Value = serde_json::from_slice(&output.stdout).unwrap();
    let baseline = &scores["baseline"];
    assert_eq!(baseline["wer"], 1.0);
    assert_eq!(baseline["cer"], 1.0);
    assert_eq!(baseline["negationRecall"], 0.0);
    assert_eq!(baseline["falseSpeech"], 0);
    assert_eq!(baseline["background"], 1);
    assert!(!scores.to_string().contains("отправляй"));
}

#[tokio::test]
#[ignore = "requires host venv and free loopback ports; runs the local supervisor with isolated HOME"]
async fn launcher_code_link_rotation_and_claim() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use p256::{ecdsa::SigningKey, pkcs8::EncodePublicKey};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    // Test the supervisor inside the suite's existing guard, with no production files or tokens.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg = home.join(".config/tern-companion");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("token"), TOKEN).unwrap();
    fs::create_dir_all(home.join("target/release")).unwrap();
    fs::create_dir(home.join("scripts")).unwrap();
    for file in ["scripts/local.py", "scripts/start-local.sh"] {
        fs::copy(file, home.join(file)).unwrap();
    }
    symlink(
        env!("CARGO_BIN_EXE_tern-companion"),
        home.join("target/release/tern-companion"),
    )
    .unwrap();
    symlink(
        std::env::current_dir().unwrap().join("stt-worker"),
        home.join("stt-worker"),
    )
    .unwrap();
    let isolated = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.current_dir(home)
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", home.join("run"))
            .env_remove("TERN_COMPANION_TOKEN")
            .env_remove("TERN_PAIRING_TOKEN")
            .env_remove("TERN_COMPANION_PAIRING_CODE");
        cmd
    };
    let mut proc = isolated("python3")
        .args(["scripts/local.py", "--pair", "--rotate-token"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(proc.stdout.as_mut().unwrap()).lines();
    let output = tokio::time::timeout(Duration::from_secs(60), async {
        let mut output = Vec::new();
        for _ in 0..3 {
            output.push(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("launcher exited before ready"),
            );
        }
        output
    })
    .await
    .unwrap();
    let read = |file: &str| fs::read_to_string(cfg.join(file)).unwrap();
    let code = read("pairing-code");
    let token = read("token");
    let legacy = read("pairing-token");
    assert!(token != TOKEN && token.len() == 48);
    assert!(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()));
    for file in ["pairing-code", "token", "pairing-token"] {
        assert_eq!(
            fs::metadata(cfg.join(file)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(
        output
            .iter()
            .all(|l| !l.contains(&token) && !l.contains(&legacy))
    );
    assert!(output[1] == format!("Pair code: {}-{}", &code[..3], &code[3..]));
    assert!(output[2] == format!("Pair link: tern://cockpit-pair?code={code}"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let key = SigningKey::from_slice(&[21; 32]).unwrap();
    let spki = STANDARD.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes());
    let request = || {
        client
            .post(format!("{API}/auth/pair-claim"))
            .json(&serde_json::json!({"code":code,"deviceId":"phone","publicKeySpkiB64":spki}))
    };
    let claimed = request().send().await.unwrap();
    assert_eq!(claimed.status(), 200);
    assert!(claimed.json::<Value>().await.unwrap()["bearerToken"] == token);
    assert!(!cfg.join("pairing-code").exists());
    assert_eq!(request().send().await.unwrap().status(), 403);
    assert_eq!(
        client
            .get(format!("{API}/projects"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert!(
        isolated("./scripts/start-local.sh")
            .arg("--stop")
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(15), proc.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!cfg.join("pairing-token").exists());
}
