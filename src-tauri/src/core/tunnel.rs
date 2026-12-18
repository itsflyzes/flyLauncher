//! Built-in zero-config TCP tunnel and automatic Minecraft LAN port detector
//! for flyLauncher's Friends tab (Stage 4).
//!
//! Primary relay (default: `free.pinggy.io`):
//! - Uses built-in OpenSSH client (`ssh` / `ssh.exe`) over port 443 — zero
//!   third-party binary downloads, zero Defender false positives, zero admin rights.
//! - Auto-generates a passwordless ed25519 key in `<launcher_data_dir>/bin/pinggy_id_ed25519`.
//! - Parses `tcp://<host>:<port>` and resolves `<host>` to a direct public IPv4
//!   via system DNS or DNS-over-HTTPS (Cloudflare 1.1.1.1 / Google 8.8.8.8) so
//!   Minecraft never hits "Unknown host" when an ISP blocks wildcard tunnel domains.
//!
//! Secondary relay (custom self-hosted `bore` servers):
//! - Native async Tokio `bore` TCP client (null-delimited JSON control frames,
//!   HMAC-SHA256 challenge auth, bidirectional zero-copy Tokio proxy).

use crate::core::config::get_launcher_data_dir;
use hmac::{Hmac, Mac};
use regex::Regex;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_RELAY_SERVER: &str = "free.pinggy.io";
const PINGGY_SSH_PORT: u16 = 443;
const BORE_CONTROL_PORT: u16 = 7835;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_FRAME_BYTES: usize = 65_536;

#[derive(Debug, Clone, Serialize)]
pub struct LanPortInfo {
    pub port: Option<u16>,
    pub is_listening: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelStatus {
    pub running: bool,
    pub address: String,
    pub local_port: Option<u16>,
    pub server: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelEvent {
    pub kind: String, // "status" | "connected" | "stopped" | "error" | "log"
    pub message: String,
    pub address: Option<String>,
    pub local_port: Option<u16>,
}

struct ActiveTunnel {
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Clone)]
pub struct TunnelManager {
    inner: Arc<Mutex<TunnelInner>>,
}

struct TunnelInner {
    running: bool,
    address: String,
    local_port: Option<u16>,
    server: String,
    active: Option<ActiveTunnel>,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TunnelManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TunnelInner {
                running: false,
                address: String::new(),
                local_port: None,
                server: DEFAULT_RELAY_SERVER.to_string(),
                active: None,
            })),
        }
    }

    pub async fn status(&self) -> TunnelStatus {
        let g = self.inner.lock().await;
        TunnelStatus {
            running: g.running,
            address: g.address.clone(),
            local_port: g.local_port,
            server: g.server.clone(),
        }
    }

    pub async fn start(
        &self,
        app: AppHandle,
        http: Client,
        local_port: u16,
        server: String,
        secret: String,
        requested_remote_port: u16,
    ) -> Result<(), String> {
        if local_port == 0 {
            return Err("Port must be a number between 1 and 65535.".to_string());
        }
        let clean_server = {
            let s = server.trim();
            if s.is_empty() {
                DEFAULT_RELAY_SERVER.to_string()
            } else {
                s.to_string()
            }
        };

        let mut guard = self.inner.lock().await;
        if guard.running {
            return Err("Tunnel is already running. Stop it before starting a new one.".to_string());
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        guard.running = true;
        guard.address.clear();
        guard.local_port = Some(local_port);
        guard.server = clean_server.clone();

        let inner_arc = self.inner.clone();
        let is_pinggy = is_pinggy_server(&clean_server);

        let task = tokio::spawn(async move {
            if is_pinggy {
                run_pinggy_worker(
                    app,
                    http,
                    inner_arc,
                    local_port,
                    clean_server,
                    secret,
                    stop_rx,
                )
                .await;
            } else {
                run_bore_worker(
                    app,
                    http,
                    inner_arc,
                    local_port,
                    clean_server,
                    secret,
                    requested_remote_port,
                    stop_rx,
                )
                .await;
            }
        });

        guard.active = Some(ActiveTunnel { stop_tx, task });
        Ok(())
    }

    pub async fn stop(&self) {
        let active = {
            let mut g = self.inner.lock().await;
            g.running = false;
            g.address.clear();
            g.active.take()
        };

        if let Some(act) = active {
            let _ = act.stop_tx.send(true);
            // Give worker a brief window to close cleanly before aborting
            let mut task = act.task;
            let _ = tokio::time::timeout(Duration::from_millis(1200), &mut task).await;
            task.abort();
        }
    }

    /// Best-effort synchronous stop for application shutdown hooks.
    pub fn stop_blocking(&self) {
        if let Ok(mut g) = self.inner.try_lock() {
            g.running = false;
            g.address.clear();
            if let Some(act) = g.active.take() {
                let _ = act.stop_tx.send(true);
                act.task.abort();
            }
        }
    }
}

