//! flyLauncher Tauri backend entry point and IPC command handlers.

pub mod core;

use crate::core::ai_modpack::{
    check_loader_version_compatibility, enhance_modpack_prompt, generate_ai_modpack_blueprint,
    install_ai_modpack, load_or_seed_conflict_rules, run_conflict_lab,
    run_fallback_deep_check_on_blueprint, AiInstallModpackResult, AiModpackBlueprint,
    CompatibilityCheckResult, ConflictLabReport, ModpackBrief,
};
use crate::core::auth::{
    authenticate_ely, authenticate_guest, authenticate_microsoft_device_code, build_http_client,
    fetch_avatar_data_uri, logout_session, restore_saved_session, SessionResponse,
};
use crate::core::config::{
    get_ai_modpack_logs_dir, get_conflict_rules_path, get_default_game_dir, get_logs_dir,
    get_system_ram_mb, load_config, normalize_theme, save_config, AuthSession, LauncherConfig,
};
use crate::core::diagnostics::{disable_all_mods, recover_temp_mods_backup};
use crate::core::installer::{
    delete_installed_version, fetch_versions as fetch_versions_core, get_profile_status,
    resolve_profile_version_id, VersionsResponse,
};
use crate::core::java::{test_java_setting, JavaTestResult};
use crate::core::launcher::{launch_profile, repair_profile, resolve_active_profile_dir};
use crate::core::mods::{
    delete_mod_file, delete_modpack, install_project, list_installed_content, search_mods,
    toggle_mod_file, InstallModResult, InstalledContentResponse, ModSearchResult,
};
use crate::core::skins::{
    apply_skin, browse_online_skins, clear_offline_skin, import_local_skin_png,
    read_offline_skin_data_uri, sync_offline_skin_pack, ApplySkinResult, SkinsCatalogResponse,
};
use crate::core::tunnel::{
    detect_lan_port, is_local_port_open, LanPortInfo, TunnelManager, TunnelStatus,
    DEFAULT_RELAY_SERVER,
};
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tokio::sync::Mutex;

pub struct AppState {
    pub config: Arc<Mutex<LauncherConfig>>,
    pub session: Arc<Mutex<Option<AuthSession>>>,
    pub http: Client,
    pub ms_cancel: Mutex<Option<Arc<AtomicBool>>>,
    pub ai_cancel: Mutex<Option<Arc<AtomicBool>>>,
    pub is_busy: Arc<AtomicBool>,
    pub tunnel: TunnelManager,
}

#[derive(Serialize)]
struct InitPayload {
    config: LauncherConfig,
    default_game_dir: String,
    system_ram_mb: u64,
    restored: Option<SessionResponse>,
}

#[derive(Serialize)]
struct ProfileInfoPayload {
    profile_dir: String,
    folder_display: String,
    resolved_version_id: Option<String>,
    status: String,
    status_reason: String,
}

fn none_of_same_type<T>(_: T) -> Option<T> {
    None
}

fn apply_window_theme(window: &tauri::WebviewWindow, theme: &str) {
    #[cfg(target_os = "windows")]
    {
        use tauri::window::{Effect, EffectsBuilder};
        if theme.trim().eq_ignore_ascii_case("transparent") {
            let acrylic = EffectsBuilder::new().effect(Effect::Acrylic).build();
            if window.set_effects(Some(acrylic)).is_err() {
                let blur = EffectsBuilder::new().effect(Effect::Blur).build();
                if window.set_effects(Some(blur)).is_err() {
                    let mica = EffectsBuilder::new().effect(Effect::Mica).build();
                    let _ = window.set_effects(Some(mica));
                }
            }
        } else {
            let _ = window.set_effects(none_of_same_type(EffectsBuilder::new().build()));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window, theme);
        let _ = none_of_same_type(());
    }
}

fn recover_all_temp_backups(game_dir: &str) {
    let root = PathBuf::from(game_dir);
    recover_temp_mods_backup(&root);
    let instances_dir = root.join("instances");
    if let Ok(entries) = std::fs::read_dir(&instances_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                recover_temp_mods_backup(&p);
            }
        }
    }
}

#[tauri::command]
async fn get_initial_state(state: State<'_, AppState>) -> Result<InitPayload, String> {
    let cfg = state.config.lock().await.clone();
    let restored = restore_saved_session(&state.http).await;
    if let Some(ref res) = restored {
        *state.session.lock().await = Some(res.session.clone());
    }
    Ok(InitPayload {
        config: cfg,
        default_game_dir: get_default_game_dir().to_string_lossy().to_string(),
        system_ram_mb: get_system_ram_mb(),
        restored,
    })
}

