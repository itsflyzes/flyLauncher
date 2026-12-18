//! Async Modrinth & CurseForge client, `.mrpack` modpack installer,
//! and installed-mods manager for flyLauncher (Stage 3).
//!
//! Capabilities:
//! - Search Modrinth v2 (mods, modpacks, resourcepacks, shaders) filtered by
//!   active Minecraft version & loader.
//! - Optional CurseForge v1 search & install when `curseforge_api_key` is set.
//! - Automatic required-dependency installation for Modrinth mods.
//! - Full `.mrpack` modpack installation: creates `instances/<pack_name>/`,
//!   downloads all modpack files in parallel (SHA-1 verified), extracts
//!   `overrides/` + `client-overrides/`, installs the required loader, and
//!   registers the pack in `launcher_config.json`.
//! - Manage installed mods (`.jar` / `.jar.disabled`): list, toggle, delete.

use crate::core::config::{
    sanitize_instance_name, save_config, LauncherConfig,
};
use crate::core::installer::{
    download_file_atomic, ensure_profile_dirs, install_profile, relpath_to_path, DownloadJob,
};
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use zip::ZipArchive;

const MODRINTH_API: &str = "https://api.modrinth.com/v2";
const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";
const CF_GAME_ID_MINECRAFT: u32 = 432;
const MAX_CONCURRENT_PACK_DOWNLOADS: usize = 16;

