//! Async Minecraft & mod-loader installer for flyLauncher (Stage 2).
//!
//! Supports:
//! - Official Mojang version manifest (`version_manifest_v2.json`) + offline fallback
//! - Parallel SHA-1 verified downloads (24 concurrent streams) for libraries, natives & assets
//! - Fabric (meta.fabricmc.net), Quilt (meta.quiltmc.org)
//! - Forge & NeoForge (official Maven installer JARs + direct `install_profile.json`
//!   processor execution with explicit Java and full `<game_dir>/logs/loader-install.log`)
//! - Strict `.flylauncher-ok` verification marker (100% compatible with Python flyLauncher)

use crate::core::config::{
    get_logs_dir, get_profile_dir, save_config, LauncherConfig, APP_NAME, APP_VERSION,
};
use crate::core::java::{
    console_java_sibling, resolve_java, sha1_hex, verify_file_sha1,
};
use regex::Regex;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use zip::ZipArchive;

pub const MARKER_FILENAME: &str = ".flylauncher-ok";
pub const INSTALL_PROFILE_FILENAME: &str = "install_profile.json";
pub const LOADER_INSTALL_LOG_NAME: &str = "loader-install.log";

const MOJANG_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const MOJANG_RESOURCES_BASE: &str = "https://resources.download.minecraft.net";
const MOJANG_LIBRARIES_BASE: &str = "https://libraries.minecraft.net";
const FABRIC_META_BASE: &str = "https://meta.fabricmc.net/v2/versions/loader";
const QUILT_META_BASE: &str = "https://meta.quiltmc.org/v3/versions/loader";
const FORGE_PROMOTIONS_URL: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const FORGE_MAVEN_BASE: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";
const NEOFORGE_MAVEN_BASE: &str =
    "https://maven.neoforged.net/releases/net/neoforged/neoforge";
const NEOFORGE_LEGACY_MAVEN_BASE: &str =
    "https://maven.neoforged.net/releases/net/neoforged/forge";
const OPTIFINE_DOWNLOADS_URL: &str = "https://optifine.net/downloads";
const OPTIFINE_BASE_URL: &str = "https://optifine.net";
const BMCLAPI_OPTIFINE_BASE: &str = "https://bmclapi2.bangbang93.com/optifine";

const MAX_CONCURRENT_DOWNLOADS: usize = 24;

#[derive(Debug, Clone, Serialize)]
pub struct VersionInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub version_type: String,
    pub release_time: String,
    pub installed: bool,
    pub is_modpack: bool,
    pub modpack_key: String,
    pub modpack_name: String,
    pub loader_override: String,
    pub status: String,
    pub status_reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VersionsResponse {
    pub versions: Vec<VersionInfo>,
    pub is_online: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoaderVerificationResult {
    pub ok: bool,
    pub has_marker: bool,
    pub missing_files: Vec<String>,
    pub empty_files: Vec<String>,
    pub checked_files: Vec<String>,
    pub reason: String,
}

pub fn get_profile_key(mc_version: &str, loader: &str, modpack_key: &str) -> String {
    if !modpack_key.trim().is_empty() {
        return format!("modpack:{}", modpack_key.trim());
    }
    let norm = if loader.trim().is_empty() {
        "Vanilla"
    } else {
        loader.trim()
    };
    format!("{}-{norm}", mc_version.trim())
}

pub fn ensure_profile_dirs(profile_dir: &Path) {
    let _ = fs::create_dir_all(profile_dir);
    for sub in [
        "mods",
        "config",
        "saves",
        "resourcepacks",
        "shaderpacks",
        "logs",
    ] {
        let _ = fs::create_dir_all(profile_dir.join(sub));
    }
}

pub fn current_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

pub fn current_arch_name() -> &'static str {
    if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
}

pub fn current_arch_bits() -> &'static str {
    if cfg!(target_pointer_width = "32") {
        "32"
    } else {
        "64"
    }
}

/// Evaluate Mojang `rules` array on libraries or arguments.
pub fn rules_allow(rules: Option<&Value>, allow_features: bool) -> bool {
    let Some(arr) = rules.and_then(|v| v.as_array()) else {
        return true;
    };
    if arr.is_empty() {
        return true;
    }

    let os_name = current_os_name();
    let arch_name = current_arch_name();
    let mut allowed = false;

    for rule in arr {
        let action = rule.get("action").and_then(|v| v.as_str()).unwrap_or("allow");

        if let Some(features) = rule.get("features").and_then(|v| v.as_object()) {
            if !allow_features || !features.is_empty() {
                continue;
            }
        }

        let mut matches = true;
        if let Some(os_obj) = rule.get("os").and_then(|v| v.as_object()) {
            if let Some(req_name) = os_obj.get("name").and_then(|v| v.as_str()) {
                if !req_name.eq_ignore_ascii_case(os_name) {
                    matches = false;
                }
            }
            if matches {
                if let Some(req_arch) = os_obj.get("arch").and_then(|v| v.as_str()) {
                    let norm_req = req_arch.to_ascii_lowercase();
                    let ok_arch = match norm_req.as_str() {
                        "x86" => arch_name == "x86",
                        "x64" | "x86_64" | "amd64" => arch_name == "x86_64",
                        "arm64" | "aarch64" => arch_name == "arm64",
                        _ => true,
                    };
                    if !ok_arch {
                        matches = false;
                    }
                }
            }
        }

        if matches {
            allowed = action == "allow";
        }
    }

    allowed
}

/// Convert Maven coordinate `[group:artifact:version[:classifier][@ext]]` into
/// relative path under `<game_dir>/libraries/`.
pub fn maven_coord_to_relpath(coord: &str) -> Option<String> {
    let mut s = coord.trim();
    if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() || !s.contains(':') {
        return None;
    }
    let (base, ext) = match s.rsplit_once('@') {
        Some((b, e)) => (b.trim(), if e.trim().is_empty() { "jar" } else { e.trim() }),
        None => (s, "jar"),
    };
    let parts: Vec<&str> = base.split(':').map(|p| p.trim()).collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let (group, artifact, version) = (parts[0], parts[1], parts[2]);
    let classifier = if parts.len() == 4 { parts[3] } else { "" };
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        return None;
    }
    let filename = if classifier.is_empty() {
        format!("{artifact}-{version}.{ext}")
    } else {
        format!("{artifact}-{version}-{classifier}.{ext}")
    };
    let group_path = group.replace('.', "/");
    Some(format!("{group_path}/{artifact}/{version}/{filename}"))
}

pub fn relpath_to_path(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.replace('\\', "/").split('/') {
        if !seg.is_empty() && seg != "." && seg != ".." {
            p.push(seg);
        }
    }
    p
}

pub fn read_version_json(game_dir: &str, version_id: &str) -> Option<Value> {
    let path = PathBuf::from(game_dir)
        .join("versions")
        .join(version_id)
        .join(format!("{version_id}.json"));
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn resolve_base_mc_version(game_dir: &str, version_id: &str, fallback: &str) -> String {
    let mut visited = HashSet::new();
    let mut current = version_id.trim().to_string();
    let mut last_seen = if fallback.trim().is_empty() {
        current.clone()
    } else {
        fallback.trim().to_string()
    };

    while !current.is_empty() && visited.insert(current.clone()) {
        let Some(data) = read_version_json(game_dir, &current) else {
            break;
        };
        let parent = data
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if parent.is_empty() {
            return current;
        }
        last_seen = parent.to_string();
        current = parent.to_string();
    }

    if !fallback.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        last_seen
    }
}

pub fn get_installed_version_ids(game_dir: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    let versions_dir = PathBuf::from(game_dir).join("versions");
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let json_path = entry.path().join(format!("{name}.json"));
        if json_path.is_file() {
            found.insert(name);
        }
    }
    found
}

fn matches_loader_id(version_id: &str, mc_version: &str, loader: &str, game_dir: &str) -> bool {
    let low = version_id.to_ascii_lowercase();
    let mc_low = mc_version.to_ascii_lowercase();
    match loader.trim().to_ascii_lowercase().as_str() {
        "vanilla" => version_id == mc_version,
        "fabric" => low.starts_with("fabric-loader-") && low.ends_with(&format!("-{mc_low}")),
        "quilt" => low.starts_with("quilt-loader-") && low.ends_with(&format!("-{mc_low}")),
        "forge" => {
            if low.contains(&format!("{mc_low}-forge-")) || low.starts_with(&format!("{mc_low}-forge")) {
                return true;
            }
            if low.contains("forge") && !low.contains("neoforge") {
                return read_version_json(game_dir, version_id)
                    .and_then(|v| v.get("inheritsFrom").and_then(|s| s.as_str()).map(|s| s.eq_ignore_ascii_case(&mc_low)))
                    .unwrap_or(false);
            }
            false
        }
        "neoforge" => {
            if low.contains("neoforge") {
                return read_version_json(game_dir, version_id)
                    .and_then(|v| v.get("inheritsFrom").and_then(|s| s.as_str()).map(|s| s.eq_ignore_ascii_case(&mc_low)))
                    .unwrap_or(false);
            }
            false
        }
        "optifine" => {
            if low.contains("optifine") {
                if low.starts_with(&format!("{mc_low}-optifine")) {
                    return true;
                }
                return read_version_json(game_dir, version_id)
                    .and_then(|v| v.get("inheritsFrom").and_then(|s| s.as_str()).map(|s| s.eq_ignore_ascii_case(&mc_low)))
                    .unwrap_or(false);
            }
            false
        }
        // ForgeOptiFine is tracked explicitly via `profile_loader_map` so plain Forge
        // never falsely shows as installed before the OptiFine mod jar is downloaded.
        "forgeoptifine" => false,
        _ => false,
    }
}

pub fn resolve_profile_version_id(
    mc_version: &str,
    loader: &str,
    game_dir: &str,
    config: Option<&LauncherConfig>,
    modpack_key: &str,
    installed_ids: Option<&HashSet<String>>,
) -> Option<String> {
    let owned_ids;
    let ids = match installed_ids {
        Some(set) => set,
        None => {
            owned_ids = get_installed_version_ids(game_dir);
            &owned_ids
        }
    };

    if !modpack_key.trim().is_empty() {
        if let Some(cfg) = config {
            if let Some(meta) = cfg.installed_modpacks.get(modpack_key) {
                if let Some(saved_id) = meta.get("installed_version_id").and_then(|v| v.as_str()) {
                    let s = saved_id.trim();
                    if !s.is_empty() && ids.contains(s) {
                        return Some(s.to_string());
                    }
                }
            }
        }
        return None;
    }

    let norm = if loader.trim().is_empty() {
        "Vanilla"
    } else {
        loader.trim()
    };
    if norm.eq_ignore_ascii_case("vanilla") {
        return if ids.contains(mc_version) {
            Some(mc_version.to_string())
        } else {
            None
        };
    }

    let profile_key = get_profile_key(mc_version, norm, "");
    if let Some(cfg) = config {
        if let Some(saved) = cfg.profile_loader_map.get(&profile_key) {
            let s = saved.trim();
            if !s.is_empty() && ids.contains(s) {
                return Some(s.to_string());
            }
        }
    }

    let mut matches: Vec<String> = ids
        .iter()
        .filter(|vid| matches_loader_id(vid, mc_version, norm, game_dir))
        .cloned()
        .collect();
    matches.sort_by(|a, b| b.cmp(a));
    matches.into_iter().next()
}

fn extract_fml_flags(version_json: &Value) -> HashMap<String, String> {
    let mut flags = HashMap::new();
    let Some(arr) = version_json.pointer("/arguments/game").and_then(|v| v.as_array()) else {
        return flags;
    };
    let flat: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
    for pair in flat.windows(2) {
        if let Some(rest) = pair[0].strip_prefix("--fml.") {
            flags.insert(rest.to_string(), pair[1].to_string());
        }
    }
    flags
}