#[tauri::command]
async fn login_ely(
    username: String,
    password: String,
    state: State<'_, AppState>,
) -> Result<SessionResponse, String> {
    let res = authenticate_ely(&state.http, &username, &password).await?;
    *state.session.lock().await = Some(res.session.clone());
    Ok(res)
}

#[tauri::command]
async fn login_guest(
    nickname: String,
    state: State<'_, AppState>,
) -> Result<SessionResponse, String> {
    let res = authenticate_guest(&nickname)?;
    *state.session.lock().await = Some(res.session.clone());
    Ok(res)
}

#[tauri::command]
async fn login_microsoft(
    app: AppHandle,
    client_id: String,
    state: State<'_, AppState>,
) -> Result<SessionResponse, String> {
    {
        let mut cfg = state.config.lock().await;
        let trimmed = client_id.trim().to_string();
        if !trimmed.is_empty() && cfg.ms_client_id != trimmed {
            cfg.ms_client_id = trimmed;
            let _ = save_config(&cfg);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.ms_cancel.lock().await;
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::Relaxed);
        }
        *guard = Some(cancel.clone());
    }

    let result =
        authenticate_microsoft_device_code(&app, &state.http, &client_id, cancel.clone()).await;

    {
        let mut guard = state.ms_cancel.lock().await;
        *guard = None;
    }

    if let Ok(ref res) = result {
        *state.session.lock().await = Some(res.session.clone());
    }
    result
}

#[tauri::command]
async fn cancel_microsoft_login(state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.ms_cancel.lock().await;
    if let Some(cancel) = guard.take() {
        cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
async fn logout(state: State<'_, AppState>) -> Result<(), String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot log out while Minecraft is installing or running.".to_string());
    }
    let current = state.session.lock().await.take();
    logout_session(&state.http, current).await;
    Ok(())
}

#[tauri::command]
async fn get_avatar(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let current = state.session.lock().await.clone();
    let game_dir = state.config.lock().await.game_dir.clone();
    match current {
        Some(s) => {
            let norm = s.auth_type.trim().to_ascii_lowercase();
            if norm == "guest" || norm == "offline" {
                if let Some(uri) = read_offline_skin_data_uri(&game_dir) {
                    return Ok(Some(format!("skin_sheet:{uri}")));
                }
                return Ok(None);
            }
            Ok(fetch_avatar_data_uri(&state.http, &s).await)
        }
        None => Ok(None),
    }
}

#[tauri::command]
async fn save_settings(
    app: AppHandle,
    ram_mb: u64,
    game_dir: String,
    java_mode: String,
    java_custom_path: String,
    curseforge_api_key: String,
    ai_max_repair_iters: Option<u32>,
    ai_allow_test_server: Option<bool>,
    ai_deep_check: Option<bool>,
    ai_server_ram_mb: Option<u64>,
    theme: Option<String>,
    snow_enabled: Option<bool>,
    state: State<'_, AppState>,
) -> Result<LauncherConfig, String> {
    let mode = if java_mode.trim().eq_ignore_ascii_case("custom") {
        "custom".to_string()
    } else {
        "auto".to_string()
    };
    let clean_java = java_custom_path.trim().trim_matches('"').to_string();
    if mode == "custom" && clean_java.is_empty() {
        return Err("Select a java.exe file or switch to Auto.".to_string());
    }

    let clean_dir = if game_dir.trim().is_empty() {
        get_default_game_dir().to_string_lossy().to_string()
    } else {
        game_dir.trim().to_string()
    };

    let mut cfg = state.config.lock().await;
    cfg.ram_mb = ram_mb.max(1024);
    cfg.game_dir = clean_dir;
    cfg.java_mode = mode;
    cfg.java_custom_path = clean_java;
    cfg.curseforge_api_key = curseforge_api_key.trim().to_string();
    if let Some(iters) = ai_max_repair_iters {
        cfg.ai_max_repair_iters = iters.clamp(1, 8);
    }
    if let Some(allow_srv) = ai_allow_test_server {
        cfg.ai_allow_test_server = allow_srv && cfg.ai_eula_accepted;
    }
    if let Some(deep) = ai_deep_check {
        cfg.ai_deep_check = deep;
    }
    if let Some(srv_ram) = ai_server_ram_mb {
        cfg.ai_server_ram_mb = srv_ram.clamp(1024, 8192);
    }
    if let Some(t) = theme {
        cfg.theme = normalize_theme(&t);
        if let Some(win) = app
            .get_webview_window("main")
            .or_else(|| app.webview_windows().values().next().cloned())
        {
            apply_window_theme(&win, &cfg.theme);
        }
    }
    if let Some(snow) = snow_enabled {
        cfg.snow_enabled = snow;
    }
    save_config(&cfg)?;
    Ok(cfg.clone())
}

#[tauri::command]
async fn set_theme_cmd(
    app: AppHandle,
    theme: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let norm = normalize_theme(&theme);

    if let Some(win) = app
        .get_webview_window("main")
        .or_else(|| app.webview_windows().values().next().cloned())
    {
        apply_window_theme(&win, &norm);
    }

    let mut cfg = state.config.lock().await;
    cfg.theme = norm.clone();
    save_config(&cfg)?;
    Ok(norm)
}

#[tauri::command]
async fn set_snow_cmd(enabled: bool, state: State<'_, AppState>) -> Result<bool, String> {
    let mut cfg = state.config.lock().await;
    cfg.snow_enabled = enabled;
    save_config(&cfg)?;
    Ok(enabled)
}

#[tauri::command]
async fn delete_version_cmd(
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot delete a version while an operation or game is active.".to_string());
    }
    let mut cfg = state.config.lock().await;
    let game_dir = cfg.game_dir.clone();
    if !modpack_key.trim().is_empty() {
        return delete_modpack(modpack_key.trim(), &game_dir, &mut cfg);
    }
    delete_installed_version(&game_dir, &mc_version, &loader, &mut cfg)
}

