//! Zero-console-flash Java runtime discovery, Mojang auto-downloader,
//! and `Test Java` inspector for flyLauncher (Stage 2).
//!
//! Capabilities:
//! - Inspects any `java` / `java.exe` / `javaw.exe` without flashing a console.
//! - Determines required Java major version & Mojang runtime component by
//!   walking `inheritsFrom` in `<game_dir>/versions/<id>/<id>.json`.
//! - Resolves Java honoring Settings (`auto` vs `custom`).
//! - Automatically downloads the official Mojang Java Runtime into
//!   `<game_dir>/runtime/<component>/<platform>/<component>/` using concurrent
//!   SHA-1 verified downloads (16 parallel connections) with Tauri progress events.

use regex::Regex;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const MOJANG_JAVA_MANIFEST_URL: &str =
    "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";
const MAX_CONCURRENT_JAVA_DOWNLOADS: usize = 16;

#[derive(Debug, Clone, Serialize)]
pub struct JavaInfo {
    pub path: String,
    pub major: u32,
    pub raw_version: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JavaTestResult {
    pub ok: bool,
    pub message: String,
}

pub fn java_exe_name() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}

/// On Windows, prefer `java.exe` over `javaw.exe` so stdout/stderr logs and
/// `-version` probes work cleanly when spawned with `CREATE_NO_WINDOW`.
pub fn console_java_sibling(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.eq_ignore_ascii_case("javaw.exe") {
                let sibling = path.with_file_name("java.exe");
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    path.to_path_buf()
}

pub fn sha1_hex(data: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn verify_file_sha1(
    path: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
) -> bool {
    let meta = match std::fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => return false,
    };
    if let Some(sz) = expected_size {
        if meta.len() != sz {
            return false;
        }
    } else if meta.len() == 0 {
        return false;
    }
    if let Some(expected) = expected_sha1 {
        let exp = expected.trim();
        if !exp.is_empty() {
            let Ok(bytes) = std::fs::read(path) else {
                return false;
            };
            return sha1_hex(&bytes).eq_ignore_ascii_case(exp);
        }
    }
    true
}

pub fn parse_mc_tuple(ver: &str) -> (u32, u32, u32) {
    let clean = ver
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('-')
        .next()
        .unwrap_or("");
    let nums: Vec<u32> = clean
        .split('.')
        .filter_map(|p| p.parse::<u32>().ok())
        .collect();
    (
        nums.first().copied().unwrap_or(0),
        nums.get(1).copied().unwrap_or(0),
        nums.get(2).copied().unwrap_or(0),
    )
}

pub fn fallback_java_requirement(mc_version: &str) -> (u32, &'static str) {
    let t = parse_mc_tuple(mc_version);
    if t == (0, 0, 0) {
        return (21, "java-runtime-delta");
    }
    if t >= (1, 20, 5) {
        (21, "java-runtime-delta")
    } else if t >= (1, 18, 0) {
        (17, "java-runtime-gamma")
    } else if t >= (1, 17, 0) {
        (16, "java-runtime-alpha")
    } else {
        (8, "jre-legacy")
    }
}

fn read_version_json(game_dir: &str, version_id: &str) -> Option<Value> {
    let path = PathBuf::from(game_dir)
        .join("versions")
        .join(version_id)
        .join(format!("{version_id}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Walk `inheritsFrom` in `<game_dir>/versions/<version_id>/<version_id>.json`
/// to extract `(required_major, mojang_component)`.
pub fn get_required_java_spec(
    game_dir: &str,
    version_id: &str,
    base_mc_version: &str,
) -> (u32, String) {
    let mut visited = HashSet::new();
    let mut current = version_id.trim().to_string();

    while !current.is_empty() && visited.insert(current.clone()) {
        let Some(data) = read_version_json(game_dir, &current) else {
            break;
        };
        if let Some(jv) = data.get("javaVersion").and_then(|v| v.as_object()) {
            let major = jv
                .get("majorVersion")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let comp = jv
                .get("component")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if major > 0 {
                let final_comp = if comp.is_empty() {
                    let (_, fb) = fallback_java_requirement(if base_mc_version.is_empty() {
                        &current
                    } else {
                        base_mc_version
                    });
                    fb.to_string()
                } else {
                    comp.to_string()
                };
                return (major, final_comp);
            }
        }
        current = data
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
    }

    let fb_ver = if base_mc_version.trim().is_empty() {
        version_id
    } else {
        base_mc_version
    };
    let (major, comp) = fallback_java_requirement(fb_ver);
    (major, comp.to_string())
}

pub async fn inspect_java(path: &Path, source: &str) -> Option<JavaInfo> {
    if !path.is_file() {
        return None;
    }
    let probe = console_java_sibling(path);
    let mut cmd = Command::new(&probe);
    cmd.arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let output = tokio::time::timeout(Duration::from_secs(8), cmd.output())
        .await
        .ok()?
        .ok()?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let re = Regex::new(r#"version\s+"(\d+)(?:\.(\d+))?"#).ok()?;
    let caps = re.captures(&combined)?;
    let first: u32 = caps.get(1)?.as_str().parse().ok()?;
    let second: u32 = caps
        .get(2)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    let major = if first == 1 { second } else { first };
    let first_line = combined
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();

    Some(JavaInfo {
        path: probe.to_string_lossy().to_string(),
        major,
        raw_version: first_line,
        source: source.to_string(),
    })
}

fn scan_java_in_dir(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut results = Vec::new();
    if !root.is_dir() {
        return results;
    }
    let exe = java_exe_name();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let direct = dir.join("bin").join(exe);
        if direct.is_file() {
            results.push(direct);
            continue;
        }
        if depth >= max_depth {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push((p, depth + 1));
                }
            }
        }
    }
    results
}

fn find_managed_java_candidates(game_dir: &str, preferred_component: Option<&str>) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let runtime_root = PathBuf::from(game_dir).join("runtime");
    if !runtime_root.is_dir() {
        return results;
    }

    let mut dirs_to_scan: Vec<PathBuf> = Vec::new();
    if let Some(pref) = preferred_component {
        let p = runtime_root.join(pref);
        if p.is_dir() {
            dirs_to_scan.push(p);
        }
    }

    let defaults = [
        "java-runtime-delta",
        "java-runtime-gamma",
        "java-runtime-gamma-snapshot",
        "java-runtime-beta",
        "java-runtime-alpha",
        "jre-legacy",
    ];
    for comp in defaults {
        let p = runtime_root.join(comp);
        if p.is_dir() && !dirs_to_scan.contains(&p) {
            dirs_to_scan.push(p);
        }
    }

    if let Ok(rd) = std::fs::read_dir(&runtime_root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && !dirs_to_scan.contains(&p) {
                dirs_to_scan.push(p);
            }
        }
    }

    for comp_dir in dirs_to_scan {
        for found in scan_java_in_dir(&comp_dir, 4) {
            if !results.contains(&found) {
                results.push(found);
            }
        }
    }
    results
}