fn emit_tunnel(
    app: &AppHandle,
    kind: &str,
    message: impl Into<String>,
    address: Option<String>,
    local_port: Option<u16>,
) {
    let _ = app.emit(
        "tunnel-event",
        TunnelEvent {
            kind: kind.to_string(),
            message: message.into(),
            address,
            local_port,
        },
    );
}

// ----------------------------------------------------------------------
// Local Port Probe & Automatic Minecraft LAN Port Detector
// ----------------------------------------------------------------------

pub async fn is_local_port_open(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    tokio::time::timeout(
        Duration::from_millis(350),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

fn extract_lan_port_from_text(text: &str) -> Option<u16> {
    let stop_pats = [
        Regex::new(r"(?i)Stopping server").ok()?,
        Regex::new(r"(?i)Stopping!").ok()?,
        Regex::new(r"(?i)Sound engine stopped").ok()?,
    ];
    let lan_pats = [
        Regex::new(r"(?i)Local game hosted on port\s+(\d{2,5})").ok()?,
        Regex::new(r"(?i)Started serving on\s+(\d{2,5})").ok()?,
        Regex::new(
            r"(?i)(?:Локальный сервер запущен|Локальная игра размещена|Локальный мир открыт).*?на порту\s+(\d{2,5})",
        )
        .ok()?,
        Regex::new(r"(?i)(?:Локальну гру|Локальний сервер).*?на порту\s+(\d{2,5})").ok()?,
        Regex::new(r"(?i)(?:hosted on port|на порту|on port)\s*[:=]?\s*(\d{4,5})\b").ok()?,
    ];

    let mut detected: Option<u16> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if stop_pats.iter().any(|p| p.is_match(line)) {
            detected = None;
            continue;
        }
        for pat in &lan_pats {
            if let Some(caps) = pat.captures(line) {
                if let Some(val) = caps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
                    if val >= 1024 {
                        detected = Some(val);
                    }
                }
                break;
            }
        }
    }
    detected
}

fn read_file_tail_string(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    let _ = file.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).to_string())
}

pub async fn detect_lan_port(game_dir: &str, profile_dir: &str) -> LanPortInfo {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if !profile_dir.trim().is_empty() {
        candidates.push(PathBuf::from(profile_dir).join("logs").join("latest.log"));
    }
    if !game_dir.trim().is_empty() {
        candidates.push(PathBuf::from(game_dir).join("logs").join("latest.log"));
        candidates.push(
            PathBuf::from(game_dir)
                .join("logs")
                .join("launcher-latest.log"),
        );
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut existing: Vec<(SystemTime, PathBuf)> = Vec::new();

    for path in candidates {
        let norm = path.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(norm) {
            continue;
        }
        if let Ok(meta) = fs::metadata(&path) {
            if meta.is_file() {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                existing.push((mtime, path));
            }
        }
    }

    existing.sort_by(|a, b| b.0.cmp(&a.0));

    let mut fallback_port: Option<u16> = None;
    for (_, log_path) in existing {
        let Some(tail) = read_file_tail_string(&log_path, 65_536) else {
            continue;
        };
        if let Some(port) = extract_lan_port_from_text(&tail) {
            if is_local_port_open(port).await {
                return LanPortInfo {
                    port: Some(port),
                    is_listening: true,
                };
            }
            if fallback_port.is_none() {
                fallback_port = Some(port);
            }
        }
    }

    LanPortInfo {
        port: fallback_port,
        is_listening: false,
    }
}

// ----------------------------------------------------------------------
// Public IPv4 Resolver (System DNS -> Cloudflare / Google DoH)
// ----------------------------------------------------------------------

fn is_valid_public_ipv4(value: &str) -> bool {
    let Ok(ip) = value.trim().parse::<Ipv4Addr>() else {
        return false;
    };
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast())
}