#[tauri::command]
async fn update_play_selection(
    last_version: String,
    selected_loader: String,
    show_releases: bool,
    show_snapshots: bool,
    show_old_versions: bool,
    state: State<'_, AppState>,
) -> Result<LauncherConfig, String> {
    let mut cfg = state.config.lock().await;
    if !last_version.trim().is_empty() {
        cfg.last_version = last_version.trim().to_string();
    }
    let valid_loader = matches!(
        selected_loader.trim(),
        "Vanilla" | "OptiFine" | "Fabric" | "Quilt" | "Forge" | "ForgeOptiFine" | "NeoForge"
    );
    if valid_loader {
        cfg.selected_loader = selected_loader.trim().to_string();
    }
    cfg.show_releases = show_releases;
    cfg.show_snapshots = show_snapshots;
    cfg.show_old_versions = show_old_versions;
    save_config(&cfg)?;
    Ok(cfg.clone())
}

#[tauri::command]
async fn fetch_versions(state: State<'_, AppState>) -> Result<VersionsResponse, String> {
    let cfg = state.config.lock().await.clone();
    Ok(fetch_versions_core(&state.http, &cfg.game_dir, &cfg).await)
}

#[tauri::command]
async fn get_profile_info(
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<ProfileInfoPayload, String> {
    let cfg = state.config.lock().await.clone();
    let norm_loader = if loader.trim().is_empty() {
        "Vanilla".to_string()
    } else {
        loader.trim().to_string()
    };

    let profile_dir =
        resolve_active_profile_dir(&cfg.game_dir, &mc_version, &norm_loader, &modpack_key, &cfg);
    let resolved_version_id = resolve_profile_version_id(
        &mc_version,
        &norm_loader,
        &cfg.game_dir,
        Some(&cfg),
        &modpack_key,
        None,
    );
    let (status, status_reason) = get_profile_status(
        &mc_version,
        &norm_loader,
        &cfg.game_dir,
        None,
        Some(&cfg),
        &modpack_key,
    );

    let folder_name = profile_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| ".mylauncher".to_string());
    let folder_display = if !modpack_key.trim().is_empty() {
        format!("Pack: instances/{folder_name}")
    } else if norm_loader.eq_ignore_ascii_case("vanilla") {
        "Folder: Main (.mylauncher)".to_string()
    } else {
        format!("Folder: instances/{folder_name}")
    };

    Ok(ProfileInfoPayload {
        profile_dir: profile_dir.to_string_lossy().to_string(),
        folder_display,
        resolved_version_id,
        status,
        status_reason,
    })
}

