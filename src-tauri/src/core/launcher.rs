//! Minecraft command builder, isolated instance launcher, Ely.by authlib-injector
//! handler, log redirection, crash diagnostics hook, and profile repair (Stage 2).

use crate::core::config::{
    get_logs_dir, get_profile_dir, sanitize_instance_name, save_config, AuthSession,
    LauncherConfig, APP_NAME, APP_VERSION,
};
use crate::core::diagnostics::{
    analyze_launch_log, find_newest_crash_report, recover_temp_mods_backup,
};
use crate::core::installer::{
    current_os_name, download_file_atomic, ensure_profile_dirs, ensure_version_libraries,
    get_profile_key, install_profile, maven_coord_to_relpath, read_version_json, relpath_to_path,
    resolve_profile_version_id, rules_allow, verify_loader_installation,
};
use crate::core::java::{console_java_sibling, get_required_java_spec, resolve_java};
use crate::core::ai_modpack::{
    ensure_ftb_quests_suite, generate_ftb_quests_files, has_ftb_quests_installed,
    sync_modpack_quests_to_saves, verify_and_repair_mods_dir,
};
use crate::core::skins::sync_offline_skin_pack;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::process::Command;

const AUTHLIB_INJECTOR_URL: &str =
    "https://github.com/yushijinhun/authlib-injector/releases/latest/download/authlib-injector-1.2.5.jar";
const AUTHLIB_INJECTOR_API: &str = "https://authserver.ely.by/api/authlib-injector";
const EARLY_EXIT_SECONDS: f64 = 20.0;

#[derive(Debug, Clone, Serialize)]
pub struct LaunchStartedPayload {
    pub version_id: String,
    pub profile_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GameExitedPayload {
    pub exit_code: i32,
}

fn emit_progress(app: &AppHandle, status: &str, progress: f64) {
    let _ = app.emit(
        "launcher-progress",
        json!({
            "status": status,
            "progress": progress.clamp(0.0, 1.0),
        }),
    );
}

pub fn resolve_active_profile_dir(
    game_dir: &str,
    mc_version: &str,
    loader: &str,
    modpack_key: &str,
    config: &LauncherConfig,
) -> PathBuf {
    if !modpack_key.trim().is_empty() {
        let folder = config
            .installed_modpacks
            .get(modpack_key)
            .and_then(|m| m.get("folder_name").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(modpack_key);
        return PathBuf::from(game_dir)
            .join("instances")
            .join(sanitize_instance_name(folder));
    }
    get_profile_dir(game_dir, mc_version, loader)
}

/// Collect the full version JSON inheritance chain ordered `[base_vanilla, ..., child]`.
pub fn load_version_chain(game_dir: &str, version_id: &str) -> Result<Vec<Value>, String> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut current = version_id.trim().to_string();

    while !current.is_empty() && visited.insert(current.clone()) {
        let data = read_version_json(game_dir, &current)
            .ok_or_else(|| format!("Version metadata not found: {current}.json"))?;
        let parent = data
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        chain.push(data);
        current = parent;
    }

    chain.reverse();
    Ok(chain)
}

/// Key for library deduplication (`group:artifact` or `group:artifact:classifier`) so
/// child loaders (Fabric/Forge/NeoForge) cleanly override parent library versions.
fn library_dedup_key(lib: &Value) -> Option<String> {
    let name = lib.get("name").and_then(|v| v.as_str())?;
    let base = name.split('@').next().unwrap_or(name);
    let parts: Vec<&str> = base.split(':').collect();
    match parts.len() {
        3 => Some(format!("{}:{}", parts[0], parts[1])),
        4 => Some(format!("{}:{}:{}", parts[0], parts[1], parts[3])),
        _ => Some(base.to_string()),
    }
}

fn library_jar_path(lib: &Value, libraries_dir: &Path) -> Option<PathBuf> {
    let rel = lib
        .pointer("/downloads/artifact/path")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            lib.get("name")
                .and_then(|v| v.as_str())
                .and_then(maven_coord_to_relpath)
        })?;
    Some(relpath_to_path(libraries_dir, &rel))
}