fn find_system_java_candidates() -> Vec<PathBuf> {
    let mut cands = Vec::new();
    let exe = java_exe_name();

    if let Some(jh) = std::env::var_os("JAVA_HOME") {
        let p = PathBuf::from(jh).join("bin").join(exe);
        if p.is_file() {
            cands.push(p);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join(exe);
            if p.is_file() && !cands.contains(&p) {
                cands.push(p);
            }
        }
    }

    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(pf) = std::env::var_os(env_key) {
                for vendor in ["Eclipse Adoptium", "Java", "Microsoft", "Zulu", "BellSoft"] {
                    let root = PathBuf::from(&pf).join(vendor);
                    if let Ok(entries) = std::fs::read_dir(&root) {
                        for entry in entries.flatten() {
                            let p = entry.path().join("bin").join(exe);
                            if p.is_file() && !cands.contains(&p) {
                                cands.push(p);
                            }
                        }
                    }
                }
            }
        }
    }

    cands
}

fn mojang_platform_keys() -> Vec<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        vec!["windows-x64", "windows-x86"]
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        vec!["windows-x86", "windows-x64"]
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        vec!["windows-arm64", "windows-x64"]
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        vec!["mac-os-arm64", "mac-os"]
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        vec!["mac-os"]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        vec!["linux"]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86"))]
    {
        vec!["linux-i386", "linux"]
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86"),
    )))]
    {
        vec!["linux"]
    }
}