#[tauri::command]
async fn launch_game(
    app: AppHandle,
    mc_version: String,
    loader: String,
    modpack_key: String,
    without_mods: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if mc_version.trim().is_empty() {
        return Err("Please select a valid Minecraft version.".to_string());
    }
    let Some(session) = state.session.lock().await.clone() else {
        return Err("You must be signed in before launching Minecraft.".to_string());
    };
    if state
        .is_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another install, repair, or game session is already active.".to_string());
    }

    let cfg_snapshot = {
        let mut cfg = state.config.lock().await;
        if modpack_key.trim().is_empty() {
            cfg.last_version = mc_version.trim().to_string();
            let valid_loader = matches!(
                loader.trim(),
                "Vanilla" | "OptiFine" | "Fabric" | "Quilt" | "Forge" | "ForgeOptiFine" | "NeoForge"
            );
            if valid_loader {
                cfg.selected_loader = loader.trim().to_string();
            }
            let _ = save_config(&cfg);
        }
        cfg.clone()
    };

    let client = state.http.clone();
    let cfg_arc = state.config.clone();
    let busy_arc = state.is_busy.clone();
    let app_handle = app.clone();

    tauri::async_runtime::spawn(async move {
        let res = launch_profile(
            app_handle.clone(),
            client,
            cfg_snapshot,
            session,
            mc_version,
            loader,
            modpack_key,
            without_mods,
        )
        .await;

        // Sync in-memory config with any loader mappings saved on disk
        *cfg_arc.lock().await = load_config();
        busy_arc.store(false, Ordering::SeqCst);

        if let Err(err) = res {
            let _ = app_handle.emit("launcher-error", err);
        }
    });

    Ok(())
}

#[tauri::command]
async fn repair_profile_cmd(
    app: AppHandle,
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if mc_version.trim().is_empty() {
        return Err("Please select a valid Minecraft version to repair.".to_string());
    }
    if state
        .is_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another install, repair, or game session is already active.".to_string());
    }

    let cfg_snapshot = state.config.lock().await.clone();
    let client = state.http.clone();
    let cfg_arc = state.config.clone();
    let busy_arc = state.is_busy.clone();
    let app_handle = app.clone();

    tauri::async_runtime::spawn(async move {
        let res = repair_profile(
            app_handle.clone(),
            client,
            cfg_snapshot,
            mc_version,
            loader,
            modpack_key,
        )
        .await;

        *cfg_arc.lock().await = load_config();
        busy_arc.store(false, Ordering::SeqCst);

        match res {
            Ok(msg) => {
                let _ = app_handle.emit("repair-done", msg);
            }
            Err(err) => {
                let _ = app_handle.emit("launcher-error", format!("Repair failed: {err}"));
            }
        }
    });

    Ok(())
}

#[tauri::command]
async fn disable_all_mods_cmd(
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot disable mods while an operation is active.".to_string());
    }
    let cfg = state.config.lock().await.clone();
    let profile_dir =
        resolve_active_profile_dir(&cfg.game_dir, &mc_version, &loader, &modpack_key, &cfg);
    disable_all_mods(&profile_dir.join("mods"))
}

#[tauri::command]
async fn search_mods_cmd(
    query: String,
    project_type: String,
    mc_version: String,
    loader: String,
    source: String,
    offset: Option<u32>,
    limit: Option<u32>,
    state: State<'_, AppState>,
) -> Result<ModSearchResult, String> {
    let cf_key = state.config.lock().await.curseforge_api_key.clone();
    search_mods(
        &state.http,
        &query,
        &project_type,
        &mc_version,
        &loader,
        &source,
        offset.unwrap_or(0),
        limit.unwrap_or(20),
        &cf_key,
    )
    .await
}

#[tauri::command]
async fn install_mod_cmd(
    app: AppHandle,
    source: String,
    project_id: String,
    title: String,
    project_type: String,
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<InstallModResult, String> {
    if state
        .is_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another install, repair, or game session is already active.".to_string());
    }

    let mut cfg_snapshot = state.config.lock().await.clone();
    let game_dir = cfg_snapshot.game_dir.clone();
    let profile_dir =
        resolve_active_profile_dir(&game_dir, &mc_version, &loader, &modpack_key, &cfg_snapshot);

    let res = install_project(
        &state.http,
        &source,
        &project_id,
        &title,
        &project_type,
        &mc_version,
        &loader,
        &game_dir,
        &profile_dir,
        &mut cfg_snapshot,
        Some(&app),
    )
    .await;

    *state.config.lock().await = load_config();
    state.is_busy.store(false, Ordering::SeqCst);

    res
}

