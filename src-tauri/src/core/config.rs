//! Configuration and session persistence for flyLauncher.
//! 100% compatible with existing `%APPDATA%\.mylauncher\launcher_config.json`
//! and `auth_session.json` from the Python version.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use sysinfo::System;

pub const APP_NAME: &str = "flyLauncher";
pub const APP_VERSION: &str = "1.0.0";
pub const USER_AGENT: &str = "flyLauncher/1.0.0 (contact@flylauncher.local)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherConfig {
    #[serde(default = "default_game_dir_string")]
    pub game_dir: String,
    #[serde(default = "default_ram_mb")]
    pub ram_mb: u64,
    #[serde(default = "default_true")]
    pub show_releases: bool,
    #[serde(default)]
    pub show_snapshots: bool,
    #[serde(default)]
    pub show_old_versions: bool,
    #[serde(default)]
    pub last_version: String,
    #[serde(default = "default_loader")]
    pub selected_loader: String,
    #[serde(default)]
    pub curseforge_api_key: String,
    #[serde(default = "default_ai_max_repair_iters")]
    pub ai_max_repair_iters: u32,
    #[serde(default)]
    pub ai_allow_test_server: bool,
    #[serde(default)]
    pub ai_deep_check: bool,
    #[serde(default)]
    pub ai_eula_accepted: bool,
    #[serde(default)]
    pub ai_smoke_prompted: bool,
    #[serde(default = "default_ai_server_ram_mb")]
    pub ai_server_ram_mb: u64,
    #[serde(default = "default_deep_check_markers")]
    pub ai_deep_check_markers: Vec<String>,
    #[serde(default)]
    pub ms_client_id: String,
    #[serde(default = "default_java_mode")]
    pub java_mode: String,
    #[serde(default)]
    pub java_custom_path: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_true")]
    pub snow_enabled: bool,
    #[serde(default)]
    pub profile_loader_map: HashMap<String, String>,
    #[serde(default)]
    pub installed_modpacks: HashMap<String, Value>,
    /// Preserves any unknown keys from future or Python versions.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn default_true() -> bool {
    true
}

fn default_ai_max_repair_iters() -> u32 {
    5
}

fn default_ai_server_ram_mb() -> u64 {
    3072
}

pub fn default_deep_check_markers() -> Vec<String> {
    vec![
        "OpenAL initialized".to_string(),
        "Sound engine started".to_string(),
        "Created: 1024x".to_string(),
        "Created: 2048x".to_string(),
        "Narrator library".to_string(),
    ]
}

fn default_loader() -> String {
    "Vanilla".to_string()
}

fn default_java_mode() -> String {
    "auto".to_string()
}

pub fn normalize_theme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "transparent" => "transparent".to_string(),
        "crimson" | "red" | "dark-red" => "crimson".to_string(),
        _ => "dark".to_string(),
    }
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_game_dir_string() -> String {
    get_default_game_dir().to_string_lossy().to_string()
}

fn default_ram_mb() -> u64 {
    get_default_ram_mb(None)
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            game_dir: default_game_dir_string(),
            ram_mb: default_ram_mb(),
            show_releases: true,
            show_snapshots: false,
            show_old_versions: false,
            last_version: String::new(),
            selected_loader: default_loader(),
            curseforge_api_key: String::new(),
            ai_max_repair_iters: default_ai_max_repair_iters(),
            ai_allow_test_server: false,
            ai_deep_check: false,
            ai_eula_accepted: false,
            ai_smoke_prompted: false,
            ai_server_ram_mb: default_ai_server_ram_mb(),
            ai_deep_check_markers: default_deep_check_markers(),
            ms_client_id: String::new(),
            java_mode: default_java_mode(),
            java_custom_path: String::new(),
            theme: default_theme(),
            snow_enabled: true,
            profile_loader_map: HashMap::new(),
            installed_modpacks: HashMap::new(),
            extra: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthSession {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub client_token: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub uuid: String,
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub xuid: String,
    #[serde(default)]
    pub refresh_token: String,
}

fn default_auth_type() -> String {
    "elyby".to_string()
}

impl AuthSession {
    pub fn is_valid_structure(&self) -> bool {
        let norm = self.auth_type.trim().to_ascii_lowercase();
        if norm == "guest" || norm == "offline" {
            return !self.username.trim().is_empty() && !self.uuid.trim().is_empty();
        }
        !self.access_token.trim().is_empty()
            && !self.client_token.trim().is_empty()
            && !self.username.trim().is_empty()
            && !self.uuid.trim().is_empty()
    }

    pub fn display_badge(&self) -> &'static str {
        match self.auth_type.trim().to_ascii_lowercase().as_str() {
            "microsoft" => "Microsoft",
            "guest" | "offline" => "Guest",
            _ => "Ely.by",
        }
    }
}

pub fn get_default_game_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join(".mylauncher");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile).join(".mylauncher");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".mylauncher");
        }
    }
    PathBuf::from(".mylauncher")
}

