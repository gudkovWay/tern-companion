//! Host telemetry, screen DPMS / noise-mode control, and biometric-signed power actions.
use crate::{App, Error, Reply, Result, auth::Signed};
use async_trait::async_trait;
use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    env, fs,
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const CACHE_TTL: Duration = Duration::from_millis(1500);
const MODE_TIMEOUT: Duration = Duration::from_secs(5);
const SCREEN_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_LIMIT: u64 = 64 * 1024;
const SHUTDOWN_DELAY_MS: u64 = 1500;
const SHUTDOWN_DELAY_SECS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Poweroff,
    Reboot,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FanInfo {
    pub channel: u8,
    pub role: String,
    pub rpm: u32,
    pub pwm_pct: u8,
    pub enable: u8,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStats {
    pub hostname: String,
    pub uptime_secs: u64,
    pub cpu_pct: f64,
    pub cpu_temp_c: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub gpu_power_w: Option<f64>,
    pub gpu_util_pct: Option<u32>,
    pub gpu_fan_pct: Option<u32>,
    pub nvme_temp_c: Option<f64>,
    pub ram_used_mib: u64,
    pub ram_total_mib: u64,
    pub ram_pct: u32,
    pub zram_used_mib: u64,
    pub power_profile: Option<String>,
    pub screen_on: bool,
    pub noise_mode: String,
    pub fans: Vec<FanInfo>,
    pub active_agents: u32,
}

#[async_trait]
pub trait SystemExecutor: Send + Sync {
    async fn stats(&self, home: &Path) -> Result<SystemStats>;
    async fn set_noise_mode(&self, home: &Path, mode: &str) -> Result<()>;
    async fn set_screen(&self, home: &Path, state: &str) -> Result<()>;
    async fn power_profile(&self) -> Option<String>;
    async fn screen_on(&self, home: &Path) -> bool;
    fn hostname(&self) -> String;
    fn read_noise_mode(&self, home: &Path) -> String;
    async fn schedule_power(&self, action: PowerAction) -> Result<()>;
}

#[derive(Default)]
struct CpuTracker {
    prev: Option<(u64, u64, Instant)>,
    last_pct: f64,
    sampled: bool,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct GpuStats {
    temp_c: Option<f64>,
    power_w: Option<f64>,
    util_pct: Option<u32>,
    fan_pct: Option<u32>,
}

#[derive(Clone)]
struct ProbeSnapshot {
    at: Instant,
    gpu: GpuStats,
    power_profile: Option<String>,
    monitors_state: Option<bool>,
}

pub struct HostSystem {
    proc_root: PathBuf,
    sys_root: PathBuf,
    cpu_state: std::sync::Mutex<CpuTracker>,
    probe_cache: tokio::sync::Mutex<Option<ProbeSnapshot>>,
}

impl HostSystem {
    pub fn new() -> Self {
        let proc_root = PathBuf::from("/proc");
        let prev = read_cpu_stat(&proc_root).map(|(t, i)| (t, i, Instant::now()));
        Self {
            proc_root,
            sys_root: PathBuf::from("/sys"),
            cpu_state: std::sync::Mutex::new(CpuTracker {
                prev,
                last_pct: 0.0,
                sampled: false,
            }),
            probe_cache: tokio::sync::Mutex::new(None),
        }
    }

    async fn sample_cpu_pct(&self) -> f64 {
        let need_cold_wait = {
            let guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.prev {
                Some((_, _, at)) => !guard.sampled && at.elapsed() < Duration::from_millis(80),
                None => true,
            }
        };
        if need_cold_wait {
            let seed = read_cpu_stat(&self.proc_root);
            if let Some((t, i)) = seed {
                let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.prev.is_none() {
                    guard.prev = Some((t, i, Instant::now()));
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let Some(curr) = read_cpu_stat(&self.proc_root) else {
            return 0.0;
        };
        let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.prev {
            Some((t1, i1, at)) if at.elapsed() >= Duration::from_millis(75) => {
                let pct = compute_cpu_pct((t1, i1), curr);
                guard.prev = Some((curr.0, curr.1, Instant::now()));
                guard.last_pct = pct;
                guard.sampled = true;
                pct
            }
            Some(_) => guard.last_pct,
            None => {
                guard.prev = Some((curr.0, curr.1, Instant::now()));
                0.0
            }
        }
    }

    async fn cached_probes(&self, home: &Path, lock_present: bool) -> ProbeSnapshot {
        let mut cache = self.probe_cache.lock().await;
        if let Some(snap) = cache.as_ref()
            && snap.at.elapsed() < CACHE_TTL
            && (lock_present || snap.monitors_state.is_some())
        {
            return snap.clone();
        }
        let gpu_fut = query_nvidia_smi();
        let profile_fut = query_power_profile();
        let monitors_fut = async {
            if lock_present {
                None
            } else {
                query_monitors_state(home).await
            }
        };
        let (gpu, power_profile, monitors_state) = tokio::join!(gpu_fut, profile_fut, monitors_fut);
        let snap = ProbeSnapshot {
            at: Instant::now(),
            gpu,
            power_profile,
            monitors_state,
        };
        *cache = Some(snap.clone());
        snap
    }

    async fn invalidate_cache(&self) {
        *self.probe_cache.lock().await = None;
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn sanitize_env(cmd: &mut Command) {
    cmd.env_remove("TERN_COMPANION_TOKEN")
        .env_remove("TERN_PAIRING_TOKEN")
        .env_remove("TERN_COMPANION_PAIRING_CODE");
}

async fn run_capture(
    mut cmd: Command,
    timeout: Duration,
    timeout_err: Error,
    fail_err: Error,
) -> Result<Vec<u8>> {
    sanitize_env(&mut cmd);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let task = async {
        let mut child = cmd.spawn().map_err(|_| fail_err)?;
        let mut out = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(PROBE_LIMIT + 1)
                .read_to_end(&mut out)
                .await
                .map_err(|_| fail_err)?;
        }
        let status = child.wait().await.map_err(|_| fail_err)?;
        if out.len() as u64 > PROBE_LIMIT || !status.success() {
            return Err(fail_err);
        }
        Ok(out)
    };
    tokio::time::timeout(timeout, task)
        .await
        .map_err(|_| timeout_err)?
}

fn resolve_runtime_dir() -> PathBuf {
    if let Some(val) = env::var_os("XDG_RUNTIME_DIR")
        && !val.is_empty()
    {
        let p = PathBuf::from(val);
        if p.is_absolute() {
            return p;
        }
    }
    if let Ok(meta) = fs::metadata("/proc/self") {
        let candidate = PathBuf::from(format!("/run/user/{}", meta.uid()));
        if candidate.is_dir() {
            return candidate;
        }
    }
    PathBuf::from("/tmp")
}

fn screen_off_lock_path(runtime_dir: &Path) -> PathBuf {
    if let Some(val) = env::var_os("SCREEN_OFF_RGB_LOCK")
        && !val.is_empty()
    {
        let p = PathBuf::from(val);
        if p.is_absolute() {
            return p;
        }
    }
    runtime_dir.join("screen-off-rgb.lock")
}

fn discover_hyprland_signature(runtime_dir: &Path) -> Option<String> {
    let env_sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    discover_hyprland_signature_with_env(runtime_dir, env_sig.as_deref())
}

fn discover_hyprland_signature_with_env(
    runtime_dir: &Path,
    env_sig: Option<&str>,
) -> Option<String> {
    let hypr_dir = runtime_dir.join("hypr");
    if let Some(sig) = env_sig
        && !sig.is_empty()
        && !sig.contains('/')
        && UnixStream::connect(hypr_dir.join(sig).join(".socket.sock")).is_ok()
    {
        return Some(sig.to_owned());
    }
    let entries = fs::read_dir(&hypr_dir).ok()?;
    let mut live: Vec<(bool, u64, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let sock = path.join(".socket.sock");
        if UnixStream::connect(&sock).is_err() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let lock = fs::read_to_string(path.join("hyprland.lock")).unwrap_or_default();
        let mut lines = lock.lines();
        let pid = lines
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        let is_primary_display = lines
            .next()
            .is_some_and(|display| display.trim() == "wayland-1");
        live.push((!is_primary_display, pid, name));
    }
    live.sort();
    live.into_iter().next().map(|(_, _, sig)| sig)
}

async fn query_nvidia_smi() -> GpuStats {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=temperature.gpu,power.draw,utilization.gpu,fan.speed",
        "--format=csv,noheader,nounits",
    ]);
    let Ok(bytes) = run_capture(
        cmd,
        PROBE_TIMEOUT,
        Error(504, "system_timeout"),
        Error(502, "system_error"),
    )
    .await
    else {
        return GpuStats::default();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return GpuStats::default();
    };
    parse_nvidia_smi(text)
}

async fn query_power_profile() -> Option<String> {
    let mut cmd = Command::new("powerprofilesctl");
    cmd.arg("get");
    let bytes = run_capture(
        cmd,
        PROBE_TIMEOUT,
        Error(504, "system_timeout"),
        Error(502, "system_error"),
    )
    .await
    .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

async fn query_monitors_state(home: &Path) -> Option<bool> {
    let runtime_dir = resolve_runtime_dir();
    let sig = discover_hyprland_signature(&runtime_dir)?;
    let script = home.join(".config/hypr/scripts/monitors.sh");
    let mut cmd = Command::new(script);
    cmd.arg("state")
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    let bytes = run_capture(
        cmd,
        PROBE_TIMEOUT,
        Error(504, "system_timeout"),
        Error(502, "system_error"),
    )
    .await
    .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    match text {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

fn parse_cpu_stat(content: &str) -> Option<(u64, u64)> {
    let line = content.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|s| s.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let total = vals.iter().take(8).copied().sum();
    Some((total, idle))
}

fn read_cpu_stat(proc_root: &Path) -> Option<(u64, u64)> {
    let content = fs::read_to_string(proc_root.join("stat")).ok()?;
    parse_cpu_stat(&content)
}

fn compute_cpu_pct(prev: (u64, u64), curr: (u64, u64)) -> f64 {
    let d_total = curr.0.saturating_sub(prev.0);
    let d_idle = curr.1.saturating_sub(prev.1);
    if d_total == 0 {
        return 0.0;
    }
    let busy = d_total.saturating_sub(d_idle) as f64;
    let pct = (busy * 100.0 / d_total as f64).clamp(0.0, 100.0);
    round1(pct)
}

fn parse_uptime(content: &str) -> u64 {
    content
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64)
        .unwrap_or(0)
}

fn parse_meminfo(content: &str) -> (u64, u64, u32) {
    let mut total_kib = 0u64;
    let mut avail_kib = None;
    let mut free_kib = 0u64;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => total_kib = val,
            "MemAvailable:" => avail_kib = Some(val),
            "MemFree:" => free_kib = val,
            _ => {}
        }
    }
    let avail = avail_kib.unwrap_or(free_kib);
    let used_kib = total_kib.saturating_sub(avail);
    let total_mib = total_kib / 1024;
    let used_mib = used_kib / 1024;
    let pct = if total_kib > 0 {
        ((used_kib.saturating_mul(100) + total_kib / 2) / total_kib).min(100) as u32
    } else {
        0
    };
    (used_mib, total_mib, pct)
}

fn parse_zram_mm_stat(content: &str) -> u64 {
    content
        .split_whitespace()
        .nth(2)
        .and_then(|s| s.parse::<u64>().ok())
        .map(|bytes| bytes / (1024 * 1024))
        .unwrap_or(0)
}

fn parse_nvidia_smi(output: &str) -> GpuStats {
    let Some(line) = output.lines().find(|l| !l.trim().is_empty()) else {
        return GpuStats::default();
    };
    let cols: Vec<&str> = line.split(',').map(str::trim).collect();
    let parse_f64 = |idx: usize| {
        cols.get(idx)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(round1)
    };
    let parse_u32 = |idx: usize| {
        cols.get(idx)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round() as u32)
    };
    GpuStats {
        temp_c: parse_f64(0),
        power_w: parse_f64(1),
        util_pct: parse_u32(2),
        fan_pct: parse_u32(3),
    }
}

fn default_fan_roles() -> Vec<(u8, String)> {
    vec![
        (1, "aio".into()),
        (3, "case".into()),
        (4, "case".into()),
        (5, "pump".into()),
    ]
}

fn parse_fans_conf(content: &str) -> Vec<(u8, String)> {
    let mut cleaned = String::new();
    for line in content.lines() {
        let code = line.split('#').next().unwrap_or("");
        cleaned.push_str(code);
        cleaned.push('\n');
    }
    let Some(start) = cleaned.find("FANS=(") else {
        return Vec::new();
    };
    let rest = &cleaned[start + "FANS=(".len()..];
    let Some(end) = rest.find(')') else {
        return Vec::new();
    };
    let block = &rest[..end];
    let mut fans = Vec::new();
    let mut chars = block.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            let mut token = String::new();
            for ch in chars.by_ref() {
                if ch == quote {
                    break;
                }
                token.push(ch);
            }
            let mut parts = token.split_whitespace();
            if let (Some(ch_s), Some(role)) = (parts.next(), parts.next())
                && let Ok(ch) = ch_s.parse::<u8>()
                && !role.is_empty()
            {
                fans.push((ch, role.to_owned()));
            }
        }
    }
    fans
}

fn read_hwmon(
    sys_root: &Path,
    configured_fans: &[(u8, String)],
) -> (Option<f64>, Option<f64>, Vec<FanInfo>) {
    let hwmon_root = sys_root.join("class/hwmon");
    let Ok(entries) = fs::read_dir(&hwmon_root) else {
        return (None, None, Vec::new());
    };
    let mut cpu_temp_c: Option<f64> = None;
    let mut nvme_temp_c: Option<f64> = None;
    let mut fans = Vec::new();
    let roles: Vec<(u8, String)> = if configured_fans.is_empty() {
        default_fan_roles()
    } else {
        configured_fans.to_vec()
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let name = name.trim();
        if name == "k10temp" {
            if let Some(c) = read_temp_c(&dir.join("temp1_input")) {
                cpu_temp_c = Some(c);
            }
        } else if name == "nvme" {
            if let Some(c) = read_temp_c(&dir.join("temp1_input")) {
                nvme_temp_c = Some(match nvme_temp_c {
                    Some(prev) => prev.max(c),
                    None => c,
                });
            }
        } else if name.starts_with("it8") && fans.is_empty() {
            for (channel, role) in &roles {
                let pwm_path = dir.join(format!("pwm{channel}"));
                if !pwm_path.exists() {
                    continue;
                }
                let pwm = read_u32(&pwm_path).unwrap_or(0).min(255);
                let pwm_pct = ((pwm * 100 + 127) / 255) as u8;
                let enable = read_u32(&dir.join(format!("pwm{channel}_enable")))
                    .unwrap_or(0)
                    .min(u8::MAX as u32) as u8;
                let rpm = read_u32(&dir.join(format!("fan{channel}_input"))).unwrap_or(0);
                fans.push(FanInfo {
                    channel: *channel,
                    role: role.clone(),
                    rpm,
                    pwm_pct,
                    enable,
                });
            }
        }
    }
    (cpu_temp_c, nvme_temp_c, fans)
}

fn read_temp_c(path: &Path) -> Option<f64> {
    let raw = fs::read_to_string(path).ok()?.trim().parse::<f64>().ok()?;
    Some(round1(raw / 1000.0))
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn count_active_agents(proc_root: &Path) -> u32 {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return 0;
    };
    let mut count = 0u32;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let Ok(comm) = fs::read_to_string(dir.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        if !matches!(comm, "omp" | "agy" | "claude") {
            continue;
        }
        if let Ok(stat) = fs::read_to_string(dir.join("stat"))
            && let Some((_, rest)) = stat.rsplit_once(')')
            && matches!(rest.split_whitespace().next(), Some("Z" | "X" | "x"))
        {
            continue;
        }
        let Ok(cmdline) = fs::read(dir.join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .collect();
        if args.is_empty() {
            continue;
        }
        if comm == "omp"
            && let Some(&arg1) = args.get(1)
            && (arg1 == b"host-serve" || arg1.starts_with(b"__omp_worker_"))
        {
            continue;
        }
        count = count.saturating_add(1);
    }
    count
}

fn valid_noise_mode(mode: &str) -> bool {
    matches!(mode, "whisper" | "quiet" | "auto")
}

fn resolve_state_home() -> Option<PathBuf> {
    let val = env::var_os("XDG_STATE_HOME")?;
    if val.is_empty() {
        return None;
    }
    let p = PathBuf::from(val);
    p.is_absolute().then_some(p)
}

fn read_noise_mode_from(home: &Path, state_home: Option<&Path>) -> String {
    let path = state_home
        .map(|s| s.join("pc-fans/screen-off-mode"))
        .unwrap_or_else(|| home.join(".local/state/pc-fans/screen-off-mode"));
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| valid_noise_mode(s))
        .unwrap_or_else(|| "whisper".to_owned())
}

#[async_trait]
impl SystemExecutor for HostSystem {
    async fn stats(&self, home: &Path) -> Result<SystemStats> {
        let runtime_dir = resolve_runtime_dir();
        let lock_present = screen_off_lock_path(&runtime_dir).exists();
        let (cpu_pct, probes) = tokio::join!(
            self.sample_cpu_pct(),
            self.cached_probes(home, lock_present)
        );
        let hostname = self.hostname();
        let uptime_secs = fs::read_to_string(self.proc_root.join("uptime"))
            .ok()
            .map(|s| parse_uptime(&s))
            .unwrap_or(0);
        let (ram_used_mib, ram_total_mib, ram_pct) =
            fs::read_to_string(self.proc_root.join("meminfo"))
                .ok()
                .map(|s| parse_meminfo(&s))
                .unwrap_or((0, 0, 0));
        let zram_used_mib = fs::read_to_string(self.sys_root.join("block/zram0/mm_stat"))
            .ok()
            .map(|s| parse_zram_mm_stat(&s))
            .unwrap_or(0);
        let fan_conf = fs::read_to_string(home.join(".config/hypr/scripts/pc-fans/pc-fans.conf"))
            .ok()
            .map(|s| parse_fans_conf(&s))
            .unwrap_or_default();
        let (cpu_temp_c, nvme_temp_c, fans) = read_hwmon(&self.sys_root, &fan_conf);
        let screen_on = if lock_present {
            false
        } else {
            probes.monitors_state.unwrap_or(true)
        };
        let noise_mode = self.read_noise_mode(home);
        let active_agents = count_active_agents(&self.proc_root);

        Ok(SystemStats {
            hostname,
            uptime_secs,
            cpu_pct,
            cpu_temp_c,
            gpu_temp_c: probes.gpu.temp_c,
            gpu_power_w: probes.gpu.power_w,
            gpu_util_pct: probes.gpu.util_pct,
            gpu_fan_pct: probes.gpu.fan_pct,
            nvme_temp_c,
            ram_used_mib,
            ram_total_mib,
            ram_pct,
            zram_used_mib,
            power_profile: probes.power_profile,
            screen_on,
            noise_mode,
            fans,
            active_agents,
        })
    }

    async fn set_noise_mode(&self, home: &Path, mode: &str) -> Result<()> {
        let runtime_dir = resolve_runtime_dir();
        let script = home.join(".config/hypr/scripts/pc-fans/pc-fans.sh");
        let mut cmd = Command::new(script);
        cmd.args(["mode", mode])
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", &runtime_dir);
        if let Some(state_home) = resolve_state_home() {
            cmd.env("XDG_STATE_HOME", state_home);
        }
        run_capture(
            cmd,
            MODE_TIMEOUT,
            Error(504, "system_timeout"),
            Error(502, "system_error"),
        )
        .await?;
        self.invalidate_cache().await;
        Ok(())
    }

    async fn set_screen(&self, home: &Path, state: &str) -> Result<()> {
        let runtime_dir = resolve_runtime_dir();
        let sig = discover_hyprland_signature(&runtime_dir)
            .ok_or(Error(503, "hyprland_unavailable"))?;
        let script = home.join(".config/hypr/scripts/monitors.sh");
        let mut cmd = Command::new(script);
        cmd.arg(state)
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("HYPRLAND_INSTANCE_SIGNATURE", sig);
        run_capture(
            cmd,
            SCREEN_TIMEOUT,
            Error(504, "system_timeout"),
            Error(502, "system_error"),
        )
        .await?;
        self.invalidate_cache().await;
        Ok(())
    }

    async fn power_profile(&self) -> Option<String> {
        query_power_profile().await
    }

    async fn screen_on(&self, home: &Path) -> bool {
        let runtime_dir = resolve_runtime_dir();
        if screen_off_lock_path(&runtime_dir).exists() {
            return false;
        }
        query_monitors_state(home).await.unwrap_or(true)
    }

    fn hostname(&self) -> String {
        fs::read_to_string(self.proc_root.join("sys/kernel/hostname"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn read_noise_mode(&self, home: &Path) -> String {
        let state_home = resolve_state_home();
        read_noise_mode_from(home, state_home.as_deref())
    }

    async fn schedule_power(&self, action: PowerAction) -> Result<()> {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(SHUTDOWN_DELAY_MS)).await;
            let arg = match action {
                PowerAction::Poweroff => "poweroff",
                PowerAction::Reboot => "reboot",
            };
            let mut cmd = Command::new("systemctl");
            sanitize_env(&mut cmd);
            let _ = cmd
                .arg(arg)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        });
        Ok(())
    }
}

#[derive(Serialize)]
struct StatsReply {
    ok: bool,
    #[serde(flatten)]
    stats: SystemStats,
}

pub async fn stats(State(app): State<App>) -> Reply {
    let stats = app.system.stats(&app.home).await?;
    let value = serde_json::to_value(StatsReply { ok: true, stats })
        .map_err(|_| Error(500, "system_error"))?;
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScreenRequest {
    state: String,
    noise_mode: Option<String>,
}

pub async fn screen(State(app): State<App>, Json(req): Json<ScreenRequest>) -> Reply {
    if !matches!(req.state.as_str(), "off" | "on" | "toggle") {
        return Err(Error(400, "invalid_state"));
    }
    if let Some(ref mode) = req.noise_mode
        && !valid_noise_mode(mode)
    {
        return Err(Error(400, "invalid_mode"));
    }
    let _guard = app
        .system_mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    if let Some(ref mode) = req.noise_mode {
        app.system.set_noise_mode(&app.home, mode).await?;
    }
    let was_on = if req.state == "toggle" {
        Some(app.system.screen_on(&app.home).await)
    } else {
        None
    };
    app.system.set_screen(&app.home, &req.state).await?;
    let screen_on = match req.state.as_str() {
        "off" => false,
        "on" => true,
        _ => !was_on.unwrap_or(true),
    };
    let noise_mode = req
        .noise_mode
        .unwrap_or_else(|| app.system.read_noise_mode(&app.home));
    Ok(Json(json!({
        "ok": true,
        "requested": req.state,
        "screenOn": screen_on,
        "noiseMode": noise_mode,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NoiseModeRequest {
    mode: String,
}

pub async fn noise_mode(State(app): State<App>, Json(req): Json<NoiseModeRequest>) -> Reply {
    if !valid_noise_mode(&req.mode) {
        return Err(Error(400, "invalid_mode"));
    }
    let _guard = app
        .system_mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    app.system.set_noise_mode(&app.home, &req.mode).await?;
    let power_profile = app.system.power_profile().await;
    Ok(Json(json!({
        "ok": true,
        "noiseMode": req.mode,
        "powerProfile": power_profile,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShutdownRequest {
    action: String,
    #[serde(flatten)]
    signed: Signed,
}

pub async fn shutdown(State(app): State<App>, Json(req): Json<ShutdownRequest>) -> Reply {
    let (power_action, auth_action) = match req.action.as_str() {
        "poweroff" => (PowerAction::Poweroff, "system_poweroff"),
        "reboot" => (PowerAction::Reboot, "system_reboot"),
        _ => return Err(Error(400, "invalid_action")),
    };
    let _guard = app
        .system_mutations
        .try_lock()
        .map_err(|_| Error(409, "operation_pending"))?;
    let hostname = app.system.hostname();
    app.devices.verify(&req.signed, auth_action, &hostname)?;
    app.system.schedule_power(power_action).await?;
    Ok(Json(json!({
        "ok": true,
        "action": req.action,
        "delaySecs": SHUTDOWN_DELAY_SECS,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_proc_cpu_uptime_meminfo_and_zram() {
        let s1 = parse_cpu_stat("cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 50 0 25 400 25 0 0 0 0 0\n")
            .unwrap();
        let s2 = parse_cpu_stat("cpu  125 5 60 850 60 0 0 0 0 0\n").unwrap();
        // d_total = 1100 - 1000 = 100, d_idle = 910 - 850 = 60 -> 40.0%
        assert_eq!(compute_cpu_pct(s1, s2), 40.0);
        assert_eq!(compute_cpu_pct(s2, s2), 0.0);

        assert_eq!(parse_uptime("123456.78 999999.01\n"), 123456);
        assert_eq!(parse_uptime("invalid"), 0);

        let mem = "MemTotal:       32768000 kB\nMemFree:         2048000 kB\nMemAvailable:   19660800 kB\n";
        let (used, total, pct) = parse_meminfo(mem);
        assert_eq!(total, 32000);
        assert_eq!(used, 12800);
        assert_eq!(pct, 40);

        assert_eq!(
            parse_zram_mm_stat("9260470272 3202280227 3331317760 0 4252078080\n"),
            3176
        );
        assert_eq!(parse_zram_mm_stat("bad"), 0);
    }

    #[test]
    fn parses_nvidia_smi_and_handles_missing_fields() {
        assert_eq!(
            parse_nvidia_smi("43.77, 108.96, 62, 31\n"),
            GpuStats {
                temp_c: Some(43.8),
                power_w: Some(109.0),
                util_pct: Some(62),
                fan_pct: Some(31),
            }
        );
        assert_eq!(
            parse_nvidia_smi("40, [N/A], 5, [Not Supported]\n"),
            GpuStats {
                temp_c: Some(40.0),
                power_w: None,
                util_pct: Some(5),
                fan_pct: None,
            }
        );
    }

    #[test]
    fn parses_fans_conf_and_reads_fake_hwmon() {
        let conf = "# comment FANS=( \"9 bad 0\" )\nFANS=( \"1 aio 89\" \"3 case 76\" \"4 case 38\" \"5 pump 0\" )\n";
        let roles = parse_fans_conf(conf);
        assert_eq!(
            roles,
            vec![
                (1, "aio".into()),
                (3, "case".into()),
                (4, "case".into()),
                (5, "pump".into()),
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let hw = dir.path().join("class/hwmon");
        let h0 = hw.join("hwmon0");
        let h1 = hw.join("hwmon1");
        let h2 = hw.join("hwmon2");
        let h3 = hw.join("hwmon3");
        for d in [&h0, &h1, &h2, &h3] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(h0.join("name"), "k10temp\n").unwrap();
        fs::write(h0.join("temp1_input"), "53875\n").unwrap();
        fs::write(h1.join("name"), "nvme\n").unwrap();
        fs::write(h1.join("temp1_input"), "35850\n").unwrap();
        fs::write(h2.join("name"), "nvme\n").unwrap();
        fs::write(h2.join("temp1_input"), "43850\n").unwrap();
        fs::write(h3.join("name"), "it8689_90060606\n").unwrap();
        fs::write(h3.join("pwm1"), "115\n").unwrap();
        fs::write(h3.join("pwm1_enable"), "5\n").unwrap();
        fs::write(h3.join("fan1_input"), "1210\n").unwrap();
        fs::write(h3.join("pwm5"), "255\n").unwrap();
        fs::write(h3.join("pwm5_enable"), "5\n").unwrap();
        fs::write(h3.join("fan5_input"), "2650\n").unwrap();

        let (cpu, nvme, fans) = read_hwmon(dir.path(), &roles);
        assert_eq!(cpu, Some(53.9));
        assert_eq!(nvme, Some(43.9));
        assert_eq!(
            fans,
            vec![
                FanInfo {
                    channel: 1,
                    role: "aio".into(),
                    rpm: 1210,
                    pwm_pct: 45,
                    enable: 5,
                },
                FanInfo {
                    channel: 5,
                    role: "pump".into(),
                    rpm: 2650,
                    pwm_pct: 100,
                    enable: 5,
                },
            ]
        );
    }

    #[test]
    fn counts_active_agents_excluding_internal_workers_and_zombies() {
        let dir = tempfile::tempdir().unwrap();
        let add = |pid: &str, comm: &str, stat: &str, cmdline: &[u8]| {
            let p = dir.path().join(pid);
            fs::create_dir(&p).unwrap();
            fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(p.join("stat"), stat).unwrap();
            fs::write(p.join("cmdline"), cmdline).unwrap();
        };
        add("100", "omp", "100 (omp) S 1 1", b"omp\0");
        add(
            "101",
            "omp",
            "101 (omp) S 1 1",
            b"/bin/omp-runtime\0--model\0astra\0",
        );
        add(
            "102",
            "omp",
            "102 (omp) S 1 1",
            b"/bin/omp-runtime\0host-serve\0--socket\0/tmp/x\0",
        );
        add(
            "103",
            "omp",
            "103 (omp) S 1 1",
            b"/bin/omp-runtime\0__omp_worker_js_eval_process\0",
        );
        add("104", "agy", "104 (agy) S 1 1", b"/usr/bin/agy\0acp\0");
        add("105", "claude", "105 (claude) S 1 1", b"claude\0");
        add("106", "claude", "106 (claude) Z 1 1", b"claude\0");
        add("107", "fish", "107 (fish) S 1 1", b"/bin/fish\0-c\0omp\0");
        assert_eq!(count_active_agents(dir.path()), 4);
    }

    #[test]
    fn discovers_only_live_hyprland_socket_and_prefers_wayland_1() {
        let dir = tempfile::tempdir().unwrap();
        let hypr = dir.path().join("hypr");
        let stale = hypr.join("stale_sig");
        let secondary = hypr.join("secondary_sig");
        let primary = hypr.join("primary_sig");
        for d in [&stale, &secondary, &primary] {
            fs::create_dir_all(d).unwrap();
        }
        // Stale socket: bind then drop listener so connect fails with ECONNREFUSED.
        {
            let _dead = UnixListener::bind(stale.join(".socket.sock")).unwrap();
        }
        let _l2 = UnixListener::bind(secondary.join(".socket.sock")).unwrap();
        fs::write(secondary.join("hyprland.lock"), "2000\nwayland-2\n").unwrap();
        let _l1 = UnixListener::bind(primary.join(".socket.sock")).unwrap();
        fs::write(primary.join("hyprland.lock"), "3000\nwayland-1\n").unwrap();

        assert_eq!(
            discover_hyprland_signature_with_env(dir.path(), Some("stale_sig")).as_deref(),
            Some("primary_sig")
        );
        assert_eq!(
            discover_hyprland_signature_with_env(dir.path(), Some("secondary_sig")).as_deref(),
            Some("secondary_sig")
        );
        assert_eq!(
            discover_hyprland_signature_with_env(dir.path(), None).as_deref(),
            Some("primary_sig")
        );
    }

    #[test]
    fn noise_mode_reads_state_file_and_defaults_to_whisper() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_noise_mode_from(dir.path(), None), "whisper");
        let state = dir.path().join(".local/state/pc-fans");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("screen-off-mode"), "quiet\n").unwrap();
        assert_eq!(read_noise_mode_from(dir.path(), None), "quiet");
        fs::write(state.join("screen-off-mode"), "invalid\n").unwrap();
        assert_eq!(read_noise_mode_from(dir.path(), None), "whisper");
    }
}