#[derive(Debug, Clone, Serialize)]
pub struct ModProject {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: String,
    pub project_type: String, // "mod" | "modpack" | "resourcepack" | "shader"
    pub source: String,       // "modrinth" | "curseforge"
    pub web_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModSearchResult {
    pub projects: Vec<ModProject>,
    pub total_hits: u64,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledModFile {
    pub filename: String,
    pub path: String,
    pub enabled: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledModpackItem {
    pub key: String,
    pub name: String,
    pub mc_version: String,
    pub loader: String,
    pub folder_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledContentResponse {
    pub mods: Vec<InstalledModFile>,
    pub modpacks: Vec<InstalledModpackItem>,
    pub profile_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallModResult {
    pub project_id: String,
    pub title: String,
    pub project_type: String,
    pub installed_files: Vec<String>,
    pub modpack_key: Option<String>,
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

fn modrinth_loader_slug(loader: &str) -> Option<&'static str> {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => Some("fabric"),
        "quilt" => Some("quilt"),
        "forge" | "forgeoptifine" => Some("forge"),
        "neoforge" => Some("neoforge"),
        _ => None,
    }
}

fn curseforge_loader_type(loader: &str) -> Option<u32> {
    match loader.trim().to_ascii_lowercase().as_str() {
        "forge" | "forgeoptifine" => Some(1),
        "fabric" => Some(4),
        "quilt" => Some(5),
        "neoforge" => Some(6),
        _ => None,
    }
}

fn curseforge_class_id(project_type: &str) -> u32 {
    match project_type.trim().to_ascii_lowercase().as_str() {
        "modpack" => 4471,
        "resourcepack" => 12,
        "shader" => 6552,
        _ => 6, // Mods
    }
}

fn target_subdir_for_type(project_type: &str) -> &'static str {
    match project_type.trim().to_ascii_lowercase().as_str() {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        _ => "mods",
    }
}

// ----------------------------------------------------------------------
// Search: Modrinth & CurseForge
// ----------------------------------------------------------------------

pub async fn search_mods(
    client: &Client,
    query: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
    source: &str,
    offset: u32,
    limit: u32,
    curseforge_api_key: &str,
) -> Result<ModSearchResult, String> {
    if source.trim().eq_ignore_ascii_case("curseforge") {
        if curseforge_api_key.trim().is_empty() {
            return Err(
                "CurseForge API key is empty. Add your key in Settings to browse CurseForge."
                    .to_string(),
            );
        }
        return search_curseforge(
            client,
            query,
            project_type,
            mc_version,
            loader,
            offset,
            limit,
            curseforge_api_key,
        )
        .await;
    }

    search_modrinth(client, query, project_type, mc_version, loader, offset, limit).await
}

async fn search_modrinth(
    client: &Client,
    query: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
    offset: u32,
    limit: u32,
) -> Result<ModSearchResult, String> {
    let ptype = match project_type.trim().to_ascii_lowercase().as_str() {
        "modpack" => "modpack",
        "resourcepack" => "resourcepack",
        "shader" => "shader",
        _ => "mod",
    };

    let mut facets: Vec<Vec<String>> = vec![vec![format!("project_type:{ptype}")]];
    if !mc_version.trim().is_empty() {
        facets.push(vec![format!("versions:{}", mc_version.trim())]);
    }
    if ptype == "mod" || ptype == "modpack" {
        if let Some(slug) = modrinth_loader_slug(loader) {
            facets.push(vec![format!("categories:{slug}")]);
        }
    }

    let facets_json = serde_json::to_string(&facets).unwrap_or_else(|_| "[]".to_string());

    let resp = client
        .get(format!("{MODRINTH_API}/search"))
        .query(&[
            ("query", query.trim()),
            ("facets", facets_json.as_str()),
            ("limit", &limit.clamp(1, 30).to_string()),
            ("offset", &offset.to_string()),
            ("index", "relevance"),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Modrinth network error: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Modrinth search failed (HTTP {}).", resp.status().as_u16()));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Modrinth search JSON: {e}"))?;

    let total_hits = data.get("total_hits").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut projects = Vec::new();

    if let Some(hits) = data.get("hits").and_then(|v| v.as_array()) {
        for hit in hits {
            let id = hit
                .get("project_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                continue;
            }
            let slug = hit
                .get("slug")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            let title = hit
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or(&slug)
                .to_string();
            let description = hit
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let author = hit
                .get("author")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string();
            let downloads = hit.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
            let icon_url = hit
                .get("icon_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let hit_type = hit
                .get("project_type")
                .and_then(|v| v.as_str())
                .unwrap_or(ptype)
                .to_string();

            projects.push(ModProject {
                id,
                web_url: format!("https://modrinth.com/{hit_type}/{slug}"),
                slug,
                title,
                description,
                author,
                downloads,
                icon_url,
                project_type: hit_type,
                source: "modrinth".to_string(),
            });
        }
    }

    Ok(ModSearchResult {
        projects,
        total_hits,
        source: "modrinth".to_string(),
    })
}

async fn search_curseforge(
    client: &Client,
    query: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
    offset: u32,
    limit: u32,
    api_key: &str,
) -> Result<ModSearchResult, String> {
    let class_id = curseforge_class_id(project_type);
    let mut params: Vec<(&str, String)> = vec![
        ("gameId", CF_GAME_ID_MINECRAFT.to_string()),
        ("classId", class_id.to_string()),
        ("searchFilter", query.trim().to_string()),
        ("pageSize", limit.clamp(1, 30).to_string()),
        ("index", offset.to_string()),
        ("sortField", "2".to_string()), // Popularity
        ("sortOrder", "desc".to_string()),
    ];
    if !mc_version.trim().is_empty() {
        params.push(("gameVersion", mc_version.trim().to_string()));
    }
    if project_type == "mod" || project_type == "modpack" {
        if let Some(lt) = curseforge_loader_type(loader) {
            params.push(("modLoaderType", lt.to_string()));
        }
    }

    let resp = client
        .get(format!("{CURSEFORGE_API}/mods/search"))
        .header("x-api-key", api_key.trim())
        .query(&params)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("CurseForge network error: {e}"))?;

    if resp.status().as_u16() == 403 {
        return Err("CurseForge rejected your API key (HTTP 403). Check Settings.".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("CurseForge search failed (HTTP {}).", resp.status().as_u16()));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid CurseForge JSON: {e}"))?;

    let total_hits = data
        .pointer("/pagination/totalCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let mut projects = Vec::new();

    if let Some(arr) = data.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("id")
                .and_then(|v| v.as_u64())
                .map(|n| n.to_string())
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let slug = item
                .get("slug")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            let title = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&slug)
                .to_string();
            let description = item
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let author = item
                .pointer("/authors/0/name")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string();
            let downloads = item
                .get("downloadCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let icon_url = item
                .pointer("/logo/thumbnailUrl")
                .or_else(|| item.pointer("/logo/url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let web_url = item
                .pointer("/links/websiteUrl")
                .and_then(|v| v.as_str())
                .unwrap_or("https://www.curseforge.com/minecraft")
                .to_string();

            projects.push(ModProject {
                id,
                slug,
                title,
                description,
                author,
                downloads,
                icon_url,
                project_type: project_type.to_string(),
                source: "curseforge".to_string(),
                web_url,
            });
        }
    }

    Ok(ModSearchResult {
        projects,
        total_hits,
        source: "curseforge".to_string(),
    })
}

// ----------------------------------------------------------------------
// Install: Modrinth (Mods / Resourcepacks / Shaders / .mrpack Modpacks)
// ----------------------------------------------------------------------

async fn fetch_modrinth_version(
    client: &Client,
    project_id: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
) -> Result<Value, String> {
    let mut query_params: Vec<(&str, String)> = Vec::new();
    if !mc_version.trim().is_empty() {
        query_params.push((
            "game_versions",
            serde_json::to_string(&vec![mc_version.trim()]).unwrap(),
        ));
    }
    if project_type == "mod" || project_type == "modpack" {
        if let Some(slug) = modrinth_loader_slug(loader) {
            query_params.push(("loaders", serde_json::to_string(&vec![slug]).unwrap()));
        }
    }

    let resp = client
        .get(format!("{MODRINTH_API}/project/{project_id}/version"))
        .query(&query_params)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Failed querying Modrinth versions: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Modrinth version lookup failed (HTTP {}).",
            resp.status().as_u16()
        ));
    }

    let arr: Vec<Value> = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Modrinth version JSON: {e}"))?;

    arr.into_iter().next().ok_or_else(|| {
        format!("No compatible {project_type} file found for Minecraft {mc_version} ({loader}).")
    })
}

fn pick_primary_modrinth_file(ver: &Value) -> Option<(String, String, Option<String>, Option<u64>)> {
    let files = ver.get("files").and_then(|v| v.as_array())?;
    let chosen = files
        .iter()
        .find(|f| f.get("primary").and_then(|v| v.as_bool()) == Some(true))
        .or_else(|| files.first())?;
    let url = chosen.get("url").and_then(|v| v.as_str())?.to_string();
    let filename = chosen.get("filename").and_then(|v| v.as_str())?.to_string();
    let sha1 = chosen
        .pointer("/hashes/sha1")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let size = chosen.get("size").and_then(|v| v.as_u64());
    Some((url, filename, sha1, size))
}

pub async fn install_project(
    client: &Client,
    source: &str,
    project_id: &str,
    title: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
    game_dir: &str,
    profile_dir: &Path,
    config: &mut LauncherConfig,
    app: Option<&AppHandle>,
) -> Result<InstallModResult, String> {
    if source.trim().eq_ignore_ascii_case("curseforge") {
        return install_curseforge_project(
            client,
            project_id,
            title,
            project_type,
            mc_version,
            loader,
            profile_dir,
            &config.curseforge_api_key,
            app,
        )
        .await;
    }

    if project_type.trim().eq_ignore_ascii_case("modpack") {
        return install_modrinth_modpack(
            client,
            project_id,
            title,
            mc_version,
            loader,
            game_dir,
            config,
            app,
        )
        .await;
    }

    ensure_profile_dirs(profile_dir);
    let target_dir = profile_dir.join(target_subdir_for_type(project_type));
    let _ = fs::create_dir_all(&target_dir);

    emit_progress(app, &format!("Resolving {title}..."), 0.10);
    let ver = fetch_modrinth_version(client, project_id, project_type, mc_version, loader).await?;
    let (url, filename, sha1, size) = pick_primary_modrinth_file(&ver)
        .ok_or_else(|| format!("No downloadable file found for {title}."))?;

    let dest = target_dir.join(&filename);
    emit_progress(app, &format!("Downloading {filename}..."), 0.35);
    download_file_atomic(client, &url, &dest, sha1.as_deref(), size, 2).await?;

    let mut installed_files = vec![filename];

    // Install required dependencies (1 level) for mods
    if project_type.trim().eq_ignore_ascii_case("mod") {
        let mut seen_deps: HashSet<String> = HashSet::new();
        seen_deps.insert(project_id.to_string());

        if let Some(deps) = ver.get("dependencies").and_then(|v| v.as_array()) {
            let req_deps: Vec<&Value> = deps
                .iter()
                .filter(|d| d.get("dependency_type").and_then(|v| v.as_str()) == Some("required"))
                .collect();

            let total_deps = req_deps.len();
            for (i, dep) in req_deps.into_iter().enumerate() {
                let dep_proj_id = dep
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let dep_ver_id = dep
                    .get("version_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();

                if !dep_proj_id.is_empty() && !seen_deps.insert(dep_proj_id.to_string()) {
                    continue;
                }

                let ratio = 0.50 + 0.45 * ((i + 1) as f64 / total_deps.max(1) as f64);
                emit_progress(
                    app,
                    &format!("Installing dependency {}/{total_deps}...", i + 1),
                    ratio,
                );

                let dep_ver_opt = if !dep_ver_id.is_empty() {
                    client
                        .get(format!("{MODRINTH_API}/version/{dep_ver_id}"))
                        .timeout(Duration::from_secs(15))
                        .send()
                        .await
                        .ok()
                        .filter(|r| r.status().is_success())
                        .and_then(|r| Some(r))
                } else {
                    None
                };

                let dep_ver_json: Option<Value> = if let Some(r) = dep_ver_opt {
                    r.json().await.ok()
                } else if !dep_proj_id.is_empty() {
                    fetch_modrinth_version(client, dep_proj_id, "mod", mc_version, loader)
                        .await
                        .ok()
                } else {
                    None
                };

                if let Some(dv) = dep_ver_json {
                    if let Some((d_url, d_name, d_sha1, d_size)) = pick_primary_modrinth_file(&dv) {
                        let d_dest = target_dir.join(&d_name);
                        if download_file_atomic(
                            client,
                            &d_url,
                            &d_dest,
                            d_sha1.as_deref(),
                            d_size,
                            2,
                        )
                        .await
                        .is_ok()
                        {
                            installed_files.push(d_name);
                        }
                    }
                }
            }
        }
    }

    emit_progress(app, &format!("Installed {title}"), 1.0);
    Ok(InstallModResult {
        project_id: project_id.to_string(),
        title: title.to_string(),
        project_type: project_type.to_string(),
        installed_files,
        modpack_key: None,
    })
}

async fn install_curseforge_project(
    client: &Client,
    project_id: &str,
    title: &str,
    project_type: &str,
    mc_version: &str,
    loader: &str,
    profile_dir: &Path,
    api_key: &str,
    app: Option<&AppHandle>,
) -> Result<InstallModResult, String> {
    if api_key.trim().is_empty() {
        return Err("CurseForge API key is not configured in Settings.".to_string());
    }
    if project_type.trim().eq_ignore_ascii_case("modpack") {
        return Err(
            "CurseForge modpacks are not yet supported; please use Modrinth for .mrpack modpacks."
                .to_string(),
        );
    }

    ensure_profile_dirs(profile_dir);
    let target_dir = profile_dir.join(target_subdir_for_type(project_type));
    let _ = fs::create_dir_all(&target_dir);

    emit_progress(app, &format!("Resolving {title} on CurseForge..."), 0.15);

    let mut params: Vec<(&str, String)> = vec![("pageSize", "10".to_string())];
    if !mc_version.trim().is_empty() {
        params.push(("gameVersion", mc_version.trim().to_string()));
    }
    if project_type == "mod" {
        if let Some(lt) = curseforge_loader_type(loader) {
            params.push(("modLoaderType", lt.to_string()));
        }
    }

    let resp = client
        .get(format!("{CURSEFORGE_API}/mods/{project_id}/files"))
        .header("x-api-key", api_key.trim())
        .query(&params)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("CurseForge file lookup failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "CurseForge file lookup failed (HTTP {}).",
            resp.status().as_u16()
        ));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid CurseForge files JSON: {e}"))?;
    let files = body
        .get("data")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            format!("No compatible CurseForge file found for {mc_version} ({loader}).")
        })?;