fn resolve_install_profile_token(
    raw_value: &str,
    data_map: &HashMap<String, String>,
    libraries_dir: &Path,
) -> String {
    let mut val = raw_value.to_string();
    if val.starts_with('{') && val.ends_with('}') && val.len() >= 2 {
        let key = &val[1..val.len() - 1];
        if let Some(rep) = data_map.get(key) {
            val = rep.clone();
        }
    } else {
        for (k, rep) in data_map {
            let tok = format!("{{{k}}}");
            if val.contains(&tok) {
                val = val.replace(&tok, rep);
            }
        }
    }

    if val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2 {
        return val[1..val.len() - 1].to_string();
    }
    if val.starts_with('[') && val.ends_with(']') {
        if let Some(rel) = maven_coord_to_relpath(&val) {
            return relpath_to_path(libraries_dir, &rel)
                .to_string_lossy()
                .to_string();
        }
    }
    val
}

fn collect_expected_loader_files(
    game_dir: &str,
    version_id: &str,
    mc_version: &str,
    loader: &str,
    version_json: &Value,
) -> Vec<PathBuf> {
    let libraries_dir = PathBuf::from(game_dir).join("libraries");
    let mut expected: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut add = |p: PathBuf| {
        let key = p.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            expected.push(p);
        }
    };

    let base_mc = resolve_base_mc_version(game_dir, version_id, mc_version);
    add(PathBuf::from(game_dir)
        .join("versions")
        .join(&base_mc)
        .join(format!("{base_mc}.jar")));

    // Check saved install_profile.json outputs
    let profile_path = PathBuf::from(game_dir)
        .join("versions")
        .join(version_id)
        .join(INSTALL_PROFILE_FILENAME);
    let mut has_profile_outputs = false;

    if let Ok(raw) = fs::read_to_string(&profile_path) {
        if let Ok(profile_data) = serde_json::from_str::<Value>(&raw) {
            let mut client_map: HashMap<String, String> = HashMap::new();
            if let Some(obj) = profile_data.get("data").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    if let Some(c) = v.get("client").and_then(|c| c.as_str()) {
                        client_map.insert(k.clone(), c.to_string());
                    }
                }
            }
            if let Some(procs) = profile_data.get("processors").and_then(|v| v.as_array()) {
                for proc in procs {
                    if let Some(sides) = proc.get("sides").and_then(|v| v.as_array()) {
                        if !sides.is_empty() && !sides.iter().any(|s| s.as_str() == Some("client")) {
                            continue;
                        }
                    }
                    if let Some(outputs) = proc.get("outputs").and_then(|v| v.as_object()) {
                        for out_key in outputs.keys() {
                            let resolved =
                                resolve_install_profile_token(out_key, &client_map, &libraries_dir);
                            let p = PathBuf::from(&resolved);
                            if p.is_absolute() && !resolved.starts_with('/') {
                                add(p);
                                has_profile_outputs = true;
                            }
                        }
                    }
                    if let Some(args) = proc.get("args").and_then(|v| v.as_array()) {
                        let strs: Vec<&str> = args.iter().filter_map(|a| a.as_str()).collect();
                        for pair in strs.windows(2) {
                            if pair[0] == "--output" || pair[0] == "--out" {
                                let resolved = resolve_install_profile_token(
                                    pair[1],
                                    &client_map,
                                    &libraries_dir,
                                );
                                let p = PathBuf::from(&resolved);
                                if p.is_absolute() && !resolved.starts_with('/') {
                                    add(p);
                                    has_profile_outputs = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback checks from --fml.* arguments
    let flags = extract_fml_flags(version_json);
    let fml_mc = flags
        .get("mcVersion")
        .cloned()
        .unwrap_or_else(|| base_mc.clone());

    match loader.trim().to_ascii_lowercase().as_str() {
        "forge" => {
            if let Some(mcp) = flags.get("mcpVersion") {
                add(libraries_dir
                    .join("net/minecraft/client")
                    .join(format!("{fml_mc}-{mcp}"))
                    .join(format!("client-{fml_mc}-{mcp}-srg.jar")));
                add(libraries_dir
                    .join("net/minecraft/client")
                    .join(format!("{fml_mc}-{mcp}"))
                    .join(format!("client-{fml_mc}-{mcp}-extra.jar")));
            }
            if let Some(fv) = flags.get("forgeVersion") {
                let grp = flags
                    .get("forgeGroup")
                    .map(|s| s.as_str())
                    .unwrap_or("net.minecraftforge");
                let rel = format!(
                    "{}/forge/{fml_mc}-{fv}/forge-{fml_mc}-{fv}-client.jar",
                    grp.replace('.', "/")
                );
                add(relpath_to_path(&libraries_dir, &rel));
            }
        }
        "neoforge" if !has_profile_outputs => {
            if let Some(nv) = flags.get("neoForgeVersion") {
                add(relpath_to_path(
                    &libraries_dir,
                    &format!("net/neoforged/neoforge/{nv}/neoforge-{nv}-client.jar"),
                ));
            }
            if let Some(nf) = flags.get("neoFormVersion") {
                add(relpath_to_path(
                    &libraries_dir,
                    &format!("net/minecraft/client/{fml_mc}-{nf}/client-{fml_mc}-{nf}-srg.jar"),
                ));
            }
        }
        _ => {}
    }

    expected
}

pub fn verify_loader_installation(
    game_dir: &str,
    version_id: &str,
    mc_version: &str,
    loader: &str,
    require_marker: bool,
) -> LoaderVerificationResult {
    let ver_dir = PathBuf::from(game_dir).join("versions").join(version_id);
    let marker_path = ver_dir.join(MARKER_FILENAME);
    let has_marker = marker_path.is_file();

    let Some(ver_json) = read_version_json(game_dir, version_id) else {
        return LoaderVerificationResult {
            ok: false,
            has_marker,
            missing_files: vec![ver_dir
                .join(format!("{version_id}.json"))
                .to_string_lossy()
                .to_string()],
            empty_files: Vec::new(),
            checked_files: Vec::new(),
            reason: format!("Version JSON is missing or unreadable: {version_id}.json"),
        };
    };

    let norm = loader.trim().to_ascii_lowercase();
    if norm == "vanilla" {
        let jar = ver_dir.join(format!("{version_id}.jar"));
        let jar_str = jar.to_string_lossy().to_string();
        if !jar.is_file() {
            return LoaderVerificationResult {
                ok: false,
                has_marker,
                missing_files: vec![jar_str.clone()],
                empty_files: Vec::new(),
                checked_files: vec![jar_str],
                reason: format!("Missing Minecraft client jar: {version_id}.jar"),
            };
        }
        if fs::metadata(&jar).map(|m| m.len()).unwrap_or(0) == 0 {
            return LoaderVerificationResult {
                ok: false,
                has_marker,
                missing_files: Vec::new(),
                empty_files: vec![jar_str.clone()],
                checked_files: vec![jar_str],
                reason: format!("Empty Minecraft client jar: {version_id}.jar"),
            };
        }
        return LoaderVerificationResult {
            ok: true,
            has_marker,
            missing_files: Vec::new(),
            empty_files: Vec::new(),
            checked_files: vec![jar_str],
            reason: String::new(),
        };
    }

    if norm == "optifine" {
        let base_mc = resolve_base_mc_version(game_dir, version_id, mc_version);
        let libraries_dir = PathBuf::from(game_dir).join("libraries");
        let mut expected = vec![PathBuf::from(game_dir)
            .join("versions")
            .join(&base_mc)
            .join(format!("{base_mc}.jar"))];

        if let Some(libs) = ver_json.get("libraries").and_then(|v| v.as_array()) {
            for lib in libs {
                if let Some(name) = lib.get("name").and_then(|v| v.as_str()) {
                    if let Some(rel) = maven_coord_to_relpath(name) {
                        expected.push(relpath_to_path(&libraries_dir, &rel));
                    }
                }
            }
        }

        let mut missing = Vec::new();
        let mut empty = Vec::new();
        let checked: Vec<String> = expected
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        for p in &expected {
            if !p.is_file() {
                missing.push(p.to_string_lossy().to_string());
            } else if fs::metadata(p).map(|m| m.len()).unwrap_or(0) == 0 {
                empty.push(p.to_string_lossy().to_string());
            }
        }
        if !missing.is_empty() || !empty.is_empty() {
            return LoaderVerificationResult {
                ok: false,
                has_marker,
                missing_files: missing,
                empty_files: empty,
                checked_files: checked,
                reason: format!("OptiFine installation ({version_id}) is incomplete."),
            };
        }
        if require_marker && !has_marker {
            return LoaderVerificationResult {
                ok: false,
                has_marker: false,
                missing_files: Vec::new(),
                empty_files: Vec::new(),
                checked_files: checked,
                reason: format!("OptiFine installation ({version_id}) was not verified."),
            };
        }
        return LoaderVerificationResult {
            ok: true,
            has_marker,
            missing_files: Vec::new(),
            empty_files: Vec::new(),
            checked_files: checked,
            reason: String::new(),
        };
    }

    if norm == "forgeoptifine" {
        let forge_check =
            verify_loader_installation(game_dir, version_id, mc_version, "Forge", require_marker);
        if !forge_check.ok {
            return forge_check;
        }
        let mods_dir = get_profile_dir(game_dir, mc_version, "ForgeOptiFine").join("mods");
        let has_optifine_jar = fs::read_dir(&mods_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let p = entry.path();
                if !p.is_file() {
                    return false;
                }
                let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                fname.contains("optifine")
                    && fname.ends_with(".jar")
                    && entry.metadata().map(|m| m.len()).unwrap_or(0) > 0
            });
        if !has_optifine_jar {
            return LoaderVerificationResult {
                ok: false,
                has_marker: forge_check.has_marker,
                missing_files: vec![mods_dir.join("OptiFine.jar").to_string_lossy().to_string()],
                empty_files: Vec::new(),
                checked_files: forge_check.checked_files,
                reason: "OptiFine mod jar is missing from the ForgeOptiFine mods folder."
                    .to_string(),
            };
        }
        return forge_check;
    }

    if norm == "fabric" || norm == "quilt" {
        let base_mc = resolve_base_mc_version(game_dir, version_id, mc_version);
        let base_jar = PathBuf::from(game_dir)
            .join("versions")
            .join(&base_mc)
            .join(format!("{base_mc}.jar"));
        let base_str = base_jar.to_string_lossy().to_string();
        if !base_jar.is_file() || fs::metadata(&base_jar).map(|m| m.len()).unwrap_or(0) == 0 {
            return LoaderVerificationResult {
                ok: false,
                has_marker,
                missing_files: if base_jar.is_file() {
                    Vec::new()
                } else {
                    vec![base_str.clone()]
                },
                empty_files: if base_jar.is_file() {
                    vec![base_str.clone()]
                } else {
                    Vec::new()
                },
                checked_files: vec![base_str],
                reason: format!("Base Minecraft jar for {base_mc} is missing or empty."),
            };
        }
        return LoaderVerificationResult {
            ok: true,
            has_marker,
            missing_files: Vec::new(),
            empty_files: Vec::new(),
            checked_files: vec![base_str],
            reason: String::new(),
        };
    }

    let expected = collect_expected_loader_files(game_dir, version_id, mc_version, loader, &ver_json);
    let mut missing = Vec::new();
    let mut empty = Vec::new();
    let checked: Vec<String> = expected
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    for p in &expected {
        if !p.is_file() {
            missing.push(p.to_string_lossy().to_string());
        } else if fs::metadata(p).map(|m| m.len()).unwrap_or(0) == 0 {
            empty.push(p.to_string_lossy().to_string());
        }
    }

    if !missing.is_empty() || !empty.is_empty() {
        let names: Vec<String> = missing
            .iter()
            .chain(empty.iter())
            .take(3)
            .map(|p| {
                Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.clone())
            })
            .collect();
        return LoaderVerificationResult {
            ok: false,
            has_marker,
            missing_files: missing,
            empty_files: empty,
            checked_files: checked,
            reason: format!(
                "The {loader} installation is incomplete: missing or empty {}.",
                names.join(", ")
            ),
        };
    }

    if require_marker && !has_marker {
        return LoaderVerificationResult {
            ok: false,
            has_marker: false,
            missing_files: Vec::new(),
            empty_files: Vec::new(),
            checked_files: checked,
            reason: format!(
                "The {loader} installation ({version_id}) was not verified (missing {MARKER_FILENAME})."
            ),
        };
    }

    LoaderVerificationResult {
        ok: true,
        has_marker,
        missing_files: Vec::new(),
        empty_files: Vec::new(),
        checked_files: checked,
        reason: String::new(),
    }
}

pub fn get_profile_status(
    mc_version: &str,
    loader: &str,
    game_dir: &str,
    installed_ids: Option<&HashSet<String>>,
    config: Option<&LauncherConfig>,
    modpack_key: &str,
) -> (String, String) {
    let Some(resolved) =
        resolve_profile_version_id(mc_version, loader, game_dir, config, modpack_key, installed_ids)
    else {
        return ("not_installed".to_string(), String::new());
    };
    let res = verify_loader_installation(game_dir, &resolved, mc_version, loader, true);
    if res.ok {
        ("installed".to_string(), String::new())
    } else {
        ("broken".to_string(), res.reason)
    }
}

fn write_ok_marker(
    game_dir: &str,
    version_id: &str,
    mc_version: &str,
    loader: &str,
    checked_files: &[String],
) -> Result<(), String> {
    let ver_dir = PathBuf::from(game_dir).join("versions").join(version_id);
    fs::create_dir_all(&ver_dir).map_err(|e| format!("Failed creating version dir: {e}"))?;
    let marker = ver_dir.join(MARKER_FILENAME);
    let tmp = ver_dir.join(format!("{MARKER_FILENAME}.tmp"));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = json!({
        "version_id": version_id,
        "mc_version": mc_version,
        "loader": loader,
        "verified_at_unix": ts,
        "checked_files": checked_files,
    });
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
    fs::write(&tmp, text).map_err(|e| format!("Failed writing marker: {e}"))?;
    let _ = fs::remove_file(&marker);
    fs::rename(&tmp, &marker).map_err(|e| format!("Failed finalizing marker: {e}"))
}

// ----------------------------------------------------------------------
// Version List Discovery (Online Mojang + Offline Local + Modpacks)
// ----------------------------------------------------------------------

pub async fn fetch_versions(
    client: &Client,
    game_dir: &str,
    config: &LauncherConfig,
) -> VersionsResponse {
    let installed_ids = get_installed_version_ids(game_dir);
    let mut modpack_entries: Vec<VersionInfo> = Vec::new();

    let mut pack_keys: Vec<(&String, &Value)> = config.installed_modpacks.iter().collect();
    pack_keys.sort_by(|a, b| {
        let na = a.1.get("name").and_then(|v| v.as_str()).unwrap_or(a.0).to_ascii_lowercase();
        let nb = b.1.get("name").and_then(|v| v.as_str()).unwrap_or(b.0).to_ascii_lowercase();
        na.cmp(&nb)
    });

    for (pack_key, meta) in pack_keys {
        let mc_ver = meta
            .get("mc_version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let pack_loader = meta
            .get("loader")
            .and_then(|v| v.as_str())
            .unwrap_or("Vanilla")
            .trim()
            .to_string();
        let pack_name = meta
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(pack_key)
            .trim()
            .to_string();
        let (status, reason) = get_profile_status(
            &mc_ver,
            &pack_loader,
            game_dir,
            Some(&installed_ids),
            Some(config),
            pack_key,
        );
        modpack_entries.push(VersionInfo {
            id: mc_ver,
            version_type: "modpack".to_string(),
            release_time: String::new(),
            installed: status == "installed",
            is_modpack: true,
            modpack_key: pack_key.clone(),
            modpack_name: pack_name,
            loader_override: pack_loader,
            status,
            status_reason: reason,
        });
    }

    let regular_loader = &config.selected_loader;

    if let Ok(resp) = client
        .get(MOJANG_MANIFEST_URL)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(manifest) = resp.json::<Value>().await {
                if let Some(arr) = manifest.get("versions").and_then(|v| v.as_array()) {
                    let mut versions = modpack_entries;
                    for item in arr {
                        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let vtype = item
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("release")
                            .to_string();
                        let rel_time = item
                            .get("releaseTime")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let (status, reason) = get_profile_status(
                            id,
                            regular_loader,
                            game_dir,
                            Some(&installed_ids),
                            Some(config),
                            "",
                        );
                        versions.push(VersionInfo {
                            id: id.to_string(),
                            version_type: vtype,
                            release_time: rel_time,
                            installed: status == "installed",
                            is_modpack: false,
                            modpack_key: String::new(),
                            modpack_name: String::new(),
                            loader_override: String::new(),
                            status,
                            status_reason: reason,
                        });
                    }
                    return VersionsResponse {
                        versions,
                        is_online: true,
                    };
                }
            }
        }
    }

    // Offline fallback
    let mut local_ids: Vec<String> = installed_ids.iter().cloned().collect();
    local_ids.sort_by(|a, b| b.cmp(a));
    let mut versions = modpack_entries;

    for vid in local_ids {
        let low = vid.to_ascii_lowercase();
        if low.contains("fabric-loader-")
            || low.contains("quilt-loader-")
            || low.contains("-forge-")
            || low.contains("neoforge-")
            || low.contains("-optifine")
        {
            continue;
        }
        let meta = read_version_json(game_dir, &vid);
        let vtype = meta
            .as_ref()
            .and_then(|v| v.get("type").and_then(|s| s.as_str()))
            .unwrap_or("release")
            .to_string();
        let rel_time = meta
            .as_ref()
            .and_then(|v| v.get("releaseTime").and_then(|s| s.as_str()))
            .unwrap_or("")
            .to_string();
        let (status, reason) = get_profile_status(
            &vid,
            regular_loader,
            game_dir,
            Some(&installed_ids),
            Some(config),
            "",
        );
        versions.push(VersionInfo {
            id: vid,
            version_type: vtype,
            release_time: rel_time,
            installed: status == "installed",
            is_modpack: false,
            modpack_key: String::new(),
            modpack_name: String::new(),
            loader_override: String::new(),
            status,
            status_reason: reason,
        });
    }

    VersionsResponse {
        versions,
        is_online: false,
    }
}

// ----------------------------------------------------------------------
// Parallel Atomic Download Engine
// ----------------------------------------------------------------------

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

#[derive(Clone)]
pub struct DownloadJob {
    pub url: String,
    pub dest: PathBuf,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

pub async fn download_file_atomic(
    client: &Client,
    url: &str,
    dest: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    retries: usize,
) -> Result<(), String> {
    if verify_file_sha1(dest, expected_sha1, expected_size) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
    }

    let mut last_err = String::new();
    for attempt in 0..=retries {
        match client.get(url).timeout(Duration::from_secs(60)).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => {
                    if let Some(exp) = expected_sha1 {
                        let exp = exp.trim();
                        if !exp.is_empty() && !sha1_hex(&bytes).eq_ignore_ascii_case(exp) {
                            last_err = format!("SHA-1 mismatch for {url}");
                        } else {
                            let tmp = dest.with_extension(format!(
                                "part.{}",
                                uuid::Uuid::new_v4().simple()
                            ));
                            tokio::fs::write(&tmp, &bytes)
                                .await
                                .map_err(|e| format!("Write failed for {}: {e}", dest.display()))?;
                            if tokio::fs::rename(&tmp, dest).await.is_err() {
                                let _ = tokio::fs::remove_file(dest).await;
                                tokio::fs::rename(&tmp, dest).await.map_err(|e| {
                                    format!("Failed moving {}: {e}", dest.display())
                                })?;
                            }
                            return Ok(());
                        }
                    } else {
                        let tmp = dest.with_extension(format!(
                            "part.{}",
                            uuid::Uuid::new_v4().simple()
                        ));
                        tokio::fs::write(&tmp, &bytes)
                            .await
                            .map_err(|e| format!("Write failed for {}: {e}", dest.display()))?;
                        if tokio::fs::rename(&tmp, dest).await.is_err() {
                            let _ = tokio::fs::remove_file(dest).await;
                            tokio::fs::rename(&tmp, dest)
                                .await
                                .map_err(|e| format!("Failed moving {}: {e}", dest.display()))?;
                        }
                        return Ok(());
                    }
                }
                Err(e) => last_err = format!("Read error for {url}: {e}"),
            },
            Ok(resp) => last_err = format!("HTTP {} for {url}", resp.status().as_u16()),
            Err(e) => last_err = format!("Network error for {url}: {e}"),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
        }
    }

    Err(last_err)
}

