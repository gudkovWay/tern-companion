//! Port of OpenTern 1eeee93 mobile_auth: Android Keystore SHA256withECDSA, DER signatures.
use crate::{App, Error, Reply, Result, matches_secret, projects::identifier};
use axum::{Json, extract::State, http::HeaderMap};
use base64::{Engine, engine::general_purpose::STANDARD};
use p256::{
    ecdsa::{Signature, VerifyingKey, signature::Verifier},
    pkcs8::DecodePublicKey,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

const STORE: Error = Error(500, "device_store_error");
const BAD_KEY: Error = Error(400, "invalid_public_key");
const BAD_SIG: Error = Error(401, "invalid_signature");
const TTL: Duration = Duration::from_secs(60);
const PAIR_TTL: Duration = Duration::from_secs(600);
const DISABLED: Error = Error(403, "pairing_disabled");

pub struct Pairing {
    legacy: Option<String>,
    code: Option<[u8; 6]>,
    expires: Instant,
    remaining: u8,
}

impl Pairing {
    pub fn new(legacy: Option<String>, code: Option<&str>) -> Result<Self> {
        Self::at(legacy, code, Instant::now())
    }

    pub fn at(legacy: Option<String>, code: Option<&str>, started: Instant) -> Result<Self> {
        let code = code
            .map(|s| {
                let digits: [u8; 6] = s.as_bytes().try_into().map_err(|_| DISABLED)?;
                if !digits.iter().all(u8::is_ascii_digit) {
                    return Err(DISABLED);
                }
                Ok(digits)
            })
            .transpose()?;
        Ok(Self {
            legacy,
            code,
            expires: started + PAIR_TTL,
            remaining: 5,
        })
    }

    fn burn_code(&mut self, app: &App) {
        if let Some(code) = self.code.take() {
            // In-memory revocation is authoritative even when file cleanup fails.
            let file = app.home.join(".config/tern-companion/pairing-code");
            if file
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() == 6)
                && fs::read(&file).is_ok_and(|bytes| bool::from(bytes.ct_eq(&code)))
            {
                let _ = fs::remove_file(file);
            }
        }
    }

    fn check(&mut self, app: &App, raw: &str) -> Result<()> {
        let expected = self.code.as_ref().ok_or(DISABLED)?;
        if Instant::now() >= self.expires {
            self.burn_code(app);
            return Err(DISABLED);
        }
        let mut input = [0u8; 6];
        let mut chars = raw.bytes().filter(|b| !matches!(b, b' ' | b'-'));
        for digit in &mut input {
            *digit = chars.next().unwrap_or_default();
        }
        let exact_length = chars.next().is_none();
        if bool::from(input.ct_eq(expected)) & exact_length {
            return Ok(());
        }
        self.remaining -= 1;
        if self.remaining == 0 {
            self.burn_code(app);
            return Err(Error(403, "pairing_locked"));
        }
        Err(Error(403, "invalid_pairing_code"))
    }
}