fn component_fallbacks(requested: &str, required_major: u32) -> Vec<String> {
    let mut out = vec![requested.to_string()];
    let extras: &[&str] = match required_major {
        21..=u32::MAX => &["java-runtime-delta", "java-runtime-epsilon"],
        17..=20 => &["java-runtime-gamma", "java-runtime-beta"],
        16 => &["java-runtime-alpha", "java-runtime-gamma"],
        _ => &["jre-legacy"],
    };
    for &c in extras {
        if !out.iter().any(|x| x == c) {
            out.push(c.to_string());
        }
    }
    out
}

fn emit_progress(app: Option<&AppHandle>, status: &str, progress: f64) {
    if let Some(handle) = app {
        let _ = handle.emit(
            "launcher-progress",
            json!({
                "status": status,
                "progress": progress.clamp(0.0, 1.0),
            }),
        );
    }
}

async fn download_bytes_with_retry(
    client: &Client,
    url: &str,
    expected_sha1: Option<&str>,
    retries: usize,
) -> Result<Vec<u8>, String> {
    let mut last_err = String::new();
    for attempt in 0..=retries {
        match client.get(url).timeout(Duration::from_secs(60)).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(b) => {
                    let bytes = b.to_vec();
                    if let Some(exp) = expected_sha1 {
                        let exp = exp.trim();
                        if !exp.is_empty() && !sha1_hex(&bytes).eq_ignore_ascii_case(exp) {
                            last_err = format!("SHA-1 mismatch for {url}");
                        } else {
                            return Ok(bytes);
                        }
                    } else {
                        return Ok(bytes);
                    }
                }
                Err(e) => last_err = format!("Read error for {url}: {e}"),
            },
            Ok(resp) => last_err = format!("HTTP {} downloading {url}", resp.status().as_u16()),
            Err(e) => last_err = format!("Network error downloading {url}: {e}"),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_err)
}

struct RuntimeFileJob {
    dest: PathBuf,
    url: String,
    sha1: Option<String>,
    size: Option<u64>,
    executable: bool,
}