async fn run_parallel_downloads(
    client: &Client,
    jobs: Vec<DownloadJob>,
    label: &str,
    base_progress: f64,
    span_progress: f64,
    app: Option<&AppHandle>,
) -> Result<(), String> {
    // Deduplicate by destination path and filter already-valid files
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for job in jobs {
        let key = job.dest.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        if verify_file_sha1(&job.dest, job.sha1.as_deref(), job.size) {
            continue;
        }
        pending.push(job);
    }

    let total = pending.len();
    if total == 0 {
        return Ok(());
    }

    emit_progress(
        app,
        &format!("{label} (0/{total})..."),
        base_progress,
    );

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS));
    let done = Arc::new(AtomicUsize::new(0));
    let mut set: JoinSet<Result<(), String>> = JoinSet::new();

    for job in pending {
        let permit_sem = sem.clone();
        let http = client.clone();
        let done_ctr = done.clone();
        let app_clone = app.cloned();
        let lbl = label.to_string();

        set.spawn(async move {
            let _permit = permit_sem
                .acquire_owned()
                .await
                .map_err(|_| "Download semaphore closed".to_string())?;
            download_file_atomic(
                &http,
                &job.url,
                &job.dest,
                job.sha1.as_deref(),
                job.size,
                2,
            )
            .await?;

            let completed = done_ctr.fetch_add(1, Ordering::Relaxed) + 1;
            if completed == total || completed % 5 == 0 {
                let ratio = base_progress + span_progress * (completed as f64 / total as f64);
                emit_progress(
                    app_clone.as_ref(),
                    &format!("{lbl} ({completed}/{total})..."),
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
                return Err(format!("Download worker panicked: {e}"));
            }
        }
    }

    Ok(())
}

// ----------------------------------------------------------------------
// Library & Natives Collection + Extraction
// ----------------------------------------------------------------------

fn native_classifier_for_lib(lib: &Value) -> Option<String> {
    let os_key = current_os_name();
    let raw = lib
        .pointer(&format!("/natives/{os_key}"))
        .and_then(|v| v.as_str())?;
    Some(raw.replace("${arch}", current_arch_bits()))
}

fn collect_library_jobs(
    version_json: &Value,
    libraries_dir: &Path,
) -> (Vec<DownloadJob>, Vec<(PathBuf, Vec<String>)>) {
    let mut jobs = Vec::new();
    let mut native_jars: Vec<(PathBuf, Vec<String>)> = Vec::new();

    let Some(libs) = version_json.get("libraries").and_then(|v| v.as_array()) else {
        return (jobs, native_jars);
    };

    for lib in libs {
        if !rules_allow(lib.get("rules"), false) {
            continue;
        }

        // Standard artifact
        if let Some(artifact) = lib.pointer("/downloads/artifact") {
            let rel = artifact
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    lib.get("name")
                        .and_then(|v| v.as_str())
                        .and_then(maven_coord_to_relpath)
                });
            let url = artifact.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(rel_path) = rel {
                if !url.is_empty() {
                    jobs.push(DownloadJob {
                        url: url.to_string(),
                        dest: relpath_to_path(libraries_dir, &rel_path),
                        sha1: artifact
                            .get("sha1")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        size: artifact.get("size").and_then(|v| v.as_u64()),
                    });
                }
            }
        } else if let Some(name) = lib.get("name").and_then(|v| v.as_str()) {
            // OptiFine patched jar & launchwrapper-of are generated locally during installation
            if name.to_ascii_lowercase().starts_with("optifine:")
                && lib.get("url").and_then(|v| v.as_str()).unwrap_or("").is_empty()
            {
                continue;
            }
            // Fabric / Quilt / Forge style library with base `url` (or Mojang default)
            if let Some(rel_path) = maven_coord_to_relpath(name) {
                let base = lib
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim_end_matches('/'))
                    .filter(|s| !s.is_empty())
                    .unwrap_or(MOJANG_LIBRARIES_BASE);
                let dest = relpath_to_path(libraries_dir, &rel_path);
                let sha1 = lib
                    .get("sha1")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let size = lib.get("size").and_then(|v| v.as_u64());
                jobs.push(DownloadJob {
                    url: format!("{base}/{rel_path}"),
                    dest,
                    sha1,
                    size,
                });
            }
        }

        // OS-specific native classifier jar
        if let Some(classifier) = native_classifier_for_lib(lib) {
            if let Some(cls_obj) = lib.pointer(&format!("/downloads/classifiers/{classifier}")) {
                let rel = cls_obj
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        lib.get("name")
                            .and_then(|v| v.as_str())
                            .and_then(|n| maven_coord_to_relpath(&format!("{n}:{classifier}")))
                    });
                let url = cls_obj.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(rel_path) = rel {
                    let dest = relpath_to_path(libraries_dir, &rel_path);
                    if !url.is_empty() {
                        jobs.push(DownloadJob {
                            url: url.to_string(),
                            dest: dest.clone(),
                            sha1: cls_obj
                                .get("sha1")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            size: cls_obj.get("size").and_then(|v| v.as_u64()),
                        });
                    }
                    let excludes: Vec<String> = lib
                        .pointer("/extract/exclude")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| e.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_else(|| vec!["META-INF/".to_string()]);
                    native_jars.push((dest, excludes));
                }
            }
        }
    }

    (jobs, native_jars)
}