fn build_classpath(
    game_dir: &str,
    chain: &[Value],
    child_version_id: &str,
    main_class: &str,
) -> Result<String, String> {
    let libraries_dir = PathBuf::from(game_dir).join("libraries");

    // Walk child-first so child loader libraries win over parent versions
    let mut chosen_keys: HashSet<String> = HashSet::new();
    let mut ordered_paths: Vec<PathBuf> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    for ver in chain.iter().rev() {
        let Some(libs) = ver.get("libraries").and_then(|v| v.as_array()) else {
            continue;
        };
        for lib in libs {
            if !rules_allow(lib.get("rules"), false) {
                continue;
            }
            // Skip pure native-only entries that have no main artifact
            if lib.get("natives").is_some() && lib.pointer("/downloads/artifact").is_none() {
                continue;
            }
            if let Some(key) = library_dedup_key(lib) {
                if !chosen_keys.insert(key) {
                    continue;
                }
            }
            if let Some(jar_path) = library_jar_path(lib, &libraries_dir) {
                if jar_path.is_file() {
                    let norm = jar_path.to_string_lossy().to_ascii_lowercase();
                    if seen_paths.insert(norm) {
                        ordered_paths.push(jar_path);
                    }
                }
            }
        }
    }

    // BootstrapLauncher (Forge 1.17-1.20.x & NeoForge) loads the patched Minecraft
    // client from `libraries/` as JPMS module `minecraft`. Putting the raw vanilla
    // `<mc_version>.jar` on `-cp` causes Java to load it as an automatic module
    // (e.g. `_1._20._1`), crashing with:
    // "Modules minecraft and _1._20._1 export package net.minecraft.client to module forge".
    let skip_vanilla_jar = main_class == "cpw.mods.bootstraplauncher.BootstrapLauncher";

    if !skip_vanilla_jar {
        // Append client jar (prefer child jar if present, otherwise base vanilla jar)
        let child_jar = PathBuf::from(game_dir)
            .join("versions")
            .join(child_version_id)
            .join(format!("{child_version_id}.jar"));
        if child_jar.is_file() {
            let norm = child_jar.to_string_lossy().to_ascii_lowercase();
            if seen_paths.insert(norm) {
                ordered_paths.push(child_jar);
            }
        } else if let Some(base_id) = chain
            .first()
            .and_then(|v| v.get("id").and_then(|s| s.as_str()))
        {
            let base_jar = PathBuf::from(game_dir)
                .join("versions")
                .join(base_id)
                .join(format!("{base_id}.jar"));
            if base_jar.is_file() {
                let norm = base_jar.to_string_lossy().to_ascii_lowercase();
                if seen_paths.insert(norm) {
                    ordered_paths.push(base_jar);
                }
            }
        }
    }

    let sep = if cfg!(windows) { ";" } else { ":" };
    Ok(ordered_paths
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(sep))
}