    let first = &files[0];
    let filename = first
        .get("fileName")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CurseForge file missing fileName.".to_string())?
        .to_string();
    let dl_url = first
        .get("downloadUrl")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "This CurseForge project disallows third-party downloads. Download it manually from curseforge.com."
                .to_string()
        })?;

    let dest = target_dir.join(&filename);
    emit_progress(app, &format!("Downloading {filename}..."), 0.45);
    download_file_atomic(client, dl_url, &dest, None, None, 2).await?;
    emit_progress(app, &format!("Installed {title}"), 1.0);

    Ok(InstallModResult {
        project_id: project_id.to_string(),
        title: title.to_string(),
        project_type: project_type.to_string(),
        installed_files: vec![filename],
        modpack_key: None,
    })
}

// ----------------------------------------------------------------------
// Modrinth `.mrpack` Modpack Installer
// ----------------------------------------------------------------------

struct MrpackPlan {
    mc_version: String,
    loader: String,
    loader_version: Option<String>,
    jobs: Vec<DownloadJob>,
}

fn unpack_mrpack_sync(mrpack_path: &Path, pack_dir: &Path) -> Result<MrpackPlan, String> {
    let file = File::open(mrpack_path).map_err(|e| format!("Failed opening .mrpack: {e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("Invalid .mrpack archive: {e}"))?;

    let mut idx_raw = String::new();
    {
        let mut entry = archive
            .by_name("modrinth.index.json")
            .map_err(|_| "Archive is missing modrinth.index.json.".to_string())?;
        entry
            .read_to_string(&mut idx_raw)
            .map_err(|e| format!("Failed reading modrinth.index.json: {e}"))?;
    }
    let idx: Value =
        serde_json::from_str(&idx_raw).map_err(|e| format!("Invalid modrinth.index.json: {e}"))?;

    let deps = idx
        .get("dependencies")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "modrinth.index.json missing 'dependencies'.".to_string())?;

    let mc_version = deps
        .get("minecraft")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Modpack missing Minecraft version in dependencies.".to_string())?
        .to_string();

    let (loader, loader_version) = if let Some(v) = deps.get("fabric-loader").and_then(|v| v.as_str()) {
        ("Fabric".to_string(), Some(v.to_string()))
    } else if let Some(v) = deps.get("quilt-loader").and_then(|v| v.as_str()) {
        ("Quilt".to_string(), Some(v.to_string()))
    } else if let Some(v) = deps.get("neoforge").and_then(|v| v.as_str()) {
        ("NeoForge".to_string(), Some(v.to_string()))
    } else if let Some(v) = deps.get("forge").and_then(|v| v.as_str()) {
        ("Forge".to_string(), Some(v.to_string()))
    } else {
        ("Vanilla".to_string(), None)
    };

    let mut jobs = Vec::new();
    if let Some(files) = idx.get("files").and_then(|v| v.as_array()) {
        for f in files {
            // Skip server-only files
            if f.pointer("/env/client").and_then(|v| v.as_str()) == Some("unsupported") {
                continue;
            }
            let Some(rel_path) = f.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = f
                .get("downloads")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let sha1 = f
                .pointer("/hashes/sha1")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let size = f.get("fileSize").and_then(|v| v.as_u64());
            jobs.push(DownloadJob {
                url: url.to_string(),
                dest: relpath_to_path(pack_dir, rel_path),
                sha1,
                size,
            });
        }
    }

    // Extract `overrides/` and `client-overrides/`
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let rel_opt = name
            .strip_prefix("overrides/")
            .or_else(|| name.strip_prefix("client-overrides/"));
        let Some(rel) = rel_opt else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let dest = relpath_to_path(pack_dir, rel);
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut out) = File::create(&dest) {
            let _ = std::io::copy(&mut entry, &mut out);
        }
    }

    Ok(MrpackPlan {
        mc_version,
        loader,
        loader_version,
        jobs,
    })
}