fn extract_natives_sync(native_jars: &[(PathBuf, Vec<String>)], natives_dir: &Path) -> Result<(), String> {
    if native_jars.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(natives_dir)
        .map_err(|e| format!("Failed creating natives folder: {e}"))?;

    for (jar_path, excludes) in native_jars {
        if !jar_path.is_file() {
            continue;
        }
        let Ok(file) = File::open(jar_path) else {
            continue;
        };
        let Ok(mut archive) = ZipArchive::new(file) else {
            continue;
        };
        for i in 0..archive.len() {
            let Ok(mut entry) = archive.by_index(i) else {
                continue;
            };
            let name = entry.name().to_string();
            if entry.is_dir()
                || name.starts_with("META-INF/")
                || excludes.iter().any(|ex| name.starts_with(ex))
            {
                continue;
            }
            let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                continue;
            };
            let dest = natives_dir.join(rel);
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let Ok(mut out) = File::create(&dest) else {
                continue;
            };
            let _ = std::io::copy(&mut entry, &mut out);
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Vanilla Installation (Mojang JSON + Client JAR + Libraries + Assets)
// ----------------------------------------------------------------------

pub async fn install_vanilla(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    app: Option<&AppHandle>,
) -> Result<(), String> {
    let ver_dir = PathBuf::from(game_dir).join("versions").join(mc_version);
    let ver_json_path = ver_dir.join(format!("{mc_version}.json"));
    fs::create_dir_all(&ver_dir)
        .map_err(|e| format!("Failed creating version dir: {e}"))?;

    emit_progress(
        app,
        &format!("Downloading Minecraft {mc_version} metadata..."),
        0.02,
    );

    let version_json: Value = if ver_json_path.is_file() {
        let raw = fs::read_to_string(&ver_json_path)
            .map_err(|e| format!("Failed reading {}: {e}", ver_json_path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("Corrupt version JSON: {e}"))?
    } else {
        let manifest: Value = client
            .get(MOJANG_MANIFEST_URL)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("Failed fetching Mojang version manifest: {e}"))?
            .error_for_status()
            .map_err(|e| format!("Mojang manifest HTTP error: {e}"))?
            .json()
            .await
            .map_err(|e| format!("Invalid Mojang manifest JSON: {e}"))?;

        let meta_url = manifest
            .get("versions")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|v| v.get("id").and_then(|s| s.as_str()) == Some(mc_version))
            })
            .and_then(|v| v.get("url").and_then(|s| s.as_str()))
            .ok_or_else(|| format!("Minecraft version '{mc_version}' was not found in Mojang manifest."))?;

        let raw_text = client
            .get(meta_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("Failed fetching {mc_version}.json: {e}"))?
            .error_for_status()
            .map_err(|e| format!("HTTP error fetching {mc_version}.json: {e}"))?
            .text()
            .await
            .map_err(|e| format!("Read error for {mc_version}.json: {e}"))?;

        let parsed: Value = serde_json::from_str(&raw_text)
            .map_err(|e| format!("Invalid {mc_version}.json: {e}"))?;
        let tmp = ver_dir.join(format!("{mc_version}.json.tmp"));
        fs::write(&tmp, &raw_text).map_err(|e| format!("Failed saving version JSON: {e}"))?;
        let _ = fs::remove_file(&ver_json_path);
        fs::rename(&tmp, &ver_json_path)
            .map_err(|e| format!("Failed finalizing version JSON: {e}"))?;
        parsed
    };

    // 1. Client JAR
    if let Some(client_dl) = version_json.pointer("/downloads/client") {
        let url = client_dl
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("Version {mc_version} JSON missing client JAR URL."))?;
        let sha1 = client_dl.get("sha1").and_then(|v| v.as_str());
        let size = client_dl.get("size").and_then(|v| v.as_u64());
        let jar_dest = ver_dir.join(format!("{mc_version}.jar"));
        emit_progress(app, &format!("Downloading Minecraft {mc_version}.jar..."), 0.08);
        download_file_atomic(client, url, &jar_dest, sha1, size, 2).await?;
    }

    // 2. Libraries + Natives
    let libraries_dir = PathBuf::from(game_dir).join("libraries");
    let (lib_jobs, native_jars) = collect_library_jobs(&version_json, &libraries_dir);
    run_parallel_downloads(
        client,
        lib_jobs,
        &format!("Downloading {mc_version} libraries"),
        0.12,
        0.33,
        app,
    )
    .await?;

    let natives_dir = ver_dir.join("natives");
    extract_natives_sync(&native_jars, &natives_dir)?;

    // 3. Asset Index & Objects
    if let Some(asset_idx) = version_json.get("assetIndex") {
        let idx_id = asset_idx
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("legacy");
        let idx_url = asset_idx.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let idx_sha1 = asset_idx.get("sha1").and_then(|v| v.as_str());
        let idx_size = asset_idx.get("size").and_then(|v| v.as_u64());

        let indexes_dir = PathBuf::from(game_dir).join("assets").join("indexes");
        let idx_path = indexes_dir.join(format!("{idx_id}.json"));
        if !idx_url.is_empty() {
            download_file_atomic(client, idx_url, &idx_path, idx_sha1, idx_size, 2).await?;
        }

        if let Ok(raw_idx) = fs::read_to_string(&idx_path) {
            if let Ok(idx_json) = serde_json::from_str::<Value>(&raw_idx) {
                if let Some(objects) = idx_json.get("objects").and_then(|v| v.as_object()) {
                    let objects_root = PathBuf::from(game_dir).join("assets").join("objects");
                    let mut asset_jobs = Vec::with_capacity(objects.len());
                    for obj in objects.values() {
                        let Some(hash) = obj.get("hash").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if hash.len() < 2 {
                            continue;
                        }
                        let prefix = &hash[..2];
                        let size = obj.get("size").and_then(|v| v.as_u64());
                        asset_jobs.push(DownloadJob {
                            url: format!("{MOJANG_RESOURCES_BASE}/{prefix}/{hash}"),
                            dest: objects_root.join(prefix).join(hash),
                            sha1: Some(hash.to_string()),
                            size,
                        });
                    }
                    run_parallel_downloads(
                        client,
                        asset_jobs,
                        &format!("Downloading {mc_version} assets"),
                        0.45,
                        0.48,
                        app,
                    )
                    .await?;
                }
            }
        }
    }

    Ok(())
}

/// Ensure libraries and natives for a child loader version JSON are downloaded.
pub async fn ensure_version_libraries(
    client: &Client,
    game_dir: &str,
    version_id: &str,
    app: Option<&AppHandle>,
) -> Result<(), String> {
    let Some(ver_json) = read_version_json(game_dir, version_id) else {
        return Err(format!("Missing version JSON for {version_id}."));
    };
    let libraries_dir = PathBuf::from(game_dir).join("libraries");
    let (lib_jobs, native_jars) = collect_library_jobs(&ver_json, &libraries_dir);
    run_parallel_downloads(
        client,
        lib_jobs,
        &format!("Downloading {version_id} libraries"),
        0.55,
        0.30,
        app,
    )
    .await?;

    let natives_dir = PathBuf::from(game_dir)
        .join("versions")
        .join(version_id)
        .join("natives");
    extract_natives_sync(&native_jars, &natives_dir)?;
    Ok(())
}

// ----------------------------------------------------------------------
// Fabric & Quilt Installers
// ----------------------------------------------------------------------

async fn install_fabric_or_quilt(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    is_quilt: bool,
    loader_version_override: Option<&str>,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    let name = if is_quilt { "Quilt" } else { "Fabric" };
    let meta_base = if is_quilt {
        QUILT_META_BASE
    } else {
        FABRIC_META_BASE
    };

    emit_progress(app, &format!("Resolving {name} loader for {mc_version}..."), 0.50);

    let chosen_loader_ver = if let Some(lv) = loader_version_override.filter(|s| !s.trim().is_empty()) {
        lv.trim().to_string()
    } else {
        let list_url = format!("{meta_base}/{mc_version}");
        let entries: Value = client
            .get(&list_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("Failed querying {name} Meta API: {e}"))?
            .error_for_status()
            .map_err(|e| format!("{name} Meta API error for {mc_version}: {e}"))?
            .json()
            .await
            .map_err(|e| format!("Invalid {name} Meta JSON: {e}"))?;

        let arr = entries
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| format!("{name} does not support Minecraft {mc_version}."))?;

        // Prefer stable build if present, otherwise newest build
        let picked = arr
            .iter()
            .find(|e| e.pointer("/loader/stable").and_then(|v| v.as_bool()) == Some(true))
            .unwrap_or(&arr[0]);

        picked
            .pointer("/loader/version")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| format!("Could not read {name} loader version for {mc_version}."))?
    };

    let profile_url = format!("{meta_base}/{mc_version}/{chosen_loader_ver}/profile/json");
    let raw_profile = client
        .get(&profile_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Failed downloading {name} profile JSON: {e}"))?
        .error_for_status()
        .map_err(|e| format!("{name} profile HTTP error: {e}"))?
        .text()
        .await
        .map_err(|e| format!("Failed reading {name} profile JSON: {e}"))?;

    let profile_json: Value = serde_json::from_str(&raw_profile)
        .map_err(|e| format!("Invalid {name} profile JSON: {e}"))?;
    let version_id = profile_json
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            format!(
                "{}-loader-{chosen_loader_ver}-{mc_version}",
                name.to_ascii_lowercase()
            )
        });

    let ver_dir = PathBuf::from(game_dir).join("versions").join(&version_id);
    fs::create_dir_all(&ver_dir)
        .map_err(|e| format!("Failed creating {name} version dir: {e}"))?;
    let ver_json_path = ver_dir.join(format!("{version_id}.json"));
    let tmp = ver_dir.join(format!("{version_id}.json.tmp"));
    fs::write(&tmp, &raw_profile).map_err(|e| format!("Failed writing {name} JSON: {e}"))?;
    let _ = fs::remove_file(&ver_json_path);
    fs::rename(&tmp, &ver_json_path)
        .map_err(|e| format!("Failed finalizing {name} JSON: {e}"))?;

    ensure_version_libraries(client, game_dir, &version_id, app).await?;

    let ver_res = verify_loader_installation(game_dir, &version_id, mc_version, name, false);
    if !ver_res.ok {
        return Err(ver_res.reason);
    }
    write_ok_marker(game_dir, &version_id, mc_version, name, &ver_res.checked_files)?;
    Ok(version_id)
}