pub fn schedule_expiry(app: App) {
    tokio::spawn(async move {
        tokio::time::sleep(PAIR_TTL).await;
        if let Ok(mut pairing) = app.pairing.lock() {
            pairing.burn_code(&app);
        }
    });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Claim {
    code: String,
    device_id: String,
    public_key_spki_b64: String,
}

pub struct Devices {
    path: PathBuf,
    keys: Mutex<HashMap<String, String>>,
    pending: Mutex<HashMap<String, (Binding, Instant)>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registration {
    device_id: String,
    public_key_spki_b64: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Binding {
    device_id: String,
    action: String,
    target_id: String,
    expected_head_sha: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signed {
    device_id: String,
    nonce: String,
    pub expected_head_sha: String,
    signature_der_b64: String,
}

fn key(raw: &str) -> Result<VerifyingKey> {
    if raw.len() > 2048 {
        return Err(BAD_KEY);
    }
    VerifyingKey::from_public_key_der(&STANDARD.decode(raw).map_err(|_| BAD_KEY)?)
        .map_err(|_| BAD_KEY)
}
pub fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
impl Binding {
    fn payload(&self, nonce: &str) -> String {
        format!(
            "{nonce}|{}|{}|{}",
            self.action, self.target_id, self.expected_head_sha
        )
    }
}
impl Devices {
    pub fn open(path: PathBuf) -> Result<Self> {
        let keys: HashMap<String, String> = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.permissions().mode() & 0o777 == 0o600 => {
                serde_json::from_slice(&fs::read(&path).map_err(|_| STORE)?).map_err(|_| STORE)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            _ => return Err(STORE),
        };
        for (id, k) in &keys {
            if !identifier(id) || key(k).is_err() {
                return Err(STORE);
            }
        }
        Ok(Self {
            path,
            keys: Mutex::new(keys),
            pending: Mutex::default(),
        })
    }
    fn enroll(&self, r: Registration, allow_rebind: bool) -> Result<()> {
        if !identifier(&r.device_id) {
            return Err(Error(400, "invalid_device"));
        }
        key(&r.public_key_spki_b64)?;
        let mut keys = self.keys.lock().map_err(|_| STORE)?;
        if let Some(old) = keys.get(&r.device_id) {
            if old == &r.public_key_spki_b64 {
                return Ok(());
            }
            if !allow_rebind {
                return Err(Error(409, "device_key_conflict"));
            }
            // No outstanding request issued for the old installation may survive a rebind.
            self.pending
                .lock()
                .map_err(|_| STORE)?
                .retain(|_, (binding, _)| binding.device_id != r.device_id);
        }
        let dir = self.path.parent().ok_or(STORE)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|_| STORE)?;
        if dir.is_symlink()
            || fs::metadata(dir).map_err(|_| STORE)?.permissions().mode() & 0o022 != 0
        {
            return Err(STORE);
        }
        let mut next = keys.clone();
        next.insert(r.device_id, r.public_key_spki_b64);
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| STORE)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| STORE)?;
        tmp.write_all(&serde_json::to_vec(&next).map_err(|_| STORE)?)
            .map_err(|_| STORE)?;
        tmp.as_file().sync_all().map_err(|_| STORE)?;
        tmp.persist(&self.path).map_err(|_| STORE)?;
        *keys = next;
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| STORE)
    }
    fn validate(&self, b: &Binding) -> Result<()> {
        if !self
            .keys
            .lock()
            .map_err(|_| STORE)?
            .contains_key(&b.device_id)
        {
            return Err(Error(401, "unknown_device"));
        }
        if !matches!(
            b.action.as_str(),
            "gitlab:merge_mr"
                | "gitlab:create_tag"
                | "gitlab:play_job"
                | "gitlab:push_mr"
                | "device_check"
                | "system_poweroff"
                | "system_reboot"
        ) {
            return Err(Error(400, "invalid_action"));
        }
        if b.target_id.is_empty()
            || b.target_id.len() > 256
            || !b
                .target_id
                .bytes()
                .all(|v| v.is_ascii_graphic() && v != b'|')
        {
            return Err(Error(400, "invalid_target"));
        }
        if !valid_sha(&b.expected_head_sha) {
            return Err(Error(400, "invalid_sha"));
        }
        Ok(())
    }

    fn challenge(&self, b: Binding, now: Instant) -> Reply {
        let mut pending = self.pending.lock().map_err(|_| STORE)?;
        pending.retain(|_, (_, expiry)| *expiry > now);
        if pending.len() >= 1024
            || pending
                .values()
                .filter(|(k, _)| k.device_id == b.device_id)
                .count()
                >= 32
        {
            return Err(Error(429, "busy"));
        }
        let mut random = [0u8; 48];
        getrandom::fill(&mut random).map_err(|_| STORE)?;
        let nonce = hex::encode(&random[..32]);
        let expires = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| STORE)?
            + TTL)
            .as_millis() as u64;
        let reply = json!({
            "ok": true, "challengeId": hex::encode(&random[32..]),
            "nonce": nonce, "canonicalPayload": b.payload(&nonce), "expiresAt": expires
        });
        pending.insert(nonce, (b, now + TTL));
        Ok(Json(reply))
    }
    pub fn verify(&self, s: &Signed, action: &str, target: &str) -> Result<()> {
        // Consume under one lock before verification or any side effect, including on mismatch.
        let (b, expiry) = self
            .pending
            .lock()
            .map_err(|_| STORE)?
            .remove(&s.nonce)
            .ok_or(Error(409, "challenge_not_found_or_replayed"))?;
        if Instant::now() >= expiry {
            return Err(Error(410, "challenge_expired"));
        }
        if (
            b.device_id.as_str(),
            b.action.as_str(),
            b.target_id.as_str(),
            &b.expected_head_sha,
        ) != (s.device_id.as_str(), action, target, &s.expected_head_sha)
        {
            return Err(Error(403, "challenge_binding_mismatch"));
        }
        let keys = self.keys.lock().map_err(|_| STORE)?;
        let k = key(keys.get(&s.device_id).ok_or(Error(401, "unknown_device"))?)?;
        if s.signature_der_b64.len() > 512 {
            return Err(BAD_SIG);
        }
        let der = STANDARD.decode(&s.signature_der_b64).map_err(|_| BAD_SIG)?;
        let sig = Signature::from_der(&der).map_err(|_| BAD_SIG)?;
        k.verify(
            b.payload(&s.nonce).as_bytes(),
            &sig.normalize_s().unwrap_or(sig),
        )
        .map_err(|_| BAD_SIG)
    }
}