async fn install_modrinth_modpack(
    client: &Client,
    project_id: &str,
    title: &str,
    mc_version: &str,
    loader: &str,
    game_dir: &str,
    config: &mut LauncherConfig,
    app: Option<&AppHandle>,
) -> Result<InstallModResult, String> {
    emit_progress(app, &format!("Resolving modpack {title}..."), 0.04);
    let ver = fetch_modrinth_version(client, project_id, "modpack", mc_version, loader).await?;
    let (url, filename, sha1, size) = pick_primary_modrinth_file(&ver)
        .ok_or_else(|| format!("No .mrpack file found for {title}."))?;

    let tmp_pack = std::env::temp_dir().join(format!(
        "flylauncher_mrpack_{}.mrpack",
        uuid::Uuid::new_v4().simple()
    ));

    emit_progress(app, &format!("Downloading {filename}..."), 0.10);
    download_file_atomic(client, &url, &tmp_pack, sha1.as_deref(), size, 2).await?;

    let folder_name = sanitize_instance_name(title);
    let pack_dir = PathBuf::from(game_dir).join("instances").join(&folder_name);
    ensure_profile_dirs(&pack_dir);

    let plan = unpack_mrpack_sync(&tmp_pack, &pack_dir);
    let _ = fs::remove_file(&tmp_pack);
    let plan = plan?;

    // Download all modpack files in parallel
    let total = plan.jobs.len();
    if total > 0 {
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PACK_DOWNLOADS));
        let done = Arc::new(AtomicUsize::new(0));
        let mut set: JoinSet<Result<(), String>> = JoinSet::new();

        for job in plan.jobs {
            let permit_sem = sem.clone();
            let http = client.clone();
            let done_ctr = done.clone();
            let app_clone = app.cloned();
            let pack_title = title.to_string();

            set.spawn(async move {
                let _permit = permit_sem
                    .acquire_owned()
                    .await
                    .map_err(|_| "Modpack download semaphore closed".to_string())?;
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
                if completed == total || completed % 3 == 0 {
                    let ratio = 0.15 + 0.45 * (completed as f64 / total as f64);
                    emit_progress(
                        app_clone.as_ref(),
                        &format!("Downloading {pack_title} files ({completed}/{total})..."),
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
                    return Err(format!("Modpack download task panicked: {e}"));
                }
            }
        }
    }

    // Install Minecraft + required loader for this modpack
    emit_progress(
        app,
        &format!("Installing {} for {title}...", plan.loader),
        0.65,
    );
    let installed_version_id = install_profile(
        client,
        game_dir,
        &plan.mc_version,
        &plan.loader,
        plan.loader_version.as_deref(),
        config,
        false,
        false,
        app,
    )
    .await?;

    let pack_key = sanitize_instance_name(&format!("{project_id}_{folder_name}"));
    config.installed_modpacks.insert(
        pack_key.clone(),
        json!({
            "name": title,
            "folder_name": folder_name,
            "mc_version": plan.mc_version,
            "loader": plan.loader,
            "loader_version": plan.loader_version.unwrap_or_default(),
            "installed_version_id": installed_version_id,
            "source": "modrinth",
            "project_id": project_id,
        }),
    );
    save_config(config)?;

    emit_progress(app, &format!("Installed modpack {title}"), 1.0);
    Ok(InstallModResult {
        project_id: project_id.to_string(),
        title: title.to_string(),
        project_type: "modpack".to_string(),
        installed_files: vec![filename],
        modpack_key: Some(pack_key),
    })
}