// ----------------------------------------------------------------------
// Forge & NeoForge Installer + Direct Processor Runner
// ----------------------------------------------------------------------

fn parse_xml_versions(xml: &str) -> Vec<String> {
    let Ok(re) = Regex::new(r"<version>([^<]+)</version>") else {
        return Vec::new();
    };
    re.captures_iter(xml)
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .collect()
}

/// Fetch all available loader versions from the official loader API / Maven metadata
/// for the exact `mc_version` (never hardcoded).
///
/// Returned versions are ordered from **oldest to newest** (or natural Maven order),
/// and use the clean version string that matches mod metadata (`mods.toml` / `fabric.mod.json`):
/// - NeoForge 1.20.2+: e.g. `"21.1.228"` (strictly matching `21.1.` for `1.21.1`, `21.0.` for `1.21`)
/// - NeoForge 1.20.1: e.g. `"47.1.106"`
/// - Forge: e.g. `"47.3.12"` (stripped of `"{mc_version}-"` prefix)
/// - Fabric / Quilt: e.g. `"0.16.9"`
pub async fn fetch_available_loader_versions(
    client: &Client,
    mc_version: &str,
    loader: &str,
) -> Result<Vec<String>, String> {
    let clean_mc = mc_version.trim();
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" | "quilt" => {
            let is_quilt = loader.trim().eq_ignore_ascii_case("quilt");
            let base = if is_quilt { QUILT_META_BASE } else { FABRIC_META_BASE };
            let url = format!("{base}/{clean_mc}");
            let entries: Value = client
                .get(&url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| format!("Failed querying {loader} Meta API: {e}"))?
                .error_for_status()
                .map_err(|e| format!("{loader} Meta API HTTP error for {clean_mc}: {e}"))?
                .json()
                .await
                .map_err(|e| format!("Invalid {loader} Meta JSON: {e}"))?;
            let arr = entries
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| format!("{loader} does not support Minecraft {clean_mc}."))?;
            let mut vers: Vec<String> = arr
                .iter()
                .filter_map(|e| e.pointer("/loader/version").and_then(|v| v.as_str()).map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            // Meta API returns newest first; reverse so oldest..newest is consistent
            vers.reverse();
            Ok(vers)
        }
        "neoforge" => {
            if clean_mc == "1.20.1" {
                let xml = client
                    .get(format!("{NEOFORGE_LEGACY_MAVEN_BASE}/maven-metadata.xml"))
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await
                    .map_err(|e| format!("Failed fetching NeoForge 1.20.1 metadata: {e}"))?
                    .error_for_status()
                    .map_err(|e| format!("NeoForge metadata HTTP error: {e}"))?
                    .text()
                    .await
                    .map_err(|e| format!("Read error for NeoForge metadata: {e}"))?;
                let prefix = "1.20.1-";
                let vers: Vec<String> = parse_xml_versions(&xml)
                    .into_iter()
                    .filter_map(|v| v.strip_prefix(prefix).map(|s| s.to_string()))
                    .collect();
                if vers.is_empty() {
                    return Err("No NeoForge versions found for Minecraft 1.20.1.".to_string());
                }
                return Ok(vers);
            }

            let parts: Vec<&str> = clean_mc.split('.').collect();
            if parts.len() < 2 || parts[0] != "1" {
                return Err(format!("NeoForge is not available for Minecraft {clean_mc}."));
            }
            let minor = parts[1];
            let patch = parts.get(2).copied().unwrap_or("0");
            let prefix = format!("{minor}.{patch}.");

            let xml = client
                .get(format!("{NEOFORGE_MAVEN_BASE}/maven-metadata.xml"))
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| format!("Failed fetching NeoForge metadata: {e}"))?
                .error_for_status()
                .map_err(|e| format!("NeoForge metadata HTTP error: {e}"))?
                .text()
                .await
                .map_err(|e| format!("Read error for NeoForge metadata: {e}"))?;

            let all: Vec<String> = parse_xml_versions(&xml)
                .into_iter()
                .filter(|v| v.starts_with(&prefix))
                .collect();
            let non_alpha: Vec<String> = all
                .iter()
                .filter(|v| !v.to_ascii_lowercase().contains("alpha"))
                .cloned()
                .collect();
            let chosen = if !non_alpha.is_empty() { non_alpha } else { all };
            if chosen.is_empty() {
                return Err(format!("No NeoForge builds found for Minecraft {clean_mc} (stream {prefix}x)."));
            }
            Ok(chosen)
        }
        "forge" => {
            let prefix = format!("{clean_mc}-");
            let mut vers: Vec<String> = Vec::new();
            if let Ok(resp) = client
                .get(format!("{FORGE_MAVEN_BASE}/maven-metadata.xml"))
                .timeout(Duration::from_secs(20))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(xml) = resp.text().await {
                        vers = parse_xml_versions(&xml)
                            .into_iter()
                            .filter_map(|v| v.strip_prefix(&prefix).map(|s| s.to_string()))
                            .filter(|s| !s.is_empty() && !s.contains('-'))
                            .collect();
                    }
                }
            }
            if vers.is_empty() {
                // Fallback to promotions_slim.json
                if let Ok((full_id, _)) = resolve_forge_installer_url(client, clean_mc, None).await {
                    let clean_v = full_id
                        .strip_prefix(&prefix)
                        .unwrap_or(&full_id)
                        .to_string();
                    if !clean_v.is_empty() {
                        vers.push(clean_v);
                    }
                }
            }
            if vers.is_empty() {
                return Err(format!("No Forge builds found for Minecraft {clean_mc}."));
            }
            Ok(vers)
        }
        _ => Ok(Vec::new()),
    }
}

pub async fn resolve_forge_installer_url(
    client: &Client,
    mc_version: &str,
    loader_version_override: Option<&str>,
) -> Result<(String, String), String> {
    if let Some(lv) = loader_version_override.filter(|s| !s.trim().is_empty()) {
        let mut clean = lv.trim().to_string();
        let prefix_forge = format!("{mc_version}-forge-");
        if clean.starts_with(&prefix_forge) {
            clean = clean.replacen(&prefix_forge, &format!("{mc_version}-"), 1);
        } else if !clean.starts_with(&format!("{mc_version}-")) {
            clean = format!("{mc_version}-{clean}");
        }
        let url = format!("{FORGE_MAVEN_BASE}/{clean}/forge-{clean}-installer.jar");
        return Ok((clean, url));
    }

    let promos: Value = client
        .get(FORGE_PROMOTIONS_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Failed fetching Forge promotions: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Forge promotions HTTP error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Invalid Forge promotions JSON: {e}"))?;

    let map = promos
        .get("promos")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "Forge promotions missing 'promos' object.".to_string())?;

    let rec_key = format!("{mc_version}-recommended");
    let lat_key = format!("{mc_version}-latest");
    let forge_ver = map
        .get(&rec_key)
        .or_else(|| map.get(&lat_key))
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("No Forge build found for Minecraft {mc_version}."))?;

    let full_id = format!("{mc_version}-{forge_ver}");
    let url = format!("{FORGE_MAVEN_BASE}/{full_id}/forge-{full_id}-installer.jar");
    Ok((full_id, url))
}

pub async fn resolve_neoforge_installer_url(
    client: &Client,
    mc_version: &str,
    loader_version_override: Option<&str>,
) -> Result<(String, String), String> {
    if let Some(lv) = loader_version_override.filter(|s| !s.trim().is_empty()) {
        let clean = lv
            .trim()
            .strip_prefix("neoforge-")
            .unwrap_or(lv.trim())
            .to_string();
        if mc_version == "1.20.1" && clean.starts_with("47.") {
            let full = format!("1.20.1-{clean}");
            let url = format!("{NEOFORGE_LEGACY_MAVEN_BASE}/{full}/forge-{full}-installer.jar");
            return Ok((full, url));
        }
        let url = format!("{NEOFORGE_MAVEN_BASE}/{clean}/neoforge-{clean}-installer.jar");
        return Ok((clean, url));
    }

    // Legacy NeoForge for 1.20.1 uses `net/neoforged/forge`
    if mc_version == "1.20.1" {
        let xml = client
            .get(format!("{NEOFORGE_LEGACY_MAVEN_BASE}/maven-metadata.xml"))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("Failed fetching NeoForge 1.20.1 metadata: {e}"))?
            .error_for_status()
            .map_err(|e| format!("NeoForge metadata HTTP error: {e}"))?
            .text()
            .await
            .map_err(|e| format!("Read error for NeoForge metadata: {e}"))?;
        let versions = parse_xml_versions(&xml);
        let picked = versions
            .into_iter()
            .rev()
            .find(|v| v.starts_with("1.20.1-"))
            .ok_or_else(|| "No NeoForge build found for Minecraft 1.20.1.".to_string())?;
        let url = format!("{NEOFORGE_LEGACY_MAVEN_BASE}/{picked}/forge-{picked}-installer.jar");
        return Ok((picked, url));
    }

    // Modern NeoForge (1.20.2+): version prefix is `<minor>.<patch>.` (e.g., 1.21.1 -> `21.1.`, 1.21 -> `21.0.`)
    let parts: Vec<&str> = mc_version.split('.').collect();
    if parts.len() < 2 || parts[0] != "1" {
        return Err(format!("NeoForge is not available for Minecraft {mc_version}."));
    }
    let minor = parts[1];
    let patch = parts.get(2).copied().unwrap_or("0");
    let prefix = format!("{minor}.{patch}.");

    let xml = client
        .get(format!("{NEOFORGE_MAVEN_BASE}/maven-metadata.xml"))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Failed fetching NeoForge metadata: {e}"))?
        .error_for_status()
        .map_err(|e| format!("NeoForge metadata HTTP error: {e}"))?
        .text()
        .await
        .map_err(|e| format!("Read error for NeoForge metadata: {e}"))?;

    let versions = parse_xml_versions(&xml);
    let picked = versions
        .iter()
        .rev()
        .find(|v| v.starts_with(&prefix) && !v.contains("-alpha"))
        .or_else(|| versions.iter().rev().find(|v| v.starts_with(&prefix)))
        .cloned()
        .ok_or_else(|| format!("No NeoForge build found for Minecraft {mc_version}."))?;

    let url = format!("{NEOFORGE_MAVEN_BASE}/{picked}/neoforge-{picked}-installer.jar");
    Ok((picked, url))
}

fn read_manifest_main_class(jar_path: &Path) -> Option<String> {
    let file = File::open(jar_path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let mut mf = archive.by_name("META-INF/MANIFEST.MF").ok()?;
    let mut raw = String::new();
    mf.read_to_string(&mut raw).ok()?;

    let mut unfolded: Vec<String> = Vec::new();
    for line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        if let Some(rest) = line.strip_prefix(' ') {
            if let Some(last) = unfolded.last_mut() {
                last.push_str(rest);
            }
        } else {
            unfolded.push(line.to_string());
        }
    }
    for line in unfolded {
        if line.len() >= 11 && line[..11].eq_ignore_ascii_case("main-class:") {
            let cls = line[11..].trim();
            if !cls.is_empty() {
                return Some(cls.to_string());
            }
        }
    }
    None
}

struct ExtractedInstaller {
    version_id: String,
    version_json_raw: String,
    install_profile_raw: String,
    profile_json: Value,
    download_jobs: Vec<DownloadJob>,
    data_map: HashMap<String, String>,
}