/// Download and verify an official Mojang Java Runtime into `<game_dir>/runtime`.
pub async fn download_mojang_java_runtime(
    client: &Client,
    game_dir: &str,
    component: &str,
    required_major: u32,
    app: Option<&AppHandle>,
) -> Result<JavaInfo, String> {
    emit_progress(
        app,
        &format!("Downloading Java {required_major} runtime ({component})..."),
        0.02,
    );

    let all_json: Value = client
        .get(MOJANG_JAVA_MANIFEST_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch Mojang Java manifest: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Mojang Java manifest HTTP error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Invalid Mojang Java manifest JSON: {e}"))?;

    let platforms = mojang_platform_keys();
    let comp_candidates = component_fallbacks(component, required_major);

    let mut chosen: Option<(&str, String, String)> = None;
    'outer: for &plat in &platforms {
        let Some(plat_obj) = all_json.get(plat).and_then(|v| v.as_object()) else {
            continue;
        };
        for comp_name in &comp_candidates {
            if let Some(arr) = plat_obj.get(comp_name).and_then(|v| v.as_array()) {
                if let Some(first) = arr.first() {
                    if let Some(url) = first.pointer("/manifest/url").and_then(|v| v.as_str()) {
                        chosen = Some((plat, comp_name.clone(), url.to_string()));
                        break 'outer;
                    }
                }
            }
        }
    }

    let (platform_key, actual_component, manifest_url) = chosen.ok_or_else(|| {
        format!(
            "No Mojang Java {required_major} runtime ({component}) available for this platform."
        )
    })?;

    let manifest_json: Value = client
        .get(&manifest_url)
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch Java runtime file list: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Java runtime manifest HTTP error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Invalid Java runtime manifest JSON: {e}"))?;

    let files_map = manifest_json
        .get("files")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "Java runtime manifest missing 'files' map.".to_string())?;

    let install_root = PathBuf::from(game_dir)
        .join("runtime")
        .join(&actual_component)
        .join(platform_key)
        .join(&actual_component);
    std::fs::create_dir_all(&install_root)
        .map_err(|e| format!("Failed to create Java runtime folder: {e}"))?;

    let mut jobs: Vec<RuntimeFileJob> = Vec::new();
    let mut symlinks: Vec<(PathBuf, String)> = Vec::new();

    for (rel_path, entry) in files_map {
        let ftype = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut dest = install_root.clone();
        for seg in rel_path.split('/') {
            if !seg.is_empty() && seg != "." && seg != ".." {
                dest.push(seg);
            }
        }
        match ftype {
            "directory" => {
                let _ = std::fs::create_dir_all(&dest);
            }
            "file" => {
                let raw = match entry.pointer("/downloads/raw") {
                    Some(v) => v,
                    None => continue,
                };
                let url = match raw.get("url").and_then(|v| v.as_str()) {
                    Some(u) if !u.is_empty() => u.to_string(),
                    _ => continue,
                };
                let sha1 = raw
                    .get("sha1")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let size = raw.get("size").and_then(|v| v.as_u64());
                let executable = entry
                    .get("executable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if verify_file_sha1(&dest, sha1.as_deref(), size) {
                    continue;
                }
                jobs.push(RuntimeFileJob {
                    dest,
                    url,
                    sha1,
                    size,
                    executable,
                });
            }
            "link" => {
                if let Some(target) = entry.get("target").and_then(|v| v.as_str()) {
                    symlinks.push((dest, target.to_string()));
                }
            }
            _ => {}
        }
    }

    let total = jobs.len();
    if total > 0 {
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_JAVA_DOWNLOADS));
        let done = Arc::new(AtomicUsize::new(0));
        let mut set: JoinSet<Result<(), String>> = JoinSet::new();

        for job in jobs {
            let permit_sem = sem.clone();
            let http = client.clone();
            let done_ctr = done.clone();
            let app_clone = app.cloned();
            let comp_label = actual_component.clone();

            set.spawn(async move {
                let _permit = permit_sem
                    .acquire_owned()
                    .await
                    .map_err(|_| "Java download semaphore closed".to_string())?;

                if let Some(parent) = job.dest.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| format!("Failed creating dir {}: {e}", parent.display()))?;
                }

                let bytes =
                    download_bytes_with_retry(&http, &job.url, job.sha1.as_deref(), 2).await?;

                let tmp_path = job
                    .dest
                    .with_extension(format!("part.{}", uuid::Uuid::new_v4().simple()));
                tokio::fs::write(&tmp_path, &bytes)
                    .await
                    .map_err(|e| format!("Write failed for {}: {e}", job.dest.display()))?;

                #[cfg(unix)]
                if job.executable {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755));
                }
                #[cfg(not(unix))]
                let _ = job.executable;

                if tokio::fs::rename(&tmp_path, &job.dest).await.is_err() {
                    let _ = tokio::fs::remove_file(&job.dest).await;
                    tokio::fs::rename(&tmp_path, &job.dest)
                        .await
                        .map_err(|e| format!("Failed moving {}: {e}", job.dest.display()))?;
                }

                let completed = done_ctr.fetch_add(1, Ordering::Relaxed) + 1;
                if completed == total || completed % 4 == 0 {
                    let ratio = 0.05 + 0.90 * (completed as f64 / total as f64);
                    emit_progress(
                        app_clone.as_ref(),
                        &format!(
                            "Downloading Java {required_major} ({comp_label}) {completed}/{total}..."
                        ),
                        ratio,
                    );
                }
                Ok(())
            });
        }

        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    set.abort_all();
                    return Err(e);
                }
                Err(e) => {
                    set.abort_all();
                    return Err(format!("Java download task panicked: {e}"));
                }
            }
        }
    }

    #[cfg(unix)]
    for (link_path, target) in symlinks {
        if !link_path.exists() {
            if let Some(parent) = link_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::os::unix::fs::symlink(target, link_path);
        }
    }
    #[cfg(not(unix))]
    let _ = symlinks;

    emit_progress(app, &format!("Verifying Java {required_major} runtime..."), 0.98);

    let java_candidates = scan_java_in_dir(&install_root, 3);
    for cand in java_candidates {
        if let Some(info) = inspect_java(&cand, "managed").await {
            return Ok(info);
        }
    }

    Err(format!(
        "Downloaded Java runtime ({actual_component}), but no working {} was found in {}.",
        java_exe_name(),
        install_root.display()
    ))
}