#[tauri::command]
async fn list_installed_content_cmd(
    mc_version: String,
    loader: String,
    modpack_key: String,
    state: State<'_, AppState>,
) -> Result<InstalledContentResponse, String> {
    let cfg = state.config.lock().await.clone();
    let profile_dir =
        resolve_active_profile_dir(&cfg.game_dir, &mc_version, &loader, &modpack_key, &cfg);
    Ok(list_installed_content(&profile_dir, &cfg))
}

#[tauri::command]
async fn toggle_mod_file_cmd(path: String, state: State<'_, AppState>) -> Result<bool, String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot modify mods while an operation is active.".to_string());
    }
    toggle_mod_file(&path)
}

#[tauri::command]
async fn delete_mod_file_cmd(path: String, state: State<'_, AppState>) -> Result<(), String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot delete mods while an operation is active.".to_string());
    }
    delete_mod_file(&path)
}

#[tauri::command]
async fn check_ai_compatibility_cmd(
    mc_version: String,
    loader: String,
    min_mods: u32,
    state: State<'_, AppState>,
) -> Result<CompatibilityCheckResult, String> {
    Ok(check_loader_version_compatibility(&state.http, &mc_version, &loader, min_mods).await)
}

#[tauri::command]
async fn enhance_ai_prompt_cmd(
    app: AppHandle,
    prompt: String,
    mc_version: String,
    loader: String,
    mod_count: u32,
    include_quests: bool,
    state: State<'_, AppState>,
) -> Result<ModpackBrief, String> {
    let cfg = state.config.lock().await.clone();
    let (brief, _) = enhance_modpack_prompt(
        &state.http,
        &cfg,
        &prompt,
        &mc_version,
        &loader,
        mod_count,
        include_quests,
        Some(&app),
    )
    .await?;
    Ok(brief)
}

#[tauri::command]
async fn generate_ai_modpack_cmd(
    app: AppHandle,
    prompt: String,
    mc_version: String,
    loader: String,
    mod_count: u32,
    include_quests: bool,
    brief_override: Option<ModpackBrief>,
    locked_ids: Option<Vec<String>>,
    excluded_ids: Option<Vec<String>>,
    state: State<'_, AppState>,
) -> Result<AiModpackBlueprint, String> {
    let cfg = state.config.lock().await.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.ai_cancel.lock().await;
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::Relaxed);
        }
        *guard = Some(cancel.clone());
    }

    let res = generate_ai_modpack_blueprint(
        &state.http,
        &cfg,
        &prompt,
        &mc_version,
        &loader,
        mod_count,
        include_quests,
        brief_override,
        locked_ids.unwrap_or_default(),
        excluded_ids.unwrap_or_default(),
        cancel,
        Some(&app),
    )
    .await;

    {
        let mut guard = state.ai_cancel.lock().await;
        *guard = None;
    }

    res
}

#[tauri::command]
async fn cancel_ai_generation_cmd(state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.ai_cancel.lock().await;
    if let Some(cancel) = guard.take() {
        cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
async fn open_conflict_rules_cmd(state: State<'_, AppState>) -> Result<(), String> {
    let game_dir = state.config.lock().await.game_dir.clone();
    let _ = load_or_seed_conflict_rules(&game_dir);
    let path = get_conflict_rules_path(&game_dir);
    open::that(&path).map_err(|e| format!("Failed to open conflict_rules.json: {e}"))
}

#[tauri::command]
async fn accept_ai_eula_cmd(state: State<'_, AppState>) -> Result<LauncherConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.ai_eula_accepted = true;
    cfg.ai_allow_test_server = true;
    cfg.ai_smoke_prompted = true;
    save_config(&cfg)?;
    Ok(cfg.clone())
}

#[tauri::command]
async fn set_ai_smoke_choice_cmd(
    mode: String,
    state: State<'_, AppState>,
) -> Result<LauncherConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.ai_smoke_prompted = true;
    match mode.trim().to_ascii_lowercase().as_str() {
        "server" => {
            cfg.ai_eula_accepted = true;
            cfg.ai_allow_test_server = true;
            cfg.ai_deep_check = false;
        }
        "client" => {
            cfg.ai_deep_check = true;
        }
        "both" => {
            cfg.ai_eula_accepted = true;
            cfg.ai_allow_test_server = true;
            cfg.ai_deep_check = true;
        }
        _ => {
            // "skip" — leave test toggles as-is and remember that user was prompted
        }
    }
    save_config(&cfg)?;
    Ok(cfg.clone())
}

fn is_debug_flag_enabled() -> bool {
    cfg!(debug_assertions)
        || std::env::args().any(|a| a == "--debug" || a == "--conflict-lab")
}

#[tauri::command]
async fn is_debug_mode_cmd() -> Result<bool, String> {
    Ok(is_debug_flag_enabled())
}

#[tauri::command]
async fn run_ai_deep_check_cmd(
    app: AppHandle,
    blueprint: AiModpackBlueprint,
    state: State<'_, AppState>,
) -> Result<AiModpackBlueprint, String> {
    let cfg = state.config.lock().await.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.ai_cancel.lock().await;
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::Relaxed);
        }
        *guard = Some(cancel.clone());
    }

    let res = run_fallback_deep_check_on_blueprint(
        &state.http,
        &cfg,
        blueprint,
        cancel,
        Some(&app),
    )
    .await;

    {
        let mut guard = state.ai_cancel.lock().await;
        *guard = None;
    }
    res
}