async fn resolve_ipv4_via_doh(client: &Client, hostname: &str) -> Option<String> {
    let endpoints = [
        "https://1.1.1.1/dns-query",
        "https://dns.google/resolve",
    ];
    for url in endpoints {
        let resp = client
            .get(url)
            .header("Accept", "application/dns-json")
            .query(&[("name", hostname), ("type", "A")])
            .timeout(Duration::from_secs(4))
            .send()
            .await;

        if let Ok(r) = resp {
            if r.status().is_success() {
                if let Ok(json) = r.json::<Value>().await {
                    if let Some(answers) = json.get("Answer").and_then(|v| v.as_array()) {
                        for ans in answers {
                            if ans.get("type").and_then(|v| v.as_u64()) == Some(1) {
                                if let Some(cand) = ans.get("data").and_then(|v| v.as_str()) {
                                    let clean = cand.trim();
                                    if is_valid_public_ipv4(clean) {
                                        return Some(clean.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

async fn resolve_host_to_ipv4(client: &Client, hostname: &str) -> Option<String> {
    let clean = hostname.trim();
    if clean.is_empty() {
        return None;
    }
    if is_valid_public_ipv4(clean) {
        return Some(clean.to_string());
    }

    if let Ok(addrs) = tokio::net::lookup_host((clean, 443)).await {
        for addr in addrs {
            if let IpAddr::V4(v4) = addr.ip() {
                let s = v4.to_string();
                if is_valid_public_ipv4(&s) {
                    return Some(s);
                }
            }
        }
    }

    resolve_ipv4_via_doh(client, clean).await
}

async fn prefer_numeric_tcp_address(client: &Client, addr: &str) -> String {
    let Some((host, port)) = addr.rsplit_once(':') else {
        return addr.to_string();
    };
    if let Some(ip) = resolve_host_to_ipv4(client, host).await {
        format!("{ip}:{port}")
    } else {
        addr.to_string()
    }
}

// ----------------------------------------------------------------------
// Backend 1: Pinggy over Built-in OpenSSH (port 443)
// ----------------------------------------------------------------------

fn strip_ansi(text: &str) -> String {
    let Ok(re) = Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]") else {
        return text.to_string();
    };
    re.replace_all(text, "").to_string()
}

fn is_pinggy_server(server: &str) -> bool {
    let mut raw = server.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return true;
    }
    if let Some((_, right)) = raw.rsplit_once('@') {
        raw = right.to_string();
    }
    if let Some((_, right)) = raw.split_once("://") {
        raw = right.to_string();
    }
    let host = raw
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim();
    host == "pinggy.io" || host.ends_with(".pinggy.io")
}

fn parse_pinggy_target(server: &str, token: &str) -> (String, String, u16) {
    let mut raw = server.trim().to_string();
    if raw.is_empty() {
        raw = DEFAULT_RELAY_SERVER.to_string();
    }
    if let Some((_, right)) = raw.split_once("://") {
        raw = right.to_string();
    }
    raw = raw.split('/').next().unwrap_or("").trim().to_string();

    let (user_part, host_port) = match raw.rsplit_once('@') {
        Some((u, hp)) => (u.trim().to_string(), hp.trim().to_string()),
        None => (String::new(), raw),
    };

    let (mut host, ssh_port) = match host_port.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) if port > 0 => (h.trim().to_string(), port),
            _ => (host_port.clone(), PINGGY_SSH_PORT),
        },
        None => (host_port.clone(), PINGGY_SSH_PORT),
    };
    if host.is_empty() {
        host = DEFAULT_RELAY_SERVER.to_string();
    }

    let clean_token = token.trim();
    let ssh_user = if !user_part.is_empty() {
        if user_part
            .to_ascii_lowercase()
            .split('+')
            .any(|seg| seg == "tcp")
        {
            user_part
        } else {
            format!("{user_part}+tcp")
        }
    } else if !clean_token.is_empty() {
        format!("{clean_token}+tcp")
    } else {
        "tcp".to_string()
    };

    (ssh_user, host, ssh_port)
}

fn find_system_tool(name: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    #[cfg(windows)]
    {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        for sub in ["System32", "Sysnative"] {
            let cand = PathBuf::from(&sys_root)
                .join(sub)
                .join("OpenSSH")
                .join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    None
}

async fn ensure_ssh_key() -> Option<PathBuf> {
    let key_dir = get_launcher_data_dir().join("bin");
    let _ = fs::create_dir_all(&key_dir);
    let key_path = key_dir.join("pinggy_id_ed25519");
    if fs::metadata(&key_path).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Some(key_path);
    }

    let keygen = find_system_tool("ssh-keygen")?;
    let mut cmd = Command::new(keygen);
    cmd.args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&key_path)
        .arg("-q")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }

    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .ok()?
        .ok()?;
    if out.status.success() && key_path.is_file() {
        Some(key_path)
    } else {
        None
    }
}

fn extract_pinggy_address(line: &str) -> Option<String> {
    let clean = strip_ansi(line);
    if let Ok(re1) = Regex::new(r"(?i)tcp://([A-Za-z0-9._-]+:\d+)") {
        if let Some(c) = re1.captures(&clean) {
            return c.get(1).map(|m| m.as_str().trim().to_string());
        }
    }
    if let Ok(re2) = Regex::new(r"(?i)\b([A-Za-z0-9-]+\.[A-Za-z0-9.-]*pinggy[A-Za-z0-9.-]*:\d+)\b") {
        if let Some(c) = re2.captures(&clean) {
            return c.get(1).map(|m| m.as_str().trim().to_string());
        }
    }
    None
}

async fn run_pinggy_worker(
    app: AppHandle,
    http: Client,
    inner: Arc<Mutex<TunnelInner>>,
    local_port: u16,
    server: String,
    secret: String,
    mut stop_rx: watch::Receiver<bool>,
) {
    let outcome: Result<(), String> = async {
        let ssh_exe = find_system_tool("ssh").ok_or_else(|| {
            "Windows OpenSSH client (ssh.exe) was not found. Enable 'OpenSSH Client' in Windows Optional Features."
                .to_string()
        })?;

        let (ssh_user, host, ssh_port) = parse_pinggy_target(&server, &secret);
        emit_tunnel(&app, "status", "Preparing SSH key...", None, Some(local_port));
        let key_path = ensure_ssh_key().await;
        if *stop_rx.borrow() {
            return Ok(());
        }

        emit_tunnel(
            &app,
            "status",
            format!("Connecting to {host}:{ssh_port}..."),
            None,
            Some(local_port),
        );
        let connect_target = resolve_host_to_ipv4(&http, &host)
            .await
            .unwrap_or_else(|| host.clone());

        let null_hosts = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let mut cmd = Command::new(&ssh_exe);
        cmd.args([
            "-p",
            &ssh_port.to_string(),
            "-T",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            &format!("UserKnownHostsFile={null_hosts}"),
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ConnectTimeout=12",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "BatchMode=yes",
        ]);
        if let Some(ref kp) = key_path {
            cmd.arg("-i").arg(kp).args(["-o", "IdentitiesOnly=yes"]);
        }
        cmd.arg(format!("-R0:127.0.0.1:{local_port}"))
            .arg(format!("{ssh_user}@{connect_target}"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed starting OpenSSH client: {e}"))?;

        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();

        if let Some(stdout) = child.stdout.take() {
            let tx = line_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let _ = tx.send(line);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let tx = line_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let _ = tx.send(line);
                }
            });
        }
        drop(line_tx);

        let mut connected_emitted = false;
        let mut error_lines: Vec<String> = Vec::new();

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        let _ = child.kill().await;
                        emit_tunnel(&app, "stopped", "Tunnel stopped.", None, Some(local_port));
                        return Ok(());
                    }
                }
                maybe_line = line_rx.recv() => {
                    let Some(raw_line) = maybe_line else {
                        break;
                    };
                    let line = strip_ansi(&raw_line).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    emit_tunnel(&app, "log", &line, None, Some(local_port));

                    if !connected_emitted {
                        if let Some(raw_addr) = extract_pinggy_address(&line) {
                            connected_emitted = true;
                            let final_addr = prefer_numeric_tcp_address(&http, &raw_addr).await;
                            {
                                let mut g = inner.lock().await;
                                g.address = final_addr.clone();
                            }
                            emit_tunnel(
                                &app,
                                "connected",
                                format!("Connected: {final_addr}"),
                                Some(final_addr),
                                Some(local_port),
                            );
                            continue;
                        }
                    }

                    let low = line.to_ascii_lowercase();
                    if low.contains("permission denied")
                        || low.contains("could not resolve")
                        || low.contains("connection refused")
                        || low.contains("timed out")
                        || low.contains("port forwarding failed")
                        || low.contains("expired")
                        || low.contains("error")
                    {
                        error_lines.push(line);
                    }
                }
            }
        }

        let status = child.wait().await.ok();
        let rc = status.and_then(|s| s.code()).unwrap_or(-1);

        if *stop_rx.borrow() {
            emit_tunnel(&app, "stopped", "Tunnel stopped.", None, Some(local_port));
        } else if connected_emitted
            && error_lines
                .iter()
                .any(|l| l.to_ascii_lowercase().contains("expired"))
        {
            emit_tunnel(
                &app,
                "stopped",
                "Free Pinggy session (60 min) ended. Click Start Tunnel to get a new IP.",
                None,
                Some(local_port),
            );
        } else if rc != 0 || !connected_emitted {
            let detail = error_lines
                .last()
                .cloned()
                .unwrap_or_else(|| format!("SSH tunnel to {host} closed (exit code {rc})."));
            return Err(detail);
        } else {
            emit_tunnel(
                &app,
                "stopped",
                "Tunnel closed. Click Start Tunnel to reconnect.",
                None,
                Some(local_port),
            );
        }

        Ok(())
    }
    .await;

    {
        let mut g = inner.lock().await;
        g.running = false;
        g.address.clear();
        g.active = None;
    }

    if let Err(err) = outcome {
        if !*stop_rx.borrow() {
            emit_tunnel(&app, "error", err, None, Some(local_port));
        }
    }
}