// ----------------------------------------------------------------------
// Installed Mods & Modpacks Management
// ----------------------------------------------------------------------

pub fn list_installed_content(
    profile_dir: &Path,
    config: &LauncherConfig,
) -> InstalledContentResponse {
    let mut mods = Vec::new();
    let mods_dir = profile_dir.join("mods");

    if let Ok(entries) = fs::read_dir(&mods_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let filename = entry.file_name().to_string_lossy().to_string();
            let low = filename.to_ascii_lowercase();
            let (valid, enabled) = if low.ends_with(".jar") {
                (true, true)
            } else if low.ends_with(".jar.disabled") || low.contains(".jar.disabled.") {
                (true, false)
            } else {
                (false, false)
            };
            if !valid {
                continue;
            }
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            mods.push(InstalledModFile {
                filename,
                path: path.to_string_lossy().to_string(),
                enabled,
                size_bytes,
            });
        }
    }
    mods.sort_by(|a, b| {
        a.filename
            .to_ascii_lowercase()
            .cmp(&b.filename.to_ascii_lowercase())
    });

    let mut modpacks = Vec::new();
    for (key, meta) in &config.installed_modpacks {
        modpacks.push(InstalledModpackItem {
            key: key.clone(),
            name: meta
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(key)
                .to_string(),
            mc_version: meta
                .get("mc_version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            loader: meta
                .get("loader")
                .and_then(|v| v.as_str())
                .unwrap_or("Vanilla")
                .to_string(),
            folder_name: meta
                .get("folder_name")
                .and_then(|v| v.as_str())
                .unwrap_or(key)
                .to_string(),
        });
    }
    modpacks.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

    InstalledContentResponse {
        mods,
        modpacks,
        profile_dir: profile_dir.to_string_lossy().to_string(),
    }
}