#[tauri::command]
async fn run_conflict_lab_cmd(
    app: AppHandle,
    max_runs: Option<usize>,
    min_mods: Option<u32>,
    state: State<'_, AppState>,
) -> Result<ConflictLabReport, String> {
    if !is_debug_flag_enabled() {
        return Err("Conflict Lab is only available in debug builds or with --debug.".to_string());
    }
    let cfg = state.config.lock().await.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.ai_cancel.lock().await;
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::Relaxed);
        }
        *guard = Some(cancel.clone());
    }

    let res = run_conflict_lab(&state.http, &cfg, max_runs, min_mods, cancel, Some(&app)).await;

    {
        let mut guard = state.ai_cancel.lock().await;
        *guard = None;
    }
    res
}

#[tauri::command]
async fn open_ai_logs_dir_cmd(
    path: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let game_dir = state.config.lock().await.game_dir.clone();
    let target = path
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| get_ai_modpack_logs_dir(&game_dir));
    let _ = std::fs::create_dir_all(&target);
    open::that(&target).map_err(|e| format!("Failed to open AI modpack logs folder: {e}"))
}

#[tauri::command]
async fn install_ai_modpack_cmd(
    app: AppHandle,
    blueprint: AiModpackBlueprint,
    state: State<'_, AppState>,
) -> Result<AiInstallModpackResult, String> {
    if state
        .is_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another install, repair, or game session is already active.".to_string());
    }

    let mut cfg_snapshot = state.config.lock().await.clone();
    let game_dir = cfg_snapshot.game_dir.clone();

    let res = install_ai_modpack(
        &state.http,
        blueprint,
        &game_dir,
        &mut cfg_snapshot,
        Some(&app),
    )
    .await;

    *state.config.lock().await = load_config();
    state.is_busy.store(false, Ordering::SeqCst);

    res
}

#[tauri::command]
async fn delete_modpack_cmd(pack_key: String, state: State<'_, AppState>) -> Result<String, String> {
    if state.is_busy.load(Ordering::SeqCst) {
        return Err("Cannot delete a modpack while an operation is active.".to_string());
    }
    let mut cfg = state.config.lock().await;
    let game_dir = cfg.game_dir.clone();
    delete_modpack(&pack_key, &game_dir, &mut cfg)
}

#[tauri::command]
async fn detect_lan_port_cmd(
    mc_version: Option<String>,
    loader: Option<String>,
    modpack_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<LanPortInfo, String> {
    let cfg = state.config.lock().await.clone();
    let ver = mc_version.unwrap_or_else(|| cfg.last_version.clone());
    let ldr = loader.unwrap_or_else(|| cfg.selected_loader.clone());
    let pack = modpack_key.unwrap_or_default();
    let profile_dir = resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg);
    let profile_str = profile_dir.to_string_lossy().to_string();
    Ok(detect_lan_port(&cfg.game_dir, &profile_str).await)
}

#[tauri::command]
async fn check_local_port_cmd(port: u16) -> Result<bool, String> {
    Ok(is_local_port_open(port).await)
}

#[tauri::command]
async fn start_tunnel_cmd(
    app: AppHandle,
    local_port: u16,
    server: String,
    secret: String,
    requested_remote_port: Option<u16>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let clean_server = {
        let s = server.trim();
        if s.is_empty() {
            DEFAULT_RELAY_SERVER.to_string()
        } else {
            s.to_string()
        }
    };
    let clean_secret = secret.trim().to_string();

    // Persist preferred relay settings in launcher_config.json (compatible with Python config)
    {
        let mut cfg = state.config.lock().await;
        cfg.extra.insert(
            "tunnel_server".to_string(),
            Value::String(clean_server.clone()),
        );
        cfg.extra.insert(
            "tunnel_secret".to_string(),
            Value::String(clean_secret.clone()),
        );
        let _ = save_config(&cfg);
    }

    state
        .tunnel
        .start(
            app,
            state.http.clone(),
            local_port,
            clean_server,
            clean_secret,
            requested_remote_port.unwrap_or(0),
        )
        .await
}