// ----------------------------------------------------------------------
// Backend 2: Native Tokio Bore Client (custom self-hosted relays)
// ----------------------------------------------------------------------

fn parse_bore_server(server: &str) -> (String, u16) {
    let mut raw = server.trim().to_string();
    if let Some((_, right)) = raw.split_once("://") {
        raw = right.to_string();
    }
    raw = raw.split('/').next().unwrap_or("").trim().to_string();
    if raw.is_empty() {
        return (DEFAULT_RELAY_SERVER.to_string(), BORE_CONTROL_PORT);
    }

    if raw.starts_with('[') {
        if let Some((h, rest)) = raw[1..].split_once(']') {
            if let Some(p_str) = rest.strip_prefix(':') {
                if let Ok(p) = p_str.parse::<u16>() {
                    if p > 0 {
                        return (h.to_string(), p);
                    }
                }
            }
            return (h.to_string(), BORE_CONTROL_PORT);
        }
    }

    if let Some((h, p_str)) = raw.rsplit_once(':') {
        if let Ok(p) = p_str.parse::<u16>() {
            if p > 0 {
                let host = if h.trim().is_empty() {
                    DEFAULT_RELAY_SERVER.to_string()
                } else {
                    h.trim().to_string()
                };
                return (host, p);
            }
        }
    }

    (raw, BORE_CONTROL_PORT)
}