pub fn get_launcher_data_dir() -> PathBuf {
    let dir = get_default_game_dir();
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn get_config_file_path() -> PathBuf {
    get_launcher_data_dir().join("launcher_config.json")
}

pub fn get_session_file_path() -> PathBuf {
    get_launcher_data_dir().join("auth_session.json")
}

pub fn get_logs_dir(game_dir: &str) -> PathBuf {
    let p = PathBuf::from(game_dir).join("logs");
    let _ = fs::create_dir_all(&p);
    p
}

pub fn get_system_ram_mb() -> u64 {
    let mut sys = System::new();
    sys.refresh_memory();
    let bytes = sys.total_memory();
    if bytes == 0 {
        return 8192;
    }
    (bytes / (1024 * 1024)).max(2048)
}

pub fn get_default_ram_mb(total_ram_mb: Option<u64>) -> u64 {
    let total = total_ram_mb.unwrap_or_else(get_system_ram_mb);
    let half_snapped = ((total / 2) / 512) * 512;
    half_snapped.clamp(2048, 6144)
}

pub fn sanitize_instance_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        let forbidden = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20;
        out.push(if forbidden { '_' } else { ch });
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c| c == ' ' || c == '.');
    let base = if trimmed.is_empty() {
        "instance".to_string()
    } else {
        trimmed.to_string()
    };
    let upper = base.to_ascii_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    let final_name = if reserved {
        format!("{base}_mc")
    } else {
        base
    };
    final_name.chars().take(96).collect()
}

pub fn get_profile_dir(game_dir: &str, mc_version: &str, loader: &str) -> PathBuf {
    let norm = loader.trim();
    if norm.eq_ignore_ascii_case("vanilla") || mc_version.trim().is_empty() {
        return PathBuf::from(game_dir);
    }
    let folder = sanitize_instance_name(&format!("{}-{norm}", mc_version.trim()));
    PathBuf::from(game_dir).join("instances").join(folder)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create folder: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(value)
        .map_err(|e| format!("Failed to serialize JSON: {e}"))?;
    fs::write(&tmp, data).map_err(|e| format!("Failed to write temp file: {e}"))?;
    fs::rename(&tmp, path)
        .or_else(|_| {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path)
        })
        .map_err(|e| format!("Failed to save {}: {e}", path.display()))
}

pub fn load_config() -> LauncherConfig {
    let path = get_config_file_path();
    if !path.is_file() {
        let cfg = LauncherConfig::default();
        let _ = save_config(&cfg);
        return cfg;
    }
    match fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<LauncherConfig>(&raw).ok())
    {
        Some(mut cfg) => {
            if cfg.game_dir.trim().is_empty() {
                cfg.game_dir = default_game_dir_string();
            }
            if cfg.ram_mb < 1024 {
                cfg.ram_mb = default_ram_mb();
            }
            let valid_loader = matches!(
                cfg.selected_loader.as_str(),
                "Vanilla"
                    | "OptiFine"
                    | "Fabric"
                    | "Quilt"
                    | "Forge"
                    | "ForgeOptiFine"
                    | "NeoForge"
            );
            if !valid_loader {
                cfg.selected_loader = "Vanilla".to_string();
            }
            let mode = cfg.java_mode.trim().to_ascii_lowercase();
            cfg.java_mode = if mode == "custom" {
                "custom".to_string()
            } else {
                "auto".to_string()
            };
            cfg.java_custom_path = cfg.java_custom_path.trim().to_string();
            cfg.ms_client_id = cfg.ms_client_id.trim().to_string();
            cfg.ai_max_repair_iters = cfg.ai_max_repair_iters.clamp(1, 8);
            cfg.theme = normalize_theme(&cfg.theme);

            // Migrate old configs: silently ignore and delete previously saved AI provider,
            // model, endpoint, and API key values without failing to load legacy files.
            const LEGACY_AI_KEYS: &[&str] = &[
                "ai_api_key",
                "ai_provider",
                "ai_base_url",
                "ai_endpoint",
                "ai_model",
                "ai_model_enhancer",
                "ai_model_architect",
                "ai_model_auditor",
                "ai_model_quests",
                "openai_api_key",
                "gemini_api_key",
                "groq_api_key",
                "openrouter_api_key",
            ];
            let mut migrated = false;
            for k in LEGACY_AI_KEYS {
                if cfg.extra.remove(*k).is_some() {
                    migrated = true;
                }
            }
            // Also clean any legacy AI key files if present in launcher data dir
            let data_dir = get_launcher_data_dir();
            for legacy_file in ["ai_api_key.txt", "ai_credentials.json"] {
                let lp = data_dir.join(legacy_file);
                if lp.is_file() {
                    let _ = fs::remove_file(&lp);
                }
            }
            if migrated {
                let _ = save_config(&cfg);
            }
            cfg
        }
        None => {
            let cfg = LauncherConfig::default();
            let _ = save_config(&cfg);
            cfg
        }
    }
}

pub fn save_config(cfg: &LauncherConfig) -> Result<(), String> {
    if !cfg.game_dir.trim().is_empty() {
        let _ = fs::create_dir_all(&cfg.game_dir);
    }
    atomic_write_json(&get_config_file_path(), cfg)
}

pub fn load_session() -> AuthSession {
    let path = get_session_file_path();
    if !path.is_file() {
        return AuthSession::default();
    }
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<AuthSession>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_session(session: &AuthSession) -> Result<(), String> {
    atomic_write_json(&get_session_file_path(), session)
}

pub fn clear_session() {
    let path = get_session_file_path();
    if path.exists() {
        if fs::remove_file(&path).is_err() {
            let _ = save_session(&AuthSession::default());
        }
    }
}

pub fn get_conflict_rules_path(game_dir: &str) -> PathBuf {
    let dir = PathBuf::from(game_dir);
    let _ = fs::create_dir_all(&dir);
    dir.join("conflict_rules.json")
}

pub fn get_ai_modpack_logs_dir(game_dir: &str) -> PathBuf {
    let dir = get_logs_dir(game_dir).join("ai-modpack");
    let _ = fs::create_dir_all(&dir);
    dir
}