/// Synchronously inspect and unpack an official Forge/NeoForge installer JAR.
fn unpack_forge_installer_sync(
    installer_jar: &Path,
    game_dir: &str,
    mc_version: &str,
    extract_dir: &Path,
) -> Result<ExtractedInstaller, String> {
    let file = File::open(installer_jar)
        .map_err(|e| format!("Failed opening installer JAR: {e}"))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Invalid installer JAR archive: {e}"))?;

    let mut install_profile_raw = String::new();
    {
        let mut entry = archive
            .by_name(INSTALL_PROFILE_FILENAME)
            .map_err(|_| "Installer JAR does not contain install_profile.json.".to_string())?;
        entry
            .read_to_string(&mut install_profile_raw)
            .map_err(|e| format!("Failed reading install_profile.json: {e}"))?;
    }
    let profile_json: Value = serde_json::from_str(&install_profile_raw)
        .map_err(|e| format!("Invalid install_profile.json: {e}"))?;

    // Modern installers embed `version.json`; legacy 1.12.2 installers embed `versionInfo` inside `install_profile.json`
    let version_json_raw = if let Ok(mut entry) = archive.by_name("version.json") {
        let mut s = String::new();
        entry
            .read_to_string(&mut s)
            .map_err(|e| format!("Failed reading version.json from installer: {e}"))?;
        s
    } else if let Some(vi) = profile_json.get("versionInfo") {
        serde_json::to_string_pretty(vi).map_err(|e| format!("Serialize versionInfo failed: {e}"))?
    } else {
        return Err("Installer JAR contains neither version.json nor versionInfo.".to_string());
    };

    let version_json: Value = serde_json::from_str(&version_json_raw)
        .map_err(|e| format!("Invalid embedded version.json: {e}"))?;
    let version_id = version_json
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| profile_json.get("version").and_then(|v| v.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Installer version.json missing 'id'.".to_string())?;

    let libraries_dir = PathBuf::from(game_dir).join("libraries");
    let mut download_jobs: Vec<DownloadJob> = Vec::new();

    // Extract any embedded `maven/` files directly into `<game_dir>/libraries`
    let zip_names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|e| e.name().to_string()))
        .collect();
    let zip_name_set: HashSet<String> = zip_names.iter().cloned().collect();

    for name in &zip_names {
        if let Some(rel) = name.strip_prefix("maven/") {
            if rel.is_empty() || rel.ends_with('/') {
                continue;
            }
            let dest = relpath_to_path(&libraries_dir, rel);
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(mut entry) = archive.by_name(name) {
                if !entry.is_dir() {
                    if let Ok(mut out) = File::create(&dest) {
                        let _ = std::io::copy(&mut entry, &mut out);
                    }
                }
            }
        }
    }

    // Legacy Forge universal jar extraction if `install.filePath` is specified
    if let Some(install_obj) = profile_json.get("install") {
        if let (Some(jar_name), Some(path_coord)) = (
            install_obj.get("filePath").and_then(|v| v.as_str()),
            install_obj.get("path").and_then(|v| v.as_str()),
        ) {
            if let Some(rel) = maven_coord_to_relpath(path_coord) {
                let dest = relpath_to_path(&libraries_dir, &rel);
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(mut entry) = archive.by_name(jar_name) {
                    if let Ok(mut out) = File::create(&dest) {
                        let _ = std::io::copy(&mut entry, &mut out);
                    }
                }
            }
        }
    }

    // Collect installer processor libraries to download
    if let Some(libs) = profile_json.get("libraries").and_then(|v| v.as_array()) {
        for lib in libs {
            let artifact = lib.pointer("/downloads/artifact");
            let rel = artifact
                .and_then(|a| a.get("path").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
                .or_else(|| {
                    lib.get("name")
                        .and_then(|v| v.as_str())
                        .and_then(maven_coord_to_relpath)
                });
            let Some(rel_path) = rel else {
                continue;
            };
            let dest = relpath_to_path(&libraries_dir, &rel_path);
            let sha1 = artifact
                .and_then(|a| a.get("sha1").and_then(|v| v.as_str()))
                .map(|s| s.to_string());
            let size = artifact.and_then(|a| a.get("size").and_then(|v| v.as_u64()));
            if verify_file_sha1(&dest, sha1.as_deref(), size) {
                continue;
            }
            let url = artifact
                .and_then(|a| a.get("url").and_then(|v| v.as_str()))
                .unwrap_or("");
            if !url.is_empty() {
                download_jobs.push(DownloadJob {
                    url: url.to_string(),
                    dest,
                    sha1,
                    size,
                });
            }
        }
    }

    // Build processor data map & extract `/` resources from installer JAR
    let vanilla_jar = PathBuf::from(game_dir)
        .join("versions")
        .join(mc_version)
        .join(format!("{mc_version}.jar"));
    let mut data_map: HashMap<String, String> = HashMap::new();
    data_map.insert("SIDE".to_string(), "client".to_string());
    data_map.insert(
        "MINECRAFT_JAR".to_string(),
        vanilla_jar.to_string_lossy().to_string(),
    );
    data_map.insert("ROOT".to_string(), game_dir.to_string());
    data_map.insert(
        "INSTALLER".to_string(),
        installer_jar.to_string_lossy().to_string(),
    );
    data_map.insert(
        "LIBRARY_DIR".to_string(),
        libraries_dir.to_string_lossy().to_string(),
    );

    if let Some(raw_data) = profile_json.get("data").and_then(|v| v.as_object()) {
        for (key, entry) in raw_data {
            let Some(val) = entry.get("client").and_then(|v| v.as_str()) else {
                continue;
            };
            if let Some(zip_member) = val.strip_prefix('/') {
                if zip_name_set.contains(zip_member) {
                    let out_path = relpath_to_path(extract_dir, zip_member);
                    if let Some(parent) = out_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Ok(mut zf) = archive.by_name(zip_member) {
                        if let Ok(mut out) = File::create(&out_path) {
                            let _ = std::io::copy(&mut zf, &mut out);
                        }
                    }
                    data_map.insert(key.clone(), out_path.to_string_lossy().to_string());
                } else {
                    data_map.insert(key.clone(), val.to_string());
                }
            } else if val.starts_with('[') && val.ends_with(']') {
                if let Some(rel) = maven_coord_to_relpath(val) {
                    data_map.insert(
                        key.clone(),
                        relpath_to_path(&libraries_dir, &rel)
                            .to_string_lossy()
                            .to_string(),
                    );
                } else {
                    data_map.insert(key.clone(), val.to_string());
                }
            } else if val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2 {
                data_map.insert(key.clone(), val[1..val.len() - 1].to_string());
            } else {
                data_map.insert(key.clone(), val.to_string());
            }
        }
    }

    Ok(ExtractedInstaller {
        version_id,
        version_json_raw,
        install_profile_raw,
        profile_json,
        download_jobs,
        data_map,
    })
}