fn compute_bore_hmac(secret: &str, challenge_uuid_str: &str) -> Result<String, String> {
    let parsed = uuid::Uuid::parse_str(challenge_uuid_str.trim())
        .map_err(|e| format!("Invalid relay challenge UUID: {e}"))?;
    let mut sha = Sha256::new();
    sha.update(secret.as_bytes());
    let key = sha.finalize();

    let mut mac = HmacSha256::new_from_slice(&key)
        .map_err(|e| format!("HMAC key error: {e}"))?;
    mac.update(parsed.as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

struct NullJsonStream {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl NullJsonStream {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(4096),
        }
    }

    async fn send_json(&mut self, val: &Value) -> Result<(), String> {
        let mut bytes =
            serde_json::to_vec(val).map_err(|e| format!("JSON serialize error: {e}"))?;
        bytes.push(0);
        self.stream
            .write_all(&bytes)
            .await
            .map_err(|e| format!("Relay write error: {e}"))
    }

    async fn recv_json(&mut self) -> Result<Option<Value>, String> {
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == 0) {
                let frame: Vec<u8> = self.buf.drain(..=pos).collect();
                let payload = &frame[..frame.len() - 1];
                if payload.is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_slice(payload)
                    .map_err(|e| format!("Invalid relay JSON frame: {e}"))?;
                return Ok(Some(val));
            }
            if self.buf.len() > MAX_FRAME_BYTES {
                return Err("Relay server sent an unexpectedly large control frame.".to_string());
            }
            let n = self
                .stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("Relay read error: {e}"))?;
            if n == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn recv_json_timeout(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        tokio::time::timeout(timeout, self.recv_json())
            .await
            .map_err(|_| "Timed out waiting for relay server handshake.".to_string())?
    }

    fn into_parts(self) -> (TcpStream, Vec<u8>) {
        (self.stream, self.buf)
    }
}