#[tauri::command]
async fn stop_tunnel_cmd(state: State<'_, AppState>) -> Result<(), String> {
    state.tunnel.stop().await;
    Ok(())
}

#[tauri::command]
async fn get_tunnel_status_cmd(state: State<'_, AppState>) -> Result<TunnelStatus, String> {
    Ok(state.tunnel.status().await)
}

#[tauri::command]
async fn browse_skins_cmd(
    query: String,
    page: Option<u32>,
    state: State<'_, AppState>,
) -> Result<SkinsCatalogResponse, String> {
    browse_online_skins(&state.http, &query, page.unwrap_or(1)).await
}

#[tauri::command]
async fn apply_skin_cmd(
    skin_name: String,
    texture_url: String,
    page_url: String,
    variant: String,
    mc_version: Option<String>,
    loader: Option<String>,
    modpack_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<ApplySkinResult, String> {
    let cfg = state.config.lock().await.clone();
    let ver = mc_version
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.last_version.clone());
    let ldr = loader
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.selected_loader.clone());
    let pack = modpack_key.unwrap_or_default();
    let profile_dir = resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg);
    let session = state.session.lock().await.clone();
    apply_skin(
        &state.http,
        session.as_ref(),
        &cfg.game_dir,
        &profile_dir,
        &ver,
        &skin_name,
        &texture_url,
        &page_url,
        &variant,
    )
    .await
}

#[tauri::command]
async fn pick_skin_png_cmd(
    mc_version: Option<String>,
    loader: Option<String>,
    modpack_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let dialog = rfd::AsyncFileDialog::new()
        .set_title("Select Minecraft Skin (.png)")
        .add_filter("PNG Skin", &["png"]);
    let Some(file) = dialog.pick_file().await else {
        return Ok(None);
    };
    let cfg = state.config.lock().await.clone();
    let saved = import_local_skin_png(file.path(), &cfg.game_dir)?;
    let session = state.session.lock().await.clone();
    let auth_norm = session
        .as_ref()
        .map(|s| s.auth_type.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "guest".to_string());
    if auth_norm == "elyby" {
        let _ = open::that("https://ely.by/skins/add");
    } else if auth_norm == "guest" || auth_norm == "offline" {
        let ver = mc_version
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.last_version.clone());
        let ldr = loader
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.selected_loader.clone());
        let pack = modpack_key.unwrap_or_default();
        let profile_dir = resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg);
        let _ = sync_offline_skin_pack(&cfg.game_dir, &profile_dir, &ver, true);
    }
    Ok(Some(saved))
}

#[tauri::command]
async fn clear_offline_skin_cmd(
    mc_version: Option<String>,
    loader: Option<String>,
    modpack_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let cfg = state.config.lock().await.clone();
    let ver = mc_version
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.last_version.clone());
    let ldr = loader
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.selected_loader.clone());
    let pack = modpack_key.unwrap_or_default();
    let profile_dir = resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg);
    clear_offline_skin(&cfg.game_dir, &profile_dir, &ver)
}

#[tauri::command]
async fn test_java(
    game_dir: String,
    java_mode: String,
    custom_path: String,
) -> Result<JavaTestResult, String> {
    Ok(test_java_setting(&game_dir, &java_mode, &custom_path).await)
}

#[tauri::command]
async fn pick_game_folder(initial_dir: String) -> Result<Option<String>, String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Select Minecraft Game Folder");
    let init = PathBuf::from(initial_dir.trim());
    if init.is_dir() {
        dialog = dialog.set_directory(init);
    }
    Ok(dialog
        .pick_folder()
        .await
        .map(|f| f.path().to_string_lossy().to_string()))
}

#[tauri::command]
async fn pick_java_file(initial_path: String) -> Result<Option<String>, String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Select Java Executable");
    #[cfg(windows)]
    {
        dialog = dialog.add_filter("Java executable", &["exe"]);
    }
    let init = PathBuf::from(initial_path.trim());
    if init.is_file() {
        if let Some(parent) = init.parent() {
            dialog = dialog.set_directory(parent);
        }
    } else if init.is_dir() {
        dialog = dialog.set_directory(init);
    }
    Ok(dialog
        .pick_file()
        .await
        .map(|f| f.path().to_string_lossy().to_string()))
}