async fn install_forge_or_neoforge(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    is_neoforge: bool,
    loader_version_override: Option<&str>,
    java_exe: &Path,
    java_major: u32,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    let loader_name = if is_neoforge { "NeoForge" } else { "Forge" };

    emit_progress(
        app,
        &format!("Resolving {loader_name} installer for {mc_version}..."),
        0.48,
    );

    let (resolved_ver, installer_url) = if is_neoforge {
        resolve_neoforge_installer_url(client, mc_version, loader_version_override).await?
    } else {
        resolve_forge_installer_url(client, mc_version, loader_version_override).await?
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "flylauncher_{}_{}",
        loader_name.to_ascii_lowercase(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("Failed creating temp installer folder: {e}"))?;

    let result = async {
        let installer_jar = tmp_dir.join(format!("{loader_name}-installer.jar"));
        emit_progress(
            app,
            &format!("Downloading {loader_name} {resolved_ver} installer..."),
            0.52,
        );
        download_file_atomic(client, &installer_url, &installer_jar, None, None, 2).await?;

        let extract_dir = tmp_dir.join("extracted");
        let extracted =
            unpack_forge_installer_sync(&installer_jar, game_dir, mc_version, &extract_dir)?;

        // Write `<version_id>.json` and `install_profile.json`
        let ver_dir = PathBuf::from(game_dir)
            .join("versions")
            .join(&extracted.version_id);
        fs::create_dir_all(&ver_dir)
            .map_err(|e| format!("Failed creating version dir: {e}"))?;

        let ver_json_path = ver_dir.join(format!("{}.json", extracted.version_id));
        fs::write(&ver_json_path, &extracted.version_json_raw)
            .map_err(|e| format!("Failed writing version JSON: {e}"))?;
        let prof_path = ver_dir.join(INSTALL_PROFILE_FILENAME);
        fs::write(&prof_path, &extracted.install_profile_raw)
            .map_err(|e| format!("Failed writing install_profile.json: {e}"))?;

        // Remove stale marker before processors run
        let _ = fs::remove_file(ver_dir.join(MARKER_FILENAME));

        // Download processor libraries & version libraries concurrently
        run_parallel_downloads(
            client,
            extracted.download_jobs,
            &format!("Downloading {loader_name} processor libraries"),
            0.56,
            0.14,
            app,
        )
        .await?;
        ensure_version_libraries(client, game_dir, &extracted.version_id, app).await?;

        // Execute client processors with explicit Java + full log capture
        let log_path = get_logs_dir(game_dir).join(LOADER_INSTALL_LOG_NAME);
        let mut log_file = File::create(&log_path)
            .map_err(|e| format!("Failed creating loader-install.log: {e}"))?;
        let _ = writeln!(
            log_file,
            "=== {APP_NAME} {APP_VERSION} Loader Install Log ===\nLoader: {loader_name} ({resolved_ver})\nMinecraft: {mc_version}\nVersion ID: {}\nJava: {} (Java {java_major})\nGame Dir: {game_dir}\n===================================================",
            extracted.version_id,
            java_exe.display()
        );

        let libraries_dir = PathBuf::from(game_dir).join("libraries");
        let processors: Vec<&Value> = extracted
            .profile_json
            .get("processors")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|p| {
                        p.get("sides")
                            .and_then(|s| s.as_array())
                            .map(|sides| {
                                sides.is_empty()
                                    || sides.iter().any(|s| s.as_str() == Some("client"))
                            })
                            .unwrap_or(true)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let total_procs = processors.len();
        let cp_sep = if cfg!(windows) { ";" } else { ":" };

        for (idx, proc) in processors.iter().enumerate() {
            let step = idx + 1;
            let jar_coord = proc.get("jar").and_then(|v| v.as_str()).unwrap_or("");
            let jar_rel = maven_coord_to_relpath(jar_coord)
                .ok_or_else(|| format!("Invalid processor jar coordinate: {jar_coord}"))?;
            let jar_path = relpath_to_path(&libraries_dir, &jar_rel);
            if !jar_path.is_file() {
                return Err(format!(
                    "Missing processor jar: {}",
                    jar_path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            let main_class = read_manifest_main_class(&jar_path).ok_or_else(|| {
                format!(
                    "No Main-Class in processor jar {}",
                    jar_path.file_name().unwrap_or_default().to_string_lossy()
                )
            })?;

            let mut cp_entries = vec![jar_path.to_string_lossy().to_string()];
            if let Some(cp_arr) = proc.get("classpath").and_then(|v| v.as_array()) {
                for cp_item in cp_arr {
                    if let Some(coord) = cp_item.as_str() {
                        if let Some(rel) = maven_coord_to_relpath(coord) {
                            cp_entries.push(
                                relpath_to_path(&libraries_dir, &rel)
                                    .to_string_lossy()
                                    .to_string(),
                            );
                        }
                    }
                }
            }

            let resolved_args: Vec<String> = proc
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.as_str())
                        .map(|s| resolve_install_profile_token(s, &extracted.data_map, &libraries_dir))
                        .collect()
                })
                .unwrap_or_default();

            let ratio = 0.72 + 0.24 * (step as f64 / total_procs.max(1) as f64);
            emit_progress(
                app,
                &format!("Running {loader_name} processor {step}/{total_procs}..."),
                ratio,
            );

            let mut cmd = Command::new(java_exe);
            cmd.current_dir(game_dir)
                .arg("-cp")
                .arg(cp_entries.join(cp_sep))
                .arg(&main_class)
                .args(&resolved_args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());

            #[cfg(windows)]
            {
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }

            let out = cmd
                .output()
                .await
                .map_err(|e| format!("Failed launching {loader_name} processor {step}: {e}"))?;

            let rc = out.status.code().unwrap_or(-1);
            let stdout_str = String::from_utf8_lossy(&out.stdout);
            let stderr_str = String::from_utf8_lossy(&out.stderr);

            let _ = writeln!(
                log_file,
                "\n--- Processor {step}/{total_procs} ({main_class}) exit code {rc} ---"
            );
            if !stdout_str.trim().is_empty() {
                let _ = writeln!(log_file, "[STDOUT]\n{}", stdout_str.trim());
            }
            if !stderr_str.trim().is_empty() {
                let _ = writeln!(log_file, "[STDERR]\n{}", stderr_str.trim());
            }
            let _ = log_file.flush();

            if !out.status.success() {
                let snippet = stderr_str
                    .lines()
                    .chain(stdout_str.lines())
                    .rev()
                    .find(|l| !l.trim().is_empty() && !l.trim().starts_with("at "))
                    .unwrap_or("See loader-install.log for details")
                    .trim();
                return Err(format!(
                    "{loader_name} processor {step}/{total_procs} failed (code {rc}): {snippet}. Log: {}",
                    log_path.display()
                ));
            }
        }

        // Strict verification + `.flylauncher-ok` marker
        emit_progress(app, &format!("Verifying {loader_name} installation..."), 0.98);
        let verify_res = verify_loader_installation(
            game_dir,
            &extracted.version_id,
            mc_version,
            loader_name,
            false,
        );
        if !verify_res.ok {
            let _ = writeln!(log_file, "\n[VERIFICATION FAILED] {}", verify_res.reason);
            return Err(format!(
                "{} See {}.",
                verify_res.reason,
                log_path.display()
            ));
        }
        write_ok_marker(
            game_dir,
            &extracted.version_id,
            mc_version,
            loader_name,
            &verify_res.checked_files,
        )?;
        let _ = writeln!(
            log_file,
            "\n[VERIFIED OK] Wrote {MARKER_FILENAME} ({} files checked).",
            verify_res.checked_files.len()
        );

        Ok(extracted.version_id)
    }
    .await;

    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

// ----------------------------------------------------------------------
// OptiFine & ForgeOptiFine Installers (optifine.net + BMCLAPI fallback)
// ----------------------------------------------------------------------

fn is_valid_zip_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    magic == [0x50, 0x4B, 0x03, 0x04]
}

fn extract_optifine_edition(filename: &str, mc_version: &str) -> String {
    let stem = filename
        .trim()
        .strip_suffix(".jar")
        .or_else(|| filename.trim().strip_suffix(".JAR"))
        .unwrap_or(filename.trim());
    let no_pre = stem
        .strip_prefix("preview_")
        .or_else(|| stem.strip_prefix("PREVIEW_"))
        .unwrap_or(stem);
    let prefix = format!("OptiFine_{mc_version}_");
    if let Some(rest) = no_pre.strip_prefix(&prefix) {
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    // Case-insensitive fallback strip
    let low_no_pre = no_pre.to_ascii_lowercase();
    let low_prefix = prefix.to_ascii_lowercase();
    if low_no_pre.starts_with(&low_prefix) && no_pre.len() > prefix.len() {
        return no_pre[prefix.len()..].to_string();
    }
    "HD_U".to_string()
}

async fn try_download_optifine_official(
    client: &Client,
    mc_version: &str,
    dest: &Path,
) -> Result<(String, String), String> {
    let html = client
        .get(OPTIFINE_DOWNLOADS_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("optifine.net request failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("optifine.net HTTP error: {e}"))?
        .text()
        .await
        .map_err(|e| format!("optifine.net read error: {e}"))?;

    let escaped_ver = regex::escape(mc_version);
    let pattern = format!(r#"(?i)adloadx\?f=((?:preview_)?OptiFine_{escaped_ver}_[^"'&\s<>]+\.jar)"#);
    let re = Regex::new(&pattern).map_err(|e| format!("Regex error: {e}"))?;

    let mut releases: Vec<String> = Vec::new();
    let mut previews: Vec<String> = Vec::new();
    for cap in re.captures_iter(&html) {
        if let Some(m) = cap.get(1) {
            let fname = m.as_str().trim().to_string();
            if fname.to_ascii_lowercase().starts_with("preview_") {
                if !previews.contains(&fname) {
                    previews.push(fname);
                }
            } else if !releases.contains(&fname) {
                releases.push(fname);
            }
        }
    }

    let chosen_file = releases
        .into_iter()
        .next()
        .or_else(|| previews.into_iter().next())
        .ok_or_else(|| format!("OptiFine has no listed release for Minecraft {mc_version} on optifine.net."))?;

    let adload_url = format!("{OPTIFINE_BASE_URL}/adloadx?f={chosen_file}");
    let ad_html = client
        .get(&adload_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("optifine.net adloadx failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("optifine.net adloadx HTTP error: {e}"))?
        .text()
        .await
        .map_err(|e| format!("optifine.net adloadx read error: {e}"))?;

    let dl_re = Regex::new(r#"(?i)(downloadx\?f=[^"'\s<>]+)"#)
        .map_err(|e| format!("Regex error: {e}"))?;
    let dl_rel = dl_re
        .captures(&ad_html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().replace("&amp;", "&"))
        .ok_or_else(|| "Could not parse OptiFine download token from optifine.net.".to_string())?;

    let dl_url = format!("{OPTIFINE_BASE_URL}/{dl_rel}");
    let _ = fs::remove_file(dest);
    download_file_atomic(client, &dl_url, dest, None, None, 1).await?;

    if !is_valid_zip_file(dest) {
        let _ = fs::remove_file(dest);
        return Err("optifine.net returned a non-JAR response.".to_string());
    }

    let edition = extract_optifine_edition(&chosen_file, mc_version);
    Ok((chosen_file, edition))
}

async fn try_download_optifine_bmclapi(
    client: &Client,
    mc_version: &str,
    dest: &Path,
) -> Result<(String, String), String> {
    let list_url = format!("{BMCLAPI_OPTIFINE_BASE}/{mc_version}");
    let entries: Value = client
        .get(&list_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("OptiFine mirror request failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("OptiFine mirror HTTP error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Invalid OptiFine mirror JSON: {e}"))?;

    let arr = entries
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| format!("OptiFine is not available for Minecraft {mc_version}."))?;

    // Prefer newest non-preview build, otherwise newest preview build
    let picked = arr
        .iter()
        .rev()
        .find(|item| {
            let patch = item
                .get("patch")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            !patch.contains("pre")
        })
        .unwrap_or(&arr[arr.len() - 1]);

    let of_type = picked
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "OptiFine entry missing type.".to_string())?;
    let patch = picked
        .get("patch")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "OptiFine entry missing patch.".to_string())?;
    let filename = picked
        .get("filename")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("OptiFine_{mc_version}_{of_type}_{patch}.jar"));

    let dl_url = format!("{BMCLAPI_OPTIFINE_BASE}/{mc_version}/{of_type}/{patch}");
    let _ = fs::remove_file(dest);
    download_file_atomic(client, &dl_url, dest, None, None, 2).await?;

    if !is_valid_zip_file(dest) {
        let _ = fs::remove_file(dest);
        return Err("OptiFine mirror returned an invalid JAR file.".to_string());
    }

    let edition = format!("{of_type}_{patch}");
    Ok((filename, edition))
}

async fn download_optifine_jar(
    client: &Client,
    mc_version: &str,
    dest: &Path,
    app: Option<&AppHandle>,
) -> Result<(String, String), String> {
    emit_progress(app, &format!("Finding OptiFine for Minecraft {mc_version}..."), 0.52);

    match try_download_optifine_official(client, mc_version, dest).await {
        Ok(res) => Ok(res),
        Err(official_err) => {
            emit_progress(
                app,
                &format!("Downloading OptiFine for {mc_version} (mirror)..."),
                0.56,
            );
            try_download_optifine_bmclapi(client, mc_version, dest).await.map_err(|mirror_err| {
                format!(
                    "No OptiFine build available for Minecraft {mc_version} ({official_err}; {mirror_err})."
                )
            })
        }
    }
}

/// Extract embedded `launchwrapper-of-<ver>.jar` from the OptiFine installer JAR
/// into `<game_dir>/libraries/optifine/launchwrapper-of/<ver>/`, returning `Some(ver)` if found.
fn extract_optifine_launchwrapper_sync(
    optifine_jar: &Path,
    libraries_dir: &Path,
) -> Result<Option<String>, String> {
    let file = File::open(optifine_jar)
        .map_err(|e| format!("Failed opening OptiFine JAR: {e}"))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Invalid OptiFine JAR archive: {e}"))?;

    let mut lw_entry_name: Option<String> = None;
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        let name = entry.name();
        if !entry.is_dir()
            && !name.contains('/')
            && name.starts_with("launchwrapper-of-")
            && name.ends_with(".jar")
        {
            lw_entry_name = Some(name.to_string());
            break;
        }
    }

    let Some(entry_name) = lw_entry_name else {
        return Ok(None);
    };
    let lw_ver = entry_name
        .strip_prefix("launchwrapper-of-")
        .and_then(|s| s.strip_suffix(".jar"))
        .unwrap_or("2.3")
        .to_string();

    let dest = libraries_dir
        .join("optifine")
        .join("launchwrapper-of")
        .join(&lw_ver)
        .join(format!("launchwrapper-of-{lw_ver}.jar"));
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating launchwrapper-of dir: {e}"))?;
    }

    let mut entry = archive
        .by_name(&entry_name)
        .map_err(|e| format!("Failed reading {entry_name}: {e}"))?;
    let mut out = File::create(&dest)
        .map_err(|e| format!("Failed creating {}: {e}", dest.display()))?;
    std::io::copy(&mut entry, &mut out)
        .map_err(|e| format!("Failed extracting {entry_name}: {e}"))?;

    Ok(Some(lw_ver))
}

async fn install_optifine(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    java_exe: &Path,
    java_major: u32,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    let tmp_dir = std::env::temp_dir().join(format!(
        "flylauncher_optifine_{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("Failed creating temp OptiFine dir: {e}"))?;

    let result = async {
        let installer_jar = tmp_dir.join("OptiFine-installer.jar");
        let (filename, edition) =
            download_optifine_jar(client, mc_version, &installer_jar, app).await?;

        let of_coord_ver = format!("{mc_version}_{edition}");
        let version_id = format!("{mc_version}-OptiFine_{edition}");
        let libraries_dir = PathBuf::from(game_dir).join("libraries");
        let vanilla_jar = PathBuf::from(game_dir)
            .join("versions")
            .join(mc_version)
            .join(format!("{mc_version}.jar"));
        if !vanilla_jar.is_file() {
            return Err(format!("Base Minecraft jar missing: {}", vanilla_jar.display()));
        }

        let patched_jar = libraries_dir
            .join("optifine")
            .join("OptiFine")
            .join(&of_coord_ver)
            .join(format!("OptiFine-{of_coord_ver}.jar"));
        if let Some(parent) = patched_jar.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating OptiFine library folder: {e}"))?;
        }

        emit_progress(app, &format!("Patching Minecraft {mc_version} with OptiFine..."), 0.72);

        let log_path = get_logs_dir(game_dir).join(LOADER_INSTALL_LOG_NAME);
        let mut log_file = File::create(&log_path)
            .map_err(|e| format!("Failed creating loader-install.log: {e}"))?;
        let _ = writeln!(
            log_file,
            "=== {APP_NAME} {APP_VERSION} OptiFine Install Log ===\nFile: {filename}\nMinecraft: {mc_version}\nVersion ID: {version_id}\nJava: {} (Java {java_major})\n===================================================",
            java_exe.display()
        );

        let mut cmd = Command::new(java_exe);
        cmd.current_dir(game_dir)
            .arg("-cp")
            .arg(&installer_jar)
            .arg("optifine.Patcher")
            .arg(&vanilla_jar)
            .arg(&installer_jar)
            .arg(&patched_jar)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }

        let out = cmd
            .output()
            .await
            .map_err(|e| format!("Failed running optifine.Patcher: {e}"))?;

        let rc = out.status.code().unwrap_or(-1);
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let stderr_str = String::from_utf8_lossy(&out.stderr);
        let _ = writeln!(log_file, "Patcher exit code: {rc}");
        if !stdout_str.trim().is_empty() {
            let _ = writeln!(log_file, "[STDOUT]\n{}", stdout_str.trim());
        }
        if !stderr_str.trim().is_empty() {
            let _ = writeln!(log_file, "[STDERR]\n{}", stderr_str.trim());
        }

        if !out.status.success() || !patched_jar.is_file() || fs::metadata(&patched_jar).map(|m| m.len()).unwrap_or(0) == 0 {
            let snippet = stderr_str
                .lines()
                .chain(stdout_str.lines())
                .rev()
                .find(|l| !l.trim().is_empty() && !l.trim().starts_with("at "))
                .unwrap_or("See loader-install.log for details")
                .trim();
            return Err(format!(
                "OptiFine patcher failed (code {rc}): {snippet}. Log: {}",
                log_path.display()
            ));
        }

        emit_progress(app, "Configuring OptiFine launch profile...", 0.85);
        let lw_of_ver = extract_optifine_launchwrapper_sync(&installer_jar, &libraries_dir)?;

        let mut libs_vec = vec![json!({ "name": format!("optifine:OptiFine:{of_coord_ver}") })];
        if let Some(lw_ver) = lw_of_ver {
            libs_vec.push(json!({ "name": format!("optifine:launchwrapper-of:{lw_ver}") }));
        } else {
            libs_vec.push(json!({
                "name": "net.minecraft:launchwrapper:1.12",
                "url": format!("{MOJANG_LIBRARIES_BASE}/")
            }));
        }

        let vanilla_json = read_version_json(game_dir, mc_version);
        let legacy_args = vanilla_json
            .as_ref()
            .and_then(|v| v.get("minecraftArguments").and_then(|s| s.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let version_json = if let Some(mc_args) = legacy_args {
            json!({
                "id": version_id,
                "inheritsFrom": mc_version,
                "type": "release",
                "mainClass": "net.minecraft.launchwrapper.Launch",
                "minecraftArguments": format!("{mc_args} --tweakClass optifine.OptiFineTweaker"),
                "libraries": libs_vec
            })
        } else {
            json!({
                "id": version_id,
                "inheritsFrom": mc_version,
                "type": "release",
                "mainClass": "net.minecraft.launchwrapper.Launch",
                "arguments": {
                    "game": ["--tweakClass", "optifine.OptiFineTweaker"]
                },
                "libraries": libs_vec
            })
        };

        let ver_dir = PathBuf::from(game_dir).join("versions").join(&version_id);
        fs::create_dir_all(&ver_dir)
            .map_err(|e| format!("Failed creating OptiFine version dir: {e}"))?;
        let ver_json_path = ver_dir.join(format!("{version_id}.json"));
        let json_str = serde_json::to_string_pretty(&version_json)
            .map_err(|e| format!("Serialize OptiFine JSON failed: {e}"))?;
        fs::write(&ver_json_path, json_str)
            .map_err(|e| format!("Failed writing OptiFine JSON: {e}"))?;

        ensure_version_libraries(client, game_dir, &version_id, app).await?;

        emit_progress(app, "Verifying OptiFine installation...", 0.96);
        let ver_res = verify_loader_installation(game_dir, &version_id, mc_version, "OptiFine", false);
        if !ver_res.ok {
            return Err(ver_res.reason);
        }
        write_ok_marker(game_dir, &version_id, mc_version, "OptiFine", &ver_res.checked_files)?;

        Ok(version_id)
    }
    .await;

    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

async fn install_forge_optifine(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    loader_version_override: Option<&str>,
    config: &LauncherConfig,
    java_exe: &Path,
    java_major: u32,
    force_reinstall_loader: bool,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    // 1. Reuse existing verified Forge build for this MC version unless Repair/reinstall requested
    let forge_version_id = if !force_reinstall_loader {
        if let Some(existing) =
            resolve_profile_version_id(mc_version, "Forge", game_dir, Some(config), "", None)
        {
            let check = verify_loader_installation(game_dir, &existing, mc_version, "Forge", true);
            if check.ok {
                existing
            } else {
                install_forge_or_neoforge(
                    client,
                    game_dir,
                    mc_version,
                    false,
                    loader_version_override,
                    java_exe,
                    java_major,
                    app,
                )
                .await?
            }
        } else {
            install_forge_or_neoforge(
                client,
                game_dir,
                mc_version,
                false,
                loader_version_override,
                java_exe,
                java_major,
                app,
            )
            .await?
        }
    } else {
        install_forge_or_neoforge(
            client,
            game_dir,
            mc_version,
            false,
            loader_version_override,
            java_exe,
            java_major,
            app,
        )
        .await?
    };

    // 2. Download OptiFine JAR directly into `instances/<mc_version>-ForgeOptiFine/mods/`
    let profile_dir = get_profile_dir(game_dir, mc_version, "ForgeOptiFine");
    ensure_profile_dirs(&profile_dir);
    let mods_dir = profile_dir.join("mods");

    // Clean any previous OptiFine jar in this profile's mods folder
    if let Ok(entries) = fs::read_dir(&mods_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let low = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if low.contains("optifine") && low.ends_with(".jar") {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }

    let tmp_jar = mods_dir.join(format!("OptiFine_{mc_version}_downloading.jar"));
    let (filename, _edition) = download_optifine_jar(client, mc_version, &tmp_jar, app).await?;
    let final_jar = mods_dir.join(&filename);
    if final_jar != tmp_jar {
        let _ = fs::remove_file(&final_jar);
        fs::rename(&tmp_jar, &final_jar)
            .map_err(|e| format!("Failed saving OptiFine mod jar: {e}"))?;
    }

    emit_progress(app, &format!("Installed Forge + OptiFine ({filename})"), 0.98);
    Ok(forge_version_id)
}

// ----------------------------------------------------------------------
// Unified Entrypoint: Install Minecraft + Selected Loader
// ----------------------------------------------------------------------

pub async fn install_profile(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    loader: &str,
    loader_version_override: Option<&str>,
    config: &mut LauncherConfig,
    save_to_profile_map: bool,
    force_reinstall_loader: bool,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    let norm_loader = if loader.trim().is_empty() {
        "Vanilla"
    } else {
        loader.trim()
    };

    // 1. Always ensure vanilla base is installed first
    install_vanilla(client, game_dir, mc_version, app).await?;
    if norm_loader.eq_ignore_ascii_case("vanilla") {
        return Ok(mc_version.to_string());
    }

    // 2. Resolve/download required Java before running Forge/NeoForge processors
    let java_info = resolve_java(
        client,
        game_dir,
        mc_version,
        mc_version,
        &config.java_mode,
        &config.java_custom_path,
        true,
        app,
    )
    .await?;
    let installer_java = console_java_sibling(Path::new(&java_info.path));

    // If force reinstalling, remove existing marker so stale installs cannot pass
    if force_reinstall_loader {
        if let Some(existing_id) =
            resolve_profile_version_id(mc_version, norm_loader, game_dir, Some(config), "", None)
        {
            let _ = fs::remove_file(
                PathBuf::from(game_dir)
                    .join("versions")
                    .join(&existing_id)
                    .join(MARKER_FILENAME),
            );
        }
    }

    let real_id = match norm_loader.to_ascii_lowercase().as_str() {
        "fabric" => {
            install_fabric_or_quilt(client, game_dir, mc_version, false, loader_version_override, app)
                .await?
        }
        "quilt" => {
            install_fabric_or_quilt(client, game_dir, mc_version, true, loader_version_override, app)
                .await?
        }
        "forge" => {
            install_forge_or_neoforge(
                client,
                game_dir,
                mc_version,
                false,
                loader_version_override,
                &installer_java,
                java_info.major,
                app,
            )
            .await?
        }
        "neoforge" => {
            install_forge_or_neoforge(
                client,
                game_dir,
                mc_version,
                true,
                loader_version_override,
                &installer_java,
                java_info.major,
                app,
            )
            .await?
        }
        "optifine" => {
            install_optifine(
                client,
                game_dir,
                mc_version,
                &installer_java,
                java_info.major,
                app,
            )
            .await?
        }
        "forgeoptifine" => {
            install_forge_optifine(
                client,
                game_dir,
                mc_version,
                loader_version_override,
                config,
                &installer_java,
                java_info.major,
                force_reinstall_loader,
                app,
            )
            .await?
        }
        _ => return Err(format!("Unsupported mod loader: {norm_loader}")),
    };

    if save_to_profile_map {
        let key = get_profile_key(mc_version, norm_loader, "");
        config.profile_loader_map.insert(key, real_id.clone());
        let _ = save_config(config);
    }

    Ok(real_id)
}

/// Delete an installed Minecraft version or loader installation from disk and
/// remove its mapping from `launcher_config.json` so it no longer shows as
/// `[Installed]`. Preserves player saves/worlds in `.mylauncher` / `instances/`.
pub fn delete_installed_version(
    game_dir: &str,
    mc_version: &str,
    loader: &str,
    config: &mut LauncherConfig,
) -> Result<String, String> {
    let mc = mc_version.trim();
    if mc.is_empty() {
        return Err("No Minecraft version selected.".to_string());
    }
    let norm_loader = if loader.trim().is_empty() {
        "Vanilla"
    } else {
        loader.trim()
    };
    let lower_loader = norm_loader.to_ascii_lowercase();
    let versions_root = PathBuf::from(game_dir).join("versions");

    if lower_loader == "vanilla" {
        let ver_dir = versions_root.join(mc);
        if !ver_dir.exists() {
            return Err(format!("Minecraft {mc} (Vanilla) is not installed."));
        }
        fs::remove_dir_all(&ver_dir)
            .map_err(|e| format!("Failed deleting Minecraft {mc}: {e}"))?;
        return Ok(format!("Minecraft {mc} (Vanilla)"));
    }

    let profile_key = get_profile_key(mc, norm_loader, "");
    let mapped_id = config.profile_loader_map.remove(&profile_key);

    if lower_loader == "forgeoptifine" {
        // Remove OptiFine mod jar(s) from the ForgeOptiFine mods folder
        let mods_dir = get_profile_dir(game_dir, mc, "ForgeOptiFine").join("mods");
        let mut removed_any = mapped_id.is_some();
        if let Ok(entries) = fs::read_dir(&mods_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if fname.contains("optifine") && fname.ends_with(".jar") {
                        let _ = fs::remove_file(&p);
                        removed_any = true;
                    }
                }
            }
        }
        // Only remove the underlying Forge version dir if plain Forge & modpacks don't use it
        if let Some(ref fid) = mapped_id {
            let used_by_other_map = config.profile_loader_map.values().any(|v| v == fid);
            let used_by_pack = config.installed_modpacks.values().any(|m| {
                m.get("installed_version_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s == fid)
            });
            if !used_by_other_map && !used_by_pack {
                let ver_dir = versions_root.join(fid);
                if ver_dir.is_dir() {
                    let _ = fs::remove_dir_all(&ver_dir);
                }
            }
        }
        save_config(config)?;
        if !removed_any {
            return Err(format!("{mc} (ForgeOptiFine) is not installed."));
        }
        return Ok(format!("{mc} (ForgeOptiFine)"));
    }

    // Collect every version directory matching `(mc_version, loader)` so fallback
    // discovery cannot pick up an older leftover build after deletion.
    let mut ids_to_remove: HashSet<String> = HashSet::new();
    if let Some(mid) = mapped_id {
        if !mid.trim().is_empty() {
            ids_to_remove.insert(mid);
        }
    }
    for vid in get_installed_version_ids(game_dir) {
        if matches_loader_id(&vid, mc, norm_loader, game_dir) {
            ids_to_remove.insert(vid);
        }
    }

    if ids_to_remove.is_empty() {
        let _ = save_config(config);
        return Err(format!("{mc} ({norm_loader}) is not installed."));
    }

    for vid in &ids_to_remove {
        let ver_dir = versions_root.join(vid);
        if ver_dir.is_dir() {
            fs::remove_dir_all(&ver_dir)
                .map_err(|e| format!("Failed deleting {vid}: {e}"))?;
        }
    }

    // Drop any other profile_loader_map entries pointing to the deleted version IDs
    config
        .profile_loader_map
        .retain(|_, v| !ids_to_remove.contains(v));
    save_config(config)?;

    Ok(format!("{mc} ({norm_loader})"))
}