async fn handle_bore_auth(
    stream: &mut NullJsonStream,
    secret: &str,
    first_msg: Option<Value>,
) -> Result<Option<Value>, String> {
    if let Some(ref v) = first_msg {
        if let Some(challenge) = v.get("Challenge").and_then(|c| c.as_str()) {
            if secret.is_empty() {
                return Err(
                    "This relay server requires a secret token (authentication required)."
                        .to_string(),
                );
            }
            let tag = compute_bore_hmac(secret, challenge)?;
            stream.send_json(&json!({ "Authenticate": tag })).await?;
            return stream.recv_json_timeout(CONNECT_TIMEOUT).await;
        }
    }
    Ok(first_msg)
}

async fn proxy_bore_connection(
    host: String,
    control_port: u16,
    local_port: u16,
    secret: String,
    conn_id: String,
    mut stop_rx: watch::Receiver<bool>,
) {
    let Ok(Ok(remote)) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((host.as_str(), control_port)),
    )
    .await
    else {
        return;
    };
    let _ = remote.set_nodelay(true);
    let mut framed = NullJsonStream::new(remote);

    if !secret.is_empty() {
        if let Ok(Some(msg)) = framed.recv_json_timeout(CONNECT_TIMEOUT).await {
            if let Some(ch) = msg.get("Challenge").and_then(|c| c.as_str()) {
                if let Ok(tag) = compute_bore_hmac(&secret, ch) {
                    if framed.send_json(&json!({ "Authenticate": tag })).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    if framed
        .send_json(&json!({ "Accept": conn_id }))
        .await
        .is_err()
    {
        return;
    }

    let Ok(Ok(mut local)) = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(("127.0.0.1", local_port)),
    )
    .await
    else {
        return;
    };
    let _ = local.set_nodelay(true);

    let (mut remote_stream, leftover) = framed.into_parts();
    if !leftover.is_empty() && local.write_all(&leftover).await.is_err() {
        return;
    }

    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut remote_stream, &mut local) => {}
        _ = stop_rx.changed() => {}
    }
}