pub fn toggle_mod_file(path_str: &str) -> Result<bool, String> {
    let path = PathBuf::from(path_str);
    if !path.is_file() {
        return Err(format!("Mod file not found: {}", path.display()));
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid mod filename.".to_string())?;
    let low = fname.to_ascii_lowercase();

    if low.ends_with(".jar") {
        let mut target = path.with_file_name(format!("{fname}.disabled"));
        let mut idx = 1u32;
        while target.exists() {
            target = path.with_file_name(format!("{fname}.disabled.{idx}"));
            idx += 1;
        }
        fs::rename(&path, &target).map_err(|e| format!("Failed disabling mod: {e}"))?;
        Ok(false)
    } else if let Some(pos) = low.find(".jar.disabled") {
        let enabled_name = format!("{}.jar", &fname[..pos]);
        let target = path.with_file_name(enabled_name);
        if target.exists() {
            return Err("An enabled copy of this mod already exists.".to_string());
        }
        fs::rename(&path, &target).map_err(|e| format!("Failed enabling mod: {e}"))?;
        Ok(true)
    } else {
        Err("File is not a .jar or .jar.disabled mod.".to_string())
    }
}

pub fn delete_mod_file(path_str: &str) -> Result<(), String> {
    let path = PathBuf::from(path_str);
    if !path.is_file() {
        return Ok(());
    }
    fs::remove_file(&path).map_err(|e| format!("Failed deleting mod: {e}"))
}

pub fn delete_modpack(
    pack_key: &str,
    game_dir: &str,
    config: &mut LauncherConfig,
) -> Result<String, String> {
    let Some(meta) = config.installed_modpacks.remove(pack_key) else {
        return Err("Modpack not found in config.".to_string());
    };
    let name = meta
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(pack_key)
        .to_string();
    let folder = meta
        .get("folder_name")
        .and_then(|v| v.as_str())
        .unwrap_or(pack_key);
    let pack_dir = PathBuf::from(game_dir)
        .join("instances")
        .join(sanitize_instance_name(folder));
    if pack_dir.is_dir() {
        let _ = fs::remove_dir_all(&pack_dir);
    }
    save_config(config)?;
    Ok(name)
}