pub async fn register(
    State(app): State<App>,
    headers: HeaderMap,
    Json(r): Json<Registration>,
) -> Reply {
    let response = json!({"ok":true,"deviceId":r.device_id});
    tokio::task::spawn_blocking(move || {
        // Keep validation, durable enrollment and consumption in one critical section.
        let mut grant = app.pairing.lock().map_err(|_| STORE)?;
        let pairing = grant.legacy.as_deref().ok_or(DISABLED)?;
        if !matches_secret(&headers, "x-pairing-token", pairing) {
            return Err(Error(403, "forbidden"));
        }
        app.devices.enroll(r, false)?;
        grant.legacy = None;
        grant.burn_code(&app);
        Ok(())
    })
    .await
    .map_err(|_| STORE)??;
    Ok(Json(response))
}

pub async fn claim(State(app): State<App>, Json(req): Json<Claim>) -> Reply {
    tokio::task::spawn_blocking(move || {
        let mut grant = app.pairing.lock().map_err(|_| STORE)?;
        grant.check(&app, &req.code)?;
        let device_id = req.device_id;
        app.devices.enroll(
            Registration {
                device_id: device_id.clone(),
                public_key_spki_b64: req.public_key_spki_b64,
            },
            true,
        )?;
        grant.burn_code(&app);
        grant.legacy = None;
        Ok(Json(
            json!({"ok":true, "deviceId":device_id, "bearerToken":app.token}),
        ))
    })
    .await
    .map_err(|_| STORE)?
}

pub async fn issue(State(app): State<App>, Json(binding): Json<Binding>) -> Reply {
    app.devices.validate(&binding)?;
    if binding.action == "gitlab:push_mr" {
        crate::gitlab::preflight(&app, &binding.target_id, &binding.expected_head_sha).await?;
    }
    app.devices.challenge(binding, Instant::now())
}

/// Verify the enrolled key without authorizing any host action. The device
/// itself is the target and a power or GitLab challenge cannot be used here.
pub async fn verify_device(State(app): State<App>, Json(signed): Json<Signed>) -> Reply {
    app.devices
        .verify(&signed, "device_check", &signed.device_id)?;
    Ok(Json(json!({"ok": true, "deviceId": signed.device_id})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_challenge_is_not_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let devices = Devices::open(dir.path().join("devices.json")).unwrap();
        devices
            .keys
            .lock()
            .unwrap()
            .insert("phone".into(), String::new());
        let sha = "a".repeat(40);
        let b = Binding {
            device_id: "phone".into(),
            action: "gitlab:merge_mr".into(),
            target_id: "app!4".into(),
            expected_head_sha: sha.clone(),
        };
        let issued = devices.challenge(b, Instant::now() - TTL).unwrap();
        let s = Signed {
            device_id: "phone".into(),
            nonce: issued["nonce"].as_str().unwrap().into(),
            expected_head_sha: sha,
            signature_der_b64: String::new(),
        };
        assert_eq!(
            devices.verify(&s, "gitlab:merge_mr", "app!4"),
            Err(Error(410, "challenge_expired"))
        );
        assert_eq!(
            devices.verify(&s, "gitlab:merge_mr", "app!4"),
            Err(Error(409, "challenge_not_found_or_replayed"))
        );
    }
}