async fn run_bore_worker(
    app: AppHandle,
    http: Client,
    inner: Arc<Mutex<TunnelInner>>,
    local_port: u16,
    server: String,
    secret: String,
    requested_remote_port: u16,
    mut stop_rx: watch::Receiver<bool>,
) {
    let (host, control_port) = parse_bore_server(&server);
    let clean_secret = secret.trim().to_string();

    let outcome: Result<(), String> = async {
        emit_tunnel(
            &app,
            "status",
            format!("Connecting to {host}:{control_port}..."),
            None,
            Some(local_port),
        );

        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((host.as_str(), control_port)),
        )
        .await
        .map_err(|_| {
            format!("Timed out connecting to {host}:{control_port}. Check firewall/internet.")
        })?
        .map_err(|e| format!("Failed connecting to {host}:{control_port}: {e}"))?;
        let _ = tcp.set_nodelay(true);

        let mut stream = NullJsonStream::new(tcp);

        if !clean_secret.is_empty() {
            let first = stream.recv_json_timeout(CONNECT_TIMEOUT).await?;
            if let Some(ref v) = first {
                if let Some(ch) = v.get("Challenge").and_then(|c| c.as_str()) {
                    let tag = compute_bore_hmac(&clean_secret, ch)?;
                    stream.send_json(&json!({ "Authenticate": tag })).await?;
                } else if let Some(err) = v.get("Error").and_then(|e| e.as_str()) {
                    return Err(err.to_string());
                }
            }
        }

        stream
            .send_json(&json!({ "Hello": requested_remote_port }))
            .await?;
        let raw_reply = stream.recv_json_timeout(CONNECT_TIMEOUT).await?;
        let reply = handle_bore_auth(&mut stream, &clean_secret, raw_reply).await?;

        let Some(reply_val) = reply else {
            return Err(format!(
                "Relay server {host} closed the connection during handshake."
            ));
        };
        if let Some(err) = reply_val.get("Error").and_then(|e| e.as_str()) {
            return Err(format!("Relay error: {err}"));
        }
        let Some(remote_port) = reply_val.get("Hello").and_then(|v| v.as_u64()) else {
            return Err(format!("Unexpected handshake reply from {host}: {reply_val}"));
        };

        let raw_addr = format!("{host}:{remote_port}");
        let final_addr = prefer_numeric_tcp_address(&http, &raw_addr).await;
        {
            let mut g = inner.lock().await;
            g.address = final_addr.clone();
        }
        emit_tunnel(
            &app,
            "connected",
            format!("Connected: {final_addr}"),
            Some(final_addr),
            Some(local_port),
        );

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        emit_tunnel(&app, "stopped", "Tunnel stopped.", None, Some(local_port));
                        return Ok(());
                    }
                }
                msg_res = stream.recv_json() => {
                    let msg_opt = msg_res?;
                    let Some(msg) = msg_opt else {
                        break;
                    };
                    if msg.as_str() == Some("Heartbeat") {
                        continue;
                    }
                    if let Some(conn_id) = msg.get("Connection").and_then(|v| v.as_str()) {
                        let h = host.clone();
                        let sec = clean_secret.clone();
                        let cid = conn_id.to_string();
                        let srx = stop_rx.clone();
                        tokio::spawn(async move {
                            proxy_bore_connection(h, control_port, local_port, sec, cid, srx).await;
                        });
                    } else if let Some(err) = msg.get("Error").and_then(|v| v.as_str()) {
                        emit_tunnel(&app, "log", format!("Relay notice: {err}"), None, Some(local_port));
                    }
                }
            }
        }

        if *stop_rx.borrow() {
            emit_tunnel(&app, "stopped", "Tunnel stopped.", None, Some(local_port));
            Ok(())
        } else {
            Err(format!("Connection to {host} was closed by the relay server."))
        }
    }
    .await;

    {
        let mut g = inner.lock().await;
        g.running = false;
        g.address.clear();
        g.active = None;
    }

    if let Err(err) = outcome {
        if !*stop_rx.borrow() {
            emit_tunnel(&app, "error", err, None, Some(local_port));
        }
    }
}