#[tauri::command]
async fn open_external_url(url: String) -> Result<(), String> {
    open::that(&url).map_err(|e| format!("Failed to open URL: {e}"))
}

#[tauri::command]
async fn open_file_path(path: String) -> Result<(), String> {
    let p = PathBuf::from(path.trim());
    if !p.is_file() {
        return Err(format!("File not found: {}", p.display()));
    }
    open::that(&p).map_err(|e| format!("Failed to open file: {e}"))
}

#[tauri::command]
async fn read_text_file_tail(path: String, max_bytes: Option<usize>) -> Result<String, String> {
    let p = PathBuf::from(path.trim());
    let bytes = std::fs::read(&p).map_err(|e| format!("Failed reading {}: {e}", p.display()))?;
    let limit = max_bytes.unwrap_or(40_000);
    let slice = if bytes.len() > limit {
        &bytes[bytes.len() - limit..]
    } else {
        &bytes[..]
    };
    Ok(String::from_utf8_lossy(slice).to_string())
}

#[tauri::command]
async fn open_folder(
    kind: String,
    mc_version: Option<String>,
    loader: Option<String>,
    modpack_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let cfg = state.config.lock().await.clone();
    let ver = mc_version.unwrap_or_else(|| cfg.last_version.clone());
    let ldr = loader.unwrap_or_else(|| cfg.selected_loader.clone());
    let pack = modpack_key.unwrap_or_default();

    let target = match kind.as_str() {
        "logs" => get_logs_dir(&cfg.game_dir),
        "skins" => PathBuf::from(&cfg.game_dir).join("skins"),
        "mods" => resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg).join("mods"),
        _ => resolve_active_profile_dir(&cfg.game_dir, &ver, &ldr, &pack, &cfg),
    };
    let _ = std::fs::create_dir_all(&target);
    open::that(&target).map_err(|e| format!("Failed to open folder: {e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let initial_cfg = load_config();
    let initial_theme = initial_cfg.theme.clone();
    recover_all_temp_backups(&initial_cfg.game_dir);

    let app_state = AppState {
        config: Arc::new(Mutex::new(initial_cfg)),
        session: Arc::new(Mutex::new(None)),
        http: build_http_client(),
        ms_cancel: Mutex::new(None),
        ai_cancel: Mutex::new(None),
        is_busy: Arc::new(AtomicBool::new(false)),
        tunnel: TunnelManager::new(),
    };

    let app = tauri::Builder::default()
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            get_initial_state,
            login_ely,
            login_guest,
            login_microsoft,
            cancel_microsoft_login,
            logout,
            get_avatar,
            save_settings,
            set_theme_cmd,
            set_snow_cmd,
            delete_version_cmd,
            update_play_selection,
            fetch_versions,
            get_profile_info,
            launch_game,
            repair_profile_cmd,
            disable_all_mods_cmd,
            search_mods_cmd,
            install_mod_cmd,
            list_installed_content_cmd,
            toggle_mod_file_cmd,
            delete_mod_file_cmd,
            delete_modpack_cmd,
            check_ai_compatibility_cmd,
            enhance_ai_prompt_cmd,
            generate_ai_modpack_cmd,
            cancel_ai_generation_cmd,
            open_conflict_rules_cmd,
            accept_ai_eula_cmd,
            set_ai_smoke_choice_cmd,
            is_debug_mode_cmd,
            run_ai_deep_check_cmd,
            run_conflict_lab_cmd,
            open_ai_logs_dir_cmd,
            install_ai_modpack_cmd,
            detect_lan_port_cmd,
            check_local_port_cmd,
            start_tunnel_cmd,
            stop_tunnel_cmd,
            get_tunnel_status_cmd,
            browse_skins_cmd,
            apply_skin_cmd,
            pick_skin_png_cmd,
            clear_offline_skin_cmd,
            test_java,
            pick_game_folder,
            pick_java_file,
            open_external_url,
            open_file_path,
            read_text_file_tail,
            open_folder,
        ])
        .build(tauri::generate_context!())
        .expect("error while building flyLauncher");

    if let Some(win) = app
        .get_webview_window("main")
        .or_else(|| app.webview_windows().values().next().cloned())
    {
        apply_window_theme(&win, &initial_theme);
    }

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            app_handle.state::<AppState>().tunnel.stop_blocking();
        }
    });
}