/// Resolve the right Java runtime for a Minecraft version, auto-downloading
/// Mojang's runtime when in `auto` mode and no compatible major version exists.
pub async fn resolve_java(
    client: &Client,
    game_dir: &str,
    version_id: &str,
    base_mc_version: &str,
    java_mode: &str,
    custom_path: &str,
    auto_download: bool,
    app: Option<&AppHandle>,
) -> Result<JavaInfo, String> {
    let (required_major, component) = get_required_java_spec(game_dir, version_id, base_mc_version);

    if java_mode.trim().eq_ignore_ascii_case("custom") {
        let cleaned = custom_path.trim().trim_matches('"');
        if cleaned.is_empty() {
            return Err(
                "Custom Java mode is enabled, but no java.exe path is configured in Settings."
                    .to_string(),
            );
        }
        let p = PathBuf::from(cleaned);
        return inspect_java(&p, "custom")
            .await
            .ok_or_else(|| format!("Configured Custom Java executable is invalid: {cleaned}"));
    }

    // 1. Check managed Mojang runtimes in `<game_dir>/runtime` for exact major match
    for cand in find_managed_java_candidates(game_dir, Some(&component)) {
        if let Some(info) = inspect_java(&cand, "managed").await {
            if info.major == required_major {
                return Ok(info);
            }
        }
    }

    // 2. Check system Java installations for exact major match
    for cand in find_system_java_candidates() {
        if let Some(info) = inspect_java(&cand, "system").await {
            if info.major == required_major {
                return Ok(info);
            }
        }
    }

    // 3. Auto-download official Mojang runtime if allowed
    if auto_download {
        return download_mojang_java_runtime(client, game_dir, &component, required_major, app)
            .await;
    }

    Err(format!(
        "Java {required_major} ({component}) was not found locally. Launch or click Repair to download it automatically."
    ))
}

/// Settings -> "Test Java" handler (never triggers a download).
pub async fn test_java_setting(
    game_dir: &str,
    java_mode: &str,
    custom_path: &str,
) -> JavaTestResult {
    let mode = java_mode.trim().to_ascii_lowercase();
    if mode == "custom" {
        let cleaned = custom_path.trim().trim_matches('"');
        if cleaned.is_empty() {
            return JavaTestResult {
                ok: false,
                message: "Select a java.exe file or switch to Auto.".to_string(),
            };
        }
        let p = PathBuf::from(cleaned);
        return match inspect_java(&p, "custom").await {
            Some(info) => JavaTestResult {
                ok: true,
                message: format!("OK: Java {} — {}", info.major, info.raw_version),
            },
            None => JavaTestResult {
                ok: false,
                message: format!("Invalid Java executable: {cleaned}"),
            },
        };
    }

    for cand in find_managed_java_candidates(game_dir, None) {
        if let Some(info) = inspect_java(&cand, "managed").await {
            return JavaTestResult {
                ok: true,
                message: format!("OK (Auto): Java {} ({})", info.major, info.path),
            };
        }
    }

    for cand in find_system_java_candidates() {
        if let Some(info) = inspect_java(&cand, "system").await {
            return JavaTestResult {
                ok: true,
                message: format!("OK (Auto): Java {} ({})", info.major, info.path),
            };
        }
    }

    JavaTestResult {
        ok: false,
        message: "No local Java found yet. It will be downloaded automatically on Play or Repair."
            .to_string(),
    }
}