fn collect_arg_array(arr: &[Value], out: &mut Vec<String>) {
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        } else if let Some(obj) = item.as_object() {
            if !rules_allow(obj.get("rules"), false) {
                continue;
            }
            match obj.get("value") {
                Some(Value::String(s)) => out.push(s.clone()),
                Some(Value::Array(vals)) => {
                    for v in vals {
                        if let Some(s) = v.as_str() {
                            out.push(s.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn substitute_vars(arg: &str, vars: &HashMap<&str, String>) -> String {
    let mut out = arg.to_string();
    for (k, v) in vars {
        let needle = format!("${{{k}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}

async fn ensure_authlib_injector(client: &Client, game_dir: &str) -> Result<PathBuf, String> {
    let jar_path = PathBuf::from(game_dir).join("authlib-injector.jar");
    if !jar_path.is_file() || fs::metadata(&jar_path).map(|m| m.len()).unwrap_or(0) == 0 {
        download_file_atomic(client, AUTHLIB_INJECTOR_URL, &jar_path, None, None, 2).await?;
    }
    Ok(jar_path)
}

pub fn build_minecraft_args(
    game_dir: &str,
    profile_dir: &Path,
    real_version_id: &str,
    chain: &[Value],
    ram_mb: u64,
    session: &AuthSession,
    config: &LauncherConfig,
    authlib_jar: Option<&Path>,
) -> Result<Vec<String>, String> {
    let main_class = chain
        .iter()
        .rev()
        .find_map(|v| v.get("mainClass").and_then(|s| s.as_str()))
        .ok_or_else(|| format!("Version {real_version_id} JSON missing mainClass."))?;

    let assets_index_name = chain
        .iter()
        .rev()
        .find_map(|v| {
            v.pointer("/assetIndex/id")
                .and_then(|s| s.as_str())
                .or_else(|| v.get("assets").and_then(|s| s.as_str()))
        })
        .unwrap_or("legacy");

    let version_type = chain
        .iter()
        .rev()
        .find_map(|v| v.get("type").and_then(|s| s.as_str()))
        .unwrap_or("release");

    let base_id = chain
        .first()
        .and_then(|v| v.get("id").and_then(|s| s.as_str()))
        .unwrap_or(real_version_id);

    // Prefer base vanilla natives dir (where LWJGL natives are extracted)
    let base_natives = PathBuf::from(game_dir)
        .join("versions")
        .join(base_id)
        .join("natives");
    let child_natives = PathBuf::from(game_dir)
        .join("versions")
        .join(real_version_id)
        .join("natives");
    let natives_dir = if base_natives.is_dir() {
        base_natives
    } else {
        let _ = fs::create_dir_all(&child_natives);
        child_natives
    };

    let classpath = build_classpath(game_dir, chain, real_version_id, main_class)?;
    let libraries_dir = PathBuf::from(game_dir).join("libraries");
    let assets_dir = PathBuf::from(game_dir).join("assets");

    let auth_type = session.auth_type.trim().to_ascii_lowercase();
    let is_ms = auth_type == "microsoft";
    let is_guest = auth_type == "guest" || auth_type == "offline";

    let user_type = if is_ms {
        "msa"
    } else if is_guest {
        "legacy"
    } else {
        "mojang"
    };
    let client_id_val = if is_ms {
        if !session.client_id.trim().is_empty() {
            session.client_id.clone()
        } else {
            config.ms_client_id.clone()
        }
    } else {
        String::new()
    };
    let xuid_val = if is_ms {
        session.xuid.clone()
    } else {
        String::new()
    };

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("auth_player_name", session.username.clone());
    vars.insert("version_name", real_version_id.to_string());
    vars.insert(
        "game_directory",
        profile_dir.to_string_lossy().to_string(),
    );
    vars.insert("assets_root", assets_dir.to_string_lossy().to_string());
    vars.insert(
        "game_assets",
        assets_dir.join("virtual/legacy").to_string_lossy().to_string(),
    );
    vars.insert("assets_index_name", assets_index_name.to_string());
    vars.insert("auth_uuid", session.uuid.clone());
    vars.insert("auth_access_token", session.access_token.clone());
    vars.insert("auth_session", session.access_token.clone());
    vars.insert("user_type", user_type.to_string());
    vars.insert("version_type", version_type.to_string());
    vars.insert("user_properties", "{}".to_string());
    vars.insert(
        "natives_directory",
        natives_dir.to_string_lossy().to_string(),
    );
    vars.insert("launcher_name", APP_NAME.to_string());
    vars.insert("launcher_version", APP_VERSION.to_string());
    vars.insert("classpath", classpath.clone());
    vars.insert(
        "library_directory",
        libraries_dir.to_string_lossy().to_string(),
    );
    vars.insert(
        "classpath_separator",
        if cfg!(windows) { ";" } else { ":" }.to_string(),
    );
    vars.insert("clientid", client_id_val);
    vars.insert("auth_xuid", xuid_val);

    // 1. Base JVM arguments (RAM + optional Ely.by authlib-injector)
    let mut jvm_args: Vec<String> = vec![
        format!("-Xmx{ram_mb}M"),
        format!("-Xms{}M", ram_mb.min(1024)),
    ];
    if let Some(jar) = authlib_jar {
        jvm_args.push(format!("-javaagent:{}={AUTHLIB_INJECTOR_API}", jar.display()));
    }

    // 2. Version JSON JVM arguments (merge parent -> child)
    let mut json_jvm_args: Vec<String> = Vec::new();
    for ver in chain {
        if let Some(arr) = ver.pointer("/arguments/jvm").and_then(|v| v.as_array()) {
            collect_arg_array(arr, &mut json_jvm_args);
        }
    }

    if json_jvm_args.is_empty() {
        // Legacy versions (1.12.2 and older) have no `arguments.jvm`
        if current_os_name() == "osx" {
            jvm_args.push("-XstartOnFirstThread".to_string());
        }
        jvm_args.push(format!("-Djava.library.path={}", natives_dir.display()));
        jvm_args.push(format!("-Dminecraft.launcher.brand={APP_NAME}"));
        jvm_args.push(format!("-Dminecraft.launcher.version={APP_VERSION}"));
        jvm_args.push("-cp".to_string());
        jvm_args.push(classpath);
    } else {
        for raw in json_jvm_args {
            jvm_args.push(substitute_vars(&raw, &vars));
        }
    }

    // 3. Game arguments (modern `arguments.game` or legacy `minecraftArguments`)
    let mut game_args: Vec<String> = Vec::new();
    let has_modern_game = chain
        .iter()
        .any(|v| v.pointer("/arguments/game").and_then(|a| a.as_array()).is_some());

    if has_modern_game {
        for ver in chain {
            if let Some(arr) = ver.pointer("/arguments/game").and_then(|v| v.as_array()) {
                collect_arg_array(arr, &mut game_args);
            }
        }
    } else if let Some(legacy_str) = chain
        .iter()
        .rev()
        .find_map(|v| v.get("minecraftArguments").and_then(|s| s.as_str()))
    {
        for tok in legacy_str.split_whitespace() {
            game_args.push(tok.to_string());
        }
    }

    let resolved_game_args: Vec<String> = game_args
        .into_iter()
        .map(|a| substitute_vars(&a, &vars))
        .collect();

    let mut full_args = jvm_args;
    full_args.push(main_class.to_string());
    full_args.extend(resolved_game_args);
    Ok(full_args)
}

fn redact_command_for_log(java_exe: &Path, args: &[String]) -> String {
    let mut parts = vec![java_exe.to_string_lossy().to_string()];
    let mut skip_next = false;
    for a in args {
        if skip_next {
            parts.push("<REDACTED>".to_string());
            skip_next = false;
            continue;
        }
        parts.push(a.clone());
        if a == "--accessToken" {
            skip_next = true;
        }
    }
    parts.join(" ")
}

/// Install/verify profile if needed, resolve Java, launch Minecraft in its
/// isolated `gameDirectory`, redirect logs, and emit crash diagnostics on failure.
pub async fn launch_profile(
    app: AppHandle,
    client: Client,
    mut config: LauncherConfig,
    session: AuthSession,
    mc_version: String,
    loader: String,
    modpack_key: String,
    without_mods: bool,
) -> Result<(), String> {
    let game_dir = config.game_dir.clone();
    let norm_loader = if loader.trim().is_empty() {
        "Vanilla".to_string()
    } else {
        loader.trim().to_string()
    };

    let profile_dir =
        resolve_active_profile_dir(&game_dir, &mc_version, &norm_loader, &modpack_key, &config);
    ensure_profile_dirs(&profile_dir);
    recover_temp_mods_backup(&profile_dir);

    let profile_key = get_profile_key(&mc_version, &norm_loader, &modpack_key);

    // 1. Check whether installed & verified; install or auto-repair if needed
    let mut real_version_id = resolve_profile_version_id(
        &mc_version,
        &norm_loader,
        &game_dir,
        Some(&config),
        &modpack_key,
        None,
    );

    let stored_loader_ver: Option<String> = if !modpack_key.is_empty() {
        config
            .installed_modpacks
            .get(&modpack_key)
            .and_then(|m| m.get("loader_version").and_then(|v| v.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let mut need_install = real_version_id.is_none();
    let mut force_reinstall = false;
    if let Some(ref vid) = real_version_id {
        let loader_mismatch = stored_loader_ver
            .as_deref()
            .is_some_and(|req_lv| !vid.to_ascii_lowercase().contains(&req_lv.to_ascii_lowercase()));
        if loader_mismatch {
            emit_progress(
                &app,
                &format!(
                    "Upgrading {norm_loader} to required version {}...",
                    stored_loader_ver.as_deref().unwrap_or("")
                ),
                0.02,
            );
            need_install = true;
            force_reinstall = true;
        } else {
            let check = verify_loader_installation(&game_dir, vid, &mc_version, &norm_loader, true);
            if !check.ok {
                emit_progress(
                    &app,
                    &format!("{} Reinstalling {norm_loader}...", check.reason),
                    0.02,
                );
                need_install = true;
                force_reinstall = true;
            }
        }
    }

    if need_install {
        let lv_override: Option<String> = if !modpack_key.is_empty() {
            config
                .installed_modpacks
                .get(&modpack_key)
                .and_then(|m| m.get("loader_version").and_then(|v| v.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let installed_id = install_profile(
            &client,
            &game_dir,
            &mc_version,
            &norm_loader,
            lv_override.as_deref(),
            &mut config,
            modpack_key.is_empty(),
            force_reinstall,
            Some(&app),
        )
        .await?;

        if !modpack_key.is_empty() {
            if let Some(meta) = config
                .installed_modpacks
                .get_mut(&modpack_key)
                .and_then(|v| v.as_object_mut())
            {
                meta.insert(
                    "installed_version_id".to_string(),
                    Value::String(installed_id.clone()),
                );
                let _ = save_config(&config);
            }
        }
        real_version_id = Some(installed_id);
    }

    let real_id = real_version_id.ok_or_else(|| "Failed to resolve installed version ID.".to_string())?;

    // Ensure child libraries exist even if profile was previously installed
    if !norm_loader.eq_ignore_ascii_case("vanilla") {
        let _ = ensure_version_libraries(&client, &game_dir, &real_id, Some(&app)).await;
    }

    // 2. Resolve/auto-download required Java runtime
    let (expected_java_major, _) = get_required_java_spec(&game_dir, &real_id, &mc_version);
    let java_info = resolve_java(
        &client,
        &game_dir,
        &real_id,
        &mc_version,
        &config.java_mode,
        &config.java_custom_path,
        true,
        Some(&app),
    )
    .await?;
    let java_exe = console_java_sibling(Path::new(&java_info.path));

    // 2.5 Sync offline skin resource pack (enabled for Guest if a skin is set; cleaned for Ely.by/Microsoft)
    let auth_norm = session.auth_type.trim().to_ascii_lowercase();
    let is_guest = auth_norm == "guest" || auth_norm == "offline";
    let _ = sync_offline_skin_pack(&game_dir, &profile_dir, &mc_version, is_guest);
    sync_modpack_quests_to_saves(&profile_dir);

    // 3. Ely.by authlib-injector ONLY for Ely.by sessions
    let is_elyby = auth_norm == "elyby";
    let authlib_jar = if is_elyby {
        emit_progress(&app, "Checking Ely.by authlib-injector...", 0.96);
        Some(ensure_authlib_injector(&client, &game_dir).await?)
    } else {
        None
    };

    // 4. Build launch command from merged version JSON chain
    let chain = load_version_chain(&game_dir, &real_id)?;
    let args = build_minecraft_args(
        &game_dir,
        &profile_dir,
        &real_id,
        &chain,
        config.ram_mb,
        &session,
        &config,
        authlib_jar.as_deref(),
    )?;

    // 5. Optional "Launch without mods" temporary move
    let mods_dir = profile_dir.join("mods");
    let backup_dir = profile_dir.join("mods._bak_nomods");
    let mut mods_moved = false;
    if without_mods && mods_dir.is_dir() {
        if backup_dir.exists() {
            recover_temp_mods_backup(&profile_dir);
        }
        fs::rename(&mods_dir, &backup_dir)
            .map_err(|e| format!("Could not temporarily hide mods folder: {e}"))?;
        let _ = fs::create_dir_all(&mods_dir);
        mods_moved = true;
    }

    // 6. Prepare `<game_dir>/logs/launcher-latest.log` and spawn Minecraft
    let log_path = get_logs_dir(&game_dir).join("launcher-latest.log");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let header = format!(
        "=== {APP_NAME} {APP_VERSION} (Rust) Launch Log ===\nUnix Time: {ts}\nProfile: {profile_key}\nVersion ID: {real_id} (base MC: {mc_version}, loader: {norm_loader})\nAccount Type: {}\nGame Directory: {}\nJava: {} (detected Java {}, required {expected_java_major})\nWithout Mods: {without_mods}\nRAM: {} MB\nCommand: {}\n=========================================\n\n",
        session.auth_type,
        profile_dir.display(),
        java_exe.display(),
        java_info.major,
        config.ram_mb,
        redact_command_for_log(&java_exe, &args)
    );

    let log_file_stdout = File::create(&log_path)
        .map_err(|e| format!("Failed creating launcher-latest.log: {e}"))?;
    {
        let mut f = &log_file_stdout;
        let _ = f.write_all(header.as_bytes());
        let _ = f.flush();
    }
    let log_file_stderr = log_file_stdout
        .try_clone()
        .map_err(|e| format!("Failed cloning log handle: {e}"))?;

    let start_ts = Instant::now();
    let mut cmd = Command::new(&java_exe);
    cmd.current_dir(&profile_dir)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file_stdout))
        .stderr(std::process::Stdio::from(log_file_stderr));

    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let spawn_res = cmd.spawn();
    let mut child = match spawn_res {
        Ok(c) => c,
        Err(e) => {
            if mods_moved {
                restore_temp_mods(&mods_dir, &backup_dir);
            }
            return Err(format!("Failed to start Java process: {e}"));
        }
    };

    let _ = app.emit(
        "game-started",
        LaunchStartedPayload {
            version_id: real_id.clone(),
            profile_dir: profile_dir.to_string_lossy().to_string(),
        },
    );

    // Wait asynchronously for game exit (0% CPU while game runs)
    let status = child.wait().await;
    if mods_moved {
        restore_temp_mods(&mods_dir, &backup_dir);
    }

    let exit_code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
    let elapsed = start_ts.elapsed().as_secs_f64();

    if exit_code != 0 || elapsed < EARLY_EXIT_SECONDS {
        let log_text = read_tail(&log_path, 60_000);
        let max_age = (elapsed as u64).saturating_add(45).max(60);
        let crash_path =
            find_newest_crash_report(&profile_dir, Path::new(&game_dir), Some(max_age));
        let crash_text = crash_path
            .as_deref()
            .map(|p| read_tail(p, 30_000))
            .unwrap_or_default();

        let analysis = analyze_launch_log(
            &log_text,
            &crash_text,
            Some(exit_code),
            expected_java_major,
            &mc_version,
            &norm_loader,
            &log_path,
            crash_path.as_deref(),
        );
        let _ = app.emit("game-crash", analysis);
    } else {
        let _ = app.emit("game-exited", GameExitedPayload { exit_code });
    }

    Ok(())
}

/// Re-verify vanilla files, re-run loader installation & processors,
/// write `.flylauncher-ok`, and verify Java runtime.
pub async fn repair_profile(
    app: AppHandle,
    client: Client,
    mut config: LauncherConfig,
    mc_version: String,
    loader: String,
    modpack_key: String,
) -> Result<String, String> {
    let game_dir = config.game_dir.clone();
    let norm_loader = if loader.trim().is_empty() {
        "Vanilla".to_string()
    } else {
        loader.trim().to_string()
    };

    let lv_override: Option<String> = if !modpack_key.is_empty() {
        config
            .installed_modpacks
            .get(&modpack_key)
            .and_then(|m| m.get("loader_version").and_then(|v| v.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let real_id = install_profile(
        &client,
        &game_dir,
        &mc_version,
        &norm_loader,
        lv_override.as_deref(),
        &mut config,
        modpack_key.is_empty(),
        true,
        Some(&app),
    )
    .await?;

    if !modpack_key.is_empty() {
        if let Some(meta) = config
            .installed_modpacks
            .get_mut(&modpack_key)
            .and_then(|v| v.as_object_mut())
        {
            meta.insert(
                "installed_version_id".to_string(),
                Value::String(real_id.clone()),
            );
            let _ = save_config(&config);
        }
    }

    let _ = resolve_java(
        &client,
        &game_dir,
        &real_id,
        &mc_version,
        &config.java_mode,
        &config.java_custom_path,
        true,
        Some(&app),
    )
    .await?;

    // Also scan & auto-fix missing mod dependencies in this profile's `mods/` folder.
    // For AI-generated modpacks, also clean unresolvable orphan addons whose parent isn't on Modrinth.
    let profile_dir =
        resolve_active_profile_dir(&game_dir, &mc_version, &norm_loader, &modpack_key, &config);
    let is_ai_pack = !modpack_key.is_empty()
        && config
            .installed_modpacks
            .get(&modpack_key)
            .and_then(|m| m.get("source").and_then(|v| v.as_str()))
            .is_some_and(|s| s == "ai_modpack");
    let mods_dir = profile_dir.join("mods");
    let fix = verify_and_repair_mods_dir(
        &client,
        &mods_dir,
        &mc_version,
        &norm_loader,
        is_ai_pack,
        Some(&app),
    )
    .await;

    // For AI modpacks: also ensure FTB Quests (`E` -> green Quest Book) & mod quest chapters exist
    let mut ftb_upgraded = false;
    if is_ai_pack {
        let pack_title = config
            .installed_modpacks
            .get(&modpack_key)
            .and_then(|m| m.get("name").and_then(|v| v.as_str()))
            .unwrap_or("AI Modpack")
            .to_string();
        let added_ftb = ensure_ftb_quests_suite(
            &client,
            &mods_dir,
            &mc_version,
            &norm_loader,
            &config.curseforge_api_key,
            Some(&app),
        )
        .await;
        let has_ftb = has_ftb_quests_installed(&mods_dir, &norm_loader);
        let ftb_data = profile_dir
            .join("config")
            .join("ftbquests")
            .join("quests")
            .join("data.snbt");
        if has_ftb && (added_ftb > 0 || !ftb_data.is_file()) {
            let _ = generate_ftb_quests_files(
                &profile_dir,
                &pack_title,
                &mc_version,
                &norm_loader,
                &[],
            );
            ftb_upgraded = true;
        }
    }

    let mut notes: Vec<String> = Vec::new();
    if fix.added_deps > 0 {
        notes.push(format!("added {} dep(s)", fix.added_deps));
    }
    if !fix.removed_broken.is_empty() {
        notes.push(format!("removed {} incompatible", fix.removed_broken.len()));
    }
    if ftb_upgraded {
        notes.push("installed FTB Quests (E -> Quest Book)".to_string());
    }
    let msg = if notes.is_empty() {
        format!("Verified {real_id}")
    } else {
        format!("Verified {real_id} ({})", notes.join(", "))
    };
    emit_progress(&app, &msg, 1.0);
    Ok(msg)
}

fn restore_temp_mods(mods_dir: &Path, backup_dir: &Path) {
    if mods_dir.is_dir() {
        let is_empty = fs::read_dir(mods_dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if is_empty {
            let _ = fs::remove_dir(mods_dir);
        }
    }
    if backup_dir.is_dir() && !mods_dir.exists() {
        let _ = fs::rename(backup_dir, mods_dir);
    }
}

fn read_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    String::from_utf8_lossy(slice).to_string()
}
