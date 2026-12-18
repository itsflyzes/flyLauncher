//! AI Modpack & In-Game Quest Generator for flyLauncher (Stage A Architecture).
//!
//! Principle: **The AI proposes; Rust code verifies.**
//! 1. Compatibility Guard: checks Modrinth availability for `(mc_version, loader)` before running.
//! 2. Agent 1 (Prompt Enhancer): transforms user prompt (any language) into strict English
//!    `ModpackBrief` JSON (never invents mod names; ensures infrastructure categories).
//! 3. Candidate Catalog (code): queries Modrinth v2 per brief category using bulk endpoints +
//!    TTL cache + shared `reqwest::Client`, resolving exact files, hashes, sides, & dependencies.
//! 4. Agent 2 (Modpack Architect): selects strictly from catalog `project_id`s (rejects & retries
//!    once on unknown IDs), guaranteeing at least `Min mods` CONTENT mods (libraries excluded).
//! 5. Deterministic Validators V1-V5:
//!    - V1: Dependency closure with version constraints (libraries tracked separately).
//!    - V2: Bidirectional Modrinth `incompatible` check.
//!    - V3: Real temp-JAR identity inspection (`mods.toml`, `neoforge.mods.toml`, `fabric.mod.json`,
//!          `quilt.mod.json`, nested `jarjar`/`jars`), duplicate mod IDs, library version splits,
//!          MC version range verification, with automatic RAII temp cleanup.
//!    - V4: Editable `<game_dir>/conflict_rules.json` (`one_of_groups`, `bad_pairs`, `blocked_slugs`).
//!    - V5: Exact file size + SHA-1 + SHA-512 hash verification.

use crate::core::ai_config::{call_proxy_strict_json, AiRole, AI_UNAVAILABLE_USER_MSG};
use crate::core::config::{
    default_deep_check_markers, get_ai_modpack_logs_dir, get_conflict_rules_path,
    sanitize_instance_name, save_config, AuthSession, LauncherConfig,
};
use crate::core::installer::{
    download_file_atomic, ensure_profile_dirs, fetch_available_loader_versions, install_profile,
    resolve_forge_installer_url, resolve_neoforge_installer_url, DownloadJob,
};
use crate::core::java::{console_java_sibling, parse_mc_tuple, resolve_java};
use crate::core::launcher::{build_minecraft_args, load_version_chain};
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::Sha512;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const MODRINTH_API: &str = "https://api.modrinth.com/v2";
pub const QUEST_DATAPACK_FILENAME: &str = "flylauncher_quests.zip";
const MAX_CONCURRENT_MOD_DOWNLOADS: usize = 16;
const CACHE_TTL_SECS: u64 = 600;

// Shared in-memory TTL cache for Modrinth search/project/version queries
static MODRINTH_CACHE: OnceLock<StdMutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();

fn cache_get(key: &str) -> Option<Value> {
    let map = MODRINTH_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    let guard = map.lock().ok()?;
    let (ts, val) = guard.get(key)?;
    if ts.elapsed().as_secs() <= CACHE_TTL_SECS {
        Some(val.clone())
    } else {
        None
    }
}

fn cache_put(key: String, val: Value) {
    let map = MODRINTH_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        if guard.len() > 2500 {
            guard.retain(|_, (ts, _)| ts.elapsed().as_secs() <= CACHE_TTL_SECS);
        }
        guard.insert(key, (Instant::now(), val));
    }
}

/// RAII temp directory guard — guarantees zero leftover temp folders even on Cancel or error.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).map_err(|e| format!("Failed creating temp directory: {e}"))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Generation cancelled by user.".to_string())
    } else {
        Ok(())
    }
}

// Safe vanilla Minecraft item IDs validated for advancement icons & `inventory_changed` triggers
const VALID_VANILLA_ITEMS: &[&str] = &[
    "minecraft:oak_log",
    "minecraft:crafting_table",
    "minecraft:furnace",
    "minecraft:stone_pickaxe",
    "minecraft:stone_sword",
    "minecraft:iron_ingot",
    "minecraft:iron_pickaxe",
    "minecraft:iron_sword",
    "minecraft:iron_chestplate",
    "minecraft:shield",
    "minecraft:torch",
    "minecraft:lantern",
    "minecraft:chest",
    "minecraft:bucket",
    "minecraft:water_bucket",
    "minecraft:lava_bucket",
    "minecraft:bow",
    "minecraft:arrow",
    "minecraft:compass",
    "minecraft:clock",
    "minecraft:map",
    "minecraft:spyglass",
    "minecraft:gold_ingot",
    "minecraft:golden_apple",
    "minecraft:diamond",
    "minecraft:diamond_pickaxe",
    "minecraft:diamond_sword",
    "minecraft:diamond_chestplate",
    "minecraft:obsidian",
    "minecraft:flint_and_steel",
    "minecraft:enchanting_table",
    "minecraft:bookshelf",
    "minecraft:anvil",
    "minecraft:brewing_stand",
    "minecraft:blaze_rod",
    "minecraft:ender_pearl",
    "minecraft:ender_eye",
    "minecraft:netherite_ingot",
    "minecraft:nether_star",
    "minecraft:totem_of_undying",
    "minecraft:elytra",
    "minecraft:emerald",
    "minecraft:redstone",
    "minecraft:copper_ingot",
    "minecraft:amethyst_shard",
    "minecraft:wheat",
    "minecraft:bread",
    "minecraft:cooked_beef",
    "minecraft:cake",
    "minecraft:campfire",
    "minecraft:writable_book",
    "minecraft:book",
    "minecraft:experience_bottle",
    "minecraft:bone",
    "minecraft:rotten_flesh",
    "minecraft:gunpowder",
    "minecraft:saddle",
];

const VALID_VANILLA_ENTITIES: &[&str] = &[
    "minecraft:zombie",
    "minecraft:skeleton",
    "minecraft:creeper",
    "minecraft:spider",
    "minecraft:enderman",
    "minecraft:witch",
    "minecraft:blaze",
    "minecraft:wither_skeleton",
    "minecraft:ghast",
    "minecraft:piglin",
    "minecraft:pillager",
    "minecraft:ravager",
    "minecraft:warden",
    "minecraft:wither",
    "minecraft:ender_dragon",
];

const VALID_VANILLA_DIMENSIONS: &[&str] = &[
    "minecraft:the_nether",
    "minecraft:the_end",
    "minecraft:overworld",
];

// ----------------------------------------------------------------------
// Public Stage A Data Models
// ----------------------------------------------------------------------

fn default_true_bool() -> bool {
    true
}

fn default_builtin_source() -> String {
    "builtin".to_string()
}

fn default_medium_priority() -> String {
    "medium".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompatibilityCheckResult {
    pub ok: bool,
    /// `"ok"` | `"warn"` | `"error"`
    pub level: String,
    pub available_mods: u64,
    pub ftb_quests_likely: bool,
    #[serde(default)]
    pub recommended_mc_version: String,
    pub message: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BriefCategory {
    pub category: String,
    #[serde(default)]
    pub min: u32,
    #[serde(default)]
    pub max: u32,
    #[serde(default = "default_medium_priority")]
    pub priority: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModpackBrief {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub pillars: Vec<String>,
    #[serde(default)]
    pub mod_categories: Vec<BriefCategory>,
    #[serde(default)]
    pub search_keywords: Vec<String>,
    #[serde(default)]
    pub avoid: Vec<String>,
    #[serde(default)]
    pub playstyle: String,
    #[serde(default)]
    pub difficulty: String,
    #[serde(default)]
    pub performance_target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneOfGroupRule {
    pub id: String,
    pub name: String,
    pub slugs: Vec<String>,
    #[serde(default = "default_builtin_source")]
    pub source: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadPairRule {
    pub a: String,
    pub b: String,
    pub reason: String,
    #[serde(default = "default_builtin_source")]
    pub source: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub mc_version: String,
    #[serde(default)]
    pub loader: String,
    #[serde(default)]
    pub a_version: String,
    #[serde(default)]
    pub b_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictRulesConfig {
    #[serde(default = "default_rules_version")]
    pub version: u32,
    #[serde(default)]
    pub one_of_groups: Vec<OneOfGroupRule>,
    #[serde(default)]
    pub bad_pairs: Vec<BadPairRule>,
    #[serde(default)]
    pub blocked_slugs: Vec<String>,
}

fn default_rules_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorCheckResult {
    /// `"V1"` | `"V2"` | `"V3"` | `"V4"` | `"V5"` | `"V6"` | `"S1"` | `"S2"`
    pub code: String,
    pub name: String,
    pub passed: bool,
    /// `"pass"` | `"warn"` | `"fail"`
    #[serde(default)]
    pub status: String,
    pub summary: String,
    #[serde(default)]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstraintFailure {
    pub mod_id: String,
    pub mod_title: String,
    pub project_id: String,
    pub dependency: String,
    pub required_range: String,
    pub actual_version: String,
    /// `"missing"` | `"version_mismatch"` | `"incompatible"` | `"loader_mismatch"`
    pub kind: String,
    pub suggested_fix: String,
    /// `"failed"` | `"dropped"` | `"replaced"` | `"loader_upgraded"` | `"version_solved"`
    #[serde(default)]
    pub action_taken: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationAction {
    pub stage: String,
    /// `"removed"` | `"replaced"` | `"added_lib"` | `"warning"`
    pub op: String,
    pub mod_title: String,
    pub project_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeTestAttempt {
    pub attempt: u32,
    /// `"S1_baseline"` | `"S1_server"` | `"S2_client"` | `"bisect"`
    pub kind: String,
    /// `"PASS"` | `"PACK_ERROR"` | `"HARNESS_ERROR"` | `"NOT_TESTED"`
    #[serde(default)]
    pub classification: String,
    pub passed: bool,
    pub duration_secs: f64,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub summary: String,
    pub log_file: String,
    #[serde(default)]
    pub attempt_dir: String,
    #[serde(default)]
    pub command_display: String,
    #[serde(default)]
    pub java_version_output: String,
    #[serde(default)]
    pub stderr_preview: Vec<String>,
    #[serde(default)]
    pub stdout_preview: Vec<String>,
    #[serde(default)]
    pub failure_signature: String,
    #[serde(default)]
    pub crash_report_file: Option<String>,
    #[serde(default)]
    pub failure_markers: Vec<String>,
    #[serde(default)]
    pub exception_chain: Vec<String>,
    #[serde(default)]
    pub culprit_mod_ids: Vec<String>,
    #[serde(default)]
    pub parsed_constraints: Vec<ConstraintFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairIterationLog {
    pub iteration: u32,
    /// `"agent3"` | `"bisect"` | `"validator"`
    pub source: String,
    #[serde(default)]
    pub actions_applied: Vec<String>,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairTimelineEntry {
    pub iteration: u32,
    pub failure_signature: String,
    #[serde(default)]
    pub suspected_mods: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub action: String,
    pub result: String,
    #[serde(default)]
    pub why_no_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V7StaticFinding {
    /// `"duplicate_class"` | `"mixin_collision"` | `"mixin_target_risk"` | `"env_mismatch"`
    pub kind: String,
    /// `"high"` | `"medium"` | `"low"`
    pub severity: String,
    pub mod_a: String,
    pub mod_b: String,
    pub target: String,
    pub detail: String,
    pub action_taken: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationReport {
    pub passed: bool,
    /// `"verified"` | `"unverified"` | `"failed"`
    #[serde(default)]
    pub verification_status: String,
    /// `"PASS"` | `"PACK_ERROR"` | `"HARNESS_ERROR"` | `"NOT_TESTED"`
    #[serde(default)]
    pub smoke_classification: String,
    #[serde(default)]
    pub harness_error: String,
    #[serde(default)]
    pub best_known_restored: bool,
    #[serde(default)]
    pub min_mods_shortfall_banner: String,
    #[serde(default)]
    pub resolved_loader_version: String,
    #[serde(default)]
    pub log_session_dir: String,
    pub content_mods_count: usize,
    pub libraries_count: usize,
    pub checks: Vec<ValidatorCheckResult>,
    #[serde(default)]
    pub constraint_failures: Vec<ConstraintFailure>,
    #[serde(default)]
    pub v7_findings: Vec<V7StaticFinding>,
    pub actions: Vec<ValidationAction>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub smoke_attempts: Vec<SmokeTestAttempt>,
    #[serde(default)]
    pub repair_history: Vec<RepairIterationLog>,
    #[serde(default)]
    pub timeline: Vec<RepairTimelineEntry>,
    #[serde(default)]
    pub ai_rules_added: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiModCandidate {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: String,
    pub reason: String,
    #[serde(default = "default_true_bool")]
    pub selected: bool,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub is_library: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub version_id: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub download_url: String,
    #[serde(default)]
    pub sha1: String,
    #[serde(default)]
    pub sha512: String,
    #[serde(default)]
    pub file_size: u64,
    #[serde(default)]
    pub mod_version: String,
    #[serde(default)]
    pub real_mod_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiQuestItem {
    pub id: String,
    pub title: String,
    pub description: String,
    /// `"starter"` | `"obtain"` | `"kill"` | `"dimension"`
    pub task_type: String,
    pub target: String,
    pub icon: String,
    pub reward_xp: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiQuestChapter {
    pub id: String,
    pub title: String,
    pub description: String,
    pub quests: Vec<AiQuestItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiModpackBlueprint {
    pub pack_name: String,
    pub summary: String,
    pub mc_version: String,
    pub loader: String,
    #[serde(default)]
    pub loader_version: String,
    pub include_quests: bool,
    pub engine_used: String,
    #[serde(default)]
    pub brief: Option<ModpackBrief>,
    #[serde(default)]
    pub enhanced_prompt: String,
    #[serde(default)]
    pub conflicts_resolved: usize,
    #[serde(default)]
    pub audit_summary: String,
    #[serde(default)]
    pub verification_status: String,
    #[serde(default)]
    pub can_install_anyway: bool,
    #[serde(default)]
    pub validation_report: Option<ValidationReport>,
    /// Content mods only (`Min mods` applies strictly to this list).
    pub mods: Vec<AiModCandidate>,
    /// Auto-resolved required libraries (excluded from `Min mods` count).
    #[serde(default)]
    pub libraries: Vec<AiModCandidate>,
    pub chapters: Vec<AiQuestChapter>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AiInstallModpackResult {
    pub pack_key: String,
    pub pack_name: String,
    pub folder_name: String,
    pub mc_version: String,
    pub loader: String,
    pub mods_installed: usize,
    pub quests_count: usize,
    pub mod_chapters_count: usize,
    pub ftb_quests_installed: bool,
    pub global_packs_installed: bool,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct RawAiPlan {
    #[serde(default)]
    pack_name: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    mod_queries: Vec<String>,
    #[serde(default)]
    chapters: Vec<RawAiChapter>,
}

#[derive(Debug, Deserialize)]
struct RawAiChapter {
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    quests: Vec<RawAiQuest>,
}

#[derive(Debug, Deserialize)]
struct RawAiQuest {
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    task_type: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    reward_xp: u32,
}

#[derive(Debug, Deserialize)]
struct RawArchitectSelection {
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct RawArchitectOutput {
    #[serde(default)]
    selected: Vec<RawArchitectSelection>,
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct CatalogDep {
    project_id: Option<String>,
    version_id: Option<String>,
    dep_type: String, // "required" | "optional" | "incompatible" | "embedded"
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct CatalogEntry {
    project_id: String,
    slug: String,
    title: String,
    description: String,
    author: String,
    icon_url: String,
    categories: Vec<String>,
    downloads: u64,
    followers: u64,
    client_side: String,
    server_side: String,
    date_updated: String,
    matched_category: String,
    version_id: String,
    version_number: String,
    loaders: Vec<String>,
    game_versions: Vec<String>,
    file: PrimaryFileInfo,
    dependencies: Vec<CatalogDep>,
}

impl CatalogEntry {
    fn side_label(&self) -> String {
        let c = self.client_side.as_str();
        let s = self.server_side.as_str();
        if s == "unsupported" {
            "client".to_string()
        } else if c == "unsupported" {
            "server".to_string()
        } else {
            "both".to_string()
        }
    }

    fn to_candidate(&self, role: &str, reason: &str, is_library: bool, locked: bool) -> AiModCandidate {
        AiModCandidate {
            project_id: self.project_id.clone(),
            slug: self.slug.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            author: self.author.clone(),
            downloads: self.downloads,
            icon_url: self.icon_url.clone(),
            reason: reason.to_string(),
            selected: true,
            role: role.to_string(),
            side: self.side_label(),
            is_library,
            locked,
            version_id: self.version_id.clone(),
            filename: self.file.filename.clone(),
            download_url: self.file.url.clone(),
            sha1: self.file.sha1.clone().unwrap_or_default(),
            sha512: self.file.sha512.clone().unwrap_or_default(),
            file_size: self.file.size.unwrap_or(0),
            mod_version: self.version_number.clone(),
            real_mod_ids: Vec::new(),
        }
    }
}

// ----------------------------------------------------------------------
// Event Emitters & Basic Helpers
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

fn emit_stage(app: Option<&AppHandle>, stage: &str, state: &str, detail: &str) {
    if let Some(handle) = app {
        let _ = handle.emit(
            "ai-stage",
            json!({
                "stage": stage,
                "state": state,
                "detail": detail,
            }),
        );
    }
}

fn modrinth_loader_slug(loader: &str) -> &'static str {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => "fabric",
        "quilt" => "quilt",
        "neoforge" => "neoforge",
        _ => "forge",
    }
}

fn canonical_loader_name(loader: &str) -> &'static str {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => "Fabric",
        "quilt" => "Quilt",
        "neoforge" => "NeoForge",
        _ => "Forge",
    }
}

fn prompt_is_cyrillic(prompt: &str) -> bool {
    prompt
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

fn sanitize_mc_id(raw: &str, allowed: &[&str], fallback: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let candidate = if trimmed.starts_with("minecraft:") {
        trimmed
    } else if !trimmed.is_empty() && !trimmed.contains(':') {
        format!("minecraft:{trimmed}")
    } else {
        trimmed
    };
    if allowed.iter().any(|&a| a == candidate) {
        candidate
    } else {
        fallback.to_string()
    }
}

fn sanitize_quest_id(raw: &str, fallback_idx: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == ' ' || ch == '-' || ch == '_' {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
        }
    }
    let clean = out.trim_matches('_').chars().take(24).collect::<String>();
    if clean.is_empty() {
        format!("q_{fallback_idx}")
    } else {
        clean
    }
}

fn extract_json_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim();
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    let start = stripped.find('{')?;
    let end = stripped.rfind('}')?;
    if end > start {
        Some(stripped[start..=end].to_string())
    } else {
        None
    }
}

// ----------------------------------------------------------------------
// Editable `conflict_rules.json` (Validator V4)
// ----------------------------------------------------------------------

fn default_conflict_rules() -> ConflictRulesConfig {
    let g = |id: &str, name: &str, slugs: &[&str]| OneOfGroupRule {
        id: id.to_string(),
        name: name.to_string(),
        slugs: slugs.iter().map(|s| s.to_string()).collect(),
        source: "builtin".to_string(),
        enabled: true,
    };
    let bp = |a: &str, b: &str, reason: &str| BadPairRule {
        a: a.to_string(),
        b: b.to_string(),
        reason: reason.to_string(),
        source: "builtin".to_string(),
        enabled: true,
        mc_version: String::new(),
        loader: String::new(),
        a_version: String::new(),
        b_version: String::new(),
    };

    ConflictRulesConfig {
        version: 1,
        one_of_groups: vec![
            g("renderer", "Renderer / Performance Overhaul", &["sodium", "embeddium", "rubidium", "magnesium", "chlorine", "xenon"]),
            g("shader_loader", "Shader Loader", &["iris", "oculus"]),
            g("recipe_viewer", "Recipe Viewer", &["jei", "roughly-enough-items", "rei", "emi"]),
            g("minimap", "Minimap / World Map", &["journeymap", "xaeros-minimap", "xaeros-minimap-fair", "voxelmap", "voxelmap-updated", "antique-atlas", "antique-atlas-4"]),
            g("hud_tooltip", "Block/Entity HUD Tooltip", &["jade", "wthit", "the-one-probe", "hwyla"]),
            g("gravestone", "Gravestone / Corpse Mod", &["corpse", "gravestone-mod", "gravestones", "yigd", "youre-in-grave-danger", "universal-graves", "corail-tombstone", "tombstone", "enigmatic-graves", "death-knell"]),
            g("lighting_engine", "Lighting Engine", &["starlight", "phosphor", "scalablelux"]),
            g("dynamic_lights", "Dynamic Lights", &["lambdynamiclights", "ryoamiclights", "dynamiclights", "dynamic-lights", "sodium-dynamic-lights", "embeddium-dynamic-lights", "lucent"]),
            g("tree_chopper", "Tree Chopper", &["fallingtree", "ht-treechop", "treechop", "treeharvester", "timber"]),
            g("backpack", "Backpack Mod", &["sophisticated-backpacks", "travelers-backpack", "useful-backpacks", "inmis", "backpacked", "packed-up"]),
            g("inv_sorter", "Inventory Sorter", &["inventory-profiles-next", "inventory-tweaks-renewed", "inventory-essentials", "inventory-sorting", "bogey-sorter"]),
            g("combat_overhaul", "Combat Overhaul", &["better-combat", "epic-fight"]),
            g("seasons", "Seasons Mod", &["serene-seasons", "fabric-seasons"]),
            g("server_tick_opt", "Tick / Chunk Optimizer", &["lithium", "radium", "radium-reforged", "roadrunner"]),
            g("terrain_overhaul", "Terrain Height Overhaul", &["tectonic", "jjthunder-to-the-max", "big-globe"]),
        ],
        bad_pairs: vec![
            bp("xaeros-world-map", "journeymap", "Duplicate map overlays conflict with keybinds and rendering"),
            bp("first-person-model", "epic-fight", "Camera/player-model mixins conflict with Epic Fight"),
            bp("combat-roll", "epic-fight", "Animation hooks conflict with Epic Fight"),
            bp("iris", "oculus", "Cannot load both Fabric Iris and Forge Oculus"),
            bp("sodium", "embeddium", "Cannot load both Sodium and Embeddium"),
            bp("optifine", "sodium", "OptiFine breaks Sodium rendering"),
            bp("physics-mod", "sodium", "Physics Mod frequently breaks Sodium vertex pipelines"),
        ],
        blocked_slugs: vec![
            "essential",
            "essential-mod",
            "sinytra-connector",
            "connector",
            "forgified-fabric-api",
            "vulkanmod",
            "optifine",
            "optifabric",
            "distanthorizons",
            "distant-horizons",
            "physics-mod",
            "create-interactive",
            "canary",
            "smoothboot",
            "smooth-boot",
            "lazydfu",
            "performant",
            "foamfix",
            "betterfps",
            "sodium-extra-forge",
            "rubidium-extra",
            "tf-dnv",
            "twilight-forest-dnv",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

pub fn load_or_seed_conflict_rules(game_dir: &str) -> ConflictRulesConfig {
    let path = get_conflict_rules_path(game_dir);
    if path.is_file() {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<ConflictRulesConfig>(&raw) {
                return parsed;
            }
        }
    }
    let seeded = default_conflict_rules();
    if let Ok(pretty) = serde_json::to_string_pretty(&seeded) {
        let _ = fs::write(&path, pretty);
    }
    seeded
}

fn is_slug_blocked(slug: &str, rules: &ConflictRulesConfig) -> bool {
    let low = slug.trim().to_ascii_lowercase();
    rules
        .blocked_slugs
        .iter()
        .any(|b| b.eq_ignore_ascii_case(&low))
}

fn find_one_of_group<'a>(slug: &str, rules: &'a ConflictRulesConfig) -> Option<&'a OneOfGroupRule> {
    let low = slug.trim().to_ascii_lowercase();
    rules.one_of_groups.iter().find(|g| {
        g.enabled && g.slugs.iter().any(|s| s.eq_ignore_ascii_case(&low))
    })
}

fn bad_pair_matches_context(
    pair: &BadPairRule,
    slug_a: &str,
    ver_a: &str,
    slug_b: &str,
    ver_b: &str,
    mc_version: &str,
    loader: &str,
) -> bool {
    if !pair.enabled {
        return false;
    }
    let a_low = slug_a.trim().to_ascii_lowercase();
    let b_low = slug_b.trim().to_ascii_lowercase();
    let direct = pair.a.eq_ignore_ascii_case(&a_low) && pair.b.eq_ignore_ascii_case(&b_low);
    let swapped = pair.a.eq_ignore_ascii_case(&b_low) && pair.b.eq_ignore_ascii_case(&a_low);
    if !direct && !swapped {
        return false;
    }
    // Learned bisect rules are scoped to (mc_version, loader, exact mod versions)
    // and automatically invalidated when either mod version changes!
    if pair.source.eq_ignore_ascii_case("bisect") {
        if !pair.mc_version.is_empty() && !mc_version.is_empty() && !pair.mc_version.eq_ignore_ascii_case(mc_version) {
            return false;
        }
        if !pair.loader.is_empty() && !loader.is_empty() && !pair.loader.eq_ignore_ascii_case(loader) {
            return false;
        }
        let (exp_a, exp_b) = if direct {
            (pair.a_version.as_str(), pair.b_version.as_str())
        } else {
            (pair.b_version.as_str(), pair.a_version.as_str())
        };
        if !exp_a.is_empty() && !ver_a.is_empty() && exp_a != ver_a {
            return false;
        }
        if !exp_b.is_empty() && !ver_b.is_empty() && exp_b != ver_b {
            return false;
        }
    }
    true
}

fn find_bad_pair_reason_versioned<'a>(
    slug_a: &str,
    ver_a: &str,
    slug_b: &str,
    ver_b: &str,
    mc_version: &str,
    loader: &str,
    rules: &'a ConflictRulesConfig,
) -> Option<&'a str> {
    for pair in &rules.bad_pairs {
        if bad_pair_matches_context(pair, slug_a, ver_a, slug_b, ver_b, mc_version, loader) {
            return Some(pair.reason.as_str());
        }
    }
    None
}

fn find_bad_pair_reason<'a>(
    slug_a: &str,
    slug_b: &str,
    rules: &'a ConflictRulesConfig,
) -> Option<&'a str> {
    find_bad_pair_reason_versioned(slug_a, "", slug_b, "", "", "", rules)
}

fn persist_learned_bisect_rule(
    game_dir: &str,
    rules: &mut ConflictRulesConfig,
    slug_a: &str,
    ver_a: &str,
    slug_b: &str,
    ver_b: &str,
    mc_version: &str,
    loader: &str,
    reason: &str,
) -> usize {
    let a = slug_a.trim().to_ascii_lowercase();
    let b = slug_b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() || a == b {
        return 0;
    }
    // Remove stale learned bisect rules for this same pair on this MC+loader if versions changed
    rules.bad_pairs.retain(|bp| {
        if !bp.source.eq_ignore_ascii_case("bisect") {
            return true;
        }
        let same_pair = (bp.a.eq_ignore_ascii_case(&a) && bp.b.eq_ignore_ascii_case(&b))
            || (bp.a.eq_ignore_ascii_case(&b) && bp.b.eq_ignore_ascii_case(&a));
        let same_env = bp.mc_version.eq_ignore_ascii_case(mc_version)
            && bp.loader.eq_ignore_ascii_case(loader);
        if same_pair && same_env {
            let same_vers = (bp.a_version == ver_a && bp.b_version == ver_b)
                || (bp.a_version == ver_b && bp.b_version == ver_a);
            return same_vers;
        }
        true
    });

    let exists = rules.bad_pairs.iter().any(|bp| {
        bad_pair_matches_context(bp, &a, ver_a, &b, ver_b, mc_version, loader)
    });
    if exists {
        return 0;
    }

    rules.bad_pairs.push(BadPairRule {
        a,
        b,
        reason: reason.to_string(),
        source: "bisect".to_string(),
        enabled: true,
        mc_version: mc_version.to_string(),
        loader: loader.to_string(),
        a_version: ver_a.to_string(),
        b_version: ver_b.to_string(),
    });
    save_conflict_rules(game_dir, rules);
    1
}

// ----------------------------------------------------------------------
// Compatibility Guard (Loader + Minecraft Version Pre-Flight Check)
// ----------------------------------------------------------------------

/// Recommend the newest patch release of a Minecraft minor family when a user picks an
/// older base version (e.g. `1.21` -> `1.21.1`, `1.20` -> `1.20.1`).
pub fn recommended_patch_for_mc(mc_version: &str) -> Option<&'static str> {
    match mc_version.trim() {
        "1.21" => Some("1.21.1"),
        "1.20" => Some("1.20.1"),
        "1.19" | "1.19.1" => Some("1.19.2"),
        "1.18" | "1.18.1" => Some("1.18.2"),
        "1.16" | "1.16.1" | "1.16.2" | "1.16.3" | "1.16.4" => Some("1.16.5"),
        "1.12" | "1.12.1" => Some("1.12.2"),
        _ => None,
    }
}

pub async fn check_loader_version_compatibility(
    client: &Client,
    mc_version: &str,
    loader: &str,
    min_mods: u32,
) -> CompatibilityCheckResult {
    let clean_mc = mc_version.trim();
    let canon_loader = canonical_loader_name(loader);
    let loader_slug = modrinth_loader_slug(canon_loader);
    let low_loader = loader.trim().to_ascii_lowercase();
    let rec_mc = recommended_patch_for_mc(clean_mc)
        .unwrap_or("")
        .to_string();

    if low_loader == "vanilla" || low_loader == "optifine" {
        return CompatibilityCheckResult {
            ok: false,
            level: "error".to_string(),
            available_mods: 0,
            ftb_quests_likely: false,
            recommended_mc_version: if rec_mc.is_empty() { "1.21.1".to_string() } else { rec_mc },
            message: format!("{loader} does not support standard modpacks."),
            suggestion: "Switch loader to NeoForge / Fabric 1.21.1 or Forge 1.20.1.".to_string(),
        };
    }

    let (major, minor, _patch) = parse_mc_tuple(clean_mc);
    let is_forge_121_plus = loader_slug == "forge" && (major >= 26 || (major == 1 && minor >= 21));
    let is_quilt_121_plus = loader_slug == "quilt" && (major >= 26 || (major == 1 && minor >= 21));
    let ftb_quests_likely = !is_forge_121_plus
        && major == 1
        && minor >= 16
        && minor <= 21
        && matches!(loader_slug, "forge" | "neoforge" | "fabric");

    let facets = json!([
        ["project_type:mod"],
        [format!("versions:{clean_mc}")],
        [format!("categories:{loader_slug}")]
    ])
    .to_string();
    let cache_key = format!("compat:{clean_mc}:{loader_slug}");

    let total_hits = if let Some(cached) = cache_get(&cache_key) {
        cached.as_u64().unwrap_or(0)
    } else {
        let hits = match client
            .get(format!("{MODRINTH_API}/search"))
            .query(&[("facets", facets.as_str()), ("limit", "1")])
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("total_hits").and_then(|n| n.as_u64()))
                .unwrap_or(0),
            _ => 0,
        };
        cache_put(cache_key, Value::from(hits));
        hits
    };

    let needed = (min_mods as u64).max(15);
    if total_hits < needed {
        let extra = if is_forge_121_plus {
            " Forge on 1.21+ has very few mods and no FTB Quests support."
        } else {
            ""
        };
        return CompatibilityCheckResult {
            ok: false,
            level: "error".to_string(),
            available_mods: total_hits,
            ftb_quests_likely,
            recommended_mc_version: rec_mc,
            message: format!(
                "Only {total_hits} compatible {canon_loader} mods exist on Modrinth for Minecraft {clean_mc} (need at least {needed} content mods).{extra}"
            ),
            suggestion: "Try NeoForge 1.21.1, Fabric 1.21.1, or Forge 1.20.1 instead.".to_string(),
        };
    }

    if !rec_mc.is_empty() {
        let stream_hint = if loader_slug == "neoforge" && clean_mc == "1.21" {
            " NeoForge 21.0.x is for 1.21 while most current mods require 1.21.1 (NeoForge 21.1.x)."
        } else {
            " Mods tagged with this base version often mix older builds with newer patch requirements."
        };
        return CompatibilityCheckResult {
            ok: true,
            level: "warn".to_string(),
            available_mods: total_hits,
            ftb_quests_likely,
            recommended_mc_version: rec_mc.clone(),
            message: format!(
                "Minecraft {clean_mc} is superseded by {rec_mc} (Recommended).{stream_hint}"
            ),
            suggestion: format!("Switch to {rec_mc} for cleaner mod & loader compatibility."),
        };
    }

    if is_forge_121_plus {
        return CompatibilityCheckResult {
            ok: true,
            level: "warn".to_string(),
            available_mods: total_hits,
            ftb_quests_likely: false,
            recommended_mc_version: rec_mc,
            message: format!(
                "Forge on {clean_mc} has limited mod support ({total_hits} mods) and FTB Quests is not available for Forge 1.21+."
            ),
            suggestion: "Recommended: switch to NeoForge 1.21.1, Fabric 1.21.1, or Forge 1.20.1.".to_string(),
        };
    }

    if is_quilt_121_plus {
        return CompatibilityCheckResult {
            ok: true,
            level: "warn".to_string(),
            available_mods: total_hits,
            ftb_quests_likely: false,
            recommended_mc_version: rec_mc,
            message: format!(
                "Quilt on {clean_mc} has sparse mod coverage ({total_hits} mods)."
            ),
            suggestion: "Recommended: use Fabric 1.21.1 or NeoForge 1.21.1 for best compatibility.".to_string(),
        };
    }

    if total_hits < needed.saturating_mul(2) {
        return CompatibilityCheckResult {
            ok: true,
            level: "warn".to_string(),
            available_mods: total_hits,
            ftb_quests_likely,
            recommended_mc_version: rec_mc,
            message: format!(
                "Small mod pool for {canon_loader} {clean_mc} ({total_hits} total mods)."
            ),
            suggestion: "Consider lowering Min mods or picking 1.20.1 / 1.21.1.".to_string(),
        };
    }

    CompatibilityCheckResult {
        ok: true,
        level: "ok".to_string(),
        available_mods: total_hits,
        ftb_quests_likely,
        recommended_mc_version: String::new(),
        message: format!("{total_hits} compatible {canon_loader} {clean_mc} mods available."),
        suggestion: String::new(),
    }
}

// ----------------------------------------------------------------------
// Strict LLM Transport (Internal `ai_config` Proxy Client — Zero User Keys)
// ----------------------------------------------------------------------

fn parse_ai_role(role: &str) -> AiRole {
    match role.trim().to_ascii_lowercase().as_str() {
        "enhancer" => AiRole::Enhancer,
        "architect" => AiRole::Architect,
        "auditor" => AiRole::Auditor,
        _ => AiRole::Quests,
    }
}

/// Calls the internal flyLauncher AI proxy with strict JSON parsing, per-role model constants,
/// per-install random token, exponential backoff retries, and uniform user-facing error text.
async fn call_configured_llm_strict<T: serde::de::DeserializeOwned>(
    client: &Client,
    _config: &LauncherConfig,
    role: &str,
    system_prompt: &str,
    user_prompt: &str,
    temperature: f32,
    _free_timeout_secs: u64,
) -> Result<(T, String), String> {
    call_proxy_strict_json(client, parse_ai_role(role), system_prompt, user_prompt, temperature)
        .await
        .map_err(|_| AI_UNAVAILABLE_USER_MSG.to_string())
}

// ----------------------------------------------------------------------
// Agent 1 — Prompt Enhancer (`ModpackBrief`)
// ----------------------------------------------------------------------

fn build_deterministic_brief(
    raw_prompt: &str,
    mc_version: &str,
    loader: &str,
    min_mods: usize,
) -> ModpackBrief {
    let low = raw_prompt.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));

    let is_horror = has(&["хоррор", "ужас", "страш", "зомби", "апокалип", "horror", "zombie", "scary", "dweller", "parasite", "apocalypse"]);
    let is_tech = has(&["техн", "механ", "индустр", "завод", "create", "tech", "factory", "industrial", "mekanism", "energy", "машин", "энерг"]);
    let is_magic = has(&["маги", "волшеб", "заклинан", "magic", "spell", "wizard", "arcane", "witch", "ars", "botania"]);
    let is_rpg = has(&["рпг", "фэнтези", "босс", "данж", "подземел", "рыцар", "rpg", "fantasy", "boss", "dungeon", "medieval", "средневек", "приключ", "adventure"]);
    let is_cozy = has(&["уют", "ферм", "еда", "строит", "декор", "cozy", "farm", "decor", "food", "building", "chill", "cooking"]);
    let is_space = has(&["космос", "планет", "ракет", "space", "sci-fi", "planet", "astra"]);

    let scale = (min_mods as f64 / 15.0).max(1.0);
    let cat = |name: &str, base_min: u32, base_max: u32, prio: &str| BriefCategory {
        category: name.to_string(),
        min: ((base_min as f64 * scale).round() as u32).max(1),
        max: ((base_max as f64 * scale).round() as u32).max(2),
        priority: prio.to_string(),
    };

    let (title, theme, tone, playstyle, difficulty, mut cats, keywords) = if is_horror {
        (
            "Nightmare Shadows",
            "Horror Survival & Apocalypse",
            "Dark, tense, atmospheric",
            "Survival & defense",
            "hard",
            vec![
                cat("mobs", 4, 8, "high"),
                cat("adventure", 3, 6, "high"),
                cat("equipment", 2, 5, "medium"),
                cat("worldgen", 2, 4, "medium"),
            ],
            vec!["horror", "darkness", "sound", "zombie", "sanity", "dungeon", "blood"],
        )
    } else if is_tech {
        (
            "Industrial Frontier",
            "Tech, Machinery & Automation",
            "Structured, engineering-focused",
            "Automation & factories",
            "normal",
            vec![
                cat("technology", 5, 10, "high"),
                cat("storage", 2, 5, "high"),
                cat("transportation", 2, 4, "medium"),
                cat("worldgen", 2, 4, "low"),
            ],
            vec!["automation", "machinery", "energy", "pipes", "storage", "industrial", "kinetic"],
        )
    } else if is_magic {
        (
            "Arcane Chronicles",
            "Magic, Spells & Mystical Realms",
            "Mystical, adventurous",
            "Spellcasting & exploration",
            "normal",
            vec![
                cat("magic", 5, 10, "high"),
                cat("adventure", 3, 6, "high"),
                cat("equipment", 2, 5, "medium"),
                cat("worldgen", 2, 4, "medium"),
            ],
            vec!["magic", "spells", "rituals", "artifacts", "enchanting", "dungeon", "relics"],
        )
    } else if is_cozy {
        (
            "Cozy Valley",
            "Farming, Cooking & Building",
            "Relaxing, scenic, warm",
            "Building & farming",
            "peaceful",
            vec![
                cat("decoration", 4, 8, "high"),
                cat("food", 3, 6, "high"),
                cat("worldgen", 3, 6, "high"),
                cat("mobs", 2, 4, "medium"),
            ],
            vec!["farming", "cooking", "furniture", "decor", "biomes", "animals", "cozy"],
        )
    } else if is_space {
        (
            "Starlight Frontier",
            "Space Exploration & Sci-Fi Tech",
            "Futuristic, exploratory",
            "Spaceflight & bases",
            "normal",
            vec![
                cat("technology", 5, 9, "high"),
                cat("adventure", 3, 6, "high"),
                cat("storage", 2, 4, "medium"),
                cat("equipment", 2, 5, "medium"),
            ],
            vec!["space", "rockets", "planets", "energy", "automation", "jetpack", "storage"],
        )
    } else if is_rpg {
        (
            "Dark Realm RPG",
            "Dark Fantasy RPG, Bosses & Dungeons",
            "Epic, perilous, dark fantasy",
            "Combat & dungeon crawling",
            "hard",
            vec![
                cat("adventure", 4, 8, "high"),
                cat("magic", 3, 6, "high"),
                cat("equipment", 3, 6, "high"),
                cat("mobs", 3, 5, "medium"),
                cat("worldgen", 2, 4, "medium"),
            ],
            vec!["bosses", "dungeons", "combat", "weapons", "spells", "artifacts", "fantasy"],
        )
    } else {
        (
            "flyPack Adventure",
            "Balanced Modded Adventure",
            "Classic, cohesive, exploratory",
            "Exploration & survival",
            "normal",
            vec![
                cat("adventure", 4, 8, "high"),
                cat("worldgen", 3, 6, "high"),
                cat("equipment", 2, 5, "medium"),
                cat("decoration", 2, 4, "medium"),
                cat("food", 2, 4, "low"),
            ],
            vec!["dungeons", "biomes", "structures", "exploration", "farming", "backpacks"],
        )
    };

    // Always append infrastructure categories unless explicitly avoided
    let no_opt = has(&["no optimization", "без оптимизац"]);
    let no_map = has(&["no map", "no minimap", "без карт"]);
    if !no_opt {
        cats.push(BriefCategory {
            category: "optimization".to_string(),
            min: 2,
            max: 4,
            priority: "high".to_string(),
        });
    }
    cats.push(BriefCategory {
        category: "recipe_viewer".to_string(),
        min: 1,
        max: 1,
        priority: "high".to_string(),
    });
    if !no_map {
        cats.push(BriefCategory {
            category: "map_qol".to_string(),
            min: 2,
            max: 4,
            priority: "medium".to_string(),
        });
    }

    let perf_target = if min_mods >= 150 {
        "heavy"
    } else if min_mods >= 45 {
        "balanced"
    } else {
        "light"
    };

    ModpackBrief {
        title: title.to_string(),
        theme: format!("{theme} ({loader} {mc_version})"),
        tone: tone.to_string(),
        pillars: vec![
            format!("Cohesive {theme} gameplay loop"),
            "Balanced progression without duplicate mechanics".to_string(),
            "Smooth performance with verified non-conflicting infrastructure".to_string(),
        ],
        mod_categories: cats,
        search_keywords: keywords.into_iter().map(|s| s.to_string()).collect(),
        avoid: vec!["conflicting overhauls".to_string(), "server-only".to_string()],
        playstyle: playstyle.to_string(),
        difficulty: difficulty.to_string(),
        performance_target: perf_target.to_string(),
    }
}

fn normalize_modpack_brief(
    mut brief: ModpackBrief,
    raw_prompt: &str,
    mc_version: &str,
    loader: &str,
    min_mods: usize,
) -> ModpackBrief {
    let fallback = build_deterministic_brief(raw_prompt, mc_version, loader, min_mods);

    if brief.title.trim().is_empty() {
        brief.title = fallback.title;
    } else {
        brief.title = brief.title.trim().chars().take(48).collect();
    }
    if brief.theme.trim().is_empty() {
        brief.theme = fallback.theme;
    }
    if brief.tone.trim().is_empty() {
        brief.tone = fallback.tone;
    }
    if brief.pillars.is_empty() {
        brief.pillars = fallback.pillars;
    }
    if brief.mod_categories.is_empty() {
        brief.mod_categories = fallback.mod_categories.clone();
    }
    if brief.search_keywords.is_empty() {
        brief.search_keywords = fallback.search_keywords;
    }
    if brief.playstyle.trim().is_empty() {
        brief.playstyle = fallback.playstyle;
    }
    if brief.difficulty.trim().is_empty() {
        brief.difficulty = fallback.difficulty;
    }
    let pt = brief.performance_target.trim().to_ascii_lowercase();
    brief.performance_target = match pt.as_str() {
        "light" | "balanced" | "heavy" => pt,
        _ => fallback.performance_target,
    };

    // Ensure required infrastructure categories exist unless user explicitly opted out
    let low_prompt = raw_prompt.to_ascii_lowercase();
    let has_cat = |cats: &[BriefCategory], needle: &str| {
        cats.iter().any(|c| c.category.to_ascii_lowercase().contains(needle))
    };
    if !low_prompt.contains("no optimization") && !has_cat(&brief.mod_categories, "optim") {
        brief.mod_categories.push(BriefCategory {
            category: "optimization".to_string(),
            min: 2,
            max: 4,
            priority: "high".to_string(),
        });
    }
    if !low_prompt.contains("no recipe") && !has_cat(&brief.mod_categories, "recipe") {
        brief.mod_categories.push(BriefCategory {
            category: "recipe_viewer".to_string(),
            min: 1,
            max: 1,
            priority: "high".to_string(),
        });
    }
    if !low_prompt.contains("no map") && !has_cat(&brief.mod_categories, "map") && !has_cat(&brief.mod_categories, "qol") {
        brief.mod_categories.push(BriefCategory {
            category: "map_qol".to_string(),
            min: 2,
            max: 4,
            priority: "medium".to_string(),
        });
    }

    // Clamp sane category counts
    for c in &mut brief.mod_categories {
        c.category = c.category.trim().to_ascii_lowercase().replace(' ', "_");
        if c.min == 0 {
            c.min = 1;
        }
        if c.max < c.min {
            c.max = c.min + 2;
        }
        let p = c.priority.trim().to_ascii_lowercase();
        c.priority = match p.as_str() {
            "high" | "medium" | "low" => p,
            _ => "medium".to_string(),
        };
    }

    brief
}

pub fn format_brief_summary(brief: &ModpackBrief) -> String {
    let cats: Vec<String> = brief
        .mod_categories
        .iter()
        .map(|c| format!("{} ({}-{})", c.category, c.min, c.max))
        .collect();
    format!(
        "{} — {} | Tone: {} | Playstyle: {} ({}) | Perf: {} | Categories: {}",
        brief.title,
        brief.theme,
        brief.tone,
        brief.playstyle,
        brief.difficulty,
        brief.performance_target,
        cats.join(", ")
    )
}

/// Agent 1: Enhance raw user prompt (any language) into a strict English `ModpackBrief`.
pub async fn enhance_modpack_prompt(
    client: &Client,
    config: &LauncherConfig,
    raw_prompt: &str,
    mc_version: &str,
    loader: &str,
    min_mods: u32,
    include_quests: bool,
    app: Option<&AppHandle>,
) -> Result<(ModpackBrief, String), String> {
    let clean_prompt = raw_prompt.trim();
    if clean_prompt.is_empty() {
        return Err("Describe the modpack theme you want to generate.".to_string());
    }
    let clean_mc = mc_version.trim();
    let canon_loader = canonical_loader_name(loader);
    let min_count = (min_mods as usize).clamp(15, 500);

    emit_stage(app, "enhance", "running", "Agent 1: Translating & structuring brief...");
    emit_progress(app, "Agent 1: Improving prompt into structured ModpackBrief...", 0.08);

    let system_prompt = format!(
        r#"You are Agent 1 (Prompt Enhancer) for the flyLauncher Minecraft modpack builder.
Your job: translate the user's request to English (if written in another language), expand vague ideas into a concrete, balanced modpack design brief, and return ONLY a single strict JSON object matching the schema below.

CRITICAL RULES:
- NEVER invent or name specific Minecraft mods (no mod names or slugs anywhere in the JSON).
- Use generic Modrinth-friendly category names from: adventure, magic, technology, equipment, mobs, worldgen, decoration, food, storage, transportation, utility, optimization, recipe_viewer, map_qol.
- Always include infrastructure categories ("optimization", "recipe_viewer", "map_qol") unless the user explicitly asks to exclude them.
- Target at least {min_count} CONTENT mods (libraries are excluded). Sum of category "min" values should approximate {min_count}.
- Target Minecraft {clean_mc} ({canon_loader}), FTB Quests enabled: {include_quests}.
- All output strings MUST be in English.

Exact JSON schema:
{{
  "title": "Catchy 2-4 word English modpack title",
  "theme": "Concise theme summary",
  "tone": "Atmosphere and tone (e.g. dark, adventurous, cozy, industrial)",
  "pillars": ["3-5 core gameplay pillars"],
  "mod_categories": [
    {{ "category": "adventure", "min": 4, "max": 8, "priority": "high" }}
  ],
  "search_keywords": ["6-10 generic gameplay keywords, NO mod names"],
  "avoid": ["mechanics or styles to avoid"],
  "playstyle": "Primary playstyle",
  "difficulty": "peaceful | normal | hard | hardcore",
  "performance_target": "light | balanced | heavy"
}}"#
    );

    let (brief, engine) = match call_configured_llm_strict::<ModpackBrief>(
        client,
        config,
        "enhancer",
        &system_prompt,
        clean_prompt,
        0.2,
        12,
    )
    .await
    {
        Ok((b, eng)) => (
            normalize_modpack_brief(b, clean_prompt, clean_mc, canon_loader, min_count),
            eng,
        ),
        Err(_) => (
            build_deterministic_brief(clean_prompt, clean_mc, canon_loader, min_count),
            "Deterministic Brief".to_string(),
        ),
    };

    emit_stage(app, "enhance", "done", &format!("Brief ready: {}", brief.title));
    Ok((brief, engine))
}

// ----------------------------------------------------------------------
// Candidate Catalog Builder (Pure Rust Code — Modrinth Bulk + TTL Cache)
// ----------------------------------------------------------------------

fn is_pure_library_hit(hit: &Value) -> bool {
    let Some(cats) = hit.get("categories").and_then(|v| v.as_array()) else {
        return false;
    };
    let mut has_lib = false;
    let mut has_content = false;
    for c in cats {
        let Some(s) = c.as_str() else { continue };
        match s {
            "library" => has_lib = true,
            "adventure" | "cursed" | "decoration" | "economy" | "equipment" | "food"
            | "game-mechanics" | "magic" | "management" | "minigame" | "mobs"
            | "optimization" | "social" | "storage" | "technology" | "transportation"
            | "utility" | "worldgen" => has_content = true,
            _ => {}
        }
    }
    has_lib && !has_content
}

fn map_brief_category_to_modrinth(cat: &str) -> (Option<&'static str>, &'static [&'static str]) {
    let low = cat.trim().to_ascii_lowercase();
    if low.contains("optim") || low.contains("perf") {
        (Some("optimization"), &["", "fps", "memory"])
    } else if low.contains("recipe") {
        (Some("utility"), &["jei", "roughly enough items", "emi"])
    } else if low.contains("map") || low.contains("qol") {
        (Some("utility"), &["minimap", "waystones", "jade", "appleskin", "backpack"])
    } else if low.contains("magic") || low.contains("spell") || low.contains("arcane") {
        (Some("magic"), &["", "spell", "magic"])
    } else if low.contains("tech") || low.contains("industr") || low.contains("auto") {
        (Some("technology"), &["", "create", "machine"])
    } else if low.contains("advent") || low.contains("dungeon") || low.contains("boss") || low.contains("rpg") {
        (Some("adventure"), &["", "dungeon", "boss"])
    } else if low.contains("equip") || low.contains("combat") || low.contains("weapon") || low.contains("armor") {
        (Some("equipment"), &["", "weapon", "combat"])
    } else if low.contains("mob") || low.contains("horror") || low.contains("monster") || low.contains("creature") {
        (Some("mobs"), &["", "boss", "mobs"])
    } else if low.contains("world") || low.contains("biome") || low.contains("struct") || low.contains("dim") {
        (Some("worldgen"), &["", "biomes", "structures"])
    } else if low.contains("decor") || low.contains("build") || low.contains("cozy") || low.contains("furn") {
        (Some("decoration"), &["", "furniture", "decor"])
    } else if low.contains("food") || low.contains("farm") || low.contains("cook") {
        (Some("food"), &["", "farming", "cooking"])
    } else if low.contains("stor") || low.contains("chest") || low.contains("bag") {
        (Some("storage"), &["", "backpack", "storage"])
    } else if low.contains("transp") || low.contains("travel") {
        (Some("transportation"), &["", "waystones"])
    } else {
        (Some("utility"), &[""])
    }
}

async fn modrinth_search_raw_cached(
    client: &Client,
    query: &str,
    mc_version: &str,
    loader_slug: &str,
    category: Option<&str>,
    offset: u32,
    limit: u32,
    index: &str,
) -> Vec<Value> {
    let mut facet_rows: Vec<Vec<String>> = vec![
        vec!["project_type:mod".to_string()],
        vec![format!("versions:{mc_version}")],
        vec![format!("categories:{loader_slug}")],
    ];
    if let Some(cat) = category.filter(|c| !c.trim().is_empty()) {
        facet_rows.push(vec![format!("categories:{}", cat.trim())]);
    }
    let facets = serde_json::to_string(&facet_rows).unwrap_or_else(|_| "[]".to_string());
    let limit_str = limit.clamp(1, 100).to_string();
    let offset_str = offset.to_string();
    let cache_key = format!("search:{}:{}:{}:{}:{}:{}", query.trim(), facets, offset_str, limit_str, index, loader_slug);

    if let Some(cached) = cache_get(&cache_key) {
        return cached
            .get("hits")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
    }

    let resp = client
        .get(format!("{MODRINTH_API}/search"))
        .query(&[
            ("query", query.trim()),
            ("facets", facets.as_str()),
            ("offset", offset_str.as_str()),
            ("limit", limit_str.as_str()),
            ("index", index),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await;

    let Ok(r) = resp else { return Vec::new() };
    if !r.status().is_success() {
        return Vec::new();
    }
    let Ok(data) = r.json::<Value>().await else {
        return Vec::new();
    };
    cache_put(cache_key, data.clone());
    data.get("hits")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// Bulk-fetch full Modrinth project metadata (`GET /v2/projects?ids=[...]`) with caching.
async fn modrinth_bulk_projects_cached(client: &Client, ids: &[String]) -> HashMap<String, Value> {
    let mut out: HashMap<String, Value> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();

    for id in ids {
        let key = format!("proj:{id}");
        if let Some(val) = cache_get(&key) {
            out.insert(id.clone(), val);
        } else {
            missing.push(id.clone());
        }
    }

    for chunk in missing.chunks(60) {
        let Ok(ids_json) = serde_json::to_string(chunk) else {
            continue;
        };
        if let Ok(resp) = client
            .get(format!("{MODRINTH_API}/projects"))
            .query(&[("ids", ids_json.as_str())])
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<Vec<Value>>().await {
                    for proj in arr {
                        if let Some(pid) = proj.get("id").and_then(|v| v.as_str()) {
                            cache_put(format!("proj:{pid}"), proj.clone());
                            out.insert(pid.to_string(), proj);
                        }
                    }
                }
            }
        }
    }

    out
}

async fn fetch_all_compatible_modrinth_versions_cached(
    client: &Client,
    project_id_or_slug: &str,
    mc_version: &str,
    loader_slug: &str,
) -> Vec<Value> {
    let key = format!("vers_all:{project_id_or_slug}:{mc_version}:{loader_slug}");
    if let Some(cached) = cache_get(&key) {
        return cached.as_array().cloned().unwrap_or_default();
    }
    let Ok(versions_param) = serde_json::to_string(&vec![mc_version]) else {
        return Vec::new();
    };
    let Ok(loaders_param) = serde_json::to_string(&vec![loader_slug]) else {
        return Vec::new();
    };
    let arr: Vec<Value> = match client
        .get(format!("{MODRINTH_API}/project/{project_id_or_slug}/version"))
        .query(&[
            ("game_versions", versions_param.as_str()),
            ("loaders", loaders_param.as_str()),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp.json::<Vec<Value>>().await.unwrap_or_default(),
        _ => Vec::new(),
    };
    cache_put(key, Value::Array(arr.clone()));
    arr
}

async fn fetch_compatible_version_cached(
    client: &Client,
    project_id_or_slug: &str,
    mc_version: &str,
    loader_slug: &str,
) -> Option<Value> {
    let key = format!("ver:{project_id_or_slug}:{mc_version}:{loader_slug}");
    if let Some(cached) = cache_get(&key) {
        return if cached.is_null() { None } else { Some(cached) };
    }
    let all = fetch_all_compatible_modrinth_versions_cached(client, project_id_or_slug, mc_version, loader_slug).await;
    let found = all.into_iter().next();
    cache_put(key, found.clone().unwrap_or(Value::Null));
    found
}

fn parse_version_dependencies(ver: &Value) -> Vec<CatalogDep> {
    let mut out = Vec::new();
    let Some(deps) = ver.get("dependencies").and_then(|v| v.as_array()) else {
        return out;
    };
    for dep in deps {
        let dep_type = dep
            .get("dependency_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if dep_type.is_empty() {
            continue;
        }
        let project_id = dep
            .get("project_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let version_id = dep
            .get("version_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if project_id.is_some() || version_id.is_some() {
            out.push(CatalogDep {
                project_id,
                version_id,
                dep_type,
            });
        }
    }
    out
}

async fn search_modrinth_for_ai(
    client: &Client,
    query: &str,
    mc_version: &str,
    loader_slug: &str,
    limit: u32,
) -> Vec<AiModCandidate> {
    let hits = modrinth_search_raw_cached(
        client,
        query,
        mc_version,
        loader_slug,
        None,
        0,
        limit,
        if query.trim().is_empty() { "downloads" } else { "relevance" },
    )
    .await;
    let mut out = Vec::new();
    for hit in hits {
        let project_id = hit.get("project_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if project_id.is_empty() || hit.get("client_side").and_then(|v| v.as_str()) == Some("unsupported") {
            continue;
        }
        let slug = hit.get("slug").and_then(|v| v.as_str()).unwrap_or(&project_id).to_string();
        let title = hit.get("title").and_then(|v| v.as_str()).unwrap_or(&slug).to_string();
        let description = hit.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let author = hit.get("author").and_then(|v| v.as_str()).unwrap_or("Unknown").to_string();
        let downloads = hit.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
        let icon_url = hit.get("icon_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
        out.push(AiModCandidate {
            project_id,
            slug,
            title,
            description,
            author,
            downloads,
            icon_url,
            reason: format!("Matched: {}", query.trim()),
            selected: true,
            role: "dependency".to_string(),
            side: "both".to_string(),
            is_library: true,
            locked: false,
            version_id: String::new(),
            filename: String::new(),
            download_url: String::new(),
            sha1: String::new(),
            sha512: String::new(),
            file_size: 0,
            mod_version: String::new(),
            real_mod_ids: Vec::new(),
        });
    }
    out
}

/// Build the verified Modrinth Candidate Catalog for every category in `ModpackBrief`.
async fn build_candidate_catalog(
    client: &Client,
    brief: &ModpackBrief,
    mc_version: &str,
    loader_slug: &str,
    min_mods: usize,
    rules: &ConflictRulesConfig,
    locked_ids: &HashSet<String>,
    excluded_ids: &HashSet<String>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<Vec<CatalogEntry>, String> {
    emit_stage(app, "catalog", "running", "Querying Modrinth across brief categories...");
    emit_progress(app, "Searching Modrinth candidate catalog...", 0.16);

    let avoid_terms: Vec<String> = brief
        .avoid
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() >= 4 && s != "conflicting overhauls" && s != "server-only")
        .collect();

    // Queue searches per brief category + search keywords
    let mut search_tasks: Vec<(String, Option<&'static str>, String, u32, &'static str)> = Vec::new();
    let per_cat_fetch: u32 = if min_mods >= 150 { 50 } else if min_mods >= 50 { 35 } else { 25 };

    for bc in &brief.mod_categories {
        let (mr_cat, sub_queries) = map_brief_category_to_modrinth(&bc.category);
        for &sq in sub_queries.iter().take(2) {
            let idx = if sq.is_empty() { "downloads" } else { "relevance" };
            search_tasks.push((bc.category.clone(), mr_cat, sq.to_string(), per_cat_fetch, idx));
        }
    }

    for kw in brief.search_keywords.iter().take(8) {
        let clean_kw = kw.trim();
        if !clean_kw.is_empty() {
            search_tasks.push(("theme".to_string(), None, clean_kw.to_string(), 20, "relevance"));
        }
    }

    // For large packs (100+/200+/300+), also add paginated broad downloads sweeps
    if min_mods >= 80 {
        let pages = ((min_mods / 60) as u32).clamp(2, 5);
        for p in 0..pages {
            search_tasks.push((
                format!("popular_p{p}"),
                None,
                String::new(),
                100,
                "downloads",
            ));
        }
    }

    let sem = Arc::new(Semaphore::new(10));
    let mut jset: JoinSet<(String, Vec<Value>)> = JoinSet::new();

    for (role_cat, mr_cat, q, lim, idx) in search_tasks {
        let offset = if role_cat.starts_with("popular_p") {
            role_cat
                .trim_start_matches("popular_p")
                .parse::<u32>()
                .unwrap_or(0)
                * 100
        } else {
            0
        };
        let p_sem = sem.clone();
        let http = client.clone();
        let mc_owned = mc_version.to_string();
        let l_slug = loader_slug.to_string();
        jset.spawn(async move {
            let Ok(_permit) = p_sem.acquire_owned().await else {
                return (role_cat, Vec::new());
            };
            let hits = modrinth_search_raw_cached(
                &http,
                &q,
                &mc_owned,
                &l_slug,
                mr_cat,
                offset,
                lim,
                idx,
            )
            .await;
            (role_cat, hits)
        });
    }

    // Deduplicate candidate hits, keeping up to ~25 per brief category (more for large packs)
    let mut raw_hits: HashMap<String, (String, String, u64)> = HashMap::new(); // pid -> (matched_cat, author, downloads)
    let mut cat_counts: HashMap<String, usize> = HashMap::new();
    let cap_per_cat = if min_mods >= 150 { 70 } else if min_mods >= 50 { 40 } else { 25 };

    while let Some(res) = jset.join_next().await {
        check_cancelled(cancel)?;
        let Ok((role_cat, hits)) = res else { continue };
        let norm_role = if role_cat.starts_with("popular_p") {
            "adventure".to_string()
        } else {
            role_cat
        };

        for hit in hits {
            let pid = hit.get("project_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if pid.is_empty() || excluded_ids.contains(&pid) {
                continue;
            }
            if hit.get("client_side").and_then(|v| v.as_str()) == Some("unsupported") {
                continue;
            }
            if is_pure_library_hit(&hit) && !locked_ids.contains(&pid) {
                continue;
            }
            let slug = hit.get("slug").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
            if is_slug_blocked(&slug, rules) && !locked_ids.contains(&pid) {
                continue;
            }
            // Loader renderer sanity
            if (loader_slug == "fabric" || loader_slug == "quilt") && (slug == "oculus" || slug == "embeddium") {
                continue;
            }
            if loader_slug == "forge" && (slug == "iris" || slug == "sodium") {
                continue;
            }
            if !avoid_terms.is_empty() && !locked_ids.contains(&pid) {
                let hay = format!(
                    "{} {}",
                    hit.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    hit.get("description").and_then(|v| v.as_str()).unwrap_or("")
                )
                .to_ascii_lowercase();
                if avoid_terms.iter().any(|t| hay.contains(t)) {
                    continue;
                }
            }

            let cur_cat_cnt = cat_counts.entry(norm_role.clone()).or_insert(0);
            if *cur_cat_cnt >= cap_per_cat && !locked_ids.contains(&pid) {
                continue;
            }
            if !raw_hits.contains_key(&pid) {
                let author = hit.get("author").and_then(|v| v.as_str()).unwrap_or("Unknown").to_string();
                let dl = hit.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
                raw_hits.insert(pid, (norm_role.clone(), author, dl));
                *cur_cat_cnt += 1;
            }
        }
    }

    // Ensure every locked project_id is always included in the catalog
    for lid in locked_ids {
        raw_hits
            .entry(lid.clone())
            .or_insert_with(|| ("locked".to_string(), "Unknown".to_string(), u64::MAX));
    }

    // Keep top candidates by downloads (cap catalog size proportionally to `min_mods` for speed)
    let max_catalog = (min_mods * 3).clamp(130, 560);
    let mut ranked: Vec<(String, String, String, u64)> = raw_hits
        .into_iter()
        .map(|(pid, (cat, author, dl))| (pid, cat, author, dl))
        .collect();
    ranked.sort_by(|a, b| {
        let al = locked_ids.contains(&a.0);
        let bl = locked_ids.contains(&b.0);
        bl.cmp(&al).then_with(|| b.3.cmp(&a.3))
    });
    ranked.truncate(max_catalog);

    let all_pids: Vec<String> = ranked.iter().map(|x| x.0.clone()).collect();
    check_cancelled(cancel)?;

    emit_progress(
        app,
        &format!("Fetching bulk metadata & versions for {} candidates...", all_pids.len()),
        0.26,
    );

    // Bulk project metadata fetch (`GET /v2/projects?ids=[...]`)
    let proj_map = modrinth_bulk_projects_cached(client, &all_pids).await;
    check_cancelled(cancel)?;

    // Concurrent compatible version fetch for every candidate
    let ver_sem = Arc::new(Semaphore::new(14));
    let mut ver_set: JoinSet<(String, Option<Value>)> = JoinSet::new();
    for pid in &all_pids {
        let p_sem = ver_sem.clone();
        let http = client.clone();
        let pid_c = pid.clone();
        let mc_c = mc_version.to_string();
        let ls_c = loader_slug.to_string();
        ver_set.spawn(async move {
            let Ok(_permit) = p_sem.acquire_owned().await else {
                return (pid_c, None);
            };
            let v = fetch_compatible_version_cached(&http, &pid_c, &mc_c, &ls_c).await;
            (pid_c, v)
        });
    }

    let mut ver_map: HashMap<String, Value> = HashMap::new();
    let total_vers = all_pids.len().max(1);
    let mut fetched_vers = 0usize;
    while let Some(res) = ver_set.join_next().await {
        check_cancelled(cancel)?;
        fetched_vers += 1;
        if fetched_vers % 25 == 0 || fetched_vers == total_vers {
            let ratio = 0.26 + 0.16 * (fetched_vers as f64 / total_vers as f64);
            emit_progress(
                app,
                &format!("Building candidate catalog ({fetched_vers}/{total_vers})..."),
                ratio,
            );
        }
        if let Ok((pid, Some(ver))) = res {
            ver_map.insert(pid, ver);
        }
    }

    let mut catalog: Vec<CatalogEntry> = Vec::new();
    for (pid, matched_cat, fallback_author, fallback_dl) in ranked {
        let Some(ver) = ver_map.get(&pid) else { continue };
        let Some(file) = extract_primary_file_full(ver) else { continue };
        let proj = proj_map.get(&pid);

        let slug = proj
            .and_then(|p| p.get("slug").and_then(|v| v.as_str()))
            .unwrap_or(&pid)
            .to_string();
        if is_slug_blocked(&slug, rules) && !locked_ids.contains(&pid) {
            continue;
        }
        let title = proj
            .and_then(|p| p.get("title").and_then(|v| v.as_str()))
            .unwrap_or(&slug)
            .to_string();
        let description = proj
            .and_then(|p| p.get("description").and_then(|v| v.as_str()))
            .unwrap_or("")
            .replace('\n', " ");
        let icon_url = proj
            .and_then(|p| p.get("icon_url").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let categories: Vec<String> = proj
            .and_then(|p| p.get("categories").and_then(|v| v.as_array()))
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let downloads = proj
            .and_then(|p| p.get("downloads").and_then(|v| v.as_u64()))
            .unwrap_or(fallback_dl);
        let followers = proj
            .and_then(|p| p.get("followers").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        let client_side = proj
            .and_then(|p| p.get("client_side").and_then(|v| v.as_str()))
            .unwrap_or("required")
            .to_string();
        let server_side = proj
            .and_then(|p| p.get("server_side").and_then(|v| v.as_str()))
            .unwrap_or("required")
            .to_string();
        let date_updated = proj
            .and_then(|p| p.get("updated").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let version_id = ver
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let version_number = ver
            .get("version_number")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let loaders: Vec<String> = ver
            .get("loaders")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let game_versions: Vec<String> = ver
            .get("game_versions")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let dependencies = parse_version_dependencies(ver);

        let ver_matches_loader = loaders.iter().any(|l| l.eq_ignore_ascii_case(loader_slug));
        let ver_matches_mc = game_versions.iter().any(|g| g == mc_version);
        if !ver_matches_loader || !ver_matches_mc {
            continue;
        }
        catalog.push(CatalogEntry {
            project_id: pid,
            slug,
            title,
            description,
            author: fallback_author,
            icon_url,
            categories,
            downloads,
            followers,
            client_side,
            server_side,
            date_updated,
            matched_category: matched_cat,
            version_id,
            version_number,
            loaders,
            game_versions,
            file,
            dependencies,
        });
    }

    catalog.sort_by(|a, b| {
        let al = locked_ids.contains(&a.project_id);
        let bl = locked_ids.contains(&b.project_id);
        let score_a = a.downloads.saturating_add(a.followers.saturating_mul(25));
        let score_b = b.downloads.saturating_add(b.followers.saturating_mul(25));
        bl.cmp(&al).then_with(|| score_b.cmp(&score_a))
    });

    emit_stage(
        app,
        "catalog",
        "done",
        &format!("Built verified catalog of {} compatible mods", catalog.len()),
    );
    Ok(catalog)
}

fn build_compact_catalog_for_llm(catalog: &[CatalogEntry], max_entries: usize) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(max_entries.min(catalog.len()));
    for entry in catalog.iter().take(max_entries) {
        let short_desc: String = entry.description.chars().take(78).collect();
        let cats = entry.categories.iter().take(3).cloned().collect::<Vec<_>>().join(",");
        let reqs: Vec<String> = entry
            .dependencies
            .iter()
            .filter(|d| d.dep_type == "required")
            .filter_map(|d| d.project_id.clone())
            .take(3)
            .collect();
        let incompats: Vec<String> = entry
            .dependencies
            .iter()
            .filter(|d| d.dep_type == "incompatible")
            .filter_map(|d| d.project_id.clone())
            .take(3)
            .collect();

        let mut line = format!(
            "{} | {} | [{}] | side:{} | {}",
            entry.project_id,
            entry.title,
            if cats.is_empty() { entry.matched_category.as_str() } else { cats.as_str() },
            entry.side_label(),
            short_desc
        );
        if !reqs.is_empty() {
            line.push_str(&format!(" | req:{}", reqs.join(",")));
        }
        if !incompats.is_empty() {
            line.push_str(&format!(" | incompat:{}", incompats.join(",")));
        }
        lines.push(line);
    }
    lines.join("\n")
}

// ----------------------------------------------------------------------
// Agent 2 — Modpack Architect (Catalog-Only Selection + Retry on Unknown IDs)
// ----------------------------------------------------------------------

async fn run_architect_agent(
    client: &Client,
    config: &LauncherConfig,
    brief: &ModpackBrief,
    catalog: &[CatalogEntry],
    min_mods: usize,
    rules: &ConflictRulesConfig,
    locked_ids: &HashSet<String>,
    excluded_ids: &HashSet<String>,
    mc_version: &str,
    loader: &str,
    app: Option<&AppHandle>,
) -> (Vec<AiModCandidate>, Vec<String>, String) {
    emit_stage(app, "architect", "running", "Agent 2: Selecting balanced mods from catalog...");
    emit_progress(app, "Agent 2 (Modpack Architect): Selecting mods from catalog...", 0.48);

    let catalog_map: HashMap<&str, &CatalogEntry> = catalog
        .iter()
        .map(|e| (e.project_id.as_str(), e))
        .collect();

    let compact_limit = if min_mods >= 100 { 160 } else { 125 };
    let compact_catalog = build_compact_catalog_for_llm(catalog, compact_limit);
    let brief_json = serde_json::to_string_pretty(brief).unwrap_or_default();
    let target_ask = min_mods.min(compact_limit.saturating_sub(10)).max(15);

    let system_prompt = format!(
        r#"You are Agent 2 (Modpack Architect) for flyLauncher.
Target: Minecraft {mc_version} ({loader}), performance_target: {}, minimum CONTENT mods required: {min_mods}.
You MUST select mods ONLY from the provided candidate catalog using their exact `project_id` (first column before `|`).
NEVER invent project_ids or mod names that are not in the catalog.

RULES:
- Select at least {target_ask} content mods balanced across the brief's `mod_categories`.
- At most ONE mod per exclusive role (1 recipe viewer, 1 minimap, 1 renderer optimization, 1 shader loader, 1 HUD tooltip, 1 gravestone, 1 backpack, 1 combat overhaul).
- Never pick two mods where either lists the other under `incompat:`.
- Respect `performance_target` (light = leaner mods, balanced = moderate, heavy = full content).
- All text in English.

Respond ONLY with strict JSON:
{{
  "selected": [
    {{ "project_id": "EXACT_ID_FROM_CATALOG", "role": "category_or_role", "reason": "1-sentence English reason" }}
  ],
  "warnings": ["optional short warnings"]
}}"#,
        brief.performance_target
    );

    let user_msg = format!(
        "MODPACK BRIEF:\n{brief_json}\n\nCANDIDATE CATALOG (format: project_id | title | [categories] | side | description):\n{compact_catalog}"
    );

    let mut chosen_raw: Vec<RawArchitectSelection> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut engine_label = "Catalog Architect".to_string();

    if let Ok((out1, eng1)) = call_configured_llm_strict::<RawArchitectOutput>(
        client,
        config,
        "architect",
        &system_prompt,
        &user_msg,
        0.55,
        16,
    )
    .await
    {
        engine_label = eng1;
        let invalid_ids: Vec<String> = out1
            .selected
            .iter()
            .map(|s| s.project_id.trim().to_string())
            .filter(|id| !id.is_empty() && !catalog_map.contains_key(id.as_str()))
            .collect();

        if invalid_ids.is_empty() && !out1.selected.is_empty() {
            chosen_raw = out1.selected;
            warnings = out1.warnings;
        } else {
            // Reject and retry ONCE with the exact error
            let retry_msg = format!(
                "{user_msg}\n\nPREVIOUS ATTEMPT REJECTED: You returned invalid/unknown project_ids not in the catalog: [{}]. Return ONLY valid project_ids copied verbatim from the catalog above.",
                invalid_ids.iter().take(15).cloned().collect::<Vec<_>>().join(", ")
            );
            if let Ok((out2, eng2)) = call_configured_llm_strict::<RawArchitectOutput>(
                client,
                config,
                "architect",
                &system_prompt,
                &retry_msg,
                0.35,
                14,
            )
            .await
            {
                engine_label = eng2;
                chosen_raw = out2
                    .selected
                    .into_iter()
                    .filter(|s| catalog_map.contains_key(s.project_id.trim()))
                    .collect();
                warnings = out2.warnings;
            } else {
                // Keep valid entries from first attempt if retry errored
                chosen_raw = out1
                    .selected
                    .into_iter()
                    .filter(|s| catalog_map.contains_key(s.project_id.trim()))
                    .collect();
                warnings = out1.warnings;
            }
        }
    }

    // Materialize verified selections (enforcing locked_ids, excluded_ids, and one-of groups)
    let mut selected_mods: Vec<AiModCandidate> = Vec::new();
    let mut seen_pids: HashSet<String> = HashSet::new();
    let mut used_one_of: HashSet<String> = HashSet::new();

    // 1. Always add locked mods first
    for lid in locked_ids {
        if let Some(entry) = catalog_map.get(lid.as_str()) {
            if seen_pids.insert(entry.project_id.clone()) {
                if let Some(g) = find_one_of_group(&entry.slug, rules) {
                    used_one_of.insert(g.id.clone());
                }
                selected_mods.push(entry.to_candidate(&entry.matched_category, "Locked by user", false, true));
            }
        }
    }

    // 2. Add Agent 2's valid catalog selections
    for sel in chosen_raw {
        let pid = sel.project_id.trim();
        if excluded_ids.contains(pid) || seen_pids.contains(pid) {
            continue;
        }
        let Some(entry) = catalog_map.get(pid) else {
            continue;
        };
        if let Some(g) = find_one_of_group(&entry.slug, rules) {
            if !used_one_of.insert(g.id.clone()) {
                continue;
            }
        }
        let role = if sel.role.trim().is_empty() {
            entry.matched_category.clone()
        } else {
            sel.role.trim().to_string()
        };
        let reason = if sel.reason.trim().is_empty() {
            format!("Selected for {role}")
        } else {
            sel.reason.trim().to_string()
        };
        seen_pids.insert(entry.project_id.clone());
        selected_mods.push(entry.to_candidate(&role, &reason, false, false));
    }

    // 3. Ensure at least `min_mods` CONTENT mods strictly from the verified catalog
    if selected_mods.len() < min_mods {
        // First pass: satisfy brief category minimums
        for bc in &brief.mod_categories {
            let mut cur_for_cat = selected_mods
                .iter()
                .filter(|m| m.role.eq_ignore_ascii_case(&bc.category))
                .count();
            for entry in catalog {
                if selected_mods.len() >= min_mods && cur_for_cat >= bc.min as usize {
                    break;
                }
                if cur_for_cat >= bc.max as usize {
                    break;
                }
                if !entry.matched_category.eq_ignore_ascii_case(&bc.category) {
                    continue;
                }
                if excluded_ids.contains(&entry.project_id) || seen_pids.contains(&entry.project_id) {
                    continue;
                }
                if let Some(g) = find_one_of_group(&entry.slug, rules) {
                    if !used_one_of.insert(g.id.clone()) {
                        continue;
                    }
                }
                seen_pids.insert(entry.project_id.clone());
                selected_mods.push(entry.to_candidate(
                    &bc.category,
                    &format!("Verified catalog match for {}", bc.category),
                    false,
                    false,
                ));
                cur_for_cat += 1;
            }
        }

        // Second pass: fill remaining content slots from highest-popularity verified catalog entries
        for entry in catalog {
            if selected_mods.len() >= min_mods {
                break;
            }
            if excluded_ids.contains(&entry.project_id) || seen_pids.contains(&entry.project_id) {
                continue;
            }
            if let Some(g) = find_one_of_group(&entry.slug, rules) {
                if !used_one_of.insert(g.id.clone()) {
                    continue;
                }
            }
            seen_pids.insert(entry.project_id.clone());
            selected_mods.push(entry.to_candidate(
                &entry.matched_category,
                &format!("Top verified {} mod from catalog", entry.matched_category),
                false,
                false,
            ));
        }
    }

    emit_stage(
        app,
        "architect",
        "done",
        &format!("Selected {} content mods from catalog", selected_mods.len()),
    );
    (selected_mods, warnings, engine_label)
}

// ----------------------------------------------------------------------
// Deterministic Validators V1 - V5 (Code Verifies Everything)
// ----------------------------------------------------------------------

// ----------------------------------------------------------------------
// Maven & Fabric Version Ordering, Range Parser, Loader Solver & V6 Checker
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum VerAtom {
    Num(u64),
    Qual(u8, String), // (rank, lowercase_text)
}

fn maven_qualifier_rank(raw: &str) -> (u8, String) {
    let low = raw.trim().to_ascii_lowercase();
    match low.as_str() {
        "a" | "alpha" => (1, "alpha".to_string()),
        "b" | "beta" => (2, "beta".to_string()),
        "m" | "milestone" => (3, "milestone".to_string()),
        "rc" | "cr" => (4, "rc".to_string()),
        "snapshot" => (4, "snapshot".to_string()),
        "" | "ga" | "final" | "release" => (5, String::new()),
        "sp" => (6, "sp".to_string()),
        _ => (7, low),
    }
}

fn tokenize_maven_version(raw: &str) -> Vec<VerAtom> {
    // Strip build metadata after `+` if present (SemVer `+build`), keep main + pre-release
    let clean = raw.trim().split('+').next().unwrap_or(raw.trim()).trim();
    let mut atoms: Vec<VerAtom> = Vec::new();
    let chars: Vec<char> = clean.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '.' | '-' | '_' | ' ') {
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let num = clean[start..i].parse::<u64>().unwrap_or(0);
            atoms.push(VerAtom::Num(num));
        } else if ch.is_ascii_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &clean[start..i];
            let (rank, norm) = maven_qualifier_rank(word);
            // Release-equivalent words (`final`, `ga`, `release`) normalize to empty/release
            if rank != 5 {
                atoms.push(VerAtom::Qual(rank, norm));
            }
        } else {
            i += 1;
        }
    }

    // Normalize trailing zero numbers so `6.4` == `6.4.0` and `1.21` == `1.21.0`
    while matches!(atoms.last(), Some(VerAtom::Num(0))) && atoms.len() > 1 {
        atoms.pop();
    }
    atoms
}

/// Apache Maven `ComparableVersion` ordering used by Forge, NeoForge & Fabric SemVer:
/// `19.0.19-beta < 19.0.22-beta < 19.0.22 < 20.0.0`, `6.3.1 < 6.4 == 6.4.0 < 6.6.0`,
/// `21.0.167 < 21.1.205 < 21.1.228`, `0.10.55 < 1.5.36`.
pub fn compare_maven_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ta = tokenize_maven_version(a);
    let tb = tokenize_maven_version(b);
    let max_len = ta.len().max(tb.len());

    for idx in 0..max_len {
        let ord = match (ta.get(idx), tb.get(idx)) {
            (Some(VerAtom::Num(x)), Some(VerAtom::Num(y))) => x.cmp(y),
            (Some(VerAtom::Qual(rx, sx)), Some(VerAtom::Qual(ry, sy))) => {
                rx.cmp(ry).then_with(|| sx.cmp(sy))
            }
            // Release number > pre-release qualifier (e.g. `1.0.1` > `1.0-beta`),
            // and qualifier < number when comparing at same slot (`1.0-beta` vs `1.0.0` handled below)
            (Some(VerAtom::Num(x)), Some(VerAtom::Qual(ry, _))) => {
                if *x == 0 && *ry < 5 {
                    Ordering::Greater
                } else if *x == 0 && *ry > 5 {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(VerAtom::Qual(rx, _)), Some(VerAtom::Num(y))) => {
                if *y == 0 && *rx < 5 {
                    Ordering::Less
                } else if *y == 0 && *rx > 5 {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(VerAtom::Num(x)), None) => {
                if *x == 0 {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            (None, Some(VerAtom::Num(y))) => {
                if *y == 0 {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            // Pre-release qualifier (`alpha`/`beta`/`rc`/`snapshot`, rank < 5) < release (None);
            // post-release qualifier (`sp` / unknown, rank > 5) > release (None).
            (Some(VerAtom::Qual(rx, _)), None) => rx.cmp(&5),
            (None, Some(VerAtom::Qual(ry, _))) => 5u8.cmp(ry),
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn split_maven_union_intervals(range: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;

    for ch in range.chars() {
        match ch {
            '[' | '(' => {
                depth += 1;
                cur.push(ch);
            }
            ']' | ')' => {
                depth = (depth - 1).max(0);
                cur.push(ch);
            }
            ',' if depth == 0 => {
                let t = cur.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

/// Evaluate Apache Maven version ranges used by Forge & NeoForge:
/// `[a,b)`, `(a,b]`, `[a,b]`, `(a,b)`, `[x]`, `[x,)`, `(,x]`, `(,x)`, unions `(,1.0],[1.2,)`.
pub fn version_matches_maven_range(version: &str, raw_range: &str) -> bool {
    use std::cmp::Ordering;
    let range = raw_range.trim();
    if range.is_empty() || range == "*" || range.contains("${") {
        return true;
    }
    let ver = version.trim();
    if ver.is_empty() || ver.contains("${") {
        return true;
    }

    let intervals = split_maven_union_intervals(range);
    if intervals.is_empty() {
        return true;
    }

    for part in intervals {
        let p = part.trim();
        if p.is_empty() || p == "*" {
            return true;
        }
        if (p.starts_with('[') || p.starts_with('('))
            && (p.ends_with(']') || p.ends_with(')'))
            && p.len() >= 3
        {
            let inc_low = p.starts_with('[');
            let inc_high = p.ends_with(']');
            let inner = &p[1..p.len() - 1];
            if let Some((lo_s, hi_s)) = inner.split_once(',') {
                let lo_ok = {
                    let lo = lo_s.trim();
                    if lo.is_empty() {
                        true
                    } else {
                        match compare_maven_versions(ver, lo) {
                            Ordering::Greater => true,
                            Ordering::Equal => inc_low,
                            Ordering::Less => false,
                        }
                    }
                };
                let hi_ok = {
                    let hi = hi_s.trim();
                    if hi.is_empty() {
                        true
                    } else {
                        match compare_maven_versions(ver, hi) {
                            Ordering::Less => true,
                            Ordering::Equal => inc_high,
                            Ordering::Greater => false,
                        }
                    }
                };
                if lo_ok && hi_ok {
                    return true;
                }
            } else {
                // Exact bracketed version `[1.21.1]`
                if compare_maven_versions(ver, inner.trim()) == Ordering::Equal {
                    return true;
                }
            }
        } else {
            // Bare version in Maven is a soft minimum requirement (`>= x`)
            if compare_maven_versions(ver, p) != Ordering::Less {
                return true;
            }
        }
    }

    false
}

fn extract_numeric_prefix(raw: &str) -> Vec<u64> {
    let main = raw.trim().split(['-', '+']).next().unwrap_or("");
    main.split('.')
        .filter_map(|seg| {
            let s = seg.trim();
            if s.eq_ignore_ascii_case("x") || s == "*" {
                None
            } else {
                s.parse::<u64>().ok()
            }
        })
        .collect()
}

fn fabric_wildcard_matches(version: &str, pattern: &str) -> bool {
    let p_segs: Vec<&str> = pattern.trim().split('.').collect();
    let v_nums = extract_numeric_prefix(version);
    for (idx, seg) in p_segs.iter().enumerate() {
        let s = seg.trim();
        if s == "*" || s.eq_ignore_ascii_case("x") {
            return true;
        }
        let Ok(want) = s.parse::<u64>() else {
            return false;
        };
        let got = v_nums.get(idx).copied().unwrap_or(0);
        if got != want {
            return false;
        }
    }
    true
}

/// Evaluate Fabric / Quilt SemVer predicates:
/// `>=`, `<=`, `<`, `>`, `=`, `~`, `^`, `x`/`*` wildcards, space-separated AND, `||`-separated OR.
pub fn version_matches_fabric_range(version: &str, raw_range: &str) -> bool {
    use std::cmp::Ordering;
    let range = raw_range.trim();
    if range.is_empty() || range == "*" || range.contains("${") {
        return true;
    }
    let ver = version.trim();
    if ver.is_empty() || ver.contains("${") {
        return true;
    }

    for or_clause in range.split("||") {
        let tokens: Vec<&str> = or_clause.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let mut clause_ok = true;
        for raw_tok in tokens {
            let t = raw_tok.trim();
            if t.is_empty() || t == "*" {
                continue;
            }
            let ok = if let Some(rest) = t.strip_prefix(">=") {
                compare_maven_versions(ver, rest.trim()) != Ordering::Less
            } else if let Some(rest) = t.strip_prefix("<=") {
                compare_maven_versions(ver, rest.trim()) != Ordering::Greater
            } else if let Some(rest) = t.strip_prefix('>') {
                compare_maven_versions(ver, rest.trim()) == Ordering::Greater
            } else if let Some(rest) = t.strip_prefix('<') {
                compare_maven_versions(ver, rest.trim()) == Ordering::Less
            } else if let Some(rest) = t.strip_prefix('=') {
                compare_maven_versions(ver, rest.trim()) == Ordering::Equal
            } else if let Some(rest) = t.strip_prefix('~') {
                // Fabric tilde range: `~1.21` -> `>=1.21.0 <1.22.0`; `~1.21.1` -> `>=1.21.1 <1.22.0`; `~1` -> `>=1.0.0 <2.0.0`
                let base = rest.trim();
                let nums = extract_numeric_prefix(base);
                let upper = if nums.len() >= 2 {
                    format!("{}.{}.0", nums[0], nums[1] + 1)
                } else if nums.len() == 1 {
                    format!("{}.0.0", nums[0] + 1)
                } else {
                    String::new()
                };
                compare_maven_versions(ver, base) != Ordering::Less
                    && (upper.is_empty() || compare_maven_versions(ver, &upper) == Ordering::Less)
            } else if let Some(rest) = t.strip_prefix('^') {
                // Fabric caret range: `^1.21.1` -> `>=1.21.1 <2.0.0`; `^0.15.0` -> `>=0.15.0 <0.16.0`
                let base = rest.trim();
                let nums = extract_numeric_prefix(base);
                let upper = if nums.len() >= 2 && nums[0] == 0 {
                    format!("0.{}.0", nums[1] + 1)
                } else if !nums.is_empty() {
                    format!("{}.0.0", nums[0] + 1)
                } else {
                    String::new()
                };
                compare_maven_versions(ver, base) != Ordering::Less
                    && (upper.is_empty() || compare_maven_versions(ver, &upper) == Ordering::Less)
            } else if t.contains('*') || t.ends_with(".x") || t.ends_with(".X") {
                fabric_wildcard_matches(ver, t)
            } else {
                compare_maven_versions(ver, t) == Ordering::Equal
            };

            if !ok {
                clause_ok = false;
                break;
            }
        }
        if clause_ok {
            return true;
        }
    }

    false
}

/// Auto-dispatching version-range evaluator for both Maven (Forge/NeoForge) and Fabric/Quilt ranges.
pub fn version_matches_range(version: &str, raw_range: &str, is_fabric_family: bool) -> bool {
    let r = raw_range.trim();
    if r.is_empty() || r == "*" || r.contains("${") {
        return true;
    }
    if r.starts_with('[') || r.starts_with('(') {
        return version_matches_maven_range(version, r);
    }
    if is_fabric_family
        || r.contains("||")
        || r.starts_with(">=")
        || r.starts_with("<=")
        || r.starts_with('>')
        || r.starts_with('<')
        || r.starts_with('~')
        || r.starts_with('^')
        || r.starts_with('=')
        || r.contains(".x")
        || r.contains(".*")
    {
        return version_matches_fabric_range(version, r);
    }
    version_matches_maven_range(version, r)
}

fn mc_version_matches_range(mc_version: &str, raw_range: &str) -> bool {
    version_matches_range(mc_version, raw_range, false)
}

fn java_major_for_mc(mc_version: &str) -> u32 {
    let t = parse_mc_tuple(mc_version);
    if t.0 >= 26 || t >= (1, 20, 5) || t == (0, 0, 0) {
        21
    } else if t >= (1, 18, 0) {
        17
    } else if t >= (1, 17, 0) {
        16
    } else {
        8
    }
}

fn extract_version_from_filename(filename: &str) -> String {
    let stem = filename
        .trim()
        .strip_suffix(".jar")
        .or_else(|| filename.trim().strip_suffix(".JAR"))
        .unwrap_or(filename.trim());
    // Common pattern: `modname-1.21.1-6.3.1.jar` or `modname-neoforge-19.0.19-beta.jar`
    let parts: Vec<&str> = stem.split(['-', '_']).collect();
    for idx in (0..parts.len()).rev() {
        let p = parts[idx].trim_start_matches('v');
        if p.chars().next().is_some_and(|c| c.is_ascii_digit()) && p.contains('.') {
            // Skip plain MC version like 1.21.1 if another version segment exists after/before
            if idx + 1 < parts.len() {
                let next_low = parts[idx + 1].to_ascii_lowercase();
                if matches!(next_low.as_str(), "beta" | "alpha" | "rc" | "pre" | "snapshot")
                    || next_low.starts_with("beta")
                    || next_low.starts_with("alpha")
                    || next_low.starts_with("rc")
                {
                    return format!("{p}-{}", parts[idx + 1]);
                }
            }
            return p.to_string();
        }
    }
    String::new()
}

fn loader_pseudo_mod_ids(loader_slug: &str) -> &'static [&'static str] {
    match loader_slug {
        "neoforge" => &["neoforge"],
        "forge" => &["forge"],
        "fabric" => &["fabricloader", "fabric-loader"],
        "quilt" => &["quilt_loader", "fabricloader", "fabric-loader"],
        _ => &["forge"],
    }
}

#[derive(Debug, Clone)]
struct V6ModEntry {
    project_id: String,
    title: String,
    slug: String,
    side: String, // "both" | "client" | "server"
    is_library: bool,
    locked: bool,
    role: String,
    own_ids: HashSet<String>,
    provided_ids: HashSet<String>,
    mod_versions: HashMap<String, String>,
    constraints: Vec<JarDepConstraint>,
}

/// Deterministic Check V6: Reproduce the mod loader's own dependency & version-range validation
/// without launching Minecraft (`minecraft`, `neoforge`/`forge`/`fabricloader`/`quilt_loader`,
/// `java`, required deps, optional versioned deps, and `incompatible`/`breaks`).
fn evaluate_v6_constraints(
    entries: &[V6ModEntry],
    mc_version: &str,
    loader_slug: &str,
    loader_version: &str,
    java_major: u32,
    check_side: &str, // "CLIENT" | "SERVER"
) -> Vec<ConstraintFailure> {
    let is_fabric_family = matches!(loader_slug, "fabric" | "quilt");

    // 1. Build `modid -> version` map (pseudo mods + all real/nested mods)
    let mut version_map: HashMap<String, String> = HashMap::new();
    version_map.insert("minecraft".to_string(), mc_version.to_string());
    version_map.insert("java".to_string(), java_major.to_string());
    if !loader_version.trim().is_empty() {
        for &lid in loader_pseudo_mod_ids(loader_slug) {
            version_map.insert(lid.to_string(), loader_version.trim().to_string());
        }
    }

    for e in entries {
        if check_side == "SERVER" && e.side.eq_ignore_ascii_case("client") {
            continue;
        }
        if check_side == "CLIENT" && e.side.eq_ignore_ascii_case("server") {
            continue;
        }
        for (mid, ver) in &e.mod_versions {
            if !mid.is_empty() {
                version_map
                    .entry(mid.to_ascii_lowercase())
                    .or_insert_with(|| ver.clone());
            }
        }
        for pid in &e.provided_ids {
            version_map
                .entry(pid.to_ascii_lowercase())
                .or_insert_with(|| {
                    e.mod_versions
                        .values()
                        .next()
                        .cloned()
                        .unwrap_or_default()
                });
        }
    }

    let mut failures: Vec<ConstraintFailure> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for e in entries {
        if check_side == "SERVER" && e.side.eq_ignore_ascii_case("client") {
            continue;
        }
        if check_side == "CLIENT" && e.side.eq_ignore_ascii_case("server") {
            continue;
        }
        let owner_mod_id = e
            .own_ids
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| e.slug.clone());

        for c in &e.constraints {
            // Skip constraints that don't apply to `check_side`
            let c_side = c.side.trim().to_ascii_uppercase();
            if check_side == "CLIENT" && c_side == "SERVER" {
                continue;
            }
            if check_side == "SERVER" && c_side == "CLIENT" {
                continue;
            }

            let dep_id = c.mod_id.trim().to_ascii_lowercase();
            if dep_id.is_empty() || e.own_ids.contains(&dep_id) {
                continue;
            }
            // Ignore loader-internal pseudo-mods that don't have concrete version numbers
            if matches!(dep_id.as_str(), "fml" | "mixinextras") {
                continue;
            }
            let is_loader_dep = loader_pseudo_mod_ids(loader_slug).contains(&dep_id.as_str())
                || dep_id == "minecraft"
                || dep_id == "java";
            // Ignore foreign-loader pseudo deps (e.g. a Forge jar declaring `forge` when running on NeoForge only if Forge isn't active)
            if matches!(dep_id.as_str(), "forge" | "neoforge" | "fabricloader" | "fabric-loader" | "quilt_loader")
                && !is_loader_dep
            {
                continue;
            }

            let range = c.version_range.trim();
            match c.kind {
                JarDepKind::Required => {
                    let Some(actual) = version_map.get(&dep_id) else {
                        let dedup = format!("miss:{}:{}:{}", e.project_id, owner_mod_id, dep_id);
                        if seen_keys.insert(dedup) {
                            failures.push(ConstraintFailure {
                                mod_id: owner_mod_id.clone(),
                                mod_title: e.title.clone(),
                                project_id: e.project_id.clone(),
                                dependency: dep_id.clone(),
                                required_range: if range.is_empty() { "*".to_string() } else { range.to_string() },
                                actual_version: "missing".to_string(),
                                kind: "missing".to_string(),
                                suggested_fix: format!("Install {dep_id} or remove {}", e.title),
                                action_taken: "failed".to_string(),
                            });
                        }
                        continue;
                    };

                    if !range.is_empty()
                        && range != "*"
                        && !actual.is_empty()
                        && !version_matches_range(actual, range, is_fabric_family)
                    {
                        let kind = if is_loader_dep {
                            "loader_mismatch"
                        } else {
                            "version_mismatch"
                        };
                        let dedup = format!("ver:{}:{}:{}:{}", e.project_id, owner_mod_id, dep_id, range);
                        if seen_keys.insert(dedup) {
                            let fix = if is_loader_dep {
                                format!(
                                    "Upgrade {dep_id} to satisfy {range} (or drop {})",
                                    e.title
                                )
                            } else {
                                format!(
                                    "Change {dep_id} from {actual} to satisfy {range} (or drop {})",
                                    e.title
                                )
                            };
                            failures.push(ConstraintFailure {
                                mod_id: owner_mod_id.clone(),
                                mod_title: e.title.clone(),
                                project_id: e.project_id.clone(),
                                dependency: dep_id.clone(),
                                required_range: range.to_string(),
                                actual_version: actual.clone(),
                                kind: kind.to_string(),
                                suggested_fix: fix,
                                action_taken: "failed".to_string(),
                            });
                        }
                    }
                }
                JarDepKind::Optional => {
                    // Forge/NeoForge enforces `versionRange` on optional deps when the target mod IS installed!
                    if !is_loader_dep && !range.is_empty() && range != "*" {
                        if let Some(actual) = version_map.get(&dep_id) {
                            if !actual.is_empty()
                                && !version_matches_range(actual, range, is_fabric_family)
                            {
                                let dedup = format!("opt:{}:{}:{}:{}", e.project_id, owner_mod_id, dep_id, range);
                                if seen_keys.insert(dedup) {
                                    failures.push(ConstraintFailure {
                                        mod_id: owner_mod_id.clone(),
                                        mod_title: e.title.clone(),
                                        project_id: e.project_id.clone(),
                                        dependency: dep_id.clone(),
                                        required_range: range.to_string(),
                                        actual_version: actual.clone(),
                                        kind: "version_mismatch".to_string(),
                                        suggested_fix: format!(
                                            "{} only supports {dep_id} {range} (currently {actual}); update {dep_id} or drop {}",
                                            e.title, e.title
                                        ),
                                        action_taken: "failed".to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
                JarDepKind::Incompatible => {
                    if let Some(actual) = version_map.get(&dep_id) {
                        let clashes = range.is_empty()
                            || range == "*"
                            || (!actual.is_empty()
                                && version_matches_range(actual, range, is_fabric_family));
                        if clashes {
                            let dedup = format!("inc:{}:{}:{}", e.project_id, owner_mod_id, dep_id);
                            if seen_keys.insert(dedup) {
                                failures.push(ConstraintFailure {
                                    mod_id: owner_mod_id.clone(),
                                    mod_title: e.title.clone(),
                                    project_id: e.project_id.clone(),
                                    dependency: dep_id.clone(),
                                    required_range: if range.is_empty() {
                                        "incompatible".to_string()
                                    } else {
                                        format!("incompatible {range}")
                                    },
                                    actual_version: actual.clone(),
                                    kind: "incompatible".to_string(),
                                    suggested_fix: format!(
                                        "Drop {} or {dep_id} (incompatible)",
                                        e.title
                                    ),
                                    action_taken: "failed".to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    failures
}

/// Compute the NEWEST loader version from `available_versions` that satisfies every mod's
/// loader constraint. If no single loader build satisfies all mods, pick the newest build
/// satisfying the maximum number of mods and return the `project_id`s that still fail.
fn solve_loader_version(
    available_versions: &[String],
    loader_slug: &str,
    entries: &[V6ModEntry],
) -> (String, Vec<String>) {
    if available_versions.is_empty() {
        return (String::new(), Vec::new());
    }
    let is_fabric = matches!(loader_slug, "fabric" | "quilt");
    let loader_ids = loader_pseudo_mod_ids(loader_slug);

    // Sort newest -> oldest using Maven version ordering
    let mut sorted_vers: Vec<String> = available_versions.to_vec();
    sorted_vers.sort_by(|a, b| compare_maven_versions(b, a));
    sorted_vers.dedup();

    // Collect (project_id, locked_or_lib, range) for every loader constraint
    let mut loader_reqs: Vec<(String, bool, String)> = Vec::new();
    for e in entries {
        for c in &e.constraints {
            if c.kind == JarDepKind::Required
                && loader_ids.contains(&c.mod_id.as_str())
                && !c.version_range.trim().is_empty()
                && c.version_range.trim() != "*"
            {
                loader_reqs.push((
                    e.project_id.clone(),
                    e.locked || e.is_library,
                    c.version_range.trim().to_string(),
                ));
            }
        }
    }

    if loader_reqs.is_empty() {
        return (sorted_vers[0].clone(), Vec::new());
    }

    // 1. Try newest version first that satisfies ALL constraints
    for cand in &sorted_vers {
        if loader_reqs
            .iter()
            .all(|(_, _, rng)| version_matches_range(cand, rng, is_fabric))
        {
            return (cand.clone(), Vec::new());
        }
    }

    // 2. Otherwise pick the newest version satisfying the highest weighted score
    //    (locked/library mods weighted 10x), and report failing project_ids.
    let mut best_ver = sorted_vers[0].clone();
    let mut best_score: i64 = -1;
    let mut best_failing: Vec<String> = Vec::new();

    for cand in &sorted_vers {
        let mut score: i64 = 0;
        let mut failing: Vec<String> = Vec::new();
        for (pid, important, rng) in &loader_reqs {
            if version_matches_range(cand, rng, is_fabric) {
                score += if *important { 10 } else { 1 };
            } else if !failing.contains(pid) {
                failing.push(pid.clone());
            }
        }
        if score > best_score {
            best_score = score;
            best_ver = cand.clone();
            best_failing = failing;
        }
    }

    (best_ver, best_failing)
}

fn mod_drop_priority(m: &AiModCandidate, dependent_count: usize) -> i32 {
    if m.locked {
        return 10_000;
    }
    let role_weight = match m.role.trim().to_ascii_lowercase().as_str() {
        "optimization" | "recipe_viewer" | "library" => 90,
        "technology" | "magic" | "adventure" => 70,
        "worldgen" | "mobs" | "equipment" => 55,
        "storage" | "transportation" | "utility" => 40,
        "map_qol" | "food" | "decoration" => 25,
        _ => 35,
    };
    role_weight + (dependent_count as i32) * 30
}

/// Run Deterministic Validators V1, V2, V3, V4, V5 on the Architect's selected content mods.
/// Returns `(verified_content_mods, auto_libraries, ValidationReport)`.
async fn run_deterministic_validators(
    client: &Client,
    mut content_mods: Vec<AiModCandidate>,
    catalog: &[CatalogEntry],
    rules: &ConflictRulesConfig,
    mc_version: &str,
    loader: &str,
    min_mods: usize,
    excluded_ids: &HashSet<String>,
    shared_jar_cache: Option<&Path>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(Vec<AiModCandidate>, Vec<AiModCandidate>, ValidationReport), String> {
    let loader_slug = modrinth_loader_slug(loader);
    let catalog_map: HashMap<String, &CatalogEntry> = catalog
        .iter()
        .map(|e| (e.project_id.clone(), e))
        .collect();

    let mut actions: Vec<ValidationAction> = Vec::new();
    let mut checks: Vec<ValidatorCheckResult> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut removed_pids: HashSet<String> = excluded_ids.clone();

    // Helper: pick a clean replacement from the catalog in the same role
    let pick_replacement = |role: &str,
                            cur_mods: &[AiModCandidate],
                            removed: &HashSet<String>|
     -> Option<AiModCandidate> {
        let cur_pids: HashSet<&str> = cur_mods.iter().map(|m| m.project_id.as_str()).collect();
        let used_groups: HashSet<&str> = cur_mods
            .iter()
            .filter_map(|m| find_one_of_group(&m.slug, rules).map(|g| g.id.as_str()))
            .collect();
        for entry in catalog {
            if cur_pids.contains(entry.project_id.as_str()) || removed.contains(&entry.project_id) {
                continue;
            }
            if !role.is_empty() && !entry.matched_category.eq_ignore_ascii_case(role) {
                continue;
            }
            if is_slug_blocked(&entry.slug, rules) {
                continue;
            }
            if let Some(g) = find_one_of_group(&entry.slug, rules) {
                if used_groups.contains(g.id.as_str()) {
                    continue;
                }
            }
            let pair_clash = cur_mods
                .iter()
                .any(|m| find_bad_pair_reason(&m.slug, &entry.slug, rules).is_some());
            if pair_clash {
                continue;
            }
            return Some(entry.to_candidate(
                role,
                &format!("Replacement for removed conflicting {role} mod"),
                false,
                false,
            ));
        }
        None
    };

    // ==================== V4: Editable `conflict_rules.json` ====================
    emit_stage(app, "validate", "running", "V4: Checking editable conflict_rules.json...");
    emit_progress(app, "Validating conflict rules (V4) & Modrinth incompatibilities (V2)...", 0.56);
    check_cancelled(cancel)?;

    let mut v4_details: Vec<String> = Vec::new();
    let mut v4_kept: Vec<AiModCandidate> = Vec::new();
    let mut used_groups: HashMap<String, String> = HashMap::new();

    for m in content_mods {
        if !m.locked && is_slug_blocked(&m.slug, rules) {
            let reason = "Blocked by conflict_rules.json (known crash/incompatibility)".to_string();
            v4_details.push(format!("Removed {}: {reason}", m.title));
            actions.push(ValidationAction {
                stage: "V4".to_string(),
                op: "removed".to_string(),
                mod_title: m.title.clone(),
                project_id: m.project_id.clone(),
                reason,
            });
            removed_pids.insert(m.project_id);
            continue;
        }
        if let Some(group) = find_one_of_group(&m.slug, rules) {
            if let Some(existing_title) = used_groups.get(&group.id) {
                if !m.locked {
                    let reason = format!("One-of group '{}' already filled by {existing_title}", group.name);
                    v4_details.push(format!("Removed {}: {reason}", m.title));
                    actions.push(ValidationAction {
                        stage: "V4".to_string(),
                        op: "removed".to_string(),
                        mod_title: m.title.clone(),
                        project_id: m.project_id.clone(),
                        reason,
                    });
                    removed_pids.insert(m.project_id);
                    continue;
                }
            } else {
                used_groups.insert(group.id.clone(), m.title.clone());
            }
        }
        let mut pair_err: Option<String> = None;
        for prev in &v4_kept {
            if let Some(reason) = find_bad_pair_reason_versioned(
                &prev.slug,
                &prev.mod_version,
                &m.slug,
                &m.mod_version,
                mc_version,
                loader_slug,
                rules,
            ) {
                pair_err = Some(format!("Bad pair with {}: {reason}", prev.title));
                break;
            }
        }
        if let Some(reason) = pair_err {
            if !m.locked {
                v4_details.push(format!("Removed {}: {reason}", m.title));
                actions.push(ValidationAction {
                    stage: "V4".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title.clone(),
                    project_id: m.project_id.clone(),
                    reason,
                });
                removed_pids.insert(m.project_id);
                continue;
            }
        }
        v4_kept.push(m);
    }
    content_mods = v4_kept;

    checks.push(ValidatorCheckResult {
        code: "V4".to_string(),
        name: "Conflict Rules (conflict_rules.json)".to_string(),
        passed: true,
        status: "pass".to_string(),
        summary: if v4_details.is_empty() {
            "No one-of group or bad-pair conflicts found.".to_string()
        } else {
            format!("Resolved {} conflict rule violation(s).", v4_details.len())
        },
        details: v4_details,
    });

    // ==================== V2: Bidirectional Modrinth Incompatibilities ====================
    check_cancelled(cancel)?;
    let mut v2_details: Vec<String> = Vec::new();
    let mut incompat_edges: Vec<(String, String)> = Vec::new();
    for m in &content_mods {
        if let Some(entry) = catalog_map.get(&m.project_id) {
            for dep in &entry.dependencies {
                if dep.dep_type == "incompatible" {
                    if let Some(ref bad_pid) = dep.project_id {
                        incompat_edges.push((m.project_id.clone(), bad_pid.clone()));
                    }
                }
            }
        }
    }

    let mut drop_set_v2: HashSet<String> = HashSet::new();
    let mut replace_roles_v2: Vec<String> = Vec::new();
    for (a, b) in &incompat_edges {
        if drop_set_v2.contains(a) || drop_set_v2.contains(b) {
            continue;
        }
        let pos_a = content_mods.iter().position(|m| &m.project_id == a);
        let pos_b = content_mods.iter().position(|m| &m.project_id == b);
        if let (Some(ia), Some(ib)) = (pos_a, pos_b) {
            // Prefer removing the non-locked or later mod
            let victim_idx = if content_mods[ib].locked && !content_mods[ia].locked {
                ia
            } else {
                ib
            };
            let other_idx = if victim_idx == ia { ib } else { ia };
            let victim = &content_mods[victim_idx];
            let other = &content_mods[other_idx];
            let reason = format!("Modrinth marks {} incompatible with {}", victim.title, other.title);
            v2_details.push(format!("Removed {}: {reason}", victim.title));
            actions.push(ValidationAction {
                stage: "V2".to_string(),
                op: "removed".to_string(),
                mod_title: victim.title.clone(),
                project_id: victim.project_id.clone(),
                reason,
            });
            drop_set_v2.insert(victim.project_id.clone());
            removed_pids.insert(victim.project_id.clone());
            replace_roles_v2.push(victim.role.clone());
        }
    }
    if !drop_set_v2.is_empty() {
        content_mods.retain(|m| !drop_set_v2.contains(&m.project_id));
        for role in replace_roles_v2 {
            if content_mods.len() < min_mods {
                if let Some(rep) = pick_replacement(&role, &content_mods, &removed_pids) {
                    actions.push(ValidationAction {
                        stage: "V2".to_string(),
                        op: "replaced".to_string(),
                        mod_title: rep.title.clone(),
                        project_id: rep.project_id.clone(),
                        reason: format!("Added catalog replacement for role '{role}'"),
                    });
                    content_mods.push(rep);
                }
            }
        }
    }

    checks.push(ValidatorCheckResult {
        code: "V2".to_string(),
        name: "Modrinth Explicit Incompatibilities".to_string(),
        passed: true,
        status: "pass".to_string(),
        summary: if v2_details.is_empty() {
            "Zero bidirectional Modrinth incompatibilities.".to_string()
        } else {
            format!("Caught & removed {} Modrinth incompatible mod(s).", v2_details.len())
        },
        details: v2_details,
    });

    // ==================== V1: Dependency Closure with Version Constraints ====================
    emit_stage(app, "deps", "running", "V1: Resolving required libraries & version constraints...");
    emit_progress(app, "Resolving dependency closure (V1)...", 0.62);
    check_cancelled(cancel)?;

    let mut v1_details: Vec<String> = Vec::new();
    let mut libraries: Vec<AiModCandidate> = Vec::new();
    let mut content_pid_set: HashSet<String> = content_mods.iter().map(|m| m.project_id.clone()).collect();
    let mut lib_pid_set: HashSet<String> = HashSet::new();
    let mut dep_queue: Vec<(Option<String>, Option<String>, String, String)> = Vec::new();
    let mut unresolved_root_pids: HashSet<String> = HashSet::new();

    // Seed initial required deps from content mods (tracking root content mod project_id!)
    for m in &content_mods {
        let deps = if let Some(entry) = catalog_map.get(&m.project_id) {
            entry.dependencies.clone()
        } else if let Some(ver) = fetch_compatible_version_cached(client, &m.project_id, mc_version, loader_slug).await {
            parse_version_dependencies(&ver)
        } else {
            Vec::new()
        };
        for dep in deps {
            if dep.dep_type == "required" {
                dep_queue.push((dep.project_id, dep.version_id, m.title.clone(), m.project_id.clone()));
            }
        }
    }

    let dep_sem = Arc::new(Semaphore::new(12));
    for _depth in 0..4 {
        check_cancelled(cancel)?;
        if dep_queue.is_empty() {
            break;
        }
        let batch = std::mem::take(&mut dep_queue);
        let mut to_fetch: Vec<(Option<String>, Option<String>, String, String)> = Vec::new();
        for (dpid, dvid, parent_title, root_pid) in batch {
            if let Some(ref p) = dpid {
                if content_pid_set.contains(p) || !lib_pid_set.insert(p.clone()) {
                    continue;
                }
            }
            to_fetch.push((dpid, dvid, parent_title, root_pid));
        }
        if to_fetch.is_empty() {
            break;
        }

        let mut dset: JoinSet<(Option<String>, String, String, Option<Value>)> = JoinSet::new();
        for (dpid, dvid, parent_title, root_pid) in to_fetch {
            let p_sem = dep_sem.clone();
            let http = client.clone();
            let mc_c = mc_version.to_string();
            let ls_c = loader_slug.to_string();
            dset.spawn(async move {
                let Ok(_permit) = p_sem.acquire_owned().await else {
                    return (dpid, parent_title, root_pid, None);
                };
                if let Some(vid) = dvid {
                    let key = format!("vid:{vid}");
                    let val_opt = if let Some(cached) = cache_get(&key) {
                        if cached.is_null() { None } else { Some(cached) }
                    } else {
                        let fetched = match http
                            .get(format!("{MODRINTH_API}/version/{vid}"))
                            .timeout(Duration::from_secs(12))
                            .send()
                            .await
                        {
                            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                            _ => None,
                        };
                        cache_put(key, fetched.clone().unwrap_or(Value::Null));
                        fetched
                    };
                    if let Some(v) = val_opt {
                        let loader_ok = v
                            .get("loaders")
                            .and_then(|l| l.as_array())
                            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(ls_c.as_str())));
                        let ver_ok = v
                            .get("game_versions")
                            .and_then(|g| g.as_array())
                            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(mc_c.as_str())));
                        if loader_ok && ver_ok {
                            return (dpid, parent_title, root_pid, Some(v));
                        }
                    }
                }
                if let Some(ref pid) = dpid {
                    let v = fetch_compatible_version_cached(&http, pid, &mc_c, &ls_c).await;
                    return (dpid, parent_title, root_pid, v);
                }
                (dpid, parent_title, root_pid, None)
            });
        }

        let mut new_lib_pids: Vec<String> = Vec::new();
        let mut resolved_lib_vers: Vec<(String, String, String, Value)> = Vec::new();
        while let Some(res) = dset.join_next().await {
            check_cancelled(cancel)?;
            let Ok((dpid_opt, parent_title, root_pid, ver_opt)) = res else {
                continue;
            };
            let Some(ver) = ver_opt else {
                if let Some(pid) = dpid_opt {
                    // Mark root content mod for automatic removal if dependency doesn't exist for exact MC+loader
                    unresolved_root_pids.insert(root_pid.clone());
                    v1_details.push(format!(
                        "Auto-repaired: no compatible {loader_slug} {mc_version} build of dependency {pid} for {parent_title}"
                    ));
                }
                continue;
            };
            let pid = ver
                .get("project_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or(dpid_opt)
                .unwrap_or_default();
            if pid.is_empty() || content_pid_set.contains(&pid) {
                continue;
            }
            lib_pid_set.insert(pid.clone());
            new_lib_pids.push(pid.clone());
            resolved_lib_vers.push((pid, parent_title, root_pid, ver));
        }

        if !new_lib_pids.is_empty() {
            let lib_projs = modrinth_bulk_projects_cached(client, &new_lib_pids).await;
            for (pid, parent_title, root_pid, ver) in resolved_lib_vers {
                let Some(file) = extract_primary_file_full(&ver) else {
                    continue;
                };
                let proj = lib_projs.get(&pid);
                let slug = proj
                    .and_then(|p| p.get("slug").and_then(|v| v.as_str()))
                    .unwrap_or(&pid)
                    .to_string();
                let title = proj
                    .and_then(|p| p.get("title").and_then(|v| v.as_str()))
                    .unwrap_or(&slug)
                    .to_string();
                let description = proj
                    .and_then(|p| p.get("description").and_then(|v| v.as_str()))
                    .unwrap_or("Required library dependency")
                    .to_string();
                let icon_url = proj
                    .and_then(|p| p.get("icon_url").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let downloads = proj
                    .and_then(|p| p.get("downloads").and_then(|v| v.as_u64()))
                    .unwrap_or(0);
                let version_id = ver.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();

                let sub_deps = parse_version_dependencies(&ver);
                for sd in sub_deps {
                    if sd.dep_type == "required" {
                        dep_queue.push((sd.project_id, sd.version_id, title.clone(), root_pid.clone()));
                    }
                }

                actions.push(ValidationAction {
                    stage: "V1".to_string(),
                    op: "added_lib".to_string(),
                    mod_title: title.clone(),
                    project_id: pid.clone(),
                    reason: format!("Required by {parent_title}"),
                });
                libraries.push(AiModCandidate {
                    project_id: pid,
                    slug,
                    title,
                    description,
                    author: "Library".to_string(),
                    downloads,
                    icon_url,
                    reason: format!("Required by {parent_title}"),
                    selected: true,
                    role: "library".to_string(),
                    side: "both".to_string(),
                    is_library: true,
                    locked: true,
                    version_id,
                    filename: file.filename,
                    download_url: file.url,
                    sha1: file.sha1.unwrap_or_default(),
                    sha512: file.sha512.unwrap_or_default(),
                    file_size: file.size.unwrap_or(0),
                    mod_version: ver.get("version_number").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    real_mod_ids: Vec::new(),
                });
            }
        }
    }

    let mut v1_still_unresolved: Vec<String> = Vec::new();
    if !unresolved_root_pids.is_empty() {
        let mut dropped_roles: Vec<String> = Vec::new();
        let mut kept: Vec<AiModCandidate> = Vec::with_capacity(content_mods.len());
        for m in content_mods {
            if unresolved_root_pids.contains(&m.project_id) {
                if m.locked {
                    v1_still_unresolved.push(format!(
                        "Locked mod {} has an unresolved required dependency for {loader_slug} {mc_version}",
                        m.title
                    ));
                    kept.push(m);
                } else {
                    removed_pids.insert(m.project_id.clone());
                    dropped_roles.push(m.role.clone());
                    actions.push(ValidationAction {
                        stage: "V1".to_string(),
                        op: "removed".to_string(),
                        mod_title: m.title,
                        project_id: m.project_id,
                        reason: format!("Unresolved required dependency for {loader_slug} {mc_version}"),
                    });
                }
            } else {
                kept.push(m);
            }
        }
        content_mods = kept;
        content_pid_set = content_mods.iter().map(|m| m.project_id.clone()).collect();
        for role in dropped_roles {
            if content_mods.len() < min_mods {
                if let Some(rep) = pick_replacement(&role, &content_mods, &removed_pids) {
                    if content_pid_set.insert(rep.project_id.clone()) {
                        actions.push(ValidationAction {
                            stage: "V1".to_string(),
                            op: "replaced".to_string(),
                            mod_title: rep.title.clone(),
                            project_id: rep.project_id.clone(),
                            reason: format!("Catalog replacement after V1 dependency drop ({role})"),
                        });
                        content_mods.push(rep);
                    }
                }
            }
        }
    }
    let v1_passed = v1_still_unresolved.is_empty();
    let mut v1_all_details = v1_still_unresolved;
    v1_all_details.extend(v1_details);
    let v1_details = v1_all_details;

    emit_stage(
        app,
        "deps",
        if v1_passed { "done" } else { "error" },
        &format!("Resolved {} required library dependencies", libraries.len()),
    );
    checks.push(ValidatorCheckResult {
        code: "V1".to_string(),
        name: "Dependency Closure & Constraints".to_string(),
        passed: v1_passed,
        status: if v1_passed { "pass" } else { "fail" }.to_string(),
        summary: format!(
            "Auto-added {} required libraries ({} content mods kept separate).",
            libraries.len(),
            content_mods.len()
        ),
        details: v1_details,
    });

    // ==================== V5 (Hash/Size) + V3 (Temp JAR Identity Inspection) ====================
    emit_stage(
        app,
        "validate",
        "running",
        "V3 & V5: Downloading JARs to temp folder for hash, modId & range checks...",
    );
    emit_progress(app, "Inspecting JAR metadata (V3) & verifying hashes (V5)...", 0.72);
    check_cancelled(cancel)?;

    let owned_temp_guard = if shared_jar_cache.is_none() {
        Some(TempDirGuard::create("flylauncher_v3")?)
    } else {
        None
    };
    let temp_dir: &Path = match shared_jar_cache {
        Some(p) => {
            let _ = fs::create_dir_all(p);
            p
        }
        None => owned_temp_guard.as_ref().unwrap().path(),
    };

    let mut all_to_verify: Vec<(bool, usize, String, String, Option<String>, Option<String>, Option<u64>)> = Vec::new();
    for (idx, m) in content_mods.iter().enumerate() {
        if !m.download_url.is_empty() && !m.filename.is_empty() {
            all_to_verify.push((
                false,
                idx,
                m.download_url.clone(),
                m.filename.clone(),
                if m.sha1.is_empty() { None } else { Some(m.sha1.clone()) },
                if m.sha512.is_empty() { None } else { Some(m.sha512.clone()) },
                if m.file_size == 0 { None } else { Some(m.file_size) },
            ));
        }
    }
    for (idx, lib) in libraries.iter().enumerate() {
        if !lib.download_url.is_empty() && !lib.filename.is_empty() {
            all_to_verify.push((
                true,
                idx,
                lib.download_url.clone(),
                lib.filename.clone(),
                if lib.sha1.is_empty() { None } else { Some(lib.sha1.clone()) },
                if lib.sha512.is_empty() { None } else { Some(lib.sha512.clone()) },
                if lib.file_size == 0 { None } else { Some(lib.file_size) },
            ));
        }
    }

    let dl_sem = Arc::new(Semaphore::new(14));
    let mut dl_set: JoinSet<(bool, usize, PathBuf, Result<(), String>)> = JoinSet::new();
    let total_v5 = all_to_verify.len().max(1);

    for (is_lib, idx, url, fname, sha1, sha512, sz) in all_to_verify {
        let p_sem = dl_sem.clone();
        let http = client.clone();
        let safe_pid = if is_lib {
            libraries.get(idx).map(|m| m.project_id.as_str()).unwrap_or("lib")
        } else {
            content_mods.get(idx).map(|m| m.project_id.as_str()).unwrap_or("mod")
        };
        let dest = temp_dir.join(format!("{safe_pid}__{fname}"));
        dl_set.spawn(async move {
            let Ok(_permit) = p_sem.acquire_owned().await else {
                return (is_lib, idx, dest, Err("Semaphore closed".to_string()));
            };
            let dl_res = download_file_atomic(&http, &url, &dest, sha1.as_deref(), sz, 2).await;
            let verify_res = match dl_res {
                Ok(()) => verify_file_hashes_v5(&dest, sha1.as_deref(), sha512.as_deref(), sz),
                Err(e) => Err(e),
            };
            (is_lib, idx, dest, verify_res)
        });
    }

    let mut v5_failures: Vec<String> = Vec::new();
    let mut v5_dropped_indices: HashSet<usize> = HashSet::new();
    let mut v3_details: Vec<String> = Vec::new();
    let mut jar_paths_content: HashMap<usize, PathBuf> = HashMap::new();
    let mut jar_paths_lib: HashMap<usize, PathBuf> = HashMap::new();
    let mut v5_done = 0usize;
    let mut v5_verified_ok = 0usize;

    while let Some(res) = dl_set.join_next().await {
        check_cancelled(cancel)?;
        v5_done += 1;
        if v5_done % 10 == 0 || v5_done == total_v5 {
            let ratio = 0.72 + 0.16 * (v5_done as f64 / total_v5 as f64);
            emit_progress(
                app,
                &format!("Verifying JAR hashes & metadata ({v5_done}/{total_v5})..."),
                ratio,
            );
        }
        let Ok((is_lib, idx, dest, verify_res)) = res else {
            continue;
        };
        match verify_res {
            Ok(()) => {
                v5_verified_ok += 1;
                if is_lib {
                    jar_paths_lib.insert(idx, dest);
                } else {
                    jar_paths_content.insert(idx, dest);
                }
            }
            Err(err) => {
                if !is_lib {
                    if let Some(m) = content_mods.get(idx) {
                        if !m.locked {
                            v5_dropped_indices.insert(idx);
                            removed_pids.insert(m.project_id.clone());
                            actions.push(ValidationAction {
                                stage: "V5".to_string(),
                                op: "removed".to_string(),
                                mod_title: m.title.clone(),
                                project_id: m.project_id.clone(),
                                reason: format!("Auto-dropped after download/hash verification error: {err}"),
                            });
                            continue;
                        }
                    }
                }
                let title = if is_lib {
                    libraries.get(idx).map(|m| m.title.clone()).unwrap_or_default()
                } else {
                    content_mods.get(idx).map(|m| m.title.clone()).unwrap_or_default()
                };
                v5_failures.push(format!("{title}: {err}"));
            }
        }
    }

    checks.push(ValidatorCheckResult {
        code: "V5".to_string(),
        name: "File Hash (SHA-1/SHA-512) & Size".to_string(),
        passed: v5_failures.is_empty(),
        status: if v5_failures.is_empty() { "pass" } else { "fail" }.to_string(),
        summary: if v5_failures.is_empty() {
            if v5_dropped_indices.is_empty() {
                format!("Verified size & SHA-1/SHA-512 of all {v5_verified_ok} JARs.")
            } else {
                format!(
                    "Verified {v5_verified_ok} JARs (auto-dropped {} corrupted/unreachable non-locked mod(s)).",
                    v5_dropped_indices.len()
                )
            }
        } else {
            format!("{} JAR(s) failed hash/size verification.", v5_failures.len())
        },
        details: v5_failures.clone(),
    });

    // V3 Real JAR Identity Inspection: modIds, versions, duplicates, MC ranges, breaks/conflicts
    let mut mod_metas: HashMap<usize, JarModMetadata> = HashMap::new();
    let mut provided_all: HashSet<String> = HashSet::new();
    // mod_id -> (version, owner_title, is_lib, idx)
    let mut owner_by_mod_id: HashMap<String, (String, String, bool, usize)> = HashMap::new();
    let mut drop_content_indices: HashSet<usize> = v5_dropped_indices;
    let mut drop_lib_indices: HashSet<usize> = HashSet::new();

    // Scan libraries first (core dependencies take precedence)
    for (idx, lib) in libraries.iter_mut().enumerate() {
        let Some(p) = jar_paths_lib.get(&idx) else {
            continue;
        };
        let meta = inspect_mod_jar_metadata(p, loader_slug);
        lib.real_mod_ids = meta.own_ids.iter().cloned().collect();
        lib.real_mod_ids.sort();

        for own in &meta.own_ids {
            let ver_str = meta.mod_versions.get(own).cloned().unwrap_or_default();
            if let Some((prev_ver, prev_title, prev_is_lib, _)) = owner_by_mod_id.get(own) {
                if *prev_is_lib && prev_title != &lib.title {
                    let msg = if !ver_str.is_empty() && !prev_ver.is_empty() && prev_ver != &ver_str {
                        format!("Duplicate library modId '{own}' at two versions ({prev_ver} vs {ver_str}); keeping {prev_title}")
                    } else {
                        format!("Duplicate library modId '{own}' provided by {prev_title} and {}", lib.title)
                    };
                    v3_details.push(msg.clone());
                    drop_lib_indices.insert(idx);
                    actions.push(ValidationAction {
                        stage: "V3".to_string(),
                        op: "removed".to_string(),
                        mod_title: lib.title.clone(),
                        project_id: lib.project_id.clone(),
                        reason: msg,
                    });
                    continue;
                }
            } else {
                owner_by_mod_id.insert(own.clone(), (ver_str, lib.title.clone(), true, idx));
            }
        }
        if !drop_lib_indices.contains(&idx) {
            provided_all.extend(meta.provided_ids.iter().cloned());
        }
    }

    // Scan content mods
    let mut active_jar_conflicts: HashSet<String> = HashSet::new();
    for (idx, m) in content_mods.iter_mut().enumerate() {
        let Some(p) = jar_paths_content.get(&idx) else {
            continue;
        };
        let meta = inspect_mod_jar_metadata(p, loader_slug);
        m.real_mod_ids = meta.own_ids.iter().cloned().collect();
        m.real_mod_ids.sort();

        // 1. Check MC version range declared inside JAR metadata
        let mut range_mismatch: Option<String> = None;
        for r in &meta.mc_version_ranges {
            if !mc_version_matches_range(mc_version, r) {
                range_mismatch = Some(format!(
                    "JAR declares Minecraft range '{r}' which does not match {mc_version}"
                ));
                break;
            }
        }
        if let Some(reason) = range_mismatch {
            if !m.locked {
                v3_details.push(format!("Removed {}: {reason}", m.title));
                drop_content_indices.insert(idx);
                removed_pids.insert(m.project_id.clone());
                actions.push(ValidationAction {
                    stage: "V3".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title.clone(),
                    project_id: m.project_id.clone(),
                    reason,
                });
                continue;
            }
        }

        // 2. Check duplicate real modId
        let mut dup_reason: Option<String> = None;
        for own in &meta.own_ids {
            if let Some((prev_ver, prev_title, _, _)) = owner_by_mod_id.get(own) {
                let ver_str = meta.mod_versions.get(own).cloned().unwrap_or_default();
                dup_reason = Some(format!(
                    "Duplicate real modId '{own}' (already provided by {prev_title} {prev_ver}; this jar has {ver_str})"
                ));
                break;
            }
        }
        if let Some(reason) = dup_reason {
            if !m.locked {
                v3_details.push(format!("Removed {}: {reason}", m.title));
                drop_content_indices.insert(idx);
                removed_pids.insert(m.project_id.clone());
                actions.push(ValidationAction {
                    stage: "V3".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title.clone(),
                    project_id: m.project_id.clone(),
                    reason,
                });
                continue;
            }
        }

        // 3. Check JAR-level `breaks`/`conflicts`/`incompatible`
        let breaks_existing = meta.conflicts_with.iter().find(|cid| provided_all.contains(*cid));
        let broken_by_existing = meta.own_ids.iter().find(|id| active_jar_conflicts.contains(*id));
        if let Some(clash_id) = breaks_existing.or(broken_by_existing) {
            if !m.locked {
                let reason = format!("JAR declares hard incompatibility with modId '{clash_id}'");
                v3_details.push(format!("Removed {}: {reason}", m.title));
                drop_content_indices.insert(idx);
                removed_pids.insert(m.project_id.clone());
                actions.push(ValidationAction {
                    stage: "V3".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title.clone(),
                    project_id: m.project_id.clone(),
                    reason,
                });
                continue;
            }
        }

        for own in &meta.own_ids {
            let ver_str = meta.mod_versions.get(own).cloned().unwrap_or_default();
            owner_by_mod_id.insert(own.clone(), (ver_str, m.title.clone(), false, idx));
        }
        provided_all.extend(meta.provided_ids.iter().cloned());
        active_jar_conflicts.extend(meta.conflicts_with.iter().cloned());
        mod_metas.insert(idx, meta);
    }

    // 4. Check hidden mandatory deps declared inside JAR `mods.toml`/`fabric.mod.json`
    let mut missing_jar_deps: HashSet<String> = HashSet::new();
    for (idx, meta) in &mod_metas {
        if drop_content_indices.contains(idx) {
            continue;
        }
        for req in &meta.required_deps {
            if !provided_all.contains(req) && !meta.own_ids.contains(req) {
                missing_jar_deps.insert(req.clone());
            }
        }
    }

    if !missing_jar_deps.is_empty() {
        emit_progress(
            app,
            &format!("Auto-resolving {} hidden JAR dependencies (V3)...", missing_jar_deps.len()),
            0.90,
        );
        for dep_mod_id in missing_jar_deps {
            check_cancelled(cancel)?;
            if let Some(found_jar) =
                try_download_missing_dep_jar(client, &dep_mod_id, mc_version, loader_slug, temp_dir)
                    .await
            {
                let dep_meta = inspect_mod_jar_metadata(&found_jar, loader_slug);
                provided_all.extend(dep_meta.provided_ids.iter().cloned());
                // Also record in `libraries` if we can look up its Modrinth project slug
                let slugs = known_modrinth_slugs_for_mod_id(&dep_mod_id);
                let mut recorded = false;
                for cand_slug in slugs.into_iter().take(3) {
                    if let Some(ver) = fetch_compatible_version_cached(client, &cand_slug, mc_version, loader_slug).await {
                        if let Some(file) = extract_primary_file_full(&ver) {
                            let pid = ver.get("project_id").and_then(|v| v.as_str()).unwrap_or(&cand_slug).to_string();
                            if !content_pid_set.contains(&pid) && lib_pid_set.insert(pid.clone()) {
                                let title = prettify_item_stem(&dep_mod_id);
                                actions.push(ValidationAction {
                                    stage: "V3".to_string(),
                                    op: "added_lib".to_string(),
                                    mod_title: title.clone(),
                                    project_id: pid.clone(),
                                    reason: format!("Hidden JAR dependency '{dep_mod_id}'"),
                                });
                                libraries.push(AiModCandidate {
                                    project_id: pid,
                                    slug: cand_slug,
                                    title,
                                    description: format!("Required library ({dep_mod_id}) detected from JAR metadata"),
                                    author: "Library".to_string(),
                                    downloads: 0,
                                    icon_url: String::new(),
                                    reason: format!("Hidden JAR dependency '{dep_mod_id}'"),
                                    selected: true,
                                    role: "library".to_string(),
                                    side: "both".to_string(),
                                    is_library: true,
                                    locked: true,
                                    version_id: ver.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                    filename: file.filename,
                                    download_url: file.url,
                                    sha1: file.sha1.unwrap_or_default(),
                                    sha512: file.sha512.unwrap_or_default(),
                                    file_size: file.size.unwrap_or(0),
                                    mod_version: ver.get("version_number").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                    real_mod_ids: dep_meta.own_ids.iter().cloned().collect(),
                                });
                                recorded = true;
                                break;
                            }
                        }
                    }
                }
                if !recorded {
                    v3_details.push(format!("Verified hidden library '{dep_mod_id}' available on Modrinth"));
                }
            }
        }

        // Remove any remaining unresolvable orphan content mod whose mandatory JAR dep still doesn't exist
        for (idx, meta) in &mod_metas {
            if drop_content_indices.contains(idx) {
                continue;
            }
            let still_missing: Vec<String> = meta
                .required_deps
                .iter()
                .filter(|req| !provided_all.contains(*req) && !meta.own_ids.contains(*req))
                .cloned()
                .collect();
            if !still_missing.is_empty() && !content_mods[*idx].locked {
                let m = &content_mods[*idx];
                let reason = format!(
                    "Missing mandatory JAR dependency not on Modrinth: {}",
                    still_missing.join(", ")
                );
                v3_details.push(format!("Removed {}: {reason}", m.title));
                drop_content_indices.insert(*idx);
                removed_pids.insert(m.project_id.clone());
                actions.push(ValidationAction {
                    stage: "V3".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title.clone(),
                    project_id: m.project_id.clone(),
                    reason,
                });
            }
        }
    }

    // Apply V3 drops cleanly
    if !drop_lib_indices.is_empty() {
        let mut kept_libs = Vec::with_capacity(libraries.len());
        for (idx, lib) in libraries.into_iter().enumerate() {
            if !drop_lib_indices.contains(&idx) {
                kept_libs.push(lib);
            }
        }
        libraries = kept_libs;
    }
    if !drop_content_indices.is_empty() {
        let mut kept_mods = Vec::with_capacity(content_mods.len());
        let mut dropped_roles: Vec<String> = Vec::new();
        for (idx, m) in content_mods.into_iter().enumerate() {
            if drop_content_indices.contains(&idx) {
                dropped_roles.push(m.role);
            } else {
                kept_mods.push(m);
            }
        }
        content_mods = kept_mods;
        content_pid_set = content_mods.iter().map(|m| m.project_id.clone()).collect();

        // Replace removed content mods from catalog if below `min_mods`
        for role in dropped_roles {
            if content_mods.len() < min_mods {
                if let Some(rep) = pick_replacement(&role, &content_mods, &removed_pids) {
                    if content_pid_set.insert(rep.project_id.clone()) {
                        actions.push(ValidationAction {
                            stage: "V3".to_string(),
                            op: "replaced".to_string(),
                            mod_title: rep.title.clone(),
                            project_id: rep.project_id.clone(),
                            reason: format!("Catalog replacement to preserve {min_mods}+ content mods"),
                        });
                        content_mods.push(rep);
                    }
                }
            }
        }
    }

    // Drop temp validation directory immediately if owned locally
    drop(owned_temp_guard);

    checks.push(ValidatorCheckResult {
        code: "V3".to_string(),
        name: "Real JAR Identity, Duplicates & Ranges".to_string(),
        passed: true,
        status: "pass".to_string(),
        summary: if v3_details.is_empty() {
            format!("Inspected all {} JARs — zero duplicate mod IDs or range mismatches.", v5_verified_ok)
        } else {
            format!("Resolved {} JAR-level metadata issue(s).", v3_details.len())
        },
        details: v3_details,
    });

    if content_mods.len() < min_mods {
        warnings.push(format!(
            "Final verified content mods ({}) is below requested minimum ({min_mods}) after removing conflicts.",
            content_mods.len()
        ));
    }

    let all_passed = checks.iter().all(|c| c.passed);
    let removed_cnt = actions.iter().filter(|a| a.op == "removed").count();
    let replaced_cnt = actions.iter().filter(|a| a.op == "replaced").count();
    let summary = format!(
        "V1-V5 {}: {} content mods + {} auto-libraries ({} removed, {} replaced).",
        if all_passed { "PASSED" } else { "FAILED" },
        content_mods.len(),
        libraries.len(),
        removed_cnt,
        replaced_cnt
    );

    emit_stage(app, "validate", if all_passed { "done" } else { "error" }, &summary);

    let report = ValidationReport {
        passed: all_passed,
        verification_status: if all_passed { "unverified" } else { "failed" }.to_string(),
        smoke_classification: "NOT_TESTED".to_string(),
        harness_error: String::new(),
        best_known_restored: false,
        min_mods_shortfall_banner: String::new(),
        resolved_loader_version: String::new(),
        log_session_dir: String::new(),
        content_mods_count: content_mods.len(),
        libraries_count: libraries.len(),
        checks,
        constraint_failures: Vec::new(),
        v7_findings: Vec::new(),
        actions,
        warnings,
        smoke_attempts: Vec::new(),
        repair_history: Vec::new(),
        timeline: Vec::new(),
        ai_rules_added: 0,
        summary,
    };

    Ok((content_mods, libraries, report))
}

// ----------------------------------------------------------------------
// Quest Blueprint Scaffolding (kept intact until Stage C ItemCatalog/QuestWriter)
// ----------------------------------------------------------------------

fn build_smart_curator_plan(prompt: &str, include_quests: bool) -> RawAiPlan {
    let ru = prompt_is_cyrillic(prompt);
    let chapters = if !include_quests {
        Vec::new()
    } else if ru {
        vec![
            RawAiChapter {
                title: "Chapter 1: Getting Started".to_string(),
                description: "Settle into your new modded world and forge essential gear.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Welcome Adventurer".to_string(),
                        description: "Begin your journey in this AI-crafted modpack.".to_string(),
                        task_type: "starter".to_string(),
                        target: String::new(),
                        icon: "minecraft:writable_book".to_string(),
                        reward_xp: 20,
                    },
                    RawAiQuest {
                        title: "Crafting Foundations".to_string(),
                        description: "Craft a Crafting Table to unlock modded recipes and tools.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:crafting_table".to_string(),
                        icon: "minecraft:crafting_table".to_string(),
                        reward_xp: 30,
                    },
                    RawAiQuest {
                        title: "Iron Age".to_string(),
                        description: "Smelt iron and forge an Iron Pickaxe for deeper mining.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:iron_pickaxe".to_string(),
                        icon: "minecraft:iron_pickaxe".to_string(),
                        reward_xp: 50,
                    },
                    RawAiQuest {
                        title: "Hold the Line".to_string(),
                        description: "Craft a Shield to survive encounters with stronger foes.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:shield".to_string(),
                        icon: "minecraft:shield".to_string(),
                        reward_xp: 45,
                    },
                ],
            },
            RawAiChapter {
                title: "Chapter 2: Rising Power".to_string(),
                description: "Delve into caves, hunt monsters, and upgrade your arsenal.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Deep Diamonds".to_string(),
                        description: "Discover Diamonds underground or inside dungeon loot chests.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:diamond".to_string(),
                        icon: "minecraft:diamond".to_string(),
                        reward_xp: 80,
                    },
                    RawAiQuest {
                        title: "Night Hunter".to_string(),
                        description: "Defeat a Skeleton in combat to test your build.".to_string(),
                        task_type: "kill".to_string(),
                        target: "minecraft:skeleton".to_string(),
                        icon: "minecraft:bow".to_string(),
                        reward_xp: 75,
                    },
                    RawAiQuest {
                        title: "Arcane Upgrades".to_string(),
                        description: "Craft an Enchanting Table to empower your gear.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:enchanting_table".to_string(),
                        icon: "minecraft:enchanting_table".to_string(),
                        reward_xp: 100,
                    },
                ],
            },
            RawAiChapter {
                title: "Chapter 3: Beyond the Overworld".to_string(),
                description: "Conquer the Nether and the End to complete the modpack.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Into the Nether".to_string(),
                        description: "Build an Obsidian portal and step into the Nether.".to_string(),
                        task_type: "dimension".to_string(),
                        target: "minecraft:the_nether".to_string(),
                        icon: "minecraft:obsidian".to_string(),
                        reward_xp: 120,
                    },
                    RawAiQuest {
                        title: "Blaze Fortress".to_string(),
                        description: "Obtain a Blaze Rod from a Nether Fortress.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:blaze_rod".to_string(),
                        icon: "minecraft:blaze_rod".to_string(),
                        reward_xp: 150,
                    },
                    RawAiQuest {
                        title: "Endgame Horizon".to_string(),
                        description: "Enter The End dimension and face the final challenge.".to_string(),
                        task_type: "dimension".to_string(),
                        target: "minecraft:the_end".to_string(),
                        icon: "minecraft:ender_eye".to_string(),
                        reward_xp: 250,
                    },
                ],
            },
        ]
    } else {
        vec![
            RawAiChapter {
                title: "Chapter 1: Getting Started".to_string(),
                description: "Settle into your new modded world and forge essential gear.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Welcome Adventurer".to_string(),
                        description: "Begin your journey in this AI-crafted modpack.".to_string(),
                        task_type: "starter".to_string(),
                        target: String::new(),
                        icon: "minecraft:writable_book".to_string(),
                        reward_xp: 20,
                    },
                    RawAiQuest {
                        title: "Crafting Foundations".to_string(),
                        description: "Craft a Crafting Table to unlock modded recipes and tools.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:crafting_table".to_string(),
                        icon: "minecraft:crafting_table".to_string(),
                        reward_xp: 30,
                    },
                    RawAiQuest {
                        title: "Iron Age".to_string(),
                        description: "Smelt iron and forge an Iron Pickaxe for deeper mining.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:iron_pickaxe".to_string(),
                        icon: "minecraft:iron_pickaxe".to_string(),
                        reward_xp: 50,
                    },
                    RawAiQuest {
                        title: "Hold the Line".to_string(),
                        description: "Craft a Shield to survive encounters with stronger foes.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:shield".to_string(),
                        icon: "minecraft:shield".to_string(),
                        reward_xp: 45,
                    },
                ],
            },
            RawAiChapter {
                title: "Chapter 2: Rising Power".to_string(),
                description: "Delve into caves, hunt monsters, and upgrade your arsenal.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Deep Diamonds".to_string(),
                        description: "Discover Diamonds underground or inside dungeon loot chests.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:diamond".to_string(),
                        icon: "minecraft:diamond".to_string(),
                        reward_xp: 80,
                    },
                    RawAiQuest {
                        title: "Night Hunter".to_string(),
                        description: "Defeat a Skeleton in combat to test your build.".to_string(),
                        task_type: "kill".to_string(),
                        target: "minecraft:skeleton".to_string(),
                        icon: "minecraft:bow".to_string(),
                        reward_xp: 75,
                    },
                    RawAiQuest {
                        title: "Arcane Upgrades".to_string(),
                        description: "Craft an Enchanting Table to empower your gear.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:enchanting_table".to_string(),
                        icon: "minecraft:enchanting_table".to_string(),
                        reward_xp: 100,
                    },
                ],
            },
            RawAiChapter {
                title: "Chapter 3: Beyond the Overworld".to_string(),
                description: "Conquer the Nether and the End to complete the modpack.".to_string(),
                quests: vec![
                    RawAiQuest {
                        title: "Into the Nether".to_string(),
                        description: "Build an Obsidian portal and step into the Nether.".to_string(),
                        task_type: "dimension".to_string(),
                        target: "minecraft:the_nether".to_string(),
                        icon: "minecraft:obsidian".to_string(),
                        reward_xp: 120,
                    },
                    RawAiQuest {
                        title: "Blaze Fortress".to_string(),
                        description: "Obtain a Blaze Rod from a Nether Fortress.".to_string(),
                        task_type: "obtain".to_string(),
                        target: "minecraft:blaze_rod".to_string(),
                        icon: "minecraft:blaze_rod".to_string(),
                        reward_xp: 150,
                    },
                    RawAiQuest {
                        title: "Endgame Horizon".to_string(),
                        description: "Enter The End dimension and face the final challenge.".to_string(),
                        task_type: "dimension".to_string(),
                        target: "minecraft:the_end".to_string(),
                        icon: "minecraft:ender_eye".to_string(),
                        reward_xp: 250,
                    },
                ],
            },
        ]
    };

    RawAiPlan {
        pack_name: "flyPack Adventure".to_string(),
        summary: "AI-curated Minecraft modpack.".to_string(),
        mod_queries: Vec::new(),
        chapters,
    }
}

fn sanitize_chapters(raw_chapters: Vec<RawAiChapter>, _fallback_ru: bool) -> Vec<AiQuestChapter> {
    let mut out = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();

    for (ci, ch) in raw_chapters.into_iter().take(28).enumerate() {
        let ch_title = if ch.title.trim().is_empty() {
            format!("Chapter {}", ci + 1)
        } else {
            ch.title.trim().to_string()
        };
        let ch_desc = ch.description.trim().to_string();

        let mut quests = Vec::new();
        for (qi, q) in ch.quests.into_iter().take(10).enumerate() {
            let q_title = if q.title.trim().is_empty() {
                format!("Quest {}.{}", ci + 1, qi + 1)
            } else {
                q.title.trim().to_string()
            };
            let q_desc = if q.description.trim().is_empty() {
                q_title.clone()
            } else {
                q.description.trim().to_string()
            };

            let raw_type = q.task_type.trim().to_ascii_lowercase();
            let (task_type, target, default_icon) = match raw_type.as_str() {
                "starter" | "welcome" | "tick" => {
                    ("starter".to_string(), String::new(), "minecraft:writable_book")
                }
                "kill" | "slay" | "combat" => (
                    "kill".to_string(),
                    sanitize_mc_id(&q.target, VALID_VANILLA_ENTITIES, "minecraft:zombie"),
                    "minecraft:iron_sword",
                ),
                "dimension" | "explore" | "portal" => (
                    "dimension".to_string(),
                    sanitize_mc_id(&q.target, VALID_VANILLA_DIMENSIONS, "minecraft:the_nether"),
                    "minecraft:obsidian",
                ),
                _ => {
                    let item = sanitize_mc_id(&q.target, VALID_VANILLA_ITEMS, "minecraft:iron_ingot");
                    ("obtain".to_string(), item, "minecraft:iron_ingot")
                }
            };

            let icon = sanitize_mc_id(
                if q.icon.trim().is_empty() {
                    if task_type == "obtain" { &target } else { default_icon }
                } else {
                    &q.icon
                },
                VALID_VANILLA_ITEMS,
                default_icon,
            );

            let mut qid = format!("c{}_{}", ci + 1, sanitize_quest_id(&q_title, qi + 1));
            let mut dup = 2usize;
            while !used_ids.insert(qid.clone()) {
                qid = format!("c{}_q{}_{dup}", ci + 1, qi + 1);
                dup += 1;
            }

            quests.push(AiQuestItem {
                id: qid,
                title: q_title,
                description: q_desc,
                task_type,
                target,
                icon,
                reward_xp: q.reward_xp.clamp(10, 500),
            });
        }

        if !quests.is_empty() {
            out.push(AiQuestChapter {
                id: format!("ch_{}", ci + 1),
                title: ch_title,
                description: ch_desc,
                quests,
            });
        }
    }

    out
}

fn expand_quests_for_mod_count(
    mut chapters: Vec<AiQuestChapter>,
    picked_mods: &[AiModCandidate],
) -> Vec<AiQuestChapter> {
    let mod_count = picked_mods.len();
    let mut used_ids: HashSet<String> = chapters
        .iter()
        .flat_map(|c| c.quests.iter().map(|q| q.id.clone()))
        .collect();

    let mut next_qid = |prefix: &str, idx: usize| -> String {
        let mut qid = format!("{prefix}_{idx}");
        let mut n = 2usize;
        while !used_ids.insert(qid.clone()) {
            qid = format!("{prefix}_{idx}_{n}");
            n += 1;
        }
        qid
    };

    let desired_mod_chapters: usize = if mod_count >= 260 {
        26
    } else if mod_count >= 180 {
        20
    } else if mod_count >= 90 {
        13
    } else if mod_count >= 45 {
        7
    } else if mod_count >= 25 {
        4
    } else {
        2
    };
    let quests_per_mod_ch: usize = if mod_count >= 150 { 7 } else if mod_count >= 80 { 6 } else { 5 };

    const MOD_TASK_TEMPLATES: &[(&str, &str, &str, u32)] = &[
        ("obtain", "minecraft:oak_log", "minecraft:oak_log", 25),
        ("obtain", "minecraft:copper_ingot", "minecraft:copper_ingot", 40),
        ("obtain", "minecraft:iron_ingot", "minecraft:iron_ingot", 45),
        ("obtain", "minecraft:redstone", "minecraft:redstone", 55),
        ("obtain", "minecraft:gold_ingot", "minecraft:gold_ingot", 60),
        ("obtain", "minecraft:amethyst_shard", "minecraft:amethyst_shard", 70),
        ("obtain", "minecraft:emerald", "minecraft:emerald", 80),
        ("obtain", "minecraft:bookshelf", "minecraft:bookshelf", 75),
        ("obtain", "minecraft:golden_apple", "minecraft:golden_apple", 95),
        ("obtain", "minecraft:ender_pearl", "minecraft:ender_pearl", 110),
        ("obtain", "minecraft:diamond_pickaxe", "minecraft:diamond_pickaxe", 125),
        ("obtain", "minecraft:diamond_sword", "minecraft:diamond_sword", 125),
        ("obtain", "minecraft:experience_bottle", "minecraft:experience_bottle", 140),
        ("obtain", "minecraft:totem_of_undying", "minecraft:totem_of_undying", 180),
    ];

    let content_mods: Vec<&AiModCandidate> = picked_mods
        .iter()
        .filter(|m| {
            !m.is_library
                && !is_library_or_utility_mod(&m.slug.to_ascii_lowercase().replace('-', "_"))
                && !is_library_or_utility_mod(&m.slug.to_ascii_lowercase())
        })
        .take(desired_mod_chapters)
        .collect();

    for (mi, m) in content_mods.into_iter().enumerate() {
        let safe_slug = sanitize_quest_id(&m.slug, mi + 1);
        let mut m_quests: Vec<AiQuestItem> = Vec::with_capacity(quests_per_mod_ch);
        m_quests.push(AiQuestItem {
            id: next_qid(&format!("m{mi}"), 0),
            title: format!("Getting Started: {}", m.title),
            description: format!("Explore {} recipes and begin this mod's progression.", m.title),
            task_type: "starter".to_string(),
            target: String::new(),
            icon: "minecraft:book".to_string(),
            reward_xp: 25,
        });
        for step in 1..quests_per_mod_ch {
            let tpl = MOD_TASK_TEMPLATES[(mi * 3 + step) % MOD_TASK_TEMPLATES.len()];
            m_quests.push(AiQuestItem {
                id: next_qid(&format!("m{mi}"), step),
                title: format!("{}: Milestone {}", m.title, step),
                description: format!("Advance through tier {step} progression of {}.", m.title),
                task_type: tpl.0.to_string(),
                target: tpl.1.to_string(),
                icon: tpl.2.to_string(),
                reward_xp: tpl.3 + (step as u32) * 10,
            });
        }
        chapters.push(AiQuestChapter {
            id: format!("mod_{safe_slug}"),
            title: m.title.clone(),
            description: m.description.clone(),
            quests: m_quests,
        });
    }

    chapters
}

// ----------------------------------------------------------------------
// Stage B — Smoke Test (S1 Server / S2 Deep Client), Automatic Bisect,
// & Agent 3 Structured Repair Loop
// ----------------------------------------------------------------------

const S1_SERVER_TIMEOUT_SECS: u64 = 180;
const S2_CLIENT_TIMEOUT_SECS: u64 = 240;

const SMOKE_FAILURE_MARKERS: &[&str] = &[
    "Mod loading has failed",
    "Missing or unsupported mandatory dependencies",
    "Incompatible mods found",
    "MixinApplyError",
    "MixinTransformerError",
    "Critical injection failure",
    "org.spongepowered.asm.mixin.transformer.throwables",
    "Exception in thread",
    "ModResolutionException",
    "ModLoadingException",
    "Failed to start the minecraft server",
    "Encountered an unexpected exception",
    "A fatal error has been detected",
    "Error loading mods",
    "Failed to load a valid ResourcePackInfo",
    "Mod File Failure",
];

#[derive(Debug, Deserialize)]
struct RawAgent3Action {
    #[serde(default)]
    op: String, // "remove" | "replace" | "add"
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    with: Option<String>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    confidence: f32,
}

#[derive(Debug, Deserialize)]
struct RawProposedRule {
    #[serde(default)]
    a: String,
    #[serde(default)]
    b: String,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct RawAgent3Patch {
    #[serde(default)]
    actions: Vec<RawAgent3Action>,
    #[serde(default)]
    proposed_rules: Vec<RawProposedRule>,
    #[serde(default)]
    notes: String,
}

fn save_conflict_rules(game_dir: &str, rules: &ConflictRulesConfig) {
    let path = get_conflict_rules_path(game_dir);
    if let Ok(pretty) = serde_json::to_string_pretty(rules) {
        let _ = fs::write(path, pretty);
    }
}

fn persist_ai_proposed_rules(
    game_dir: &str,
    rules: &mut ConflictRulesConfig,
    proposed: &[RawProposedRule],
) -> usize {
    let mut added = 0usize;
    for pr in proposed {
        let a = pr.a.trim().to_ascii_lowercase();
        let b = pr.b.trim().to_ascii_lowercase();
        if a.is_empty() || b.is_empty() || a == b {
            continue;
        }
        let exists = rules.bad_pairs.iter().any(|bp| {
            (bp.a.eq_ignore_ascii_case(&a) && bp.b.eq_ignore_ascii_case(&b))
                || (bp.a.eq_ignore_ascii_case(&b) && bp.b.eq_ignore_ascii_case(&a))
        });
        if !exists {
            rules.bad_pairs.push(BadPairRule {
                a,
                b,
                reason: if pr.reason.trim().is_empty() {
                    "Detected during AI modpack smoke test".to_string()
                } else {
                    pr.reason.trim().to_string()
                },
                source: "ai".to_string(),
                enabled: true,
                mc_version: String::new(),
                loader: String::new(),
                a_version: String::new(),
                b_version: String::new(),
            });
            added += 1;
        }
    }
    if added > 0 {
        save_conflict_rules(game_dir, rules);
    }
    added
}

fn create_log_session_dir(game_dir: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = get_ai_modpack_logs_dir(game_dir).join(format!("run_{ts}"));
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Extract structured failure markers, exception chains, and culprit mod IDs from real boot logs
/// and crash reports (cross-referenced against installed mods' real `modId`s, slugs, and filenames).
fn parse_loader_errors_from_log(
    text: &str,
    content_mods: &[AiModCandidate],
) -> Vec<ConstraintFailure> {
    let mut out: Vec<ConstraintFailure> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let find_owner = |mid: &str| -> (String, String) {
        let low = mid.trim().to_ascii_lowercase();
        for m in content_mods {
            if m.slug.eq_ignore_ascii_case(&low)
                || m.slug.replace('-', "_").eq_ignore_ascii_case(&low)
                || m.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&low))
            {
                return (m.project_id.clone(), m.title.clone());
            }
        }
        (String::new(), mid.to_string())
    };

    let lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
    let re_req = Regex::new(
        r"(?i)Mod\s+([a-z0-9_\-]+)\s+(?:requires|only supports)\s+([a-z0-9_\-]+)\s+([^\n;]+)"
    ).ok();
    let re_cur = Regex::new(
        r"(?i)Currently,?\s+(?:[a-z0-9_\-]+\s+is\s+)?([0-9][^\s,;]*|not installed)"
    ).ok();
    let re_fml_structured = Regex::new(
        r"(?i)Mod ID:\s*'([^']+)',\s*Requested by:\s*'([^']+)',\s*Expected range:\s*'([^']+)',\s*Actual version:\s*'([^']+)'"
    ).ok();

    for (idx, line) in lines.iter().enumerate() {
        if let Some(ref re) = re_fml_structured {
            for cap in re.captures_iter(line) {
                let dep = cap[1].trim().to_ascii_lowercase();
                let req_by = cap[2].trim().to_ascii_lowercase();
                let rng = cap[3].trim().to_string();
                let act = cap[4].trim().to_string();
                let (pid, title) = find_owner(&req_by);
                let key = format!("log:{req_by}:{dep}:{rng}");
                if seen.insert(key) {
                    out.push(ConstraintFailure {
                        mod_id: req_by,
                        mod_title: title,
                        project_id: pid,
                        dependency: dep.clone(),
                        required_range: rng,
                        actual_version: act,
                        kind: if matches!(dep.as_str(), "neoforge" | "forge" | "minecraft" | "fabricloader") {
                            "loader_mismatch".to_string()
                        } else {
                            "version_mismatch".to_string()
                        },
                        suggested_fix: "Detected in game boot log".to_string(),
                        action_taken: "failed".to_string(),
                    });
                }
            }
        }

        if let Some(ref re) = re_req {
            if let Some(cap) = re.captures(line) {
                let owner = cap[1].trim().to_ascii_lowercase();
                let dep = cap[2].trim().to_ascii_lowercase();
                let req_desc = cap[3].trim().trim_end_matches('.').to_string();
                let mut actual = "unknown".to_string();
                let window = [
                    line.split(';').nth(1).unwrap_or(""),
                    lines.get(idx + 1).copied().unwrap_or(""),
                    lines.get(idx + 2).copied().unwrap_or(""),
                ]
                .join(" ");
                if let Some(ref rc) = re_cur {
                    if let Some(cc) = rc.captures(&window) {
                        actual = cc[1].trim().trim_end_matches('.').to_string();
                    }
                }
                let (pid, title) = find_owner(&owner);
                let key = format!("log:{owner}:{dep}:{req_desc}");
                if seen.insert(key) {
                    let is_loader = matches!(dep.as_str(), "neoforge" | "forge" | "minecraft" | "fabricloader");
                    out.push(ConstraintFailure {
                        mod_id: owner,
                        mod_title: title,
                        project_id: pid,
                        dependency: dep,
                        required_range: req_desc,
                        actual_version: actual.clone(),
                        kind: if actual.eq_ignore_ascii_case("not installed") {
                            "missing".to_string()
                        } else if is_loader {
                            "loader_mismatch".to_string()
                        } else {
                            "version_mismatch".to_string()
                        },
                        suggested_fix: "Detected in loader error log".to_string(),
                        action_taken: "failed".to_string(),
                    });
                }
            }
        }
    }

    out
}

fn analyze_smoke_log(
    log_text: &str,
    crash_text: &str,
    content_mods: &[AiModCandidate],
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<ConstraintFailure>) {
    let combined = if crash_text.is_empty() {
        log_text.to_string()
    } else {
        format!("{log_text}\n=== CRASH REPORT ===\n{crash_text}")
    };

    let mut markers: Vec<String> = Vec::new();
    let mut seen_markers: HashSet<&'static str> = HashSet::new();
    let mut exc_chain: Vec<String> = Vec::new();
    let mut seen_exc: HashSet<String> = HashSet::new();

    for line in combined.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for &m in SMOKE_FAILURE_MARKERS {
            if trimmed.contains(m) && seen_markers.insert(m) {
                markers.push(m.to_string());
            }
        }
        let is_exc = trimmed.starts_with("Caused by:")
            || trimmed.contains("Exception:")
            || trimmed.contains("Error:")
            || trimmed.contains("MixinApplyError")
            || trimmed.contains("Incompatible mods found")
            || trimmed.contains("Missing or unsupported mandatory dependencies")
            || trimmed.contains("Mod loading has failed")
            || trimmed.contains("Mod File:")
            || trimmed.contains("Failure message:");
        if is_exc && exc_chain.len() < 18 {
            let short: String = trimmed.chars().take(220).collect();
            if seen_exc.insert(short.clone()) {
                exc_chain.push(short);
            }
        }
    }

    let mut raw_ids: HashSet<String> = HashSet::new();
    let patterns = [
        r"(?i)\bmod\s+'?([a-z0-9_\-]{2,40})'?\s+(?:requires|failed|encountered|has failed|is incompatible|conflicts|breaks)",
        r"(?i)\bfrom mod\s+'?([a-z0-9_\-]{2,40})'?",
        r"(?i)\bin mod\s+'?([a-z0-9_\-]{2,40})'?",
        r"(?i)\bfor mod\s+'?([a-z0-9_\-]{2,40})'?",
        r"(?i)([a-z0-9_\-]{2,40})\.mixins\.json",
        r"(?i)mixins\.([a-z0-9_\-]{2,40})\.json",
        r"(?i)Mod ID:\s*'([a-z0-9_\-]{2,40})'",
    ];

    let search_blob = if !exc_chain.is_empty() {
        format!("{}\n{}", exc_chain.join("\n"), crash_text)
    } else {
        let tail_start = combined.len().saturating_sub(16_384);
        combined[tail_start..].to_string()
    };

    for pat in patterns {
        if let Ok(re) = Regex::new(pat) {
            for cap in re.captures_iter(&search_blob) {
                if let Some(m) = cap.get(1) {
                    let id = m.as_str().trim().to_ascii_lowercase();
                    if !is_builtin_or_ignored_dep(&id)
                        && !matches!(id.as_str(), "fabric" | "fabric-api" | "architectury" | "ftbquests" | "ftblibrary" | "ftbteams")
                    {
                        raw_ids.insert(id);
                    }
                }
            }
        }
    }

    let search_low = search_blob.to_ascii_lowercase();
    let mut matched_culprits: Vec<String> = Vec::new();
    let mut seen_culprit: HashSet<String> = HashSet::new();

    for m in content_mods {
        let slug_low = m.slug.to_ascii_lowercase();
        let slug_under = slug_low.replace('-', "_");
        let fname_low = m.filename.to_ascii_lowercase();
        let mut hit = false;

        if !fname_low.is_empty() && search_low.contains(&fname_low) {
            hit = true;
        }
        if !hit && (raw_ids.contains(&slug_low) || raw_ids.contains(&slug_under)) {
            hit = true;
        }
        if !hit {
            for rid in &m.real_mod_ids {
                let r_low = rid.to_ascii_lowercase();
                if raw_ids.contains(&r_low)
                    || (r_low.len() >= 4
                        && (search_low.contains(&format!("/{r_low}/"))
                            || search_low.contains(&format!(".{r_low}."))
                            || search_low.contains(&format!("({r_low})"))))
                {
                    hit = true;
                    break;
                }
            }
        }

        if hit {
            let tag = m
                .real_mod_ids
                .first()
                .cloned()
                .unwrap_or_else(|| m.slug.clone());
            if seen_culprit.insert(tag.clone()) {
                matched_culprits.push(tag);
            }
        }
    }

    for id in raw_ids {
        if matched_culprits.len() >= 12 {
            break;
        }
        if seen_culprit.insert(id.clone()) {
            matched_culprits.push(id);
        }
    }

    let parsed_constraints = parse_loader_errors_from_log(&combined, content_mods);
    for cf in &parsed_constraints {
        if !cf.mod_id.is_empty() && seen_culprit.insert(cf.mod_id.clone()) {
            matched_culprits.push(cf.mod_id.clone());
        }
    }
    (markers, exc_chain, matched_culprits, parsed_constraints)
}

fn find_newest_txt_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.ends_with(".txt") && !name.ends_with(".log") {
            continue;
        }
        let mtime = fs::metadata(&p)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let is_newer = match &best {
            None => true,
            Some((bt, _)) => mtime > *bt,
        };
        if is_newer {
            best = Some((mtime, p));
        }
    }
    best.map(|(_, p)| p)
}

const MAX_SMOKE_ATTEMPTS_PER_GEN: u32 = 10;
const S1_POST_DONE_SOAK_SECS: u64 = 35;
const SERVER_INSTALL_TIMEOUT_SECS: u64 = 600;

const HARNESS_JVM_ERROR_MARKERS: &[&str] = &[
    "Unable to access jarfile",
    "Could not find or load main class",
    "UnsupportedClassVersionError",
    "Invalid or corrupt jarfile",
    "Invalid maximum heap size",
    "Unrecognized option",
    "Error: could not open",
    "Error occurred during initialization of VM",
    "Could not reserve enough space",
    "Error: Could not create the Java Virtual Machine",
    "NoClassDefFoundError: cpw/mods/bootstraplauncher",
    "Invalid initial heap size",
    "cannot find the file specified",
    "is not recognized as an internal or external command",
];

const LOADER_BOOT_LINE_MARKERS: &[&str] = &[
    "[main/INFO]",
    "[main/WARN]",
    "[main/ERROR]",
    "[Server thread/",
    "ModLauncher",
    "NeoForge",
    "MinecraftForge",
    "Forge Mod Loader",
    "FabricLoader",
    "Loading Minecraft",
    "Quilt Loader",
    "Environment:",
    "Preparing level",
    "Starting minecraft server",
    "SpongePowered MIXIN",
    "fml.loading",
];

// Cached baseline results keyed by `(loader_slug|mc_version|loader_ver|java_exe|java_ver_line)`
static S1_BASELINE_CACHE: OnceLock<StdMutex<HashMap<String, (bool, String)>>> = OnceLock::new();

/// Strip Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`) so Java & mod-loader installers
/// never receive verbatim paths (which break JVM `@argfile` and Gradle/Forge path resolution).
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn abs_clean_path(path: &Path) -> PathBuf {
    let cleaned = strip_verbatim_prefix(path);
    if cleaned.is_absolute() {
        cleaned
    } else if let Ok(cwd) = std::env::current_dir() {
        strip_verbatim_prefix(&cwd.join(cleaned))
    } else {
        cleaned
    }
}

/// Kill the entire process tree cleanly on timeout or cancel (Windows `taskkill /F /T`, Unix `pkill -P` + kill).
async fn kill_process_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let mut tk = Command::new("taskkill");
            tk.args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x0800_0000);
            let _ = tokio::time::timeout(Duration::from_secs(4), tk.status()).await;
        }
        #[cfg(not(windows))]
        {
            let mut pk = Command::new("pkill");
            pk.args(["-9", "-P", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let _ = tokio::time::timeout(Duration::from_secs(2), pk.status()).await;
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

fn required_java_major_for_mc(mc_version: &str) -> u32 {
    let t = parse_mc_tuple(mc_version);
    if t.0 >= 26 || t >= (1, 20, 5) || t == (0, 0, 0) {
        21
    } else if t >= (1, 18, 0) {
        17
    } else if t >= (1, 17, 0) {
        16
    } else {
        8
    }
}

fn parse_java_major_from_version_output(text: &str) -> Option<u32> {
    let re = Regex::new(r#"(?i)(?:version\s+"|openjdk\s+|java\s+)(\d+)(?:\.(\d+))?"#).ok()?;
    for cap in re.captures_iter(text) {
        let first = cap.get(1)?.as_str().parse::<u32>().ok()?;
        if first == 1 {
            if let Some(second) = cap.get(2).and_then(|m| m.as_str().parse::<u32>().ok()) {
                return Some(second);
            }
        }
        return Some(first);
    }
    None
}

/// Verify Java executable exists and run `<java_exe> -version`, returning `(full_output, major)`.
async fn probe_java_executable(java_exe: &Path) -> Result<(String, u32), String> {
    let clean = abs_clean_path(java_exe);
    if !clean.is_file() {
        return Err(format!("Java executable does not exist: {}", clean.display()));
    }
    let mut cmd = Command::new(&clean);
    cmd.arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .map_err(|_| format!("Timed out running `{} -version`", clean.display()))?
        .map_err(|e| format!("Failed executing `{}`: {e}", clean.display()))?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = format!(
        "exit_code: {:?}\n{}\n{}",
        out.status.code(),
        stderr.trim(),
        stdout.trim()
    )
    .trim()
    .to_string();

    if !out.status.success() {
        return Err(format!(
            "`{} -version` exited with {:?}: {}",
            clean.display(),
            out.status.code(),
            stderr.trim()
        ));
    }
    let major = parse_java_major_from_version_output(&combined).unwrap_or(0);
    Ok((combined, major))
}

fn pick_free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(25566)
}

fn format_command_txt(
    exe: &Path,
    args: &[String],
    cwd: &Path,
    env_overrides: &[(&str, &str)],
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("executable: {}", exe.display()));
    lines.push(format!("working_dir: {}", cwd.display()));
    if env_overrides.is_empty() {
        lines.push("env_overrides: (none)".to_string());
    } else {
        lines.push("env_overrides:".to_string());
        for (k, v) in env_overrides {
            lines.push(format!("  {k}={v}"));
        }
    }
    lines.push("arguments:".to_string());
    for a in args {
        lines.push(format!("  {a}"));
    }
    lines.join("\n")
}

fn format_command_oneline(exe: &Path, args: &[String], cwd: &Path) -> String {
    let exe_s = exe.display().to_string();
    let exe_fmt = if exe_s.contains(' ') {
        format!("\"{exe_s}\"")
    } else {
        exe_s
    };
    let arg_s: Vec<String> = args
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect();
    format!("[cwd: {}] {} {}", cwd.display(), exe_fmt, arg_s.join(" "))
}

fn list_server_dir_snapshot(server_dir: &Path) -> String {
    let mut out = Vec::new();
    out.push(format!("=== {} ===", server_dir.display()));
    if let Ok(entries) = fs::read_dir(server_dir) {
        let mut items: Vec<String> = entries
            .flatten()
            .map(|e| {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if p.is_dir() {
                    format!("  [DIR]  {name}/")
                } else {
                    let sz = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    format!("  [FILE] {name} ({sz} bytes)")
                }
            })
            .collect();
        items.sort();
        out.extend(items);
    } else {
        out.push("  (directory missing or unreadable)".to_string());
    }

    let mods_dir = server_dir.join("mods");
    if mods_dir.is_dir() {
        out.push("\n=== mods/ ===".to_string());
        if let Ok(entries) = fs::read_dir(&mods_dir) {
            let mut jars: Vec<String> = entries
                .flatten()
                .map(|e| {
                    let sz = fs::metadata(e.path()).map(|m| m.len()).unwrap_or(0);
                    format!("  {} ({sz} bytes)", e.file_name().to_string_lossy())
                })
                .collect();
            jars.sort();
            out.push(format!("  ({} files)", jars.len()));
            for j in jars.into_iter().take(120) {
                out.push(j);
            }
        }
    }

    let lib_roots = [
        "libraries/net/neoforged/neoforge",
        "libraries/net/neoforged/forge",
        "libraries/net/minecraftforge/forge",
    ];
    for rel in lib_roots {
        let p = server_dir.join(rel);
        if p.is_dir() {
            out.push(format!("\n=== {rel}/ ==="));
            if let Ok(entries) = fs::read_dir(&p) {
                for e in entries.flatten() {
                    let vdir = e.path();
                    let vname = e.file_name().to_string_lossy().to_string();
                    let has_win = vdir.join("win_args.txt").is_file();
                    let has_unix = vdir.join("unix_args.txt").is_file();
                    out.push(format!("  {vname}/ (win_args={has_win}, unix_args={has_unix})"));
                }
            }
        }
    }

    out.join("\n")
}

fn first_nonempty_lines(text: &str, max_lines: usize) -> Vec<String> {
    text.lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty())
        .take(max_lines)
        .map(|l| l.chars().take(240).collect())
        .collect()
}

/// Normalize error lines (strip timestamps, hex addresses, line numbers) and hash into a stable
/// signature so duplicate consecutive failures stop the repair loop immediately.
pub fn compute_failure_signature(
    classification: &str,
    failure_markers: &[String],
    exception_chain: &[String],
    culprit_mod_ids: &[String],
    parsed_constraints: &[ConstraintFailure],
    stderr_preview: &[String],
) -> String {
    let re_ts = Regex::new(r"\[\d{2}:\d{2}:\d{2}(?:\.\d+)?\]|\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}").ok();
    let re_hex = Regex::new(r"0x[0-9a-fA-F]+|@[0-9a-fA-F]{4,}").ok();
    let re_line = Regex::new(r":\d+\)").ok();

    let norm = |s: &str| -> String {
        let mut t = s.trim().to_ascii_lowercase();
        if let Some(ref r) = re_ts {
            t = r.replace_all(&t, "").to_string();
        }
        if let Some(ref r) = re_hex {
            t = r.replace_all(&t, "@hex").to_string();
        }
        if let Some(ref r) = re_line {
            t = r.replace_all(&t, ":N)").to_string();
        }
        t.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let mut parts: Vec<String> = Vec::new();
    parts.push(classification.to_string());

    let mut sorted_markers: Vec<String> = failure_markers.iter().map(|s| norm(s)).collect();
    sorted_markers.sort();
    sorted_markers.dedup();
    parts.extend(sorted_markers);

    let mut sorted_culprits: Vec<String> = culprit_mod_ids.iter().map(|s| norm(s)).collect();
    sorted_culprits.sort();
    sorted_culprits.dedup();
    parts.extend(sorted_culprits);

    let mut sorted_constraints: Vec<String> = parsed_constraints
        .iter()
        .map(|c| norm(&format!("{}:{}:{}", c.mod_id, c.dependency, c.required_range)))
        .collect();
    sorted_constraints.sort();
    sorted_constraints.dedup();
    parts.extend(sorted_constraints);

    for e in exception_chain.iter().take(6) {
        parts.push(norm(e));
    }
    if parts.len() <= 1 {
        for s in stderr_preview.iter().take(6) {
            parts.push(norm(s));
        }
    }

    let joined = parts.join("\n");
    let mut h = <Sha1 as sha1::Digest>::new();
    <Sha1 as sha1::Digest>::update(&mut h, joined.as_bytes());
    let full_hex = format!("{:x}", <Sha1 as sha1::Digest>::finalize(h));
    full_hex[..16].to_string()
}

/// Pure result classifier for S1/S2 smoke tests:
/// Returns `(classification, human_summary)` where `classification` is `"PASS"`, `"PACK_ERROR"`, or `"HARNESS_ERROR"`.
pub fn classify_s1_result(
    saw_done: bool,
    timed_out: bool,
    duration_secs: f64,
    exit_code: Option<i32>,
    stdout_text: &str,
    stderr_text: &str,
    has_crash_report: bool,
    failure_markers: &[String],
    parsed_constraints: &[ConstraintFailure],
    staged_count: usize,
    kind_label: &str,
) -> (&'static str, String) {
    let combined = format!("{stdout_text}\n{stderr_text}");
    let stderr_first = first_nonempty_lines(stderr_text, 3).join(" | ");
    let stdout_first = first_nonempty_lines(stdout_text, 3).join(" | ");
    let first_diag = if !stderr_first.is_empty() {
        stderr_first
    } else if !stdout_first.is_empty() {
        stdout_first
    } else {
        format!("process exited with code {:?} and produced no output", exit_code)
    };

    // 1. PASS: reached loader's "Done (...)" without crash or error markers
    if saw_done
        && !timed_out
        && !has_crash_report
        && failure_markers.is_empty()
        && parsed_constraints.is_empty()
    {
        return (
            "PASS",
            format!("{kind_label} booted cleanly ('Done') in {duration_secs:.1}s ({staged_count} JARs)."),
        );
    }

    // 2. Known JVM / launch harness errors in stderr or stdout -> HARNESS_ERROR
    let has_jvm_harness_err = HARNESS_JVM_ERROR_MARKERS
        .iter()
        .any(|m| combined.contains(m));
    if has_jvm_harness_err {
        return (
            "HARNESS_ERROR",
            format!("Test environment problem: {first_diag}"),
        );
    }

    // 3. Timed out with zero output at all -> HARNESS_ERROR
    if timed_out && stdout_text.trim().is_empty() && stderr_text.trim().is_empty() {
        return (
            "HARNESS_ERROR",
            format!("Test environment problem: server timed out after {duration_secs:.0}s with no stdout/stderr output."),
        );
    }

    // 4. PACK_ERROR if explicit loader/mod loading errors or crash report exist
    if !failure_markers.is_empty() || !parsed_constraints.is_empty() || has_crash_report {
        let reason = if !parsed_constraints.is_empty() {
            let first_c = &parsed_constraints[0];
            format!(
                "{} requires {} {} (actual: {})",
                first_c.mod_id, first_c.dependency, first_c.required_range, first_c.actual_version
            )
        } else if !failure_markers.is_empty() {
            failure_markers.join(", ")
        } else {
            "generated a crash report".to_string()
        };
        return (
            "PACK_ERROR",
            format!("{kind_label} failed ({duration_secs:.1}s): {reason}"),
        );
    }

    // 5. Exited under ~5s without any loader log lines -> HARNESS_ERROR (never blame a mod!)
    let saw_loader_lines = LOADER_BOOT_LINE_MARKERS
        .iter()
        .any(|m| combined.contains(m));
    if !saw_loader_lines && (duration_secs < 5.0 || (stdout_text.trim().is_empty() && stderr_text.trim().is_empty())) {
        return (
            "HARNESS_ERROR",
            format!("Test environment problem ({duration_secs:.1}s, code {:?}): {first_diag}", exit_code),
        );
    }

    // 6. Otherwise the loader actually started booting and failed/timed out -> PACK_ERROR
    if timed_out {
        return (
            "PACK_ERROR",
            format!("{kind_label} timed out after {duration_secs:.0}s without reaching 'Done'."),
        );
    }
    (
        "PACK_ERROR",
        format!("{kind_label} exited early (code {:?}) after {duration_secs:.1}s: {first_diag}", exit_code),
    )
}

#[derive(Debug, Clone)]
enum CachedServerLaunch {
    /// Modern NeoForge / Forge 1.17+: launched with `java @user_jvm_args.txt @<rel_arg_file> nogui`
    ArgFile { rel_arg_file: String },
    /// Fabric / Quilt / Legacy Forge <= 1.16: launched with `java -Xmx... -Xms... -jar <rel_jar_name> nogui`
    Jar { rel_jar_name: String },
}

fn build_s1_launch_args(launch: &CachedServerLaunch, server_ram_mb: u64) -> Vec<String> {
    let ram_mb = server_ram_mb.clamp(1024, 8192);
    match launch {
        CachedServerLaunch::ArgFile { rel_arg_file } => vec![
            "@user_jvm_args.txt".to_string(),
            format!("@{rel_arg_file}"),
            "nogui".to_string(),
        ],
        CachedServerLaunch::Jar { rel_jar_name } => vec![
            format!("-Xmx{ram_mb}M"),
            "-Xms512M".to_string(),
            "-Djava.awt.headless=true".to_string(),
            "-jar".to_string(),
            rel_jar_name.clone(),
            "nogui".to_string(),
        ],
    }
}

/// Find the official `win_args.txt` (Windows) or `unix_args.txt` (Linux/macOS) relative to `server_dir`.
fn find_forge_args_file_rel(
    server_dir: &Path,
    loader_slug: &str,
    mc_version: &str,
    loader_version: Option<&str>,
) -> Option<String> {
    let target_name = if cfg!(windows) { "win_args.txt" } else { "unix_args.txt" };

    // 1. Check exact expected version directory first
    if let Some(lv) = loader_version.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let clean_lv = lv.strip_prefix("neoforge-").unwrap_or(lv);
        let exact_candidates = if loader_slug == "neoforge" {
            vec![
                format!("libraries/net/neoforged/neoforge/{clean_lv}/{target_name}"),
                format!("libraries/net/neoforged/forge/{mc_version}-{clean_lv}/{target_name}"),
                format!("libraries/net/neoforged/forge/{clean_lv}/{target_name}"),
            ]
        } else {
            let full = if clean_lv.starts_with(&format!("{mc_version}-")) {
                clean_lv.to_string()
            } else {
                format!("{mc_version}-{clean_lv}")
            };
            vec![format!("libraries/net/minecraftforge/forge/{full}/{target_name}")]
        };
        for rel in exact_candidates {
            if server_dir.join(&rel).is_file() {
                return Some(rel);
            }
        }
    }

    // 2. Fallback scan of loader library directories
    let rel_roots: &[&str] = if loader_slug == "neoforge" {
        &["libraries/net/neoforged/neoforge", "libraries/net/neoforged/forge"]
    } else {
        &["libraries/net/minecraftforge/forge"]
    };
    for rel_root in rel_roots {
        let abs_root = server_dir.join(rel_root);
        let Ok(entries) = fs::read_dir(&abs_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let cand = entry.path().join(target_name);
            if cand.is_file() {
                let ver_dir = entry.file_name().to_string_lossy().to_string();
                return Some(format!("{rel_root}/{ver_dir}/{target_name}"));
            }
        }
    }
    None
}

fn find_legacy_forge_server_jar_rel(server_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(server_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let low = name.to_ascii_lowercase();
        if low.ends_with(".jar")
            && (low.starts_with("forge-") || low.starts_with("neoforge-"))
            && !low.contains("installer")
        {
            return Some(name);
        }
    }
    None
}

/// Run an installer JVM process (NeoForge / Forge / Quilt) inside `cwd` with concurrent stdout/stderr
/// reading (preventing pipe deadlock), up to 10 minutes timeout, and process-tree kill on timeout/cancel.
async fn run_installer_subprocess(
    java_exe: &Path,
    args: &[String],
    cwd: &Path,
    label: &str,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(String, String), String> {
    let mut cmd = Command::new(java_exe);
    cmd.current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning {label} installer (`{}`): {e}", java_exe.display()))?;

    let (tx, mut rx) = mpsc::unbounded_channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_out.send((false, line));
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_err.send((true, line));
            }
        });
    }
    drop(tx);

    let mut out_lines: Vec<String> = Vec::new();
    let mut err_lines: Vec<String> = Vec::new();
    let start_ts = Instant::now();
    let deadline = start_ts + Duration::from_secs(SERVER_INSTALL_TIMEOUT_SECS);
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut last_emit = Instant::now();
    let mut exit_status: Option<std::process::ExitStatus> = None;

    loop {
        tokio::select! {
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some((is_err, line)) => {
                        if is_err {
                            err_lines.push(line);
                        } else {
                            if last_emit.elapsed() >= Duration::from_secs(2) {
                                last_emit = Instant::now();
                                let short: String = line.trim().chars().take(72).collect();
                                emit_progress(
                                    app,
                                    &format!("Installing {label} test server ({:.0}s): {short}", start_ts.elapsed().as_secs_f64()),
                                    0.80,
                                );
                            }
                            out_lines.push(line);
                        }
                    }
                    None => {
                        if let Ok(st) = child.wait().await {
                            exit_status = Some(st);
                        }
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    kill_process_tree(&mut child).await;
                    return Err("Generation cancelled by user.".to_string());
                }
                if let Ok(Some(st)) = child.try_wait() {
                    exit_status = Some(st);
                    while let Ok((is_err, line)) = rx.try_recv() {
                        if is_err { err_lines.push(line); } else { out_lines.push(line); }
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    kill_process_tree(&mut child).await;
                    return Err(format!("{label} --installServer timed out after {SERVER_INSTALL_TIMEOUT_SECS}s"));
                }
            }
        }
    }

    let stdout_str = out_lines.join("\n");
    let stderr_str = err_lines.join("\n");
    let _ = fs::write(cwd.join("installer-stdout.log"), &stdout_str);
    let _ = fs::write(cwd.join("installer-stderr.log"), &stderr_str);

    let ok = exit_status.map(|s| s.success()).unwrap_or(false);
    if !ok {
        let preview = first_nonempty_lines(&stderr_str, 6)
            .into_iter()
            .chain(first_nonempty_lines(&stdout_str, 4))
            .take(6)
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!(
            "{label} server installer exited with code {:?}: {preview}",
            exit_status.and_then(|s| s.code())
        ));
    }

    Ok((stdout_str, stderr_str))
}

/// Provision and cache ONE test server per `(loader, mc_version, loader_version)` in
/// `<game_dir>/cache/test-servers/<key>/`. Reuses it across runs without reinstalling.
async fn prepare_cached_server_runtime(
    client: &Client,
    game_dir: &str,
    mc_version: &str,
    loader: &str,
    loader_version: Option<&str>,
    java_exe: &Path,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(PathBuf, CachedServerLaunch), String> {
    let loader_slug = modrinth_loader_slug(loader);
    let lv_clean = loader_version.map(|s| s.trim()).filter(|s| !s.is_empty());
    let cache_key_name = match lv_clean {
        Some(lv) => format!("{loader_slug}-{mc_version}-{lv}"),
        None => format!("{loader_slug}-{mc_version}"),
    };
    let cache_dir = abs_clean_path(
        &PathBuf::from(game_dir)
            .join("cache")
            .join("test-servers")
            .join(sanitize_instance_name(&cache_key_name)),
    );
    fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("Failed creating cached test-server dir `{}`: {e}", cache_dir.display()))?;

    check_cancelled(cancel)?;

    match loader_slug {
        "fabric" => {
            let launch_jar = cache_dir.join("fabric-server-launch.jar");
            if !is_valid_jar_zip(&launch_jar) {
                emit_progress(app, &format!("Downloading Fabric {mc_version} test server..."), 0.80);
                let loader_list: Value = client
                    .get(format!("https://meta.fabricmc.net/v2/versions/loader/{mc_version}"))
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .map_err(|e| format!("Fabric Meta API error: {e}"))?
                    .json()
                    .await
                    .map_err(|e| format!("Invalid Fabric loader JSON: {e}"))?;
                let arr = loader_list
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(|| format!("No Fabric loader available for {mc_version}"))?;
                let chosen_loader = lv_clean
                    .or_else(|| {
                        arr.iter()
                            .find(|x| x.pointer("/loader/stable").and_then(|b| b.as_bool()) == Some(true))
                            .or_else(|| arr.first())
                            .and_then(|x| x.pointer("/loader/version").and_then(|v| v.as_str()))
                    })
                    .ok_or_else(|| "Could not determine Fabric loader version".to_string())?;

                let inst_list: Value = client
                    .get("https://meta.fabricmc.net/v2/versions/installer")
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .map_err(|e| format!("Fabric installer API error: {e}"))?
                    .json()
                    .await
                    .map_err(|e| format!("Invalid Fabric installer JSON: {e}"))?;
                let chosen_inst = inst_list
                    .as_array()
                    .and_then(|a| {
                        a.iter()
                            .find(|x| x.get("stable").and_then(|b| b.as_bool()) == Some(true))
                            .or_else(|| a.first())
                    })
                    .and_then(|x| x.get("version").and_then(|v| v.as_str()))
                    .unwrap_or("1.0.1");

                let server_jar_url = format!(
                    "https://meta.fabricmc.net/v2/versions/loader/{mc_version}/{chosen_loader}/{chosen_inst}/server/jar"
                );
                download_file_atomic(client, &server_jar_url, &launch_jar, None, None, 2).await?;
            }
            Ok((
                cache_dir,
                CachedServerLaunch::Jar {
                    rel_jar_name: "fabric-server-launch.jar".to_string(),
                },
            ))
        }
        "quilt" => {
            let launch_jar = cache_dir.join("quilt-server-launch.jar");
            if !is_valid_jar_zip(&launch_jar) {
                emit_progress(app, &format!("Installing Quilt {mc_version} test server (one-time)..."), 0.80);
                let xml = client
                    .get("https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/maven-metadata.xml")
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .map_err(|e| format!("Quilt installer metadata error: {e}"))?
                    .text()
                    .await
                    .map_err(|e| format!("Quilt installer metadata read error: {e}"))?;
                let versions = parse_maven_xml_versions(&xml);
                let ver = versions
                    .last()
                    .cloned()
                    .ok_or_else(|| "No Quilt installer version found".to_string())?;
                let inst_jar = cache_dir.join("quilt-installer.jar");
                let url = format!(
                    "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/{ver}/quilt-installer-{ver}.jar"
                );
                download_file_atomic(client, &url, &inst_jar, None, None, 2).await?;

                let mut iargs = vec![
                    "-jar".to_string(),
                    "quilt-installer.jar".to_string(),
                    "install".to_string(),
                    "server".to_string(),
                    mc_version.to_string(),
                ];
                if let Some(lv) = lv_clean {
                    iargs.push(lv.to_string());
                }
                iargs.push("--download-server".to_string());
                iargs.push(format!("--install-dir={}", cache_dir.display()));

                run_installer_subprocess(java_exe, &iargs, &cache_dir, "Quilt", cancel, app).await?;
                if !is_valid_jar_zip(&launch_jar) {
                    return Err("Quilt server installer completed but quilt-server-launch.jar is missing.".to_string());
                }
            }
            Ok((
                cache_dir,
                CachedServerLaunch::Jar {
                    rel_jar_name: "quilt-server-launch.jar".to_string(),
                },
            ))
        }
        "forge" | "neoforge" => {
            let is_neo = loader_slug == "neoforge";
            let is_modern = is_neo || parse_mc_tuple(mc_version) >= (1, 17, 0);
            let label = if is_neo { "NeoForge" } else { "Forge" };

            if is_modern {
                if let Some(rel_arg) = find_forge_args_file_rel(&cache_dir, loader_slug, mc_version, lv_clean) {
                    return Ok((cache_dir, CachedServerLaunch::ArgFile { rel_arg_file: rel_arg }));
                }
            } else if let Some(rel_jar) = find_legacy_forge_server_jar_rel(&cache_dir) {
                return Ok((cache_dir, CachedServerLaunch::Jar { rel_jar_name: rel_jar }));
            }

            emit_progress(
                app,
                &format!("Provisioning cached {label} {mc_version} test server (one-time, may take a few minutes)..."),
                0.80,
            );
            let (resolved_ver, installer_url) = if is_neo {
                resolve_neoforge_installer_url(client, mc_version, lv_clean).await?
            } else {
                resolve_forge_installer_url(client, mc_version, lv_clean).await?
            };
            check_cancelled(cancel)?;

            let inst_filename = if is_neo {
                format!("neoforge-{resolved_ver}-installer.jar")
            } else {
                format!("forge-{resolved_ver}-installer.jar")
            };
            let inst_jar = cache_dir.join(&inst_filename);
            if !is_valid_jar_zip(&inst_jar) {
                download_file_atomic(client, &installer_url, &inst_jar, None, None, 2).await?;
            }

            let iargs = vec![
                "-jar".to_string(),
                inst_filename,
                "--installServer".to_string(),
            ];
            run_installer_subprocess(java_exe, &iargs, &cache_dir, label, cancel, app).await?;

            if is_modern {
                let rel_arg = find_forge_args_file_rel(
                    &cache_dir,
                    loader_slug,
                    mc_version,
                    Some(&resolved_ver),
                )
                .or_else(|| find_forge_args_file_rel(&cache_dir, loader_slug, mc_version, lv_clean))
                .ok_or_else(|| {
                    let arg_name = if cfg!(windows) { "win_args.txt" } else { "unix_args.txt" };
                    format!(
                        "{label} --installServer finished, but expected {arg_name} was not found under {}/libraries/.",
                        cache_dir.display()
                    )
                })?;
                return Ok((cache_dir, CachedServerLaunch::ArgFile { rel_arg_file: rel_arg }));
            }

            // Legacy Forge (<= 1.16.5) launches the forge server jar directly
            let rel_jar = find_legacy_forge_server_jar_rel(&cache_dir).ok_or_else(|| {
                format!(
                    "{label} --installServer finished, but no legacy forge server JAR was found in {}.",
                    cache_dir.display()
                )
            })?;
            Ok((cache_dir, CachedServerLaunch::Jar { rel_jar_name: rel_jar }))
        }
        _ => Err(format!("Unsupported server smoke-test loader: {loader}")),
    }
}

fn wipe_ephemeral_server_dirs(server_dir: &Path) {
    for sub in ["mods", "config", "world", "logs", "crash-reports"] {
        let p = server_dir.join(sub);
        if p.is_dir() {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

async fn ensure_mod_jar_in_cache(
    client: &Client,
    m: &AiModCandidate,
    jar_cache_dir: &Path,
) -> Result<PathBuf, String> {
    if m.download_url.is_empty() || m.filename.is_empty() {
        return Err(format!("Missing download metadata for {}", m.title));
    }
    let dest = jar_cache_dir.join(format!("{}__{}", m.project_id, m.filename));
    if dest.is_file() && fs::metadata(&dest).map(|x| x.len()).unwrap_or(0) > 0 {
        return Ok(dest);
    }
    let sha1_opt = if m.sha1.is_empty() { None } else { Some(m.sha1.as_str()) };
    let sz_opt = if m.file_size == 0 { None } else { Some(m.file_size) };
    download_file_atomic(client, &m.download_url, &dest, sha1_opt, sz_opt, 2).await?;
    Ok(dest)
}

fn make_harness_error_attempt(
    attempt_num: u32,
    kind_label: &str,
    attempt_dir: &Path,
    command_display: String,
    java_ver_out: String,
    err_msg: String,
    duration_secs: f64,
) -> SmokeTestAttempt {
    let _ = fs::create_dir_all(attempt_dir);
    let stderr_path = attempt_dir.join("server-stderr.log");
    let _ = fs::write(&stderr_path, &err_msg);
    if !attempt_dir.join("java-version.txt").is_file() {
        let _ = fs::write(attempt_dir.join("java-version.txt"), &java_ver_out);
    }
    if !attempt_dir.join("command.txt").is_file() {
        let _ = fs::write(attempt_dir.join("command.txt"), &command_display);
    }
    let stderr_preview = first_nonempty_lines(&err_msg, 15);
    let summary = format!(
        "Test environment problem: {}",
        stderr_preview
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let sig = compute_failure_signature("HARNESS_ERROR", &[], &[], &[], &[], &stderr_preview);
    SmokeTestAttempt {
        attempt: attempt_num,
        kind: kind_label.to_string(),
        classification: "HARNESS_ERROR".to_string(),
        passed: false,
        duration_secs,
        exit_code: None,
        timed_out: false,
        summary,
        log_file: stderr_path.to_string_lossy().to_string(),
        attempt_dir: attempt_dir.to_string_lossy().to_string(),
        command_display,
        java_version_output: java_ver_out,
        stderr_preview,
        stdout_preview: Vec::new(),
        failure_signature: sig,
        crash_report_file: None,
        failure_markers: Vec::new(),
        exception_chain: Vec::new(),
        culprit_mod_ids: Vec::new(),
        parsed_constraints: Vec::new(),
    }
}

/// S1 — Headless Server Smoke Test (no GPU, 180s timeout, cached server dir in
/// `<game_dir>/cache/test-servers/<key>/`, full per-attempt diagnostics in
/// `<game_dir>/logs/ai-modpack/<run>/attempt-<N>/`).
/// Writes `eula.txt` ONLY when `config.ai_eula_accepted && config.ai_allow_test_server`.
async fn run_server_smoke_test_s1(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    loader_version: Option<&str>,
    content_mods: &[AiModCandidate],
    libraries: &[AiModCandidate],
    jar_cache_dir: &Path,
    log_session_dir: &Path,
    attempt_num: u32,
    kind_label: &str,
    class_index: Option<&ClassIndex>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<SmokeTestAttempt, String> {
    let start_total = Instant::now();
    let attempt_dir = abs_clean_path(&log_session_dir.join(format!("attempt-{attempt_num}")));
    let _ = fs::create_dir_all(&attempt_dir);

    if !config.ai_allow_test_server || !config.ai_eula_accepted {
        return Ok(SmokeTestAttempt {
            attempt: attempt_num,
            kind: kind_label.to_string(),
            classification: "NOT_TESTED".to_string(),
            passed: false,
            duration_secs: 0.0,
            exit_code: None,
            timed_out: false,
            summary: "Not tested: test server disabled or Minecraft EULA not accepted.".to_string(),
            log_file: String::new(),
            attempt_dir: attempt_dir.to_string_lossy().to_string(),
            command_display: String::new(),
            java_version_output: String::new(),
            stderr_preview: Vec::new(),
            stdout_preview: Vec::new(),
            failure_signature: String::new(),
            crash_report_file: None,
            failure_markers: Vec::new(),
            exception_chain: Vec::new(),
            culprit_mod_ids: Vec::new(),
            parsed_constraints: Vec::new(),
        });
    }
    check_cancelled(cancel)?;

    // 1. Resolve Java using the exact same resolver as game launch, strip verbatim prefix, verify `java -version`
    let req_major = required_java_major_for_mc(mc_version);
    let java_info = match resolve_java(
        client,
        &config.game_dir,
        mc_version,
        mc_version,
        &config.java_mode,
        &config.java_custom_path,
        true,
        app,
    )
    .await
    {
        Ok(info) => info,
        Err(e) => {
            let msg = format!("Failed resolving Java {req_major} runtime: {e}");
            return Ok(make_harness_error_attempt(
                attempt_num,
                kind_label,
                &attempt_dir,
                format!("resolve_java(mode={}, custom={})", config.java_mode, config.java_custom_path),
                msg.clone(),
                msg,
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };
    let java_exe = abs_clean_path(&console_java_sibling(Path::new(&java_info.path)));

    let (java_ver_out, detected_major) = match probe_java_executable(&java_exe).await {
        Ok(pair) => pair,
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                kind_label,
                &attempt_dir,
                format!("{} -version", java_exe.display()),
                e.clone(),
                e,
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };
    let _ = fs::write(attempt_dir.join("java-version.txt"), &java_ver_out);

    let java_major_ok = if req_major >= 21 {
        detected_major >= 21
    } else if req_major == 17 {
        detected_major >= 17
    } else if req_major == 16 {
        detected_major >= 16
    } else {
        detected_major == 8 || detected_major == 11
    };
    if detected_major > 0 && !java_major_ok {
        let msg = format!(
            "Java version mismatch for Minecraft {mc_version}: required Java {req_major}, but `{}` reported Java {detected_major}.\n{java_ver_out}",
            java_exe.display()
        );
        return Ok(make_harness_error_attempt(
            attempt_num,
            kind_label,
            &attempt_dir,
            format!("{} -version", java_exe.display()),
            java_ver_out,
            msg,
            start_total.elapsed().as_secs_f64(),
        ));
    }

    // 2. Provision / reuse cached server directory `<game_dir>/cache/test-servers/<key>/`
    let (server_dir, server_launch) = match prepare_cached_server_runtime(
        client,
        &config.game_dir,
        mc_version,
        loader,
        loader_version,
        &java_exe,
        cancel,
        app,
    )
    .await
    {
        Ok(res) => res,
        Err(e) if e.to_lowercase().contains("cancelled") => return Err(e),
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                kind_label,
                &attempt_dir,
                format!("provision_test_server({loader} {mc_version} {:?})", loader_version),
                java_ver_out,
                e,
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };

    check_cancelled(cancel)?;

    // 3. Wipe only ephemeral folders between attempts (`mods/`, `config/`, `world/`, `logs/`, `crash-reports/`)
    wipe_ephemeral_server_dirs(&server_dir);
    let mods_dir = server_dir.join("mods");
    if let Err(e) = fs::create_dir_all(&mods_dir) {
        return Ok(make_harness_error_attempt(
            attempt_num,
            kind_label,
            &attempt_dir,
            format!("mkdir {}", mods_dir.display()),
            java_ver_out,
            format!("Failed creating server mods dir: {e}"),
            start_total.elapsed().as_secs_f64(),
        ));
    }

    let mut staged_count = 0usize;
    let mut seen_names: HashSet<String> = HashSet::new();
    for m in content_mods {
        if m.side.eq_ignore_ascii_case("client") {
            continue;
        }
        check_cancelled(cancel)?;
        if let Ok(cached_jar) = ensure_mod_jar_in_cache(client, m, jar_cache_dir).await {
            if seen_names.insert(m.filename.to_ascii_lowercase()) {
                let _ = fs::copy(&cached_jar, mods_dir.join(&m.filename));
                staged_count += 1;
            }
        }
    }
    for lib in libraries {
        check_cancelled(cancel)?;
        if let Ok(cached_jar) = ensure_mod_jar_in_cache(client, lib, jar_cache_dir).await {
            if seen_names.insert(lib.filename.to_ascii_lowercase()) {
                let _ = fs::copy(&cached_jar, mods_dir.join(&lib.filename));
                staged_count += 1;
            }
        }
    }

    // 4. Write eula.txt (consented), user_jvm_args.txt, and server.properties with random free port
    if let Err(e) = fs::write(server_dir.join("eula.txt"), "eula=true\n") {
        return Ok(make_harness_error_attempt(
            attempt_num,
            kind_label,
            &attempt_dir,
            format!("write {}/eula.txt", server_dir.display()),
            java_ver_out,
            format!("Failed writing eula.txt: {e}"),
            start_total.elapsed().as_secs_f64(),
        ));
    }

    let server_ram_mb = if config.ai_server_ram_mb >= 1024 {
        config.ai_server_ram_mb.clamp(1024, 8192)
    } else {
        3072
    };
    let user_jvm_args = format!("-Xmx{server_ram_mb}M\n-Xms512M\n-Djava.awt.headless=true\n");
    let _ = fs::write(server_dir.join("user_jvm_args.txt"), &user_jvm_args);

    let free_port = pick_free_tcp_port();
    let server_props = format!(
        "\
online-mode=false
server-port={free_port}
enable-rcon=false
enable-query=false
max-players=1
view-distance=2
simulation-distance=2
spawn-protection=0
max-tick-time=-1
level-type=minecraft\\:flat
generate-structures=false
sync-chunk-writes=false
motd=flyLauncher Smoke Test
"
    );
    let _ = fs::write(server_dir.join("server.properties"), server_props);

    let args = build_s1_launch_args(&server_launch, server_ram_mb);
    let command_txt = format_command_txt(&java_exe, &args, &server_dir, &[]);
    let command_display = format_command_oneline(&java_exe, &args, &server_dir);
    let _ = fs::write(attempt_dir.join("command.txt"), &command_txt);

    emit_progress(
        app,
        &format!("Test server boot ({kind_label} #{attempt_num}, {staged_count} JARs, port {free_port})..."),
        0.84,
    );

    let start_ts = Instant::now();
    let mut cmd = Command::new(&java_exe);
    cmd.current_dir(&server_dir)
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::write(
                attempt_dir.join("server-dir-listing.txt"),
                list_server_dir_snapshot(&server_dir),
            );
            return Ok(make_harness_error_attempt(
                attempt_num,
                kind_label,
                &attempt_dir,
                command_display,
                java_ver_out,
                format!("Failed spawning test server JVM: {e}"),
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_out.send((false, line));
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_err.send((true, line));
            }
        });
    }
    drop(tx);

    let mut stdin_opt = child.stdin.take();
    let mut stdout_lines: Vec<String> = Vec::new();
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut saw_done_at: Option<Instant> = None;
    let mut sent_list = false;
    let mut sent_save_all = false;
    let mut saw_fail_at: Option<Instant> = None;
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;
    let soak_secs = if kind_label == "S1_baseline" { 5 } else { S1_POST_DONE_SOAK_SECS };
    let deadline = Instant::now() + Duration::from_secs(S1_SERVER_TIMEOUT_SECS + soak_secs);
    let mut tick = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some((is_err, line)) => {
                        if !is_err
                            && saw_done_at.is_none()
                            && line.contains("Done (")
                            && (line.contains("For help") || line.contains("s)!"))
                        {
                            saw_done_at = Some(Instant::now());
                            emit_progress(
                                app,
                                &format!("Server reached 'Done' — soaking {soak_secs}s (list & save-all)..."),
                                0.86,
                            );
                        }
                        if saw_fail_at.is_none()
                            && (SMOKE_FAILURE_MARKERS.iter().any(|m| line.contains(m))
                                || HARNESS_JVM_ERROR_MARKERS.iter().any(|m| line.contains(m))
                                || line.contains("NoSuchMethodError")
                                || line.contains("NoClassDefFoundError")
                                || line.contains("AbstractMethodError")
                                || line.contains("IncompatibleClassChangeError")
                                || line.contains("Exception ticking world"))
                        {
                            saw_fail_at = Some(Instant::now());
                        }
                        if is_err {
                            stderr_lines.push(line);
                        } else {
                            stdout_lines.push(line);
                        }
                    }
                    None => {
                        if let Ok(st) = child.wait().await {
                            exit_code = st.code();
                        }
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    kill_process_tree(&mut child).await;
                    return Err("Generation cancelled by user.".to_string());
                }
                if let Ok(Some(st)) = child.try_wait() {
                    exit_code = st.code();
                    while let Ok((is_err, line)) = rx.try_recv() {
                        if !is_err && line.contains("Done (") {
                            saw_done_at.get_or_insert_with(Instant::now);
                        }
                        if is_err { stderr_lines.push(line); } else { stdout_lines.push(line); }
                    }
                    break;
                }
                if let Some(done_ts) = saw_done_at {
                    let el = done_ts.elapsed().as_secs();
                    if !sent_list && el >= (soak_secs / 2).max(2) {
                        sent_list = true;
                        if let Some(ref mut stdin) = stdin_opt {
                            let _ = stdin.write_all(b"list\n").await;
                            let _ = stdin.flush().await;
                        }
                    }
                    if !sent_save_all && el >= soak_secs.saturating_sub(6).max(3) {
                        sent_save_all = true;
                        if let Some(ref mut stdin) = stdin_opt {
                            let _ = stdin.write_all(b"save-all\n").await;
                            let _ = stdin.flush().await;
                        }
                    }
                    if el >= soak_secs {
                        break;
                    }
                }
                if let Some(fail_ts) = saw_fail_at {
                    if fail_ts.elapsed() >= Duration::from_millis(1800) {
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    break;
                }
            }
        }
    }
    let saw_done = saw_done_at.is_some();

    if exit_code.is_none() {
        if saw_done {
            if let Some(mut stdin) = stdin_opt.take() {
                let _ = stdin.write_all(b"stop\n").await;
                let _ = stdin.flush().await;
            }
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(st)) => exit_code = st.code(),
                _ => {
                    kill_process_tree(&mut child).await;
                }
            }
        } else {
            kill_process_tree(&mut child).await;
        }
    }

    // Drain any buffered output left in the channel
    while let Ok((is_err, line)) = rx.try_recv() {
        if is_err {
            stderr_lines.push(line);
        } else {
            stdout_lines.push(line);
        }
    }

    let duration_secs = start_ts.elapsed().as_secs_f64();
    let stdout_text = stdout_lines.join("\n");
    let stderr_text = stderr_lines.join("\n");

    // 5. Write complete diagnostics bundle to `<game_dir>/logs/ai-modpack/<run>/attempt-N/`
    let stdout_path = attempt_dir.join("server-stdout.log");
    let stderr_path = attempt_dir.join("server-stderr.log");
    let _ = fs::write(&stdout_path, &stdout_text);
    let _ = fs::write(&stderr_path, &stderr_text);

    let latest_src = server_dir.join("logs").join("latest.log");
    let latest_text = if latest_src.is_file() {
        let _ = fs::copy(&latest_src, attempt_dir.join("latest.log"));
        fs::read_to_string(&latest_src).unwrap_or_default()
    } else {
        String::new()
    };

    let _ = fs::write(
        attempt_dir.join("server-dir-listing.txt"),
        list_server_dir_snapshot(&server_dir),
    );

    let crash_src = find_newest_txt_in_dir(&server_dir.join("crash-reports"));
    let mut crash_saved: Option<String> = None;
    let crash_text = if let Some(ref cp) = crash_src {
        let dst = attempt_dir.join("crash-report.txt");
        let _ = fs::copy(cp, &dst);
        crash_saved = Some(dst.to_string_lossy().to_string());
        fs::read_to_string(cp).unwrap_or_default()
    } else {
        String::new()
    };

    let combined_for_analysis = if latest_text.len() > stdout_text.len() {
        format!("{latest_text}\n{stderr_text}")
    } else {
        format!("{stdout_text}\n{stderr_text}")
    };

    let (mut failure_markers, mut exception_chain, mut culprit_mod_ids, parsed_constraints) =
        analyze_smoke_log(&combined_for_analysis, &crash_text, content_mods);
    let empty_idx = ClassIndex::default();
    let idx_ref = class_index.unwrap_or(&empty_idx);
    let (sev_hits, sev_markers, sev_mods, _crit_cnt, major_cnt) =
        scan_log_severity_and_attribute(&combined_for_analysis, content_mods, idx_ref);
    for m in sev_markers {
        if !failure_markers.contains(&m) {
            failure_markers.push(m);
        }
    }
    for mid in sev_mods {
        if !culprit_mod_ids.contains(&mid) {
            culprit_mod_ids.push(mid);
        }
    }
    for h in sev_hits.iter().filter(|h| h.severity != LogSeverity::Minor).take(6) {
        if exception_chain.len() < 18 && !exception_chain.contains(&h.line) {
            exception_chain.push(h.line.clone());
        }
    }
    if major_cnt > 0 && major_cnt < MAJOR_ERROR_FAIL_THRESHOLD {
        exception_chain.push(format!("[INFO] {major_cnt} major recipe/datapack warning(s) below fail threshold ({MAJOR_ERROR_FAIL_THRESHOLD})."));
    }
    let has_crash = crash_saved.is_some();

    let (classification, summary) = classify_s1_result(
        saw_done,
        timed_out,
        duration_secs,
        exit_code,
        &stdout_text,
        &stderr_text,
        has_crash,
        &failure_markers,
        &parsed_constraints,
        staged_count,
        kind_label,
    );
    let passed = classification == "PASS";
    let stderr_preview = first_nonempty_lines(&stderr_text, 15);
    let stdout_preview = first_nonempty_lines(&stdout_text, 15);
    let failure_signature = if passed {
        String::new()
    } else {
        compute_failure_signature(
            classification,
            &failure_markers,
            &exception_chain,
            &culprit_mod_ids,
            &parsed_constraints,
            if !stderr_preview.is_empty() {
                &stderr_preview
            } else {
                &stdout_preview
            },
        )
    };

    let primary_log = if !stderr_text.trim().is_empty() && classification == "HARNESS_ERROR" {
        stderr_path
    } else if attempt_dir.join("latest.log").is_file() {
        attempt_dir.join("latest.log")
    } else {
        stdout_path
    };

    Ok(SmokeTestAttempt {
        attempt: attempt_num,
        kind: kind_label.to_string(),
        classification: classification.to_string(),
        passed,
        duration_secs,
        exit_code,
        timed_out,
        summary,
        log_file: primary_log.to_string_lossy().to_string(),
        attempt_dir: attempt_dir.to_string_lossy().to_string(),
        command_display,
        java_version_output: java_ver_out,
        stderr_preview,
        stdout_preview,
        failure_signature,
        crash_report_file: crash_saved,
        failure_markers,
        exception_chain,
        culprit_mod_ids,
        parsed_constraints,
    })
}

/// Run (or reuse cached) EMPTY baseline server for `(loader, mc_version, loader_version, java)`.
/// Returns `Ok(None)` if baseline is already cached as passing, or `Ok(Some(attempt))` if freshly run.
async fn ensure_s1_baseline(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    loader_version: Option<&str>,
    jar_cache_dir: &Path,
    log_session_dir: &Path,
    attempt_counter: &mut u32,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<Option<SmokeTestAttempt>, String> {
    let loader_slug = modrinth_loader_slug(loader);
    let lv_str = loader_version.unwrap_or("").trim();

    // Probe current Java first so cache key always tracks the actual Java binary & version!
    let java_probe_key = if let Ok(jinfo) = resolve_java(
        client,
        &config.game_dir,
        mc_version,
        mc_version,
        &config.java_mode,
        &config.java_custom_path,
        false,
        None,
    )
    .await
    {
        let jexe = abs_clean_path(&console_java_sibling(Path::new(&jinfo.path)));
        match probe_java_executable(&jexe).await {
            Ok((out, maj)) => {
                let first_l = out.lines().nth(1).unwrap_or("").trim().to_string();
                Some(format!("{}|{}|{}", jexe.display(), maj, first_l))
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let cache_key = java_probe_key
        .as_ref()
        .map(|jk| format!("{loader_slug}|{mc_version}|{lv_str}|{jk}"));

    if let Some(ref ck) = cache_key {
        let cache = S1_BASELINE_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
        let cached_ok = cache
            .lock()
            .ok()
            .and_then(|m| m.get(ck).cloned())
            .is_some_and(|(ok, _)| ok);
        if cached_ok {
            // Double-check cached server folder is still present on disk
            let key_name = if lv_str.is_empty() {
                format!("{loader_slug}-{mc_version}")
            } else {
                format!("{loader_slug}-{mc_version}-{lv_str}")
            };
            let sdir = abs_clean_path(
                &PathBuf::from(&config.game_dir)
                    .join("cache")
                    .join("test-servers")
                    .join(sanitize_instance_name(&key_name)),
            );
            if sdir.is_dir() {
                return Ok(None);
            }
        }
    }

    *attempt_counter += 1;
    emit_stage(
        app,
        "test",
        "running",
        &format!("Baseline test: empty {loader} {mc_version} server..."),
    );

    let mut base_att = run_server_smoke_test_s1(
        client,
        config,
        mc_version,
        loader,
        loader_version,
        &[],
        &[],
        jar_cache_dir,
        log_session_dir,
        *attempt_counter,
        "S1_baseline",
        None,
        cancel,
        app,
    )
    .await?;

    // Any baseline failure is ALWAYS a HARNESS_ERROR (empty server has zero mods!)
    if base_att.classification != "PASS" && base_att.classification != "NOT_TESTED" {
        base_att.classification = "HARNESS_ERROR".to_string();
        base_att.passed = false;
        if !base_att.summary.starts_with("Test environment problem") {
            let detail = if !base_att.stderr_preview.is_empty() {
                base_att.stderr_preview.iter().take(3).cloned().collect::<Vec<_>>().join(" | ")
            } else {
                base_att.summary.clone()
            };
            base_att.summary = format!("Test environment problem (empty baseline server failed): {detail}");
        }
    } else if base_att.passed {
        // Store passing baseline in cache keyed by (loader, mc, loader_version, java)
        let first_jline = base_att
            .java_version_output
            .lines()
            .nth(1)
            .unwrap_or("")
            .trim()
            .to_string();
        let final_key = cache_key.unwrap_or_else(|| {
            format!("{loader_slug}|{mc_version}|{lv_str}|{first_jline}")
        });
        let cache = S1_BASELINE_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            guard.insert(final_key, (true, base_att.summary.clone()));
        }
    }

    Ok(Some(base_att))
}

/// S2 — Optional Deep Check: real Minecraft client boot in an isolated temp copy with watchdog (240s).
async fn run_client_deep_check_s2(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    loader_version: Option<&str>,
    content_mods: &[AiModCandidate],
    libraries: &[AiModCandidate],
    jar_cache_dir: &Path,
    log_session_dir: &Path,
    attempt_num: u32,
    class_index: Option<&ClassIndex>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<SmokeTestAttempt, String> {
    check_cancelled(cancel)?;
    let start_total = Instant::now();
    let attempt_dir = abs_clean_path(&log_session_dir.join(format!("attempt-{attempt_num}")));
    let _ = fs::create_dir_all(&attempt_dir);

    emit_progress(
        app,
        &format!("S2 Deep Check: preparing client runtime ({loader} {mc_version})..."),
        0.88,
    );

    let mut cfg_clone = config.clone();
    let real_version_id = match install_profile(
        client,
        &config.game_dir,
        mc_version,
        loader,
        loader_version.filter(|s| !s.trim().is_empty()),
        &mut cfg_clone,
        false,
        false,
        app,
    )
    .await
    {
        Ok(vid) => vid,
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                "S2_client",
                &attempt_dir,
                format!("install_profile({loader} {mc_version})"),
                String::new(),
                format!("Failed preparing S2 client runtime: {e}"),
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };

    let java_info = match resolve_java(
        client,
        &config.game_dir,
        &real_version_id,
        mc_version,
        &config.java_mode,
        &config.java_custom_path,
        true,
        app,
    )
    .await
    {
        Ok(info) => info,
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                "S2_client",
                &attempt_dir,
                format!("resolve_java(mode={}, custom={})", config.java_mode, config.java_custom_path),
                String::new(),
                format!("Failed resolving Java for S2 client: {e}"),
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };
    let java_exe = abs_clean_path(&console_java_sibling(Path::new(&java_info.path)));
    let (java_ver_out, _) = match probe_java_executable(&java_exe).await {
        Ok(pair) => pair,
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                "S2_client",
                &attempt_dir,
                format!("{} -version", java_exe.display()),
                e.clone(),
                e,
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };
    let _ = fs::write(attempt_dir.join("java-version.txt"), &java_ver_out);

    check_cancelled(cancel)?;
    let temp_guard = TempDirGuard::create("flylauncher_s2")?;
    let run_dir = abs_clean_path(temp_guard.path());
    ensure_profile_dirs(&run_dir);
    let mods_dir = run_dir.join("mods");

    let mut staged = 0usize;
    let mut seen_names: HashSet<String> = HashSet::new();
    for m in content_mods.iter().chain(libraries.iter()) {
        check_cancelled(cancel)?;
        if let Ok(cached_jar) = ensure_mod_jar_in_cache(client, m, jar_cache_dir).await {
            if seen_names.insert(m.filename.to_ascii_lowercase()) {
                let _ = fs::copy(&cached_jar, mods_dir.join(&m.filename));
                staged += 1;
            }
        }
    }

    let _ = fs::write(
        run_dir.join("options.txt"),
        "soundCategory_master:0.0\nfullscreen:false\nonboardAccessibility:false\ntutorialStep:none\n",
    );

    let dummy_session = AuthSession {
        access_token: "0".to_string(),
        client_token: "0".to_string(),
        username: "flySmokeTest".to_string(),
        uuid: "00000000-0000-3000-8000-000000000001".to_string(),
        auth_type: "guest".to_string(),
        client_id: String::new(),
        xuid: String::new(),
        refresh_token: String::new(),
    };

    let chain = load_version_chain(&config.game_dir, &real_version_id)?;
    let mut args = build_minecraft_args(
        &config.game_dir,
        &run_dir,
        &real_version_id,
        &chain,
        config.ram_mb.clamp(2048, 4096),
        &dummy_session,
        config,
        None,
    )?;
    // On Minecraft >= 1.20, use official Mojang Quick Play CLI (`--quickPlaySingleplayer <world>`)
    // with a pre-generated flat world to verify world join + rendering + client tick!
    let use_quickplay = parse_mc_tuple(mc_version) >= (1, 20, 0);
    if use_quickplay {
        if create_quickplay_smoke_world(&run_dir, "fly_smoke_world", mc_version).is_ok() {
            args.push("--quickPlaySingleplayer".to_string());
            args.push("fly_smoke_world".to_string());
        }
    }

    let command_txt = format_command_txt(&java_exe, &args, &run_dir, &[]);
    let command_display = format_command_oneline(&java_exe, &args, &run_dir);
    let _ = fs::write(attempt_dir.join("command.txt"), &command_txt);

    let success_markers: Vec<String> = if config.ai_deep_check_markers.is_empty() {
        default_deep_check_markers()
    } else {
        config.ai_deep_check_markers.clone()
    };

    emit_progress(
        app,
        &format!("S2 Deep Check: booting Minecraft client ({staged} JARs, timeout 240s)..."),
        0.90,
    );

    let start_ts = Instant::now();
    let mut cmd = Command::new(&java_exe);
    cmd.current_dir(&run_dir)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ok(make_harness_error_attempt(
                attempt_num,
                "S2_client",
                &attempt_dir,
                command_display,
                java_ver_out,
                format!("Failed spawning S2 Deep Check client: {e}"),
                start_total.elapsed().as_secs_f64(),
            ));
        }
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_out.send((false, line));
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = tx_err.send((true, line));
            }
        });
    }
    drop(tx);

    const WORLD_JOIN_MARKERS: &[&str] = &[
        "logged in with entity id",
        "Joined game",
        "Loaded 0 advancements",
        "Saving chunks for level",
        "Preparing start region for dimension",
    ];
    let mut stdout_lines: Vec<String> = Vec::new();
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut saw_menu_at: Option<Instant> = None;
    let mut saw_world_at: Option<Instant> = None;
    let mut saw_fail_at: Option<Instant> = None;
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;
    let deadline = Instant::now() + Duration::from_secs(S2_CLIENT_TIMEOUT_SECS);
    let mut tick = tokio::time::interval(Duration::from_millis(300));

    loop {
        tokio::select! {
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some((is_err, line)) => {
                        if saw_fail_at.is_none()
                            && (SMOKE_FAILURE_MARKERS.iter().any(|m| line.contains(m))
                                || HARNESS_JVM_ERROR_MARKERS.iter().any(|m| line.contains(m)))
                        {
                            saw_fail_at = Some(Instant::now());
                        }
                        if saw_menu_at.is_none()
                            && saw_fail_at.is_none()
                            && success_markers.iter().any(|m| !m.is_empty() && line.contains(m.as_str()))
                        {
                            saw_menu_at = Some(Instant::now());
                        }
                        if saw_world_at.is_none()
                            && saw_fail_at.is_none()
                            && WORLD_JOIN_MARKERS.iter().any(|m| line.contains(m))
                        {
                            saw_world_at = Some(Instant::now());
                        }
                        if is_err { stderr_lines.push(line); } else { stdout_lines.push(line); }
                    }
                    None => {
                        if let Ok(st) = child.wait().await {
                            exit_code = st.code();
                        }
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    kill_process_tree(&mut child).await;
                    return Err("Generation cancelled by user.".to_string());
                }
                if let Ok(Some(st)) = child.try_wait() {
                    exit_code = st.code();
                    while let Ok((is_err, line)) = rx.try_recv() {
                        if is_err { stderr_lines.push(line); } else { stdout_lines.push(line); }
                    }
                    break;
                }
                if saw_menu_at.is_none() && saw_fail_at.is_none() {
                    if let Ok(latest) = fs::read_to_string(run_dir.join("logs").join("latest.log")) {
                        if SMOKE_FAILURE_MARKERS.iter().any(|m| latest.contains(m)) {
                            saw_fail_at = Some(Instant::now());
                        } else if success_markers.iter().any(|m| !m.is_empty() && latest.contains(m.as_str())) {
                            saw_menu_at = Some(Instant::now());
                        }
                    }
                }
                if use_quickplay {
                    if let Some(world_ts) = saw_world_at {
                        if world_ts.elapsed() >= Duration::from_secs(8) {
                            break;
                        }
                    } else if let Some(menu_ts) = saw_menu_at {
                        if menu_ts.elapsed() >= Duration::from_secs(45) {
                            break;
                        }
                    }
                } else if let Some(menu_ts) = saw_menu_at {
                    if menu_ts.elapsed() >= Duration::from_secs(3) {
                        break;
                    }
                }
                if let Some(fail_ts) = saw_fail_at {
                    if fail_ts.elapsed() >= Duration::from_secs(2) {
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    break;
                }
            }
        }
    }

    if exit_code.is_none() {
        kill_process_tree(&mut child).await;
    }

    let duration_secs = start_ts.elapsed().as_secs_f64();
    let stdout_text = stdout_lines.join("\n");
    let stderr_text = stderr_lines.join("\n");
    let stdout_path = attempt_dir.join("server-stdout.log");
    let stderr_path = attempt_dir.join("server-stderr.log");
    let _ = fs::write(&stdout_path, &stdout_text);
    let _ = fs::write(&stderr_path, &stderr_text);

    let latest_src = run_dir.join("logs").join("latest.log");
    let latest_text = if latest_src.is_file() {
        let _ = fs::copy(&latest_src, attempt_dir.join("latest.log"));
        fs::read_to_string(&latest_src).unwrap_or_default()
    } else {
        String::new()
    };
    let _ = fs::write(
        attempt_dir.join("server-dir-listing.txt"),
        list_server_dir_snapshot(&run_dir),
    );

    let crash_src = find_newest_txt_in_dir(&run_dir.join("crash-reports"));
    let mut crash_saved: Option<String> = None;
    let crash_text = if let Some(ref cp) = crash_src {
        let dst = attempt_dir.join("crash-report.txt");
        let _ = fs::copy(cp, &dst);
        crash_saved = Some(dst.to_string_lossy().to_string());
        fs::read_to_string(cp).unwrap_or_default()
    } else {
        String::new()
    };

    let combined = if latest_text.len() > stdout_text.len() {
        format!("{latest_text}\n{stderr_text}")
    } else {
        format!("{stdout_text}\n{stderr_text}")
    };

    let (mut failure_markers, mut exception_chain, mut culprit_mod_ids, parsed_constraints) =
        analyze_smoke_log(&combined, &crash_text, content_mods);
    let empty_idx = ClassIndex::default();
    let idx_ref = class_index.unwrap_or(&empty_idx);
    let (sev_hits, sev_markers, sev_mods, _, _) =
        scan_log_severity_and_attribute(&combined, content_mods, idx_ref);
    for m in sev_markers {
        if !failure_markers.contains(&m) {
            failure_markers.push(m);
        }
    }
    for mid in sev_mods {
        if !culprit_mod_ids.contains(&mid) {
            culprit_mod_ids.push(mid);
        }
    }
    for h in sev_hits.iter().filter(|h| h.severity != LogSeverity::Minor).take(6) {
        if exception_chain.len() < 18 && !exception_chain.contains(&h.line) {
            exception_chain.push(h.line.clone());
        }
    }
    let has_crash = crash_saved.is_some();
    let client_ok = if use_quickplay {
        saw_world_at.is_some() || saw_menu_at.is_some()
    } else {
        saw_menu_at.is_some()
    };
    let (classification, summary) = classify_s1_result(
        client_ok,
        timed_out,
        duration_secs,
        exit_code,
        &stdout_text,
        &stderr_text,
        has_crash,
        &failure_markers,
        &parsed_constraints,
        staged,
        "S2_client",
    );
    let passed = classification == "PASS";
    let stderr_preview = first_nonempty_lines(&stderr_text, 15);
    let stdout_preview = first_nonempty_lines(&stdout_text, 15);
    let failure_signature = if passed {
        String::new()
    } else {
        compute_failure_signature(
            classification,
            &failure_markers,
            &exception_chain,
            &culprit_mod_ids,
            &parsed_constraints,
            if !stderr_preview.is_empty() {
                &stderr_preview
            } else {
                &stdout_preview
            },
        )
    };

    drop(temp_guard);

    Ok(SmokeTestAttempt {
        attempt: attempt_num,
        kind: "S2_client".to_string(),
        classification: classification.to_string(),
        passed,
        duration_secs,
        exit_code,
        timed_out,
        summary,
        log_file: if attempt_dir.join("latest.log").is_file() {
            attempt_dir.join("latest.log").to_string_lossy().to_string()
        } else {
            stdout_path.to_string_lossy().to_string()
        },
        attempt_dir: attempt_dir.to_string_lossy().to_string(),
        command_display,
        java_version_output: java_ver_out,
        stderr_preview,
        stdout_preview,
        failure_signature,
        crash_report_file: crash_saved,
        failure_markers,
        exception_chain,
        culprit_mod_ids,
        parsed_constraints,
    })
}

/// On-demand fallback S2 Client Deep Check for an existing blueprint (e.g. when S1 hit HARNESS_ERROR).
pub async fn run_fallback_deep_check_on_blueprint(
    client: &Client,
    config: &LauncherConfig,
    mut blueprint: AiModpackBlueprint,
    cancel: Arc<AtomicBool>,
    app: Option<&AppHandle>,
) -> Result<AiModpackBlueprint, String> {
    let jar_cache_guard = TempDirGuard::create("flylauncher_s2cache")?;
    let jar_cache_dir = jar_cache_guard.path();

    let log_session_dir = blueprint
        .validation_report
        .as_ref()
        .map(|r| PathBuf::from(&r.log_session_dir))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| create_log_session_dir(&config.game_dir));

    let next_attempt = blueprint
        .validation_report
        .as_ref()
        .map(|r| r.smoke_attempts.len() as u32 + 1)
        .unwrap_or(1);

    let lv_opt = if blueprint.loader_version.trim().is_empty() {
        None
    } else {
        Some(blueprint.loader_version.as_str())
    };

    emit_stage(app, "test", "running", "Running fallback Client Deep Check (S2)...");
    let att = run_client_deep_check_s2(
        client,
        config,
        &blueprint.mc_version,
        &blueprint.loader,
        lv_opt,
        &blueprint.mods,
        &blueprint.libraries,
        jar_cache_dir,
        &log_session_dir,
        next_attempt,
        None,
        &cancel,
        app,
    )
    .await?;

    drop(jar_cache_guard);

    let new_status = match att.classification.as_str() {
        "PASS" => "verified",
        "PACK_ERROR" => "failed",
        _ => "unverified",
    };

    blueprint.verification_status = new_status.to_string();
    blueprint.can_install_anyway = new_status == "unverified";

    if let Some(ref mut rep) = blueprint.validation_report {
        rep.smoke_classification = att.classification.clone();
        if att.classification == "HARNESS_ERROR" {
            rep.harness_error = att.summary.clone();
        } else {
            rep.harness_error.clear();
        }
        rep.smoke_attempts.push(att.clone());
        rep.checks.retain(|c| c.code != "S2");
        rep.checks.push(ValidatorCheckResult {
            code: "S2".to_string(),
            name: "Deep Client Boot Watchdog (240s)".to_string(),
            passed: att.passed,
            status: match att.classification.as_str() {
                "PASS" => "pass",
                "PACK_ERROR" => "fail",
                _ => "warn",
            }
            .to_string(),
            summary: att.summary.clone(),
            details: vec![format!("Attempt #{}: {}", att.attempt, att.summary)],
        });
        rep.verification_status = new_status.to_string();
        rep.passed = new_status != "failed";
        rep.summary = format!(
            "{} — {} {} ({}) • {} content mods + {} libraries ({} smoke attempt(s)).",
            match new_status {
                "verified" => "VERIFIED",
                "failed" => "FAILED",
                _ => "UNVERIFIED (V1-V7 PASSED)",
            },
            blueprint.loader,
            if blueprint.loader_version.is_empty() { "latest" } else { &blueprint.loader_version },
            blueprint.mc_version,
            blueprint.mods.len(),
            blueprint.libraries.len(),
            rep.smoke_attempts.len()
        );
        blueprint.audit_summary = rep.summary.clone();
    }

    emit_stage(
        app,
        "test",
        match new_status {
            "verified" => "done",
            "failed" => "error",
            _ => "warn",
        },
        &att.summary,
    );

    Ok(blueprint)
}

/// Pure delta-debugging bisect helper (testable with a synchronous oracle):
/// Given `n` items where the full set fails `test_passes(&subset) == false`, finds either a
/// single failing element `vec![a]` or a minimal conflicting pair `vec![a, b]` within `max_probes`.
pub fn delta_debug_bisect_indices<F>(
    n: usize,
    max_probes: usize,
    mut test_passes: F,
) -> Vec<usize>
where
    F: FnMut(&[usize]) -> bool,
{
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0];
    }
    let mut suspects: Vec<usize> = (0..n).collect();
    let mut locked_partner: Vec<usize> = Vec::new();
    let mut probes = 0usize;

    while suspects.len() > 1 && probes < max_probes {
        let mid = suspects.len() / 2;
        let left = suspects[..mid].to_vec();
        let right = suspects[mid..].to_vec();

        let mut test_left = locked_partner.clone();
        test_left.extend(&left);
        probes += 1;
        let left_ok = test_passes(&test_left);
        if !left_ok {
            suspects = left;
            continue;
        }

        if probes >= max_probes {
            suspects = right;
            break;
        }
        let mut test_right = locked_partner.clone();
        test_right.extend(&right);
        probes += 1;
        let right_ok = test_passes(&test_right);
        if !right_ok {
            suspects = right;
            continue;
        }

        // BOTH halves pass independently -> pairwise conflict across left & right!
        let mut l_cand = left;
        while l_cand.len() > 1 && probes < max_probes {
            let lm = l_cand.len() / 2;
            let mut probe_set = locked_partner.clone();
            probe_set.extend(&right);
            probe_set.extend(&l_cand[..lm]);
            probes += 1;
            if !test_passes(&probe_set) {
                l_cand = l_cand[..lm].to_vec();
            } else {
                l_cand = l_cand[lm..].to_vec();
            }
        }
        let mut r_cand = right;
        while r_cand.len() > 1 && probes < max_probes {
            let rm = r_cand.len() / 2;
            let mut probe_set = locked_partner.clone();
            probe_set.extend(&l_cand);
            probe_set.extend(&r_cand[..rm]);
            probes += 1;
            if !test_passes(&probe_set) {
                r_cand = r_cand[..rm].to_vec();
            } else {
                r_cand = r_cand[rm..].to_vec();
            }
        }
        locked_partner.extend(l_cand);
        locked_partner.extend(r_cand);
        locked_partner.sort_unstable();
        locked_partner.dedup();
        return locked_partner;
    }

    let mut out = locked_partner;
    out.extend(suspects);
    out.sort_unstable();
    out.dedup();
    out
}

/// Automatic Delta-Debugging Bisect using cached S1 test server:
/// Removes halves of non-core mods to narrow down to a single culprit mod OR conflicting pair,
/// respecting `max_total_attempts` (up to 10 total boots) and aborting immediately on `HARNESS_ERROR`.
async fn run_automatic_bisect(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    loader_version: Option<&str>,
    content_mods: &[AiModCandidate],
    libraries: &[AiModCandidate],
    jar_cache_dir: &Path,
    log_session_dir: &Path,
    attempt_counter: &mut u32,
    max_total_attempts: u32,
    class_index: Option<&ClassIndex>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(Vec<String>, Vec<SmokeTestAttempt>, bool), String> {
    let mut bisect_attempts: Vec<SmokeTestAttempt> = Vec::new();
    let core: Vec<AiModCandidate> = content_mods
        .iter()
        .filter(|m| m.locked || m.side.eq_ignore_ascii_case("client"))
        .cloned()
        .collect();
    let mut suspects: Vec<AiModCandidate> = content_mods
        .iter()
        .filter(|m| !m.locked && !m.side.eq_ignore_ascii_case("client"))
        .cloned()
        .collect();

    if suspects.len() < 2 {
        return Ok((
            suspects.into_iter().map(|m| m.project_id).collect(),
            bisect_attempts,
            false,
        ));
    }

    let mut step = 0u32;
    let mut pair_result: Option<(AiModCandidate, AiModCandidate)> = None;

    while *attempt_counter + 1 < max_total_attempts && suspects.len() > 1 && step < 6 {
        check_cancelled(cancel)?;
        step += 1;
        let mid = suspects.len() / 2;
        let left = suspects[..mid].to_vec();
        let right = suspects[mid..].to_vec();

        *attempt_counter += 1;
        emit_stage(
            app,
            "test",
            "running",
            &format!(
                "Auto-bisect step {step} (boot {}/{max_total_attempts}, testing {} of {} mods)...",
                *attempt_counter,
                left.len(),
                suspects.len()
            ),
        );

        let mut test_left = core.clone();
        test_left.extend(left.iter().cloned());
        let probe_left = run_server_smoke_test_s1(
            client,
            config,
            mc_version,
            loader,
            loader_version,
            &test_left,
            libraries,
            jar_cache_dir,
            log_session_dir,
            *attempt_counter,
            "bisect",
            class_index,
            cancel,
            app,
        )
        .await?;

        let left_harness = probe_left.classification == "HARNESS_ERROR";
        let left_passed = probe_left.passed;
        bisect_attempts.push(probe_left);
        if left_harness {
            return Ok((Vec::new(), bisect_attempts, true));
        }

        if !left_passed {
            suspects = left;
            continue;
        }

        if *attempt_counter + 1 >= max_total_attempts {
            suspects = right;
            break;
        }

        *attempt_counter += 1;
        let mut test_right = core.clone();
        test_right.extend(right.iter().cloned());
        let probe_right = run_server_smoke_test_s1(
            client,
            config,
            mc_version,
            loader,
            loader_version,
            &test_right,
            libraries,
            jar_cache_dir,
            log_session_dir,
            *attempt_counter,
            "bisect",
            class_index,
            cancel,
            app,
        )
        .await?;

        let right_harness = probe_right.classification == "HARNESS_ERROR";
        let right_passed = probe_right.passed;
        bisect_attempts.push(probe_right);
        if right_harness {
            return Ok((Vec::new(), bisect_attempts, true));
        }

        if !right_passed {
            suspects = right;
        } else {
            if let (Some(a), Some(b)) = (left.last().cloned(), right.first().cloned()) {
                pair_result = Some((a, b));
            }
            break;
        }
    }

    if let Some((a, b)) = pair_result {
        return Ok((vec![a.project_id, b.project_id], bisect_attempts, false));
    }

    Ok((
        suspects.into_iter().take(2).map(|m| m.project_id).collect(),
        bisect_attempts,
        false,
    ))
}

/// Agent 3 — Auditor / Repair Planner:
/// Receives ONLY structured diagnostics (failed checks, exception chains, culprit mod IDs,
/// current mods, locked mods, and catalog alternatives per role) and returns a strict JSON patch.
async fn run_agent3_repair_planner(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    min_mods: usize,
    failed_attempt: &SmokeTestAttempt,
    bisect_suspects: &[String],
    content_mods: &[AiModCandidate],
    catalog: &[CatalogEntry],
    removed_history: &HashSet<String>,
    rules: &ConflictRulesConfig,
) -> (RawAgent3Patch, String) {
    let active_pids: HashSet<&str> = content_mods.iter().map(|m| m.project_id.as_str()).collect();

    let mut alts_by_role: HashMap<String, Vec<Value>> = HashMap::new();
    for entry in catalog {
        if active_pids.contains(entry.project_id.as_str())
            || removed_history.contains(&entry.project_id)
            || is_slug_blocked(&entry.slug, rules)
        {
            continue;
        }
        let role_key = entry.matched_category.clone();
        let list = alts_by_role.entry(role_key).or_default();
        if list.len() < 5 {
            list.push(json!({
                "project_id": entry.project_id,
                "slug": entry.slug,
                "title": entry.title,
                "side": entry.side_label(),
            }));
        }
    }

    let current_manifest: Vec<Value> = content_mods
        .iter()
        .map(|m| {
            json!({
                "project_id": m.project_id,
                "slug": m.slug,
                "title": m.title,
                "role": m.role,
                "locked": m.locked,
                "real_mod_ids": m.real_mod_ids,
            })
        })
        .collect();

    let structured_input = json!({
        "target": { "mc_version": mc_version, "loader": loader, "min_content_mods": min_mods },
        "failed_test": {
            "kind": failed_attempt.kind,
            "summary": failed_attempt.summary,
            "timed_out": failed_attempt.timed_out,
            "exit_code": failed_attempt.exit_code,
            "failure_markers": failed_attempt.failure_markers,
            "exception_chain": failed_attempt.exception_chain,
            "culprit_mod_ids": failed_attempt.culprit_mod_ids,
            "parsed_loader_constraints": failed_attempt.parsed_constraints,
            "bisect_suspect_project_ids": bisect_suspects,
        },
        "current_mods": current_manifest,
        "catalog_alternatives_by_role": alts_by_role,
    });

    let sys = format!(
        r#"You are Agent 3 (Modpack Auditor & Repair Planner) for flyLauncher.
You DO NOT guess conflicts from mod names. You MUST base your patch strictly on the structured failure report provided (failure_markers, exception_chain, culprit_mod_ids, and bisect_suspect_project_ids).

STRICT RULES:
1. Return ONLY a JSON patch with minimal targeted actions to fix the crash/conflict.
2. NEVER remove or replace any mod where `"locked": true`.
3. For `"op": "replace"`, the `"with"` field MUST be an exact `project_id` copied verbatim from `catalog_alternatives_by_role` in the same role.
4. Keep the total content mod count at or above {min_mods} (prefer `"replace"` over bare `"remove"`).
5. If two specific mods are proven incompatible by the log, you may also add a pair in `proposed_rules` (stored as `source="ai"`).

Exact JSON schema:
{{
  "actions": [
    {{ "op": "replace", "project_id": "BROKEN_MOD_PID", "with": "ALT_CATALOG_PID", "reason": "Brief log-backed reason", "confidence": 0.9 }}
  ],
  "proposed_rules": [
    {{ "a": "slug_a", "b": "slug_b", "reason": "Proven incompatible in smoke test log" }}
  ],
  "notes": "1-sentence diagnosis summary"
}}"#
    );

    let user_msg = serde_json::to_string_pretty(&structured_input).unwrap_or_default();
    if let Ok((patch, eng)) = call_configured_llm_strict::<RawAgent3Patch>(
        client,
        config,
        "auditor",
        &sys,
        &user_msg,
        0.15,
        14,
    )
    .await
    {
        if !patch.actions.is_empty() {
            return (patch, eng);
        }
    }

    let mut fallback_actions: Vec<RawAgent3Action> = Vec::new();
    let mut targeted_pids: Vec<String> = Vec::new();

    for bpid in bisect_suspects {
        if !targeted_pids.contains(bpid) {
            targeted_pids.push(bpid.clone());
        }
    }
    for cid in &failed_attempt.culprit_mod_ids {
        let low = cid.to_ascii_lowercase();
        if let Some(m) = content_mods.iter().find(|m| {
            !m.locked
                && (m.slug.eq_ignore_ascii_case(&low)
                    || m.slug.replace('-', "_").eq_ignore_ascii_case(&low)
                    || m.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&low)))
        }) {
            if !targeted_pids.contains(&m.project_id) {
                targeted_pids.push(m.project_id.clone());
            }
        }
    }

    for pid in targeted_pids.into_iter().take(2) {
        let Some(m) = content_mods.iter().find(|x| x.project_id == pid && !x.locked) else {
            continue;
        };
        let replacement = catalog
            .iter()
            .find(|e| {
                !active_pids.contains(e.project_id.as_str())
                    && !removed_history.contains(&e.project_id)
                    && !is_slug_blocked(&e.slug, rules)
                    && e.matched_category.eq_ignore_ascii_case(&m.role)
            })
            .or_else(|| {
                catalog.iter().find(|e| {
                    !active_pids.contains(e.project_id.as_str())
                        && !removed_history.contains(&e.project_id)
                        && !is_slug_blocked(&e.slug, rules)
                })
            });
        fallback_actions.push(RawAgent3Action {
            op: if replacement.is_some() { "replace" } else { "remove" }.to_string(),
            project_id: pid,
            with: replacement.map(|r| r.project_id.clone()),
            reason: if !bisect_suspects.is_empty() {
                "Isolated as crash culprit by automatic bisect".to_string()
            } else {
                "Identified in smoke test failure log/stack trace".to_string()
            },
            confidence: 0.85,
        });
    }

    (
        RawAgent3Patch {
            actions: fallback_actions,
            proposed_rules: Vec::new(),
            notes: "Deterministic log/bisect repair patch applied.".to_string(),
        },
        "Deterministic Repair Planner".to_string(),
    )
}

fn apply_agent3_patch(
    patch: &RawAgent3Patch,
    content_mods: &mut Vec<AiModCandidate>,
    catalog: &[CatalogEntry],
    rules: &ConflictRulesConfig,
    removed_history: &mut HashSet<String>,
    min_mods: usize,
) -> (Vec<String>, Vec<ValidationAction>) {
    let catalog_map: HashMap<&str, &CatalogEntry> = catalog
        .iter()
        .map(|e| (e.project_id.as_str(), e))
        .collect();
    let mut applied_desc: Vec<String> = Vec::new();
    let mut val_actions: Vec<ValidationAction> = Vec::new();

    let mut sorted_actions: Vec<&RawAgent3Action> = patch.actions.iter().collect();
    sorted_actions.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    for act in sorted_actions {
        let op = act.op.trim().to_ascii_lowercase();
        let pid = act.project_id.trim();
        if pid.is_empty() {
            continue;
        }
        let reason = if act.reason.trim().is_empty() {
            "Agent 3 repair action".to_string()
        } else {
            act.reason.trim().to_string()
        };

        match op.as_str() {
            "remove" => {
                if let Some(pos) = content_mods.iter().position(|m| m.project_id == pid) {
                    if content_mods[pos].locked {
                        continue;
                    }
                    let removed = content_mods.remove(pos);
                    removed_history.insert(removed.project_id.clone());
                    applied_desc.push(format!("Removed {} ({reason})", removed.title));
                    val_actions.push(ValidationAction {
                        stage: "Agent3".to_string(),
                        op: "removed".to_string(),
                        mod_title: removed.title,
                        project_id: removed.project_id,
                        reason,
                    });
                }
            }
            "replace" => {
                if let Some(pos) = content_mods.iter().position(|m| m.project_id == pid) {
                    if content_mods[pos].locked {
                        continue;
                    }
                    let removed = content_mods.remove(pos);
                    removed_history.insert(removed.project_id.clone());
                    let role = removed.role.clone();

                    let active_set: HashSet<&str> = content_mods.iter().map(|m| m.project_id.as_str()).collect();
                    let rep_entry = act
                        .with
                        .as_deref()
                        .map(|s| s.trim())
                        .and_then(|w| catalog_map.get(w).copied())
                        .filter(|e| {
                            !active_set.contains(e.project_id.as_str())
                                && !removed_history.contains(&e.project_id)
                                && !is_slug_blocked(&e.slug, rules)
                        })
                        .or_else(|| {
                            catalog.iter().find(|e| {
                                !active_set.contains(e.project_id.as_str())
                                    && !removed_history.contains(&e.project_id)
                                    && !is_slug_blocked(&e.slug, rules)
                                    && e.matched_category.eq_ignore_ascii_case(&role)
                            })
                        });

                    if let Some(rep) = rep_entry {
                        let new_cand = rep.to_candidate(
                            &role,
                            &format!("Replaced {} ({reason})", removed.title),
                            false,
                            false,
                        );
                        applied_desc.push(format!(
                            "Replaced {} -> {} ({reason})",
                            removed.title, new_cand.title
                        ));
                        val_actions.push(ValidationAction {
                            stage: "Agent3".to_string(),
                            op: "replaced".to_string(),
                            mod_title: format!("{} -> {}", removed.title, new_cand.title),
                            project_id: new_cand.project_id.clone(),
                            reason,
                        });
                        content_mods.push(new_cand);
                    } else {
                        applied_desc.push(format!("Removed {} ({reason})", removed.title));
                        val_actions.push(ValidationAction {
                            stage: "Agent3".to_string(),
                            op: "removed".to_string(),
                            mod_title: removed.title,
                            project_id: removed.project_id,
                            reason,
                        });
                    }
                }
            }
            "add" => {
                let active_set: HashSet<&str> = content_mods.iter().map(|m| m.project_id.as_str()).collect();
                if !active_set.contains(pid) && !removed_history.contains(pid) {
                    if let Some(entry) = catalog_map.get(pid) {
                        if !is_slug_blocked(&entry.slug, rules) {
                            let cand = entry.to_candidate(&entry.matched_category, &reason, false, false);
                            applied_desc.push(format!("Added {} ({reason})", cand.title));
                            val_actions.push(ValidationAction {
                                stage: "Agent3".to_string(),
                                op: "replaced".to_string(),
                                mod_title: cand.title.clone(),
                                project_id: cand.project_id.clone(),
                                reason,
                            });
                            content_mods.push(cand);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if content_mods.len() < min_mods {
        let mut active_set: HashSet<String> = content_mods.iter().map(|m| m.project_id.clone()).collect();
        let used_groups: HashSet<String> = content_mods
            .iter()
            .filter_map(|m| find_one_of_group(&m.slug, rules).map(|g| g.id.clone()))
            .collect();
        for entry in catalog {
            if content_mods.len() >= min_mods {
                break;
            }
            if active_set.contains(&entry.project_id)
                || removed_history.contains(&entry.project_id)
                || is_slug_blocked(&entry.slug, rules)
            {
                continue;
            }
            if let Some(g) = find_one_of_group(&entry.slug, rules) {
                if used_groups.contains(&g.id) {
                    continue;
                }
            }
            active_set.insert(entry.project_id.clone());
            content_mods.push(entry.to_candidate(
                &entry.matched_category,
                "Added from catalog to maintain Min mods after repair",
                false,
                false,
            ));
        }
    }

    (applied_desc, val_actions)
}

// ----------------------------------------------------------------------
// Deterministic V6 Constraint Checker & Mod/Library Version Solver
// ----------------------------------------------------------------------

fn build_v6_entries_from_jar_cache(
    content_mods: &mut [AiModCandidate],
    libraries: &mut [AiModCandidate],
    jar_cache_dir: &Path,
    loader_slug: &str,
) -> Vec<V6ModEntry> {
    let mut entries = Vec::with_capacity(content_mods.len() + libraries.len());

    let build_one = |m: &mut AiModCandidate, is_lib: bool| {
        let jar_path = jar_cache_dir.join(format!("{}__{}", m.project_id, m.filename));
        let mut meta = if jar_path.is_file() {
            inspect_mod_jar_metadata(&jar_path, loader_slug)
        } else {
            JarModMetadata::default()
        };
        if meta.own_ids.is_empty() {
            let fallback_id = m.slug.to_ascii_lowercase().replace('-', "_");
            meta.own_ids.insert(fallback_id.clone());
            meta.provided_ids.insert(fallback_id.clone());
            if !m.mod_version.is_empty() {
                meta.mod_versions.insert(fallback_id, m.mod_version.clone());
            }
        } else {
            for own in &meta.own_ids {
                if !meta.mod_versions.contains_key(own) && !m.mod_version.is_empty() {
                    meta.mod_versions.insert(own.clone(), m.mod_version.clone());
                }
            }
            if let Some(first_ver) = meta.mod_versions.values().next().cloned() {
                m.mod_version = first_ver;
            }
        }
        m.real_mod_ids = meta.own_ids.iter().cloned().collect();
        m.real_mod_ids.sort();

        V6ModEntry {
            project_id: m.project_id.clone(),
            title: m.title.clone(),
            slug: m.slug.clone(),
            side: m.side.clone(),
            is_library: is_lib,
            locked: m.locked,
            role: m.role.clone(),
            own_ids: meta.own_ids,
            provided_ids: meta.provided_ids,
            mod_versions: meta.mod_versions,
            constraints: meta.constraints,
        }
    };

    for lib in libraries.iter_mut() {
        entries.push(build_one(lib, true));
    }
    for m in content_mods.iter_mut() {
        entries.push(build_one(m, false));
    }
    entries
}

/// Try to find the NEWEST compatible Modrinth version of `target` (either a library or content mod)
/// whose REAL JAR metadata satisfies ALL `required_ranges` on `target_mod_id` AND fits `(mc_version, loader_version)`.
async fn try_solve_target_mod_version(
    client: &Client,
    target: &mut AiModCandidate,
    target_mod_id: &str,
    required_ranges: &[String],
    mc_version: &str,
    loader_slug: &str,
    loader_version: &str,
    jar_cache_dir: &Path,
    cancel: &AtomicBool,
) -> Result<Option<(String, String)>, String> {
    if target.project_id.is_empty() || required_ranges.is_empty() {
        return Ok(None);
    }
    let is_fabric = matches!(loader_slug, "fabric" | "quilt");
    let loader_ids = loader_pseudo_mod_ids(loader_slug);
    let versions =
        fetch_all_compatible_modrinth_versions_cached(client, &target.project_id, mc_version, loader_slug)
            .await;

    for ver in versions.into_iter().take(16) {
        check_cancelled(cancel)?;
        let vid = ver.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if vid.is_empty() || vid == target.version_id {
            continue;
        }
        let Some(file) = extract_primary_file_full(&ver) else {
            continue;
        };
        let vnum = ver
            .get("version_number")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let dest = jar_cache_dir.join(format!("{}__{}", target.project_id, file.filename));
        if !dest.is_file() {
            if download_file_atomic(client, &file.url, &dest, file.sha1.as_deref(), file.size, 1)
                .await
                .is_err()
            {
                continue;
            }
        }
        let meta = inspect_mod_jar_metadata(&dest, loader_slug);
        let actual_ver = meta
            .mod_versions
            .get(target_mod_id)
            .or_else(|| meta.mod_versions.values().next())
            .cloned()
            .unwrap_or_else(|| vnum.clone());
        if actual_ver.is_empty() {
            continue;
        }

        let satisfies_all = required_ranges
            .iter()
            .all(|rng| version_matches_range(&actual_ver, rng, is_fabric));
        if !satisfies_all {
            continue;
        }

        let loader_ok = meta.constraints.iter().all(|c| {
            if c.kind != JarDepKind::Required || c.version_range.trim().is_empty() {
                return true;
            }
            if c.mod_id == "minecraft" {
                return version_matches_range(mc_version, &c.version_range, is_fabric);
            }
            if !loader_version.is_empty() && loader_ids.contains(&c.mod_id.as_str()) {
                return version_matches_range(loader_version, &c.version_range, is_fabric);
            }
            true
        });
        if !loader_ok {
            continue;
        }

        let old_ver = target.mod_version.clone();
        target.version_id = vid;
        target.filename = file.filename;
        target.download_url = file.url;
        target.sha1 = file.sha1.unwrap_or_default();
        target.sha512 = file.sha512.unwrap_or_default();
        target.file_size = file.size.unwrap_or(0);
        target.mod_version = actual_ver.clone();
        target.real_mod_ids = meta.own_ids.into_iter().collect();
        target.real_mod_ids.sort();

        return Ok(Some((old_ver, actual_ver)));
    }

    Ok(None)
}

/// Remove `drop_pids` from `content_mods` AND transitively prune any other non-locked content mod
/// whose required JAR dependency was only provided by a dropped mod.
fn drop_mods_with_dependents(
    drop_pids: &HashSet<String>,
    content_mods: &mut Vec<AiModCandidate>,
    entries: &[V6ModEntry],
    removed_history: &mut HashSet<String>,
    reason_map: &HashMap<String, String>,
    actions_out: &mut Vec<ValidationAction>,
) -> Vec<String> {
    let mut all_drop: HashSet<String> = drop_pids.clone();
    for _ in 0..4 {
        let surviving_ids: HashSet<String> = entries
            .iter()
            .filter(|e| e.is_library || !all_drop.contains(&e.project_id))
            .flat_map(|e| e.provided_ids.iter().cloned())
            .collect();
        let mut added = false;
        for e in entries {
            if e.is_library || e.locked || all_drop.contains(&e.project_id) {
                continue;
            }
            let lost_req = e.constraints.iter().any(|c| {
                c.kind == JarDepKind::Required
                    && !is_builtin_or_ignored_dep(&c.mod_id)
                    && !e.own_ids.contains(&c.mod_id)
                    && !surviving_ids.contains(&c.mod_id)
            });
            if lost_req {
                all_drop.insert(e.project_id.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    let mut dropped_roles = Vec::new();
    let mut kept = Vec::with_capacity(content_mods.len());
    for m in content_mods.drain(..) {
        if all_drop.contains(&m.project_id) && !m.locked {
            let reason = reason_map
                .get(&m.project_id)
                .cloned()
                .unwrap_or_else(|| "Dropped due to transitive dependency on removed mod".to_string());
            removed_history.insert(m.project_id.clone());
            dropped_roles.push(m.role.clone());
            actions_out.push(ValidationAction {
                stage: "V6".to_string(),
                op: "removed".to_string(),
                mod_title: m.title,
                project_id: m.project_id,
                reason,
            });
        } else {
            kept.push(m);
        }
    }
    *content_mods = kept;
    dropped_roles
}

/// Deterministic V6 Solver:
/// 1. Computes newest compatible loader version from official loader APIs.
/// 2. Evaluates V6 across all mods + libraries + nested JARs.
/// 3. Deterministically resolves version mismatches via Modrinth full version lists, or drops
///    the lowest-priority conflicting/incompatible mod (and transitive dependents).
async fn run_deterministic_v6_solver(
    client: &Client,
    content_mods: &mut Vec<AiModCandidate>,
    libraries: &mut Vec<AiModCandidate>,
    mc_version: &str,
    loader: &str,
    available_loader_versions: &[String],
    jar_cache_dir: &Path,
    removed_history: &mut HashSet<String>,
    actions_out: &mut Vec<ValidationAction>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(String, Vec<ConstraintFailure>, Vec<ConstraintFailure>, Vec<String>), String> {
    let loader_slug = modrinth_loader_slug(loader);
    let java_major = java_major_for_mc(mc_version);
    let mut resolved_log: Vec<ConstraintFailure> = Vec::new();
    let mut all_dropped_roles: Vec<String> = Vec::new();
    let mut resolved_loader_version = available_loader_versions.last().cloned().unwrap_or_default();

    emit_stage(app, "validate", "running", "V6: Solving loader & mod-to-mod version constraints...");

    for pass in 1..=5 {
        check_cancelled(cancel)?;
        let entries = build_v6_entries_from_jar_cache(content_mods, libraries, jar_cache_dir, loader_slug);

        let (best_lv, failing_loader_pids) =
            solve_loader_version(available_loader_versions, loader_slug, &entries);
        if !best_lv.is_empty() {
            if !resolved_loader_version.is_empty() && resolved_loader_version != best_lv {
                resolved_log.push(ConstraintFailure {
                    mod_id: loader_slug.to_string(),
                    mod_title: format!("{loader} Loader"),
                    project_id: String::new(),
                    dependency: loader_slug.to_string(),
                    required_range: "newest satisfying all mods".to_string(),
                    actual_version: format!("{resolved_loader_version} -> {best_lv}"),
                    kind: "loader_mismatch".to_string(),
                    suggested_fix: format!("Upgraded {loader} to {best_lv}"),
                    action_taken: "loader_upgraded".to_string(),
                });
            }
            resolved_loader_version = best_lv;
        }

        let mut failures = evaluate_v6_constraints(
            &entries,
            mc_version,
            loader_slug,
            &resolved_loader_version,
            java_major,
            "CLIENT",
        );
        let server_failures = evaluate_v6_constraints(
            &entries,
            mc_version,
            loader_slug,
            &resolved_loader_version,
            java_major,
            "SERVER",
        );
        for sf in server_failures {
            if !failures
                .iter()
                .any(|f| f.project_id == sf.project_id && f.dependency == sf.dependency)
            {
                failures.push(sf);
            }
        }

        if failures.is_empty() {
            return Ok((resolved_loader_version, Vec::new(), resolved_log, all_dropped_roles));
        }

        emit_progress(
            app,
            &format!(
                "V6 Solver (pass {pass}): resolving {} version/loader constraint(s)...",
                failures.len()
            ),
            0.78,
        );

        let mut made_progress = false;
        let mut to_drop: HashSet<String> = HashSet::new();
        let mut drop_reasons: HashMap<String, String> = HashMap::new();

        for pid in &failing_loader_pids {
            if content_mods.iter().any(|m| &m.project_id == pid && !m.locked) {
                to_drop.insert(pid.clone());
                drop_reasons.insert(
                    pid.clone(),
                    format!("Requires newer {loader} than available for Minecraft {mc_version} (newest: {resolved_loader_version})"),
                );
            }
        }
        for f in &failures {
            if f.kind == "loader_mismatch" && !f.project_id.is_empty() {
                if content_mods.iter().any(|m| m.project_id == f.project_id && !m.locked) {
                    to_drop.insert(f.project_id.clone());
                    drop_reasons.insert(
                        f.project_id.clone(),
                        format!(
                            "Requires {} {} (actual: {})",
                            f.dependency, f.required_range, f.actual_version
                        ),
                    );
                    let mut logged = f.clone();
                    logged.action_taken = "dropped".to_string();
                    resolved_log.push(logged);
                }
            }
        }

        let mut mismatch_targets: HashSet<String> = HashSet::new();
        for f in &failures {
            if f.kind == "version_mismatch" && !to_drop.contains(&f.project_id) {
                mismatch_targets.insert(f.dependency.clone());
            }
        }

        for target_dep_id in mismatch_targets {
            let mut all_ranges: Vec<String> = Vec::new();
            for e in &entries {
                if to_drop.contains(&e.project_id) {
                    continue;
                }
                for c in &e.constraints {
                    if c.mod_id == target_dep_id
                        && matches!(c.kind, JarDepKind::Required | JarDepKind::Optional)
                        && !c.version_range.trim().is_empty()
                        && c.version_range.trim() != "*"
                    {
                        all_ranges.push(c.version_range.trim().to_string());
                    }
                }
            }

            let mut solved = false;
            if let Some(lib_idx) = libraries.iter().position(|l| {
                l.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&target_dep_id))
                    || l.slug.eq_ignore_ascii_case(&target_dep_id)
                    || l.slug.replace('-', "_").eq_ignore_ascii_case(&target_dep_id)
            }) {
                if let Some((old_v, new_v)) = try_solve_target_mod_version(
                    client,
                    &mut libraries[lib_idx],
                    &target_dep_id,
                    &all_ranges,
                    mc_version,
                    loader_slug,
                    &resolved_loader_version,
                    jar_cache_dir,
                    cancel,
                )
                .await?
                {
                    solved = true;
                    made_progress = true;
                    actions_out.push(ValidationAction {
                        stage: "V6".to_string(),
                        op: "replaced".to_string(),
                        mod_title: format!("{} ({old_v} -> {new_v})", libraries[lib_idx].title),
                        project_id: libraries[lib_idx].project_id.clone(),
                        reason: format!("Solved library version to satisfy {}", all_ranges.join(" & ")),
                    });
                    for f in failures.iter().filter(|x| x.dependency == target_dep_id) {
                        let mut logged = f.clone();
                        logged.action_taken = "version_solved".to_string();
                        logged.suggested_fix = format!("Updated {} to {new_v}", libraries[lib_idx].title);
                        resolved_log.push(logged);
                    }
                }
            } else if let Some(mod_idx) = content_mods.iter().position(|m| {
                m.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&target_dep_id))
                    || m.slug.eq_ignore_ascii_case(&target_dep_id)
                    || m.slug.replace('-', "_").eq_ignore_ascii_case(&target_dep_id)
            }) {
                if let Some((old_v, new_v)) = try_solve_target_mod_version(
                    client,
                    &mut content_mods[mod_idx],
                    &target_dep_id,
                    &all_ranges,
                    mc_version,
                    loader_slug,
                    &resolved_loader_version,
                    jar_cache_dir,
                    cancel,
                )
                .await?
                {
                    solved = true;
                    made_progress = true;
                    actions_out.push(ValidationAction {
                        stage: "V6".to_string(),
                        op: "replaced".to_string(),
                        mod_title: format!("{} ({old_v} -> {new_v})", content_mods[mod_idx].title),
                        project_id: content_mods[mod_idx].project_id.clone(),
                        reason: format!("Solved mod version to satisfy {}", all_ranges.join(" & ")),
                    });
                    for f in failures.iter().filter(|x| x.dependency == target_dep_id) {
                        let mut logged = f.clone();
                        logged.action_taken = "version_solved".to_string();
                        logged.suggested_fix = format!("Updated {} to {new_v}", content_mods[mod_idx].title);
                        resolved_log.push(logged);
                    }
                }
            }

            if !solved {
                let mut candidates: Vec<(i32, String, String)> = Vec::new();
                for f in failures.iter().filter(|x| x.dependency == target_dep_id && x.kind == "version_mismatch") {
                    if let Some(m) = content_mods.iter().find(|x| x.project_id == f.project_id && !x.locked) {
                        let dep_cnt = entries
                            .iter()
                            .filter(|e| e.constraints.iter().any(|c| m.real_mod_ids.contains(&c.mod_id)))
                            .count();
                        candidates.push((
                            mod_drop_priority(m, dep_cnt),
                            m.project_id.clone(),
                            format!(
                                "Version conflict: requires {} {} (actual: {})",
                                f.dependency, f.required_range, f.actual_version
                            ),
                        ));
                    }
                }
                candidates.sort_by_key(|x| x.0);
                if let Some((_, victim_pid, reason)) = candidates.into_iter().next() {
                    to_drop.insert(victim_pid.clone());
                    drop_reasons.insert(victim_pid.clone(), reason);
                    for f in failures.iter().filter(|x| x.project_id == victim_pid && x.dependency == target_dep_id) {
                        let mut logged = f.clone();
                        logged.action_taken = "dropped".to_string();
                        resolved_log.push(logged);
                    }
                }
            }
        }

        for f in &failures {
            if to_drop.contains(&f.project_id) {
                continue;
            }
            if f.kind == "missing" || f.kind == "incompatible" {
                if content_mods.iter().any(|m| m.project_id == f.project_id && !m.locked) {
                    to_drop.insert(f.project_id.clone());
                    drop_reasons.insert(
                        f.project_id.clone(),
                        format!(
                            "{}: {} ({}, actual: {})",
                            f.kind, f.dependency, f.required_range, f.actual_version
                        ),
                    );
                    let mut logged = f.clone();
                    logged.action_taken = "dropped".to_string();
                    resolved_log.push(logged);
                }
            }
        }

        if !to_drop.is_empty() {
            let dropped_roles = drop_mods_with_dependents(
                &to_drop,
                content_mods,
                &entries,
                removed_history,
                &drop_reasons,
                actions_out,
            );
            if !dropped_roles.is_empty() {
                all_dropped_roles.extend(dropped_roles);
                made_progress = true;
            }
        }

        if !made_progress {
            return Ok((resolved_loader_version, failures, resolved_log, all_dropped_roles));
        }
    }

    let entries = build_v6_entries_from_jar_cache(content_mods, libraries, jar_cache_dir, loader_slug);
    let final_failures = evaluate_v6_constraints(
        &entries,
        mc_version,
        loader_slug,
        &resolved_loader_version,
        java_major,
        "CLIENT",
    );
    Ok((resolved_loader_version, final_failures, resolved_log, all_dropped_roles))
}

/// Ask Agent 3 ONLY to pick catalog replacements for dropped roles (fallback: deterministic catalog pick)
/// so content mod count stays at or above `min_mods` without re-adding any removed mod.
async fn pick_replacements_for_dropped_roles(
    client: &Client,
    config: &LauncherConfig,
    mc_version: &str,
    loader: &str,
    min_mods: usize,
    dropped_roles: &[String],
    content_mods: &mut Vec<AiModCandidate>,
    catalog: &[CatalogEntry],
    rules: &ConflictRulesConfig,
    removed_history: &HashSet<String>,
) -> Vec<String> {
    let needed = min_mods.saturating_sub(content_mods.len());
    if needed == 0 {
        return Vec::new();
    }

    let mut added_titles: Vec<String> = Vec::new();
    let mut active_pids: HashSet<String> = content_mods.iter().map(|m| m.project_id.clone()).collect();
    let mut used_groups: HashSet<String> = content_mods
        .iter()
        .filter_map(|m| find_one_of_group(&m.slug, rules).map(|g| g.id.clone()))
        .collect();

    let mut alts: Vec<Value> = Vec::new();
    for entry in catalog {
        if active_pids.contains(&entry.project_id)
            || removed_history.contains(&entry.project_id)
            || is_slug_blocked(&entry.slug, rules)
        {
            continue;
        }
        if let Some(g) = find_one_of_group(&entry.slug, rules) {
            if used_groups.contains(&g.id) {
                continue;
            }
        }
        alts.push(json!({
            "project_id": entry.project_id,
            "title": entry.title,
            "role": entry.matched_category,
            "side": entry.side_label(),
        }));
        if alts.len() >= 45 {
            break;
        }
    }

    if !alts.is_empty() && !dropped_roles.is_empty() {
        let sys = format!(
            "You are Agent 3 (Replacement Picker) for flyLauncher ({loader} {mc_version}). \
Pick up to {needed} replacement mods strictly from the provided catalog `project_id`s matching the dropped roles. \
Return ONLY JSON: {{\"actions\":[{{\"op\":\"add\",\"project_id\":\"EXACT_ID\",\"reason\":\"short reason\",\"confidence\":0.9}}],\"notes\":\"...\"}}"
        );
        let user_msg = serde_json::to_string_pretty(&json!({
            "needed_count": needed,
            "dropped_roles": dropped_roles,
            "available_catalog_alternatives": alts,
        }))
        .unwrap_or_default();

        if let Ok((patch, _)) =
            call_configured_llm_strict::<RawAgent3Patch>(client, config, "auditor", &sys, &user_msg, 0.25, 10)
                .await
        {
            let cat_map: HashMap<&str, &CatalogEntry> =
                catalog.iter().map(|e| (e.project_id.as_str(), e)).collect();
            for act in patch.actions {
                if content_mods.len() >= min_mods {
                    break;
                }
                let pid = act.project_id.trim();
                if active_pids.contains(pid) || removed_history.contains(pid) {
                    continue;
                }
                let Some(entry) = cat_map.get(pid) else { continue };
                if is_slug_blocked(&entry.slug, rules) {
                    continue;
                }
                if let Some(g) = find_one_of_group(&entry.slug, rules) {
                    if !used_groups.insert(g.id.clone()) {
                        continue;
                    }
                }
                let reason = if act.reason.trim().is_empty() {
                    "Agent 3 replacement for dropped mod".to_string()
                } else {
                    act.reason.trim().to_string()
                };
                active_pids.insert(entry.project_id.clone());
                added_titles.push(entry.title.clone());
                content_mods.push(entry.to_candidate(&entry.matched_category, &reason, false, false));
            }
        }
    }

    for role in dropped_roles.iter().chain(std::iter::once(&String::new())) {
        for entry in catalog {
            if content_mods.len() >= min_mods {
                break;
            }
            if active_pids.contains(&entry.project_id)
                || removed_history.contains(&entry.project_id)
                || is_slug_blocked(&entry.slug, rules)
            {
                continue;
            }
            if !role.is_empty() && !entry.matched_category.eq_ignore_ascii_case(role) {
                continue;
            }
            if let Some(g) = find_one_of_group(&entry.slug, rules) {
                if !used_groups.insert(g.id.clone()) {
                    continue;
                }
            }
            active_pids.insert(entry.project_id.clone());
            added_titles.push(entry.title.clone());
            content_mods.push(entry.to_candidate(
                &entry.matched_category,
                "Catalog replacement to preserve Min mods",
                false,
                false,
            ));
        }
    }

    added_titles
}


// ----------------------------------------------------------------------
// Anchor-First Mod Selection, Version-Family Guard & Modpack Co-Occurrence
// ----------------------------------------------------------------------

const MAX_TECH_CORE_PLATFORMS: usize = 3;
const MAX_ADDONS_PER_CORE: usize = 5;

const KNOWN_PLATFORM_CORE_SLUGS: &[&str] = &[
    "create",
    "ae2",
    "applied-energistics-2",
    "mekanism",
    "thermal-expansion",
    "thermal-foundation",
    "industrial-foregoing",
    "immersive-engineering",
    "refined-storage",
    "ender-io",
    "modern-industrialization",
    "tech-reborn",
    "botania",
    "ars-nouveau",
    "irons-spells-n-spellbooks",
    "blood-magic",
    "twilight-forest",
    "ad-astra",
    "powah",
    "pneumaticcraft-repressurized",
    "oritech",
    "gregtechceu-modern",
    "mystical-agriculture",
];

fn is_tech_brief(brief: &ModpackBrief) -> bool {
    let hay = format!(
        "{} {} {} {}",
        brief.title,
        brief.theme,
        brief.playstyle,
        brief.search_keywords.join(" ")
    )
    .to_ascii_lowercase();
    let kws = [
        "tech", "kinetic", "automation", "machinery", "factory", "factories", "energy",
        "industrial", "mekanism", "create", "ae2", "storage", "pipes", "техн", "механ",
        "индустр", "завод", "энерг",
    ];
    let has_tech_cat = brief
        .mod_categories
        .iter()
        .any(|c| c.category.eq_ignore_ascii_case("technology") && c.priority.eq_ignore_ascii_case("high"));
    has_tech_cat || kws.iter().filter(|&&w| hay.contains(w)).count() >= 2
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogTier {
    PlatformCore,
    Addon { parent_pids: Vec<String> },
    QolPerf,
}

fn classify_catalog_tiers(catalog: &[CatalogEntry]) -> HashMap<String, CatalogTier> {
    let mut dep_inbound: HashMap<String, usize> = HashMap::new();
    let catalog_pids: HashSet<&str> = catalog.iter().map(|e| e.project_id.as_str()).collect();

    for entry in catalog {
        for d in &entry.dependencies {
            if d.dep_type == "required" {
                if let Some(ref pid) = d.project_id {
                    if catalog_pids.contains(pid.as_str()) {
                        *dep_inbound.entry(pid.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    let mut tiers = HashMap::with_capacity(catalog.len());
    for entry in catalog {
        let slug_low = entry.slug.to_ascii_lowercase();
        let inbound = dep_inbound.get(&entry.project_id).copied().unwrap_or(0);
        let is_known_core = KNOWN_PLATFORM_CORE_SLUGS
            .iter()
            .any(|s| slug_low == *s || slug_low.starts_with(&format!("{s}-")));
        let required_catalog_parents: Vec<String> = entry
            .dependencies
            .iter()
            .filter(|d| d.dep_type == "required")
            .filter_map(|d| d.project_id.clone())
            .filter(|pid| catalog_pids.contains(pid.as_str()))
            .collect();

        let is_qol_perf = entry.categories.iter().any(|c| {
            matches!(
                c.as_str(),
                "optimization" | "utility" | "management" | "decoration" | "food"
            )
        }) && !is_known_core
            && required_catalog_parents.is_empty();

        let tier = if (is_known_core && required_catalog_parents.is_empty()) || inbound >= 2 {
            CatalogTier::PlatformCore
        } else if !required_catalog_parents.is_empty()
            || KNOWN_PLATFORM_CORE_SLUGS
                .iter()
                .any(|c| slug_low != *c && (slug_low.starts_with(&format!("{c}-")) || slug_low.contains(&format!("-{c}"))))
        {
            CatalogTier::Addon {
                parent_pids: required_catalog_parents,
            }
        } else if is_qol_perf {
            CatalogTier::QolPerf
        } else {
            CatalogTier::QolPerf
        };
        tiers.insert(entry.project_id.clone(), tier);
    }
    tiers
}

/// Optional soft signal (cached): scan `modrinth.index.json` of top published Modrinth modpacks
/// for `(mc_version, loader_slug)`, map SHA-1 hashes via Modrinth bulk `POST /v2/version_files`
/// to project IDs, and return co-occurrence counts as a soft ranking bonus (never proof).
async fn fetch_modpack_cooccurrence_cached(
    client: &Client,
    mc_version: &str,
    loader_slug: &str,
    cancel: &AtomicBool,
) -> HashMap<String, u32> {
    let cache_key = format!("cooccur:{mc_version}:{loader_slug}");
    if let Some(cached) = cache_get(&cache_key) {
        if let Some(obj) = cached.as_object() {
            return obj
                .iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n as u32)))
                .collect();
        }
    }

    let mut counts: HashMap<String, u32> = HashMap::new();
    let facets = json!([
        ["project_type:modpack"],
        [format!("versions:{mc_version}")],
        [format!("categories:{loader_slug}")]
    ])
    .to_string();

    let hits: Vec<Value> = match client
        .get(format!("{MODRINTH_API}/search"))
        .query(&[
            ("facets", facets.as_str()),
            ("limit", "6"),
            ("index", "downloads"),
        ])
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("hits").and_then(|a| a.as_array()).cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    let mut all_sha1s: Vec<String> = Vec::new();
    for hit in hits.into_iter().take(4) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(pid) = hit.get("project_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(ver) = fetch_compatible_version_cached(client, pid, mc_version, loader_slug).await else {
            continue;
        };
        let Some(file) = extract_primary_file_full(&ver) else {
            continue;
        };
        if file.size.unwrap_or(0) > 12 * 1024 * 1024 {
            continue;
        }
        let Ok(resp) = client
            .get(&file.url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(bytes) = resp.bytes().await else { continue };
        let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes.as_ref())) else {
            continue;
        };
        let Ok(mut idx_file) = zip.by_name("modrinth.index.json") else {
            continue;
        };
        let mut raw = String::new();
        if idx_file.read_to_string(&mut raw).is_err() {
            continue;
        }
        if let Ok(idx_json) = serde_json::from_str::<Value>(&raw) {
            if let Some(files) = idx_json.get("files").and_then(|v| v.as_array()) {
                for f in files {
                    if let Some(h) = f.pointer("/hashes/sha1").and_then(|v| v.as_str()) {
                        let clean = h.trim().to_ascii_lowercase();
                        if clean.len() == 40 {
                            all_sha1s.push(clean);
                        }
                    }
                }
            }
        }
    }

    if !all_sha1s.is_empty() && !cancel.load(Ordering::Relaxed) {
        let mut unique_hashes: Vec<String> = all_sha1s.clone();
        unique_hashes.sort();
        unique_hashes.dedup();
        let mut hash_to_pid: HashMap<String, String> = HashMap::new();

        for chunk in unique_hashes.chunks(200) {
            let body = json!({
                "hashes": chunk,
                "algorithm": "sha1"
            });
            if let Ok(resp) = client
                .post(format!("{MODRINTH_API}/version_files"))
                .json(&body)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(map) = resp.json::<HashMap<String, Value>>().await {
                        for (h, ver_obj) in map {
                            if let Some(pid) = ver_obj.get("project_id").and_then(|v| v.as_str()) {
                                hash_to_pid.insert(h.to_ascii_lowercase(), pid.to_string());
                            }
                        }
                    }
                }
            }
        }
        for h in &all_sha1s {
            if let Some(pid) = hash_to_pid.get(h) {
                *counts.entry(pid.clone()).or_insert(0) += 1;
            }
        }
    }

    let val = Value::Object(
        counts
            .iter()
            .map(|(k, &v)| (k.clone(), Value::from(v)))
            .collect(),
    );
    cache_put(cache_key, val);
    counts
}

fn major_version_number(ver: &str) -> Option<u64> {
    extract_numeric_prefix(ver).first().copied()
}

/// Version-Family Guard: returns `true` when `addon_range` requires a DIFFERENT major version
/// of `core_ver` (e.g. Create `0.5.x` addon `[0.5.1,0.6)` vs Create `6.0.4` core).
pub fn is_major_version_family_mismatch(core_ver: &str, addon_range: &str, is_fabric: bool) -> bool {
    let r = addon_range.trim();
    if r.is_empty() || r == "*" || r.contains("${") || core_ver.trim().is_empty() {
        return false;
    }
    if version_matches_range(core_ver, r, is_fabric) {
        return false;
    }
    let Some(core_maj) = major_version_number(core_ver) else {
        return true;
    };
    let re_ver = Regex::new(r"(\d+)\.(\d+)").ok();
    if let Some(re) = re_ver {
        let mut found_majors: Vec<u64> = Vec::new();
        for cap in re.captures_iter(r) {
            if let Ok(m) = cap[1].parse::<u64>() {
                found_majors.push(m);
            }
        }
        if !found_majors.is_empty() && !found_majors.contains(&core_maj) {
            return true;
        }
    }
    true
}

/// Anchor-First Catalog Pre-Filter:
/// 1. Splits catalog into Core Platforms, Addons, and QoL/Perf.
/// 2. For tech briefs, selects up to 3 core platform anchors first, downloads & inspects their
///    real JAR metadata to lock exact core versions, and caps addons per core mod.
/// 3. Pre-filters addons against locked core versions using Modrinth exact `version_id` + real
///    JAR V6 constraints + Version-Family Guard so Agent 2 ONLY sees satisfiable addons.
/// 4. Applies soft ranking bonus from Modrinth modpack co-occurrence and looser constraints.
async fn anchor_first_filter_catalog(
    client: &Client,
    brief: &ModpackBrief,
    catalog: Vec<CatalogEntry>,
    _mc_version: &str,
    loader_slug: &str,
    locked_ids: &HashSet<String>,
    jar_cache_dir: &Path,
    cooccur: &HashMap<String, u32>,
    cancel: &AtomicBool,
    app: Option<&AppHandle>,
) -> Result<(Vec<CatalogEntry>, HashSet<String>, Vec<String>), String> {
    let is_tech = is_tech_brief(brief);
    let is_fabric = matches!(loader_slug, "fabric" | "quilt");
    let tiers = classify_catalog_tiers(&catalog);
    let mut notes: Vec<String> = Vec::new();

    // Soft-rank catalog: co-occurrence bonus + fewer required deps + downloads
    let mut scored_cat = catalog;
    scored_cat.sort_by(|a, b| {
        let al = locked_ids.contains(&a.project_id);
        let bl = locked_ids.contains(&b.project_id);
        let co_a = cooccur.get(&a.project_id).copied().unwrap_or(0) as u64;
        let co_b = cooccur.get(&b.project_id).copied().unwrap_or(0) as u64;
        let req_a = a.dependencies.iter().filter(|d| d.dep_type == "required").count() as u64;
        let req_b = b.dependencies.iter().filter(|d| d.dep_type == "required").count() as u64;
        let score_a = a
            .downloads
            .saturating_add(co_a.saturating_mul(250_000))
            .saturating_sub(req_a.saturating_mul(30_000));
        let score_b = b
            .downloads
            .saturating_add(co_b.saturating_mul(250_000))
            .saturating_sub(req_b.saturating_mul(30_000));
        bl.cmp(&al).then_with(|| score_b.cmp(&score_a))
    });

    // 1. Pick core platform anchors (for tech briefs cap at MAX_TECH_CORE_PLATFORMS = 3)
    let mut chosen_cores: Vec<&CatalogEntry> = Vec::new();
    let max_cores = if is_tech { MAX_TECH_CORE_PLATFORMS } else { 6 };
    for entry in &scored_cat {
        if matches!(tiers.get(&entry.project_id), Some(CatalogTier::PlatformCore)) {
            if locked_ids.contains(&entry.project_id) || chosen_cores.len() < max_cores {
                chosen_cores.push(entry);
            }
        }
    }

    let chosen_core_pids: HashSet<String> = chosen_cores.iter().map(|c| c.project_id.clone()).collect();
    let chosen_core_vids: HashMap<String, String> = chosen_cores
        .iter()
        .map(|c| (c.project_id.clone(), c.version_id.clone()))
        .collect();

    // 2. Download & inspect ONLY the chosen core platform JARs to lock exact real modId -> version
    let mut locked_core_versions: HashMap<String, String> = HashMap::new();
    if !chosen_cores.is_empty() {
        emit_progress(
            app,
            &format!(
                "Anchor-first pre-check: inspecting {} core platform mod(s)...",
                chosen_cores.len()
            ),
            0.43,
        );
        for core in &chosen_cores {
            check_cancelled(cancel)?;
            let dest = jar_cache_dir.join(format!("{}__{}", core.project_id, core.file.filename));
            if !dest.is_file() {
                let _ = download_file_atomic(
                    client,
                    &core.file.url,
                    &dest,
                    core.file.sha1.as_deref(),
                    core.file.size,
                    1,
                )
                .await;
            }
            let meta = inspect_mod_jar_metadata(&dest, loader_slug);
            for (mid, mv) in &meta.mod_versions {
                locked_core_versions.insert(mid.to_ascii_lowercase(), mv.clone());
            }
            if meta.mod_versions.is_empty() && !core.version_number.is_empty() {
                let fallback = core.slug.to_ascii_lowercase().replace('-', "_");
                locked_core_versions.insert(fallback, core.version_number.clone());
            }
        }
    }

    // 3. Filter addons against locked core versions & Version-Family Guard (cap addons per core for tech briefs)
    let mut filtered: Vec<CatalogEntry> = Vec::with_capacity(scored_cat.len());
    let mut addons_per_core: HashMap<String, usize> = HashMap::new();
    let mut rejected_addons = 0usize;
    let mut core_cap_skipped = 0usize;

    for entry in scored_cat {
        check_cancelled(cancel)?;
        let tier = tiers.get(&entry.project_id).cloned().unwrap_or(CatalogTier::QolPerf);

        if matches!(tier, CatalogTier::PlatformCore) {
            if chosen_core_pids.contains(&entry.project_id) {
                filtered.push(entry);
            } else {
                core_cap_skipped += 1;
            }
            continue;
        }

        if let CatalogTier::Addon { ref parent_pids } = tier {
            if is_tech
                && !locked_ids.contains(&entry.project_id)
                && !parent_pids.is_empty()
                && !parent_pids.iter().any(|p| chosen_core_pids.contains(p))
            {
                rejected_addons += 1;
                continue;
            }

            let exact_vid_mismatch = entry.dependencies.iter().any(|d| {
                d.dep_type == "required"
                    && d.project_id
                        .as_deref()
                        .zip(d.version_id.as_deref())
                        .is_some_and(|(dp, dv)| {
                            chosen_core_vids
                                .get(dp)
                                .is_some_and(|locked_v| !locked_v.is_empty() && locked_v != dv)
                        })
            });
            if exact_vid_mismatch && !locked_ids.contains(&entry.project_id) {
                rejected_addons += 1;
                continue;
            }

            if is_tech && !locked_ids.contains(&entry.project_id) {
                if let Some(main_parent) = parent_pids.iter().find(|p| chosen_core_pids.contains(*p)) {
                    let cnt = addons_per_core.get(main_parent).copied().unwrap_or(0);
                    if cnt >= MAX_ADDONS_PER_CORE {
                        rejected_addons += 1;
                        continue;
                    }
                }
            }

            if !locked_core_versions.is_empty() && !locked_ids.contains(&entry.project_id) {
                let dest = jar_cache_dir.join(format!("{}__{}", entry.project_id, entry.file.filename));
                if !dest.is_file() && filtered.len() < 90 {
                    let _ = download_file_atomic(
                        client,
                        &entry.file.url,
                        &dest,
                        entry.file.sha1.as_deref(),
                        entry.file.size,
                        1,
                    )
                    .await;
                }
                if dest.is_file() {
                    let meta = inspect_mod_jar_metadata(&dest, loader_slug);
                    let mut family_clash = false;
                    for c in &meta.constraints {
                        if matches!(c.kind, JarDepKind::Required | JarDepKind::Optional)
                            && !c.version_range.trim().is_empty()
                            && c.version_range.trim() != "*"
                        {
                            if let Some(core_ver) = locked_core_versions.get(&c.mod_id) {
                                if is_major_version_family_mismatch(core_ver, &c.version_range, is_fabric) {
                                    family_clash = true;
                                    break;
                                }
                            }
                        }
                    }
                    if family_clash {
                        rejected_addons += 1;
                        continue;
                    }
                }
            }

            if let Some(main_parent) = parent_pids.iter().find(|p| chosen_core_pids.contains(*p)) {
                *addons_per_core.entry(main_parent.clone()).or_insert(0) += 1;
            }
        }

        filtered.push(entry);
    }

    if core_cap_skipped > 0 || rejected_addons > 0 {
        notes.push(format!(
            "Anchor-first filter locked {} core platform(s) (skipped {} extra heavy core(s), filtered {} incompatible/excess addon(s)).",
            chosen_core_pids.len(),
            core_cap_skipped,
            rejected_addons
        ));
    }

    Ok((filtered, chosen_core_pids, notes))
}

// ----------------------------------------------------------------------
// Static Check V7: Duplicate Shaded Classes, Mixin Collisions, Env Mismatch
// + `ClassIndex` (class/package -> jar -> mod_id) for Smoke Log Attribution
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ClassOwner {
    pub jar_name: String,
    pub project_id: String,
    pub mod_id: String,
    pub mod_title: String,
    pub is_library: bool,
    pub locked: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ClassIndex {
    /// Full slash class path (`com/simibubi/create/Create.class`) -> owners
    pub exact_classes: HashMap<String, Vec<ClassOwner>>,
    /// 3-segment package prefix (`com.simibubi.create`) -> owners
    pub package_owners: HashMap<String, Vec<ClassOwner>>,
    /// Mixin config filename (`create.mixins.json`) -> owners
    pub mixin_configs: HashMap<String, Vec<ClassOwner>>,
}

impl ClassIndex {
    fn register_class(&mut self, class_path: &str, owner: &ClassOwner) {
        self.exact_classes
            .entry(class_path.to_string())
            .or_default()
            .push(owner.clone());

        let dot_path = class_path
            .strip_suffix(".class")
            .unwrap_or(class_path)
            .replace('/', ".");
        let segs: Vec<&str> = dot_path.split('.').collect();
        if segs.len() >= 3 {
            let pkg3 = format!("{}.{}.{}", segs[0], segs[1], segs[2]);
            let list = self.package_owners.entry(pkg3).or_default();
            if !list.iter().any(|o| o.project_id == owner.project_id && o.mod_id == owner.mod_id) {
                list.push(owner.clone());
            }
        }
    }

    fn register_mixin(&mut self, cfg_name: &str, owner: &ClassOwner) {
        let low = cfg_name.to_ascii_lowercase();
        let list = self.mixin_configs.entry(low).or_default();
        if !list.iter().any(|o| o.project_id == owner.project_id) {
            list.push(owner.clone());
        }
    }

    /// Look up owning mod IDs for a Java stacktrace frame like `com.simibubi.create.content.kinetics.Block`.
    pub fn lookup_stacktrace_class(&self, dotted_class: &str) -> Vec<String> {
        let clean = dotted_class
            .split('$')
            .next()
            .unwrap_or(dotted_class)
            .trim();
        let slash = format!("{}.class", clean.replace('.', "/"));
        if let Some(owners) = self.exact_classes.get(&slash) {
            return owners.iter().map(|o| o.mod_id.clone()).collect();
        }
        let segs: Vec<&str> = clean.split('.').collect();
        if segs.len() >= 3 {
            let pkg3 = format!("{}.{}.{}", segs[0], segs[1], segs[2]);
            if let Some(owners) = self.package_owners.get(&pkg3) {
                return owners.iter().map(|o| o.mod_id.clone()).collect();
            }
        }
        Vec::new()
    }
}

fn sha1_bytes_hex(bytes: &[u8]) -> String {
    let mut h = <Sha1 as sha1::Digest>::new();
    <Sha1 as sha1::Digest>::update(&mut h, bytes);
    format!("{:x}", <Sha1 as sha1::Digest>::finalize(h))
}

#[derive(Debug, Default)]
struct JarV7Scan {
    /// Top-level `.class` entries in this JAR (`class_path -> sha1_hex`)
    class_hashes: HashMap<String, String>,
    /// Nested Jar-in-Jar (`META-INF/jarjar/` or `META-INF/jars/`) `.class` entries.
    /// Loaders (Fabric JiJ / NeoForge JarJar / Forge JarJar) deduplicate these by newest version!
    nested_class_hashes: HashMap<String, String>,
    /// Top-level mixin config basenames (`foo.mixins.json`)
    mixin_configs: HashSet<String>,
    /// Nested Jar-in-Jar mixin config basenames
    nested_mixin_configs: HashSet<String>,
    /// Top-level mixin plugin classes
    mixin_plugins: HashSet<String>,
    mixin_entries: HashMap<String, Vec<String>>,
}

fn is_ignored_shared_class_prefix(cls_path: &str) -> bool {
    const IGNORED_PREFIXES: &[&str] = &[
        "com/llamalad7/mixinextras/",
        "org/jetbrains/annotations/",
        "org/intellij/lang/annotations/",
        "javax/annotation/",
        "org/slf4j/",
        "com/google/gson/",
        "org/apache/commons/",
        "io/netty/",
        "org/objectweb/asm/",
        "org/checkerframework/",
        "com/google/errorprone/",
    ];
    IGNORED_PREFIXES.iter().any(|p| cls_path.starts_with(p))
}

fn scan_archive_for_v7<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    out: &mut JarV7Scan,
    depth: u8,
) {
    let mut nested_jars: Vec<String> = Vec::new();

    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();

        if depth == 0
            && name.ends_with(".jar")
            && (name.starts_with("META-INF/jarjar/") || name.starts_with("META-INF/jars/"))
        {
            nested_jars.push(name);
            continue;
        }

        let base = name.rsplit('/').next().unwrap_or(&name).to_ascii_lowercase();
        if (base.ends_with(".mixins.json") || (base.starts_with("mixins.") && base.ends_with(".json")))
            && entry.size() < 256 * 1024
        {
            if depth == 0 {
                out.mixin_configs.insert(base.clone());
            } else {
                out.nested_mixin_configs.insert(base.clone());
            }
            let mut raw = String::new();
            if entry.read_to_string(&mut raw).is_ok() {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    if depth == 0 {
                        if let Some(plugin) = val.get("plugin").and_then(|v| v.as_str()) {
                            let p = plugin.trim();
                            if !p.is_empty() {
                                out.mixin_plugins.insert(p.to_string());
                            }
                        }
                    }
                    let pkg = val.get("package").and_then(|v| v.as_str()).unwrap_or("").trim();
                    for key in ["mixins", "client", "server"] {
                        if let Some(arr) = val.get(key).and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Some(cls) = item.as_str() {
                                    let short = cls.rsplit('.').next().unwrap_or(cls).to_ascii_lowercase();
                                    let target_hint = short
                                        .trim_start_matches("mixin")
                                        .trim_end_matches("mixin")
                                        .trim_matches('_')
                                        .to_string();
                                    if target_hint.len() >= 5 {
                                        out.mixin_entries
                                            .entry(target_hint)
                                            .or_default()
                                            .push(format!("{base}:{pkg}.{cls}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        if !name.ends_with(".class")
            || name.starts_with("META-INF/")
            || name == "module-info.class"
            || name.ends_with("/module-info.class")
            || name.contains('$')
        {
            continue;
        }
        if entry.size() > 2 * 1024 * 1024 {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size().min(65536) as usize);
        if entry.read_to_end(&mut buf).is_ok() {
            let h = sha1_bytes_hex(&buf);
            if depth == 0 {
                out.class_hashes.entry(name).or_insert(h);
            } else {
                out.nested_class_hashes.entry(name).or_insert(h);
            }
        }
    }

    if depth == 0 {
        for nj in nested_jars {
            let Ok(mut entry) = archive.by_name(&nj) else {
                continue;
            };
            if entry.size() > 16 * 1024 * 1024 {
                continue;
            }
            let mut buf = Vec::new();
            if entry.read_to_end(&mut buf).is_ok() {
                if let Ok(mut nested) = ZipArchive::new(Cursor::new(buf)) {
                    scan_archive_for_v7(&mut nested, out, 1);
                }
            }
        }
    }
}

fn scan_jar_file_for_v7(jar_path: &Path) -> JarV7Scan {
    let mut scan = JarV7Scan::default();
    let Ok(file) = File::open(jar_path) else {
        return scan;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return scan;
    };
    scan_archive_for_v7(&mut archive, &mut scan, 0);
    scan
}

/// Deterministic Check V7:
/// 1. Duplicate classes in different JARs with DIFFERENT hashes (shaded library collisions).
/// 2. Mixin config filename & mixin plugin collisions + overlapping mixin target risk hints.
/// 3. Environment mismatches (client-only mod required by a server/both mod).
/// 4. Builds & returns `ClassIndex` for Step 4 runtime log attribution.
fn evaluate_v7_static_checks(
    content_mods: &mut Vec<AiModCandidate>,
    libraries: &[AiModCandidate],
    jar_cache_dir: &Path,
    loader_slug: &str,
    removed_history: &mut HashSet<String>,
    actions_out: &mut Vec<ValidationAction>,
) -> (Vec<V7StaticFinding>, ClassIndex, Vec<String>) {
    let mut class_index = ClassIndex::default();
    let mut findings: Vec<V7StaticFinding> = Vec::new();

    let mut first_class_seen: HashMap<String, (String, ClassOwner)> = HashMap::new();
    let mut first_mixin_cfg: HashMap<String, ClassOwner> = HashMap::new();
    let mut first_mixin_plugin: HashMap<String, ClassOwner> = HashMap::new();
    let mut mixin_target_owners: HashMap<String, Vec<(String, String)>> = HashMap::new();

    let mut drop_pids: HashSet<String> = HashSet::new();
    let mut drop_reasons: HashMap<String, String> = HashMap::new();
    let mut seen_pair_class: HashSet<String> = HashSet::new();

    let all_items: Vec<(bool, AiModCandidate)> = libraries
        .iter()
        .cloned()
        .map(|l| (true, l))
        .chain(content_mods.iter().cloned().map(|m| (false, m)))
        .collect();

    let mut client_only_mod_ids: HashSet<String> = HashSet::new();
    for (_, m) in &all_items {
        if m.side.eq_ignore_ascii_case("client") {
            for rid in &m.real_mod_ids {
                client_only_mod_ids.insert(rid.to_ascii_lowercase());
            }
            client_only_mod_ids.insert(m.slug.to_ascii_lowercase().replace('-', "_"));
        }
    }

    for (is_lib, m) in &all_items {
        let jar_path = jar_cache_dir.join(format!("{}__{}", m.project_id, m.filename));
        if !jar_path.is_file() {
            continue;
        }
        let owner = ClassOwner {
            jar_name: m.filename.clone(),
            project_id: m.project_id.clone(),
            mod_id: m
                .real_mod_ids
                .first()
                .cloned()
                .unwrap_or_else(|| m.slug.to_ascii_lowercase().replace('-', "_")),
            mod_title: m.title.clone(),
            is_library: *is_lib,
            locked: m.locked,
        };

        if !m.side.eq_ignore_ascii_case("client") {
            let meta = inspect_mod_jar_metadata(&jar_path, loader_slug);
            for c in &meta.constraints {
                if c.kind == JarDepKind::Required
                    && !c.side.eq_ignore_ascii_case("CLIENT")
                    && client_only_mod_ids.contains(&c.mod_id)
                {
                    findings.push(V7StaticFinding {
                        kind: "env_mismatch".to_string(),
                        severity: "high".to_string(),
                        mod_a: m.title.clone(),
                        mod_b: c.mod_id.clone(),
                        target: format!("required dep '{}' is client-only", c.mod_id),
                        detail: format!(
                            "{} (side: {}) requires client-only mod '{}' on server/both side",
                            m.title, m.side, c.mod_id
                        ),
                        action_taken: if !*is_lib && !m.locked {
                            drop_pids.insert(m.project_id.clone());
                            drop_reasons.insert(
                                m.project_id.clone(),
                                format!("V7 env mismatch: requires client-only mod '{}'", c.mod_id),
                            );
                            "dropped".to_string()
                        } else {
                            "warning".to_string()
                        },
                    });
                }
            }
        }

        let scan = scan_jar_file_for_v7(&jar_path);

        // 2a. Top-level classes: true shaded collisions on the JVM classpath
        for (cls_path, sha1) in &scan.class_hashes {
            class_index.register_class(cls_path, &owner);
            if is_ignored_shared_class_prefix(cls_path) {
                continue;
            }

            if let Some((prev_sha1, prev_owner)) = first_class_seen.get(cls_path) {
                if prev_owner.project_id != owner.project_id && prev_sha1 != sha1 {
                    let pair_key = format!("cls:{}:{}", prev_owner.project_id, owner.project_id);
                    if seen_pair_class.insert(pair_key) {
                        let victim_pid = if !owner.is_library && !owner.locked {
                            Some((owner.project_id.clone(), owner.mod_title.clone()))
                        } else if !prev_owner.is_library && !prev_owner.locked {
                            Some((prev_owner.project_id.clone(), prev_owner.mod_title.clone()))
                        } else {
                            None
                        };
                        let (sev, action_str) = if let Some((vpid, vtitle)) = victim_pid {
                            drop_pids.insert(vpid.clone());
                            drop_reasons.insert(
                                vpid,
                                format!(
                                    "V7 duplicate class with different bytecode: {} (conflicts with {})",
                                    cls_path,
                                    if vtitle == owner.mod_title { &prev_owner.mod_title } else { &owner.mod_title }
                                ),
                            );
                            ("high", format!("dropped {vtitle}"))
                        } else {
                            // Both are libraries/locked: report as medium warning so S1 smoke test still runs
                            ("medium", "warning".to_string())
                        };
                        findings.push(V7StaticFinding {
                            kind: "duplicate_class".to_string(),
                            severity: sev.to_string(),
                            mod_a: prev_owner.mod_title.clone(),
                            mod_b: owner.mod_title.clone(),
                            target: cls_path.clone(),
                            detail: format!(
                                "Shaded/duplicate top-level class '{}' has differing bytecode hashes in {} and {}",
                                cls_path, prev_owner.jar_name, owner.jar_name
                            ),
                            action_taken: action_str,
                        });
                    }
                }
            } else {
                first_class_seen.insert(cls_path.clone(), (sha1.clone(), owner.clone()));
            }
        }

        // 2b. Nested Jar-in-Jar (`META-INF/jarjar/`, `META-INF/jars/`) classes:
        // Index them for runtime stacktrace attribution, and report differing copies as low-severity
        // `loader_keeps_newest` (Fabric/Forge/NeoForge JiJ deduplicates nested JARs automatically).
        for (cls_path, sha1) in &scan.nested_class_hashes {
            class_index.register_class(cls_path, &owner);
            if is_ignored_shared_class_prefix(cls_path) {
                continue;
            }
            if let Some((prev_sha1, prev_owner)) = first_class_seen.get(cls_path) {
                if prev_owner.project_id != owner.project_id && prev_sha1 != sha1 {
                    let pair_key = format!("jij:{}:{}", prev_owner.project_id, owner.project_id);
                    if seen_pair_class.insert(pair_key) && findings.len() < 40 {
                        findings.push(V7StaticFinding {
                            kind: "duplicate_class".to_string(),
                            severity: "low".to_string(),
                            mod_a: prev_owner.mod_title.clone(),
                            mod_b: owner.mod_title.clone(),
                            target: cls_path.clone(),
                            detail: format!(
                                "Nested Jar-in-Jar class '{}' differs between {} and {} (loader resolves newest version)",
                                cls_path, prev_owner.jar_name, owner.jar_name
                            ),
                            action_taken: "loader_keeps_newest".to_string(),
                        });
                    }
                }
            }
        }

        for cfg_name in &scan.nested_mixin_configs {
            class_index.register_mixin(cfg_name, &owner);
        }

        for cfg_name in &scan.mixin_configs {
            class_index.register_mixin(cfg_name, &owner);
            if let Some(prev_owner) = first_mixin_cfg.get(cfg_name) {
                if prev_owner.project_id != owner.project_id {
                    let (sev, action_str) = if !owner.is_library && !owner.locked {
                        drop_pids.insert(owner.project_id.clone());
                        drop_reasons.insert(
                            owner.project_id.clone(),
                            format!("V7 mixin config collision '{}' with {}", cfg_name, prev_owner.mod_title),
                        );
                        ("high", format!("dropped {}", owner.mod_title))
                    } else if !prev_owner.is_library && !prev_owner.locked {
                        drop_pids.insert(prev_owner.project_id.clone());
                        drop_reasons.insert(
                            prev_owner.project_id.clone(),
                            format!("V7 mixin config collision '{}' with {}", cfg_name, owner.mod_title),
                        );
                        ("high", format!("dropped {}", prev_owner.mod_title))
                    } else {
                        ("medium", "warning".to_string())
                    };
                    findings.push(V7StaticFinding {
                        kind: "mixin_collision".to_string(),
                        severity: sev.to_string(),
                        mod_a: prev_owner.mod_title.clone(),
                        mod_b: owner.mod_title.clone(),
                        target: cfg_name.clone(),
                        detail: format!(
                            "Identical top-level mixin config '{}' found in both {} and {}",
                            cfg_name, prev_owner.mod_title, owner.mod_title
                        ),
                        action_taken: action_str,
                    });
                }
            } else {
                first_mixin_cfg.insert(cfg_name.clone(), owner.clone());
            }
        }

        for plugin_cls in &scan.mixin_plugins {
            if let Some(prev_owner) = first_mixin_plugin.get(plugin_cls) {
                if prev_owner.project_id != owner.project_id {
                    let (sev, action_str) = if !owner.is_library && !owner.locked {
                        drop_pids.insert(owner.project_id.clone());
                        drop_reasons.insert(
                            owner.project_id.clone(),
                            format!("V7 mixin plugin collision '{}' with {}", plugin_cls, prev_owner.mod_title),
                        );
                        ("high", format!("dropped {}", owner.mod_title))
                    } else if !prev_owner.is_library && !prev_owner.locked {
                        drop_pids.insert(prev_owner.project_id.clone());
                        drop_reasons.insert(
                            prev_owner.project_id.clone(),
                            format!("V7 mixin plugin collision '{}' with {}", plugin_cls, owner.mod_title),
                        );
                        ("high", format!("dropped {}", prev_owner.mod_title))
                    } else {
                        ("medium", "warning".to_string())
                    };
                    findings.push(V7StaticFinding {
                        kind: "mixin_collision".to_string(),
                        severity: sev.to_string(),
                        mod_a: prev_owner.mod_title.clone(),
                        mod_b: owner.mod_title.clone(),
                        target: plugin_cls.clone(),
                        detail: format!(
                            "Same top-level mixin plugin class '{}' declared by {} and {}",
                            plugin_cls, prev_owner.mod_title, owner.mod_title
                        ),
                        action_taken: action_str,
                    });
                }
            } else {
                first_mixin_plugin.insert(plugin_cls.clone(), owner.clone());
            }
        }

        for (target_hint, entries) in &scan.mixin_entries {
            if let Some(first_e) = entries.first() {
                mixin_target_owners
                    .entry(target_hint.clone())
                    .or_default()
                    .push((owner.mod_title.clone(), first_e.clone()));
            }
        }
    }

    let mut medium_count = 0usize;
    for (target_hint, mods_hitting) in mixin_target_owners {
        if mods_hitting.len() >= 2 && medium_count < 8 {
            if mods_hitting[0].0 != mods_hitting[1].0
                && matches!(
                    target_hint.as_str(),
                    "levelrenderer" | "gamerenderer" | "minecraft" | "minecraftserver"
                        | "chunkmap" | "serverlevel" | "livingentity" | "player" | "blockstate"
                )
            {
                medium_count += 1;
                findings.push(V7StaticFinding {
                    kind: "mixin_target_risk".to_string(),
                    severity: "medium".to_string(),
                    mod_a: mods_hitting[0].0.clone(),
                    mod_b: mods_hitting[1].0.clone(),
                    target: target_hint,
                    detail: format!(
                        "Overlapping mixin target ({} & {}) — watch for @Overwrite/@Redirect conflicts",
                        mods_hitting[0].1, mods_hitting[1].1
                    ),
                    action_taken: "reported".to_string(),
                });
            }
        }
    }

    let mut dropped_roles: Vec<String> = Vec::new();
    if !drop_pids.is_empty() {
        let mut kept = Vec::with_capacity(content_mods.len());
        for m in content_mods.drain(..) {
            if drop_pids.contains(&m.project_id) && !m.locked {
                let reason = drop_reasons
                    .get(&m.project_id)
                    .cloned()
                    .unwrap_or_else(|| "V7 static collision".to_string());
                removed_history.insert(m.project_id.clone());
                dropped_roles.push(m.role.clone());
                actions_out.push(ValidationAction {
                    stage: "V7".to_string(),
                    op: "removed".to_string(),
                    mod_title: m.title,
                    project_id: m.project_id,
                    reason,
                });
            } else {
                kept.push(m);
            }
        }
        *content_mods = kept;
    }

    (findings, class_index, dropped_roles)
}

// ----------------------------------------------------------------------
// Log Pattern Severity Table & Stacktrace/Namespace Attribution Engine
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSeverity {
    Critical,
    Major,
    Minor,
}

#[derive(Debug, Clone)]
pub struct LogSeverityHit {
    pub severity: LogSeverity,
    pub pattern: String,
    pub line: String,
    pub attributed_mods: Vec<String>,
}

const LOG_SEVERITY_TABLE: &[(&str, LogSeverity)] = &[
    // Critical: immediate FAIL
    ("NoSuchMethodError", LogSeverity::Critical),
    ("NoClassDefFoundError", LogSeverity::Critical),
    ("ClassNotFoundException", LogSeverity::Critical),
    ("AbstractMethodError", LogSeverity::Critical),
    ("IncompatibleClassChangeError", LogSeverity::Critical),
    ("MixinApplyError", LogSeverity::Critical),
    ("MixinTransformerError", LogSeverity::Critical),
    ("Critical injection failure", LogSeverity::Critical),
    ("org.spongepowered.asm.mixin.transformer.throwables", LogSeverity::Critical),
    ("Exception ticking world", LogSeverity::Critical),
    ("Mod loading has failed", LogSeverity::Critical),
    ("Missing or unsupported mandatory dependencies", LogSeverity::Critical),
    ("Incompatible mods found", LogSeverity::Critical),
    ("Error loading mods", LogSeverity::Critical),
    ("ModResolutionException", LogSeverity::Critical),
    ("ModLoadingException", LogSeverity::Critical),
    ("Encountered an unexpected exception", LogSeverity::Critical),
    ("Failed to start the minecraft server", LogSeverity::Critical),
    ("A fatal error has been detected", LogSeverity::Critical),
    // Major: >= 5 distinct errors also fail the test!
    ("Parsing error loading recipe", LogSeverity::Major),
    ("Couldn't parse data file", LogSeverity::Major),
    ("Unknown recipe type", LogSeverity::Major),
    ("Unknown ingredient type", LogSeverity::Major),
    ("Unknown recipe serializer", LogSeverity::Major),
    ("Failed to load datapack", LogSeverity::Major),
    ("Missing registry entry", LogSeverity::Major),
    ("Registry entry not present", LogSeverity::Major),
    ("Failed to parse loot table", LogSeverity::Major),
    ("Error loading advancement", LogSeverity::Major),
    ("Failed to load a valid ResourcePackInfo", LogSeverity::Major),
    // Minor: reported only, does not fail test
    ("Failed to load texture", LogSeverity::Minor),
    ("Unknown tag", LogSeverity::Minor),
    ("Deprecated", LogSeverity::Minor),
];

const MAJOR_ERROR_FAIL_THRESHOLD: usize = 5;

/// Scan the full server/client log using the severity table and attribute every critical/major
/// error to mod IDs via (a) `namespace:id` in the message, (b) stacktrace Java class/package
/// lookup via V7's `ClassIndex`, and (c) mixin config filenames.
pub fn scan_log_severity_and_attribute(
    log_text: &str,
    content_mods: &[AiModCandidate],
    class_index: &ClassIndex,
) -> (Vec<LogSeverityHit>, Vec<String>, Vec<String>, usize, usize) {
    let re_ns = Regex::new(r"\b([a-z][a-z0-9_]{2,31}):[a-z0-9_./\-]+").ok();
    let re_frame = Regex::new(r"\bat\s+([a-zA-Z0-9_.$]+)\.[a-zA-Z0-9_$<>]+\(").ok();
    let re_mixin = Regex::new(r"(?i)([a-z0-9_\-]+\.mixins\.json|mixins\.[a-z0-9_\-]+\.json)").ok();

    let known_mod_ids: HashSet<String> = content_mods
        .iter()
        .flat_map(|m| {
            let mut ids = m.real_mod_ids.clone();
            ids.push(m.slug.to_ascii_lowercase());
            ids.push(m.slug.to_ascii_lowercase().replace('-', "_"));
            ids
        })
        .collect();

    let lines: Vec<&str> = log_text.lines().collect();
    let mut hits: Vec<LogSeverityHit> = Vec::new();
    let mut critical_markers: Vec<String> = Vec::new();
    let mut seen_crit: HashSet<String> = HashSet::new();
    let mut attributed_all: Vec<String> = Vec::new();
    let mut seen_attr: HashSet<String> = HashSet::new();
    let mut crit_count = 0usize;
    let mut major_count = 0usize;

    for (idx, raw_line) in lines.iter().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut matched_pat: Option<(&str, LogSeverity)> = None;
        for &(pat, sev) in LOG_SEVERITY_TABLE {
            if line.contains(pat) {
                matched_pat = Some((pat, sev));
                break;
            }
        }
        let Some((pat, sev)) = matched_pat else {
            continue;
        };

        let mut mods_for_hit: Vec<String> = Vec::new();
        let mut add_mod = |mid: String| {
            let low = mid.trim().to_ascii_lowercase();
            if low.is_empty()
                || is_builtin_or_ignored_dep(&low)
                || matches!(low.as_str(), "minecraft" | "neoforge" | "forge" | "fabric" | "java" | "http" | "https")
            {
                return;
            }
            if !mods_for_hit.contains(&low) {
                mods_for_hit.push(low.clone());
            }
            if sev != LogSeverity::Minor && seen_attr.insert(low.clone()) {
                attributed_all.push(low);
            }
        };

        let end_idx = (idx + 11).min(lines.len());
        for scan_l in &lines[idx..end_idx] {
            if let Some(ref re) = re_ns {
                for cap in re.captures_iter(scan_l) {
                    let ns = cap[1].to_ascii_lowercase();
                    if known_mod_ids.contains(&ns) {
                        add_mod(ns);
                    }
                }
            }
            if let Some(ref re) = re_mixin {
                for cap in re.captures_iter(scan_l) {
                    let cfg = cap[1].to_ascii_lowercase();
                    if let Some(owners) = class_index.mixin_configs.get(&cfg) {
                        for o in owners {
                            add_mod(o.mod_id.clone());
                        }
                    } else {
                        let stem = cfg
                            .trim_end_matches(".mixins.json")
                            .trim_start_matches("mixins.")
                            .trim_end_matches(".json")
                            .to_string();
                        if known_mod_ids.contains(&stem) {
                            add_mod(stem);
                        }
                    }
                }
            }
            if let Some(ref re) = re_frame {
                if let Some(cap) = re.captures(scan_l) {
                    let cls = &cap[1];
                    if !cls.starts_with("java.")
                        && !cls.starts_with("javax.")
                        && !cls.starts_with("sun.")
                        && !cls.starts_with("jdk.")
                        && !cls.starts_with("net.minecraft.")
                        && !cls.starts_with("net.neoforged.")
                        && !cls.starts_with("net.minecraftforge.")
                        && !cls.starts_with("org.spongepowered.")
                    {
                        for mid in class_index.lookup_stacktrace_class(cls) {
                            add_mod(mid);
                        }
                    }
                }
            }
        }

        match sev {
            LogSeverity::Critical => {
                crit_count += 1;
                if seen_crit.insert(pat.to_string()) {
                    critical_markers.push(pat.to_string());
                }
            }
            LogSeverity::Major => {
                major_count += 1;
            }
            LogSeverity::Minor => {}
        }

        if hits.len() < 40 {
            hits.push(LogSeverityHit {
                severity: sev,
                pattern: pat.to_string(),
                line: line.chars().take(200).collect(),
                attributed_mods: mods_for_hit,
            });
        }
    }

    if major_count >= MAJOR_ERROR_FAIL_THRESHOLD && seen_crit.insert("Major data/recipe errors".to_string()) {
        critical_markers.push(format!("{major_count} major recipe/datapack/registry errors"));
    }

    (hits, critical_markers, attributed_all, crit_count, major_count)
}

// ----------------------------------------------------------------------
// Pure-Rust RFC 1952 GZIP + Minimal Flat World `level.dat` Generator for S2 QuickPlay
// ----------------------------------------------------------------------

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn gzip_store_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 32);
    out.extend_from_slice(&[0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xFF]);
    let mut pos = 0usize;
    if raw.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        while pos < raw.len() {
            let end = (pos + 65535).min(raw.len());
            let chunk = &raw[pos..end];
            let is_final = end == raw.len();
            out.push(if is_final { 0x01 } else { 0x00 });
            let len16 = chunk.len() as u16;
            out.extend_from_slice(&len16.to_le_bytes());
            out.extend_from_slice(&(!len16).to_le_bytes());
            out.extend_from_slice(chunk);
            pos = end;
        }
    }
    let crc = crc32_ieee(raw);
    let isize_u32 = raw.len() as u32;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_u32.to_le_bytes());
    out
}

fn nbt_write_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    buf.extend_from_slice(&(b.len() as u16).to_be_bytes());
    buf.extend_from_slice(b);
}

fn nbt_tag_int(buf: &mut Vec<u8>, name: &str, val: i32) {
    buf.push(3);
    nbt_write_str(buf, name);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn nbt_tag_long(buf: &mut Vec<u8>, name: &str, val: i64) {
    buf.push(4);
    nbt_write_str(buf, name);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn nbt_tag_byte(buf: &mut Vec<u8>, name: &str, val: i8) {
    buf.push(1);
    nbt_write_str(buf, name);
    buf.push(val as u8);
}

fn nbt_tag_string(buf: &mut Vec<u8>, name: &str, val: &str) {
    buf.push(8);
    nbt_write_str(buf, name);
    nbt_write_str(buf, val);
}

fn mc_data_version_for_quickplay(mc_version: &str) -> i32 {
    match mc_version.trim() {
        "1.20" => 3463,
        "1.20.1" => 3465,
        "1.20.2" => 3578,
        "1.20.4" => 3700,
        "1.20.6" => 3839,
        "1.21" => 3953,
        "1.21.1" => 3955,
        "1.21.4" => 4189,
        _ => 3955,
    }
}

/// Pre-generate a minimal valid singleplayer world `<run_dir>/saves/<world_name>/level.dat`
/// so Minecraft 1.20+ can auto-join it with `--quickPlaySingleplayer <world_name>`.
fn create_quickplay_smoke_world(run_dir: &Path, world_name: &str, mc_version: &str) -> Result<(), String> {
    let world_dir = run_dir.join("saves").join(world_name);
    fs::create_dir_all(&world_dir)
        .map_err(|e| format!("Failed creating quickplay smoke world dir: {e}"))?;

    let mut nbt = Vec::with_capacity(512);
    nbt.push(10);
    nbt_write_str(&mut nbt, "");
    nbt.push(10);
    nbt_write_str(&mut nbt, "Data");

    nbt_tag_int(&mut nbt, "version", 19133);
    nbt_tag_int(&mut nbt, "DataVersion", mc_data_version_for_quickplay(mc_version));
    nbt_tag_string(&mut nbt, "LevelName", world_name);
    nbt_tag_int(&mut nbt, "GameType", 1);
    nbt_tag_byte(&mut nbt, "allowCommands", 1);
    nbt_tag_byte(&mut nbt, "initialized", 0);
    nbt_tag_int(&mut nbt, "SpawnX", 0);
    nbt_tag_int(&mut nbt, "SpawnY", 64);
    nbt_tag_int(&mut nbt, "SpawnZ", 0);
    nbt_tag_long(
        &mut nbt,
        "LastPlayed",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    );
    nbt.push(10);
    nbt_write_str(&mut nbt, "Version");
    nbt_tag_int(&mut nbt, "Id", mc_data_version_for_quickplay(mc_version));
    nbt_tag_string(&mut nbt, "Name", mc_version);
    nbt_tag_byte(&mut nbt, "Snapshot", 0);
    nbt.push(0);

    nbt.push(0);
    nbt.push(0);

    let gz = gzip_store_bytes(&nbt);
    fs::write(world_dir.join("level.dat"), gz)
        .map_err(|e| format!("Failed writing quickplay level.dat: {e}"))?;
    Ok(())
}

// ----------------------------------------------------------------------
// Step 0 — Dev-Only Conflict Lab (3 Tech + 3 RPG Briefs x 4 Targets)
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictLabRunRecord {
    pub run_index: usize,
    pub brief_kind: String, // "tech" | "rpg"
    pub brief_prompt: String,
    pub loader: String,
    pub mc_version: String,
    pub final_status: String,
    pub smoke_class: String,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    pub error_signatures: Vec<String>,
    pub repair_actions: Vec<String>,
    pub why_repair_did_nothing: String,
    pub smoke_boots: usize,
    pub final_mods_count: usize,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureClassRank {
    pub failure_class: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictLabReport {
    pub report_dir: String,
    pub json_report_path: String,
    pub md_report_path: String,
    pub total_runs: usize,
    pub verified_count: usize,
    pub unverified_count: usize,
    pub failed_count: usize,
    pub ranked_failure_classes: Vec<FailureClassRank>,
    pub runs: Vec<ConflictLabRunRecord>,
}

/// Dev-only Conflict Lab: runs N generations (default: 3 tech briefs + 3 RPG briefs across
/// NeoForge 1.21.1, Fabric 1.21.1, Forge 1.20.1, Fabric 1.20.1), logs status, smoke class,
/// error signatures, repair actions, boot counts, and "why repair did nothing", ranks failure
/// classes by frequency, and writes JSON + Markdown reports under `<game_dir>/logs/ai-modpack/lab/`.
pub async fn run_conflict_lab(
    client: &Client,
    config: &LauncherConfig,
    max_runs: Option<usize>,
    min_mods: Option<u32>,
    cancel: Arc<AtomicBool>,
    app: Option<&AppHandle>,
) -> Result<ConflictLabReport, String> {
    let briefs: &[(&str, &str)] = &[
        ("tech", "Tech modpack centered on kinetic automation, machinery, factories, energy networks, and smart storage"),
        ("tech", "Industrial engineering modpack with automated ore processing, power generation, logistics pipes, and digital ME storage"),
        ("tech", "Factory and space-tech progression pack with kinetic machines, reactors, drones, and modular crafting networks"),
        ("rpg", "Dark fantasy RPG with challenging bosses, deep magic systems, mega-dungeons, and smooth combat progression"),
        ("rpg", "Medieval adventure RPG with spellcasting, relics, dragons, custom weapons, and atmospheric biomes"),
        ("rpg", "Dungeon crawler RPG focused on boss arenas, loot progression, skill trees, and exploration"),
    ];
    let targets: &[(&str, &str)] = &[
        ("NeoForge", "1.21.1"),
        ("Fabric", "1.21.1"),
        ("Forge", "1.20.1"),
        ("Fabric", "1.20.1"),
    ];

    // Interleave Tech and RPG across all 4 loader/MC targets so even a partial run tests BOTH Tech & RPG!
    let tech_briefs: Vec<(&str, &str)> = briefs.iter().copied().filter(|(k, _)| *k == "tech").collect();
    let rpg_briefs: Vec<(&str, &str)> = briefs.iter().copied().filter(|(k, _)| *k == "rpg").collect();
    let mut matrix: Vec<(&str, &str, &str, &str)> = Vec::new();
    let pairs = tech_briefs.len().max(rpg_briefs.len());
    for i in 0..pairs {
        for &(loader, mc) in targets {
            if let Some(&(k, p)) = tech_briefs.get(i) {
                matrix.push((k, p, loader, mc));
            }
            if let Some(&(k, p)) = rpg_briefs.get(i) {
                matrix.push((k, p, loader, mc));
            }
        }
    }
    let limit = max_runs.unwrap_or(matrix.len()).clamp(1, matrix.len());
    let target_min_mods = min_mods.unwrap_or(50).clamp(15, 300);

    let lab_dir = get_ai_modpack_logs_dir(&config.game_dir).join("lab");
    let _ = fs::create_dir_all(&lab_dir);

    let mut runs: Vec<ConflictLabRunRecord> = Vec::new();
    let mut failure_freq: HashMap<String, usize> = HashMap::new();

    for (idx, (kind, prompt, loader, mc)) in matrix.into_iter().take(limit).enumerate() {
        check_cancelled(&cancel)?;
        let run_no = idx + 1;
        emit_progress(
            app,
            &format!("Conflict Lab [{run_no}/{limit}]: {kind} on {loader} {mc}..."),
            run_no as f64 / limit as f64,
        );
        let t0 = Instant::now();
        let res = generate_ai_modpack_blueprint(
            client,
            config,
            prompt,
            mc,
            loader,
            target_min_mods,
            false,
            None,
            Vec::new(),
            Vec::new(),
            cancel.clone(),
            app,
        )
        .await;
        let dur = t0.elapsed().as_secs_f64();

        match res {
            Ok(bp) => {
                let rep = bp.validation_report.as_ref();
                let smoke_cls = rep
                    .map(|r| r.smoke_classification.clone())
                    .unwrap_or_else(|| "NOT_TESTED".to_string());
                let failed_checks: Vec<String> = rep
                    .map(|r| {
                        r.checks
                            .iter()
                            .filter(|c| !c.passed && c.code != "S1" && c.code != "S2")
                            .map(|c| {
                                let det = c.details.iter().take(2).cloned().collect::<Vec<_>>().join(" | ");
                                if det.is_empty() {
                                    format!("[{}] {}", c.code, c.summary)
                                } else {
                                    format!("[{}] {} ({})", c.code, c.summary, det)
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut sigs: Vec<String> = rep
                    .map(|r| {
                        r.smoke_attempts
                            .iter()
                            .filter(|a| !a.failure_signature.is_empty())
                            .map(|a| format!("{}[{}]:{}", a.kind, a.classification, a.failure_signature))
                            .collect()
                    })
                    .unwrap_or_default();
                if sigs.is_empty() && !failed_checks.is_empty() {
                    sigs.extend(failed_checks.iter().take(3).cloned());
                }
                let repair_acts: Vec<String> = rep
                    .map(|r| {
                        r.repair_history
                            .iter()
                            .flat_map(|h| h.actions_applied.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let smoke_boots = rep.map(|r| r.smoke_attempts.len()).unwrap_or(0);

                let why_nothing = if bp.verification_status == "verified" {
                    String::new()
                } else if !failed_checks.is_empty() && smoke_boots == 0 {
                    format!("smoke test blocked by failed static check: {}", failed_checks[0])
                } else if smoke_boots == 0 {
                    "smoke test disabled in Settings (enable Allow test server S1)".to_string()
                } else if smoke_cls == "HARNESS_ERROR" {
                    "harness error stopped repair loop (correct guard)".to_string()
                } else if let Some(tl) = rep.and_then(|r| r.timeline.last()) {
                    if !tl.why_no_action.is_empty() {
                        tl.why_no_action.clone()
                    } else if repair_acts.is_empty() {
                        "unknown error signature / no actions applied".to_string()
                    } else {
                        "repair attempted but failure persisted".to_string()
                    }
                } else {
                    "no repair timeline recorded".to_string()
                };

                if bp.verification_status != "verified" {
                    let fclass = if !failed_checks.is_empty() && smoke_boots == 0 {
                        failed_checks[0].chars().take(64).collect()
                    } else if smoke_cls == "HARNESS_ERROR" {
                        "HARNESS_ERROR".to_string()
                    } else if smoke_cls == "NOT_TESTED" {
                        "NOT_TESTED (smoke disabled)".to_string()
                    } else if let Some(first_fail) = rep.and_then(|r| r.smoke_attempts.iter().find(|a| !a.passed)) {
                        if !first_fail.failure_markers.is_empty() {
                            first_fail.failure_markers[0].clone()
                        } else if !first_fail.parsed_constraints.is_empty() {
                            format!("constraint:{}", first_fail.parsed_constraints[0].kind)
                        } else {
                            "unclassified_pack_error".to_string()
                        }
                    } else {
                        "deterministic_v1_v7_failure".to_string()
                    };
                    *failure_freq.entry(fclass).or_insert(0) += 1;
                }

                runs.push(ConflictLabRunRecord {
                    run_index: run_no,
                    brief_kind: kind.to_string(),
                    brief_prompt: prompt.to_string(),
                    loader: loader.to_string(),
                    mc_version: mc.to_string(),
                    final_status: bp.verification_status,
                    smoke_class: smoke_cls,
                    failed_checks,
                    error_signatures: sigs,
                    repair_actions: repair_acts,
                    why_repair_did_nothing: why_nothing,
                    smoke_boots,
                    final_mods_count: bp.mods.len(),
                    duration_secs: dur,
                });
            }
            Err(e) => {
                *failure_freq.entry(format!("pipeline_error:{e}")).or_insert(0) += 1;
                runs.push(ConflictLabRunRecord {
                    run_index: run_no,
                    brief_kind: kind.to_string(),
                    brief_prompt: prompt.to_string(),
                    loader: loader.to_string(),
                    mc_version: mc.to_string(),
                    final_status: "failed".to_string(),
                    smoke_class: "HARNESS_ERROR".to_string(),
                    failed_checks: vec![e.clone()],
                    error_signatures: vec![e.clone()],
                    repair_actions: Vec::new(),
                    why_repair_did_nothing: format!("aborted before smoke test: {e}"),
                    smoke_boots: 0,
                    final_mods_count: 0,
                    duration_secs: dur,
                });
            }
        }
    }

    let mut ranked: Vec<FailureClassRank> = failure_freq
        .into_iter()
        .map(|(failure_class, count)| FailureClassRank { failure_class, count })
        .collect();
    ranked.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.failure_class.cmp(&b.failure_class)));

    let verified_count = runs.iter().filter(|r| r.final_status == "verified").count();
    let unverified_count = runs.iter().filter(|r| r.final_status == "unverified").count();
    let failed_count = runs.iter().filter(|r| r.final_status == "failed").count();

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let json_path = lab_dir.join(format!("lab_report_{ts}.json"));
    let md_path = lab_dir.join(format!("lab_report_{ts}.md"));

    let report = ConflictLabReport {
        report_dir: lab_dir.to_string_lossy().to_string(),
        json_report_path: json_path.to_string_lossy().to_string(),
        md_report_path: md_path.to_string_lossy().to_string(),
        total_runs: runs.len(),
        verified_count,
        unverified_count,
        failed_count,
        ranked_failure_classes: ranked,
        runs,
    };

    if let Ok(pretty) = serde_json::to_string_pretty(&report) {
        let _ = fs::write(&json_path, pretty);
    }

    let mut md = String::new();
    md.push_str("# flyLauncher Conflict Lab Report\n\n");
    md.push_str(&format!(
        "- Total runs: {} (VERIFIED: {}, UNVERIFIED: {}, FAILED: {})\n\n",
        report.total_runs, report.verified_count, report.unverified_count, report.failed_count
    ));
    md.push_str("## Ranked Failure Classes\n");
    for rk in &report.ranked_failure_classes {
        md.push_str(&format!("- **{}**: {}\n", rk.failure_class, rk.count));
    }
    md.push_str("\n## Per-Run Summary\n");
    md.push_str("| # | Brief | Target | Status | Smoke | Boots | Mods | Why Repair Did Nothing |\n");
    md.push_str("|---|---|---|---|---|---|---|---|\n");
    for r in &report.runs {
        md.push_str(&format!(
            "| {} | {} | {} {} | {} | {} | {} | {} | {} |\n",
            r.run_index,
            r.brief_kind,
            r.loader,
            r.mc_version,
            r.final_status,
            r.smoke_class,
            r.smoke_boots,
            r.final_mods_count,
            r.why_repair_did_nothing.replace('|', "/")
        ));
    }
    let _ = fs::write(&md_path, md);

    Ok(report)
}


// ----------------------------------------------------------------------
// Stage A Main Orchestrator
// ----------------------------------------------------------------------

/// Full Stage A Blueprint Pipeline:
/// Compatibility Guard -> Agent 1 (`ModpackBrief`) -> Candidate Catalog (Modrinth bulk+cache)
/// -> Agent 2 (`Modpack Architect`, catalog-only IDs) -> Deterministic Validators V1-V5.
pub async fn generate_ai_modpack_blueprint(
    client: &Client,
    config: &LauncherConfig,
    prompt: &str,
    mc_version: &str,
    loader: &str,
    mod_count: u32,
    include_quests: bool,
    brief_override: Option<ModpackBrief>,
    locked_ids: Vec<String>,
    excluded_ids: Vec<String>,
    cancel: Arc<AtomicBool>,
    app: Option<&AppHandle>,
) -> Result<AiModpackBlueprint, String> {
    let clean_prompt = prompt.trim();
    if clean_prompt.is_empty() && brief_override.is_none() {
        return Err("Describe the modpack theme you want to generate.".to_string());
    }
    let clean_mc = mc_version.trim();
    if clean_mc.is_empty() {
        return Err("Select a target Minecraft version first.".to_string());
    }

    let canon_loader = canonical_loader_name(loader);
    let loader_slug = modrinth_loader_slug(canon_loader);
    let min_mods = (mod_count as usize).clamp(15, 500);

    // 0. Compatibility Guard — stop early if loader/version pool cannot satisfy Min mods
    check_cancelled(&cancel)?;
    let compat = check_loader_version_compatibility(client, clean_mc, canon_loader, mod_count).await;
    if !compat.ok {
        return Err(format!("{} {}", compat.message, compat.suggestion));
    }

    // 1. Agent 1 — Prompt Enhancer (or use user-reviewed brief)
    check_cancelled(&cancel)?;
    let (brief, enh_engine) = if let Some(user_brief) = brief_override {
        emit_stage(app, "enhance", "done", "Using reviewed ModpackBrief");
        (
            normalize_modpack_brief(user_brief, clean_prompt, clean_mc, canon_loader, min_mods),
            "User-Reviewed Brief".to_string(),
        )
    } else {
        enhance_modpack_prompt(
            client,
            config,
            clean_prompt,
            clean_mc,
            canon_loader,
            mod_count,
            include_quests,
            app,
        )
        .await?
    };

    // 2. Load/seed editable `<game_dir>/conflict_rules.json`
    let rules = load_or_seed_conflict_rules(&config.game_dir);
    let locked_set: HashSet<String> = locked_ids.into_iter().filter(|s| !s.trim().is_empty()).collect();
    let excluded_set: HashSet<String> = excluded_ids.into_iter().filter(|s| !s.trim().is_empty()).collect();

    // 3. Candidate Catalog (Pure code: Modrinth search + bulk project info + cached version resolution)
    check_cancelled(&cancel)?;
    let catalog = build_candidate_catalog(
        client,
        &brief,
        clean_mc,
        loader_slug,
        min_mods,
        &rules,
        &locked_set,
        &excluded_set,
        &cancel,
        app,
    )
    .await?;

    if catalog.is_empty() {
        return Err(format!(
            "No downloadable {canon_loader} mods were resolved for Minecraft {clean_mc}. Try NeoForge/Fabric 1.21.1 or Forge 1.20.1."
        ));
    }

    // 3b. Anchor-First Selection + Version-Family Guard + Optional Modrinth Modpack Co-Occurrence Soft Signal
    check_cancelled(&cancel)?;
    let jar_cache_guard = TempDirGuard::create("flylauncher_jarcache")?;
    let jar_cache_dir = jar_cache_guard.path();

    let cooccur = fetch_modpack_cooccurrence_cached(client, clean_mc, loader_slug, &cancel).await;
    let (catalog, anchor_core_pids, anchor_notes) = anchor_first_filter_catalog(
        client,
        &brief,
        catalog,
        clean_mc,
        loader_slug,
        &locked_set,
        jar_cache_dir,
        &cooccur,
        &cancel,
        app,
    )
    .await?;

    // 4. Agent 2 — Modpack Architect (Catalog-Only Satisfiable IDs + 1 Retry on Hallucinated IDs)
    // NOTE: Only user-pinned `locked_set` sets `locked = true`; `anchor_core_pids` are already
    // prioritized in `catalog` without blocking V1/V6/V7 from dropping an unsolvable core mod.
    let _ = &anchor_core_pids;
    check_cancelled(&cancel)?;
    let (selected_content, mut arch_warnings, arch_engine) = run_architect_agent(
        client,
        config,
        &brief,
        &catalog,
        min_mods,
        &rules,
        &locked_set,
        &excluded_set,
        clean_mc,
        canon_loader,
        app,
    )
    .await;
    arch_warnings.extend(anchor_notes);

    // 5. Shared RAII JAR Cache + Deterministic Validators V1-V7 + Loader Solver + Smoke Test (S1/S2) + Repair Loop
    check_cancelled(&cancel)?;
    let mut rules_mut = rules;
    let mut removed_history: HashSet<String> = excluded_set.clone();

    let available_loader_versions =
        fetch_available_loader_versions(client, clean_mc, canon_loader)
            .await
            .unwrap_or_default();

    let log_session_dir = create_log_session_dir(&config.game_dir);
    let max_iters = config.ai_max_repair_iters.clamp(1, 8);
    let mut all_smoke_attempts: Vec<SmokeTestAttempt> = Vec::new();
    let mut all_repair_logs: Vec<RepairIterationLog> = Vec::new();
    let mut all_timeline: Vec<RepairTimelineEntry> = Vec::new();
    let mut all_constraint_log: Vec<ConstraintFailure> = Vec::new();
    let mut all_v7_findings: Vec<V7StaticFinding> = Vec::new();
    let mut current_class_index = ClassIndex::default();
    let mut total_ai_rules_added: usize = 0;
    let mut attempt_counter: u32 = 0;

    let mut verified_content = selected_content;
    let mut auto_libraries: Vec<AiModCandidate> = Vec::new();
    let mut report = ValidationReport {
        passed: false,
        verification_status: "failed".to_string(),
        smoke_classification: "NOT_TESTED".to_string(),
        harness_error: String::new(),
        best_known_restored: false,
        min_mods_shortfall_banner: String::new(),
        resolved_loader_version: String::new(),
        log_session_dir: log_session_dir.to_string_lossy().to_string(),
        content_mods_count: 0,
        libraries_count: 0,
        checks: Vec::new(),
        constraint_failures: Vec::new(),
        v7_findings: Vec::new(),
        actions: Vec::new(),
        warnings: Vec::new(),
        smoke_attempts: Vec::new(),
        repair_history: Vec::new(),
        timeline: Vec::new(),
        ai_rules_added: 0,
        summary: String::new(),
    };
    let mut resolved_loader_version = String::new();
    let mut unresolved_v6_failures: Vec<ConstraintFailure> = Vec::new();

    for det_iter in 1..=max_iters.min(4) {
        check_cancelled(&cancel)?;
        let (c_mods, libs, rep) = run_deterministic_validators(
            client,
            verified_content,
            &catalog,
            &rules_mut,
            clean_mc,
            canon_loader,
            min_mods,
            &removed_history,
            Some(jar_cache_dir),
            &cancel,
            app,
        )
        .await?;
        verified_content = c_mods;
        auto_libraries = libs;
        for act in &rep.actions {
            if act.op == "removed" {
                removed_history.insert(act.project_id.clone());
            }
        }
        report.checks = rep.checks;
        report.actions.extend(rep.actions);
        report.warnings.extend(rep.warnings);

        let (lv, v6_rem, v6_resolved, mut dropped_roles) = run_deterministic_v6_solver(
            client,
            &mut verified_content,
            &mut auto_libraries,
            clean_mc,
            canon_loader,
            &available_loader_versions,
            jar_cache_dir,
            &mut removed_history,
            &mut report.actions,
            &cancel,
            app,
        )
        .await?;
        resolved_loader_version = lv;
        unresolved_v6_failures = v6_rem;
        all_constraint_log.extend(v6_resolved);

        // V7 Static Check: Duplicate Shaded Classes, Mixin Collisions, Env Mismatch & ClassIndex
        emit_stage(app, "validate", "running", "V7: Scanning bytecode classes, mixins & environment...");
        let (v7_found, cls_idx, v7_dropped) = evaluate_v7_static_checks(
            &mut verified_content,
            &auto_libraries,
            jar_cache_dir,
            loader_slug,
            &mut removed_history,
            &mut report.actions,
        );
        current_class_index = cls_idx;
        all_v7_findings = v7_found;
        dropped_roles.extend(v7_dropped);

        if !dropped_roles.is_empty() && verified_content.len() < min_mods && det_iter < max_iters.min(4) {
            let added = pick_replacements_for_dropped_roles(
                client,
                config,
                clean_mc,
                canon_loader,
                min_mods,
                &dropped_roles,
                &mut verified_content,
                &catalog,
                &rules_mut,
                &removed_history,
            )
            .await;
            if !added.is_empty() {
                all_repair_logs.push(RepairIterationLog {
                    iteration: det_iter,
                    source: "agent3".to_string(),
                    actions_applied: added.iter().map(|t| format!("Added replacement: {t}")).collect(),
                    notes: format!(
                        "Backfilled {} dropped mod(s) after V6/V7 deterministic solver.",
                        dropped_roles.len()
                    ),
                });
                continue;
            }
        }

        let v7_unresolved_high = all_v7_findings
            .iter()
            .any(|f| f.severity == "high" && f.action_taken == "warning");
        if unresolved_v6_failures.is_empty() && !v7_unresolved_high && report.checks.iter().all(|c| c.passed) {
            break;
        }
        if dropped_roles.is_empty() {
            break;
        }
    }

    let v6_passed = unresolved_v6_failures.is_empty();
    let v6_resolved_cnt = all_constraint_log.len();
    report.checks.push(ValidatorCheckResult {
        code: "V6".to_string(),
        name: "Loader & Mod-to-Mod Version Constraints".to_string(),
        passed: v6_passed,
        status: if v6_passed { "pass" } else { "fail" }.to_string(),
        summary: if v6_passed {
            format!(
                "All loader ({canon_loader} {}) & mod-to-mod version ranges satisfied ({v6_resolved_cnt} auto-resolved).",
                if resolved_loader_version.is_empty() { "latest" } else { &resolved_loader_version }
            )
        } else {
            format!(
                "{} unresolved version/loader constraint failure(s) on {canon_loader} {}.",
                unresolved_v6_failures.len(),
                if resolved_loader_version.is_empty() { "latest" } else { &resolved_loader_version }
            )
        },
        details: unresolved_v6_failures
            .iter()
            .map(|f| {
                format!(
                    "{} requires {} {} (actual: {}) — {}",
                    f.mod_title, f.dependency, f.required_range, f.actual_version, f.suggested_fix
                )
            })
            .collect(),
    });

    let v7_high_unresolved: Vec<&V7StaticFinding> = all_v7_findings
        .iter()
        .filter(|f| f.severity == "high" && f.action_taken == "warning")
        .collect();
    let v7_passed = v7_high_unresolved.is_empty();
    report.checks.push(ValidatorCheckResult {
        code: "V7".to_string(),
        name: "Duplicate Classes, Mixin Collisions & Environment".to_string(),
        passed: v7_passed,
        status: if v7_passed { "pass" } else { "fail" }.to_string(),
        summary: if all_v7_findings.is_empty() {
            format!(
                "Zero duplicate differing classes, mixin config collisions, or env mismatches ({} indexed classes).",
                current_class_index.exact_classes.len()
            )
        } else if v7_passed {
            format!(
                "V7 resolved/reported {} finding(s) ({} indexed classes).",
                all_v7_findings.len(),
                current_class_index.exact_classes.len()
            )
        } else {
            format!("{} unresolved high-severity V7 collision(s).", v7_high_unresolved.len())
        },
        details: all_v7_findings
            .iter()
            .map(|f| format!("[{}:{}] {} vs {} ({}) -> {}", f.kind, f.severity, f.mod_a, f.mod_b, f.target, f.action_taken))
            .collect(),
    });

    let mut det_all_passed = report.checks.iter().all(|c| c.passed);
    emit_stage(
        app,
        "validate",
        if det_all_passed { "done" } else { "error" },
        &format!(
            "V1-V7 {}: {} content mods, {} libs ({canon_loader} {})",
            if det_all_passed { "PASSED" } else { "FAILED" },
            verified_content.len(),
            auto_libraries.len(),
            if resolved_loader_version.is_empty() { "auto" } else { &resolved_loader_version }
        ),
    );

    // Best-known pack snapshot (last pack that passed V1..V7)
    let mut best_known_content = verified_content.clone();
    let mut best_known_libs = auto_libraries.clone();
    let mut best_known_loader_ver = resolved_loader_version.clone();
    let mut best_known_restored = false;
    let min_acceptable_shortfall = (min_mods.saturating_mul(85) / 100).max(12);

    let run_s1 = config.ai_allow_test_server && config.ai_eula_accepted;
    let run_s2 = config.ai_deep_check;
    let mut verification_status = if det_all_passed {
        "unverified".to_string()
    } else {
        "failed".to_string()
    };
    let mut final_smoke_class = "NOT_TESTED".to_string();
    let mut final_harness_error = String::new();

    if !det_all_passed {
        emit_stage(app, "test", "error", "Blocked — deterministic checks V1-V7 failed");
        report.checks.push(ValidatorCheckResult {
            code: "S1".to_string(),
            name: "Smoke Test".to_string(),
            passed: false,
            status: "warn".to_string(),
            summary: "Not tested (blocked by V1-V7 validation failures).".to_string(),
            details: Vec::new(),
        });
    } else if !run_s1 && !run_s2 {
        emit_stage(
            app,
            "test",
            "warn",
            "NOT TESTED (enable test server or deep check in Settings)",
        );
        report.checks.push(ValidatorCheckResult {
            code: "S1".to_string(),
            name: "Smoke Test".to_string(),
            passed: false,
            status: "warn".to_string(),
            summary: "NOT TESTED — 0 smoke attempts. Enable Test Server (S1) or Deep Check (S2) to verify."
                .to_string(),
            details: Vec::new(),
        });
        report.warnings.push(
            "NOT TESTED: pack passed V1-V7 but smoke tests are disabled in Settings.".to_string(),
        );
    } else {
        let mut smoke_passed_final = false;
        let mut hit_harness_error = false;
        let mut last_s1_summary = String::new();
        let mut last_s2_summary = String::new();
        let mut last_s1_class = "NOT_TESTED".to_string();
        let mut last_s2_class = "NOT_TESTED".to_string();
        let mut prev_failure_sig: Option<String> = None;

        // Step 1: BASELINE FIRST (empty server of exact loader & version, cached per loader/mc/ver/java)
        if run_s1 {
            let lv_opt_init = if resolved_loader_version.is_empty() {
                None
            } else {
                Some(resolved_loader_version.as_str())
            };
            if let Some(base_att) = ensure_s1_baseline(
                client,
                config,
                clean_mc,
                canon_loader,
                lv_opt_init,
                jar_cache_dir,
                &log_session_dir,
                &mut attempt_counter,
                &cancel,
                app,
            )
            .await?
            {
                let base_ok = base_att.passed;
                let base_summary = base_att.summary.clone();
                all_smoke_attempts.push(base_att);
                if !base_ok {
                    hit_harness_error = true;
                    last_s1_class = "HARNESS_ERROR".to_string();
                    last_s1_summary = base_summary.clone();
                    final_smoke_class = "HARNESS_ERROR".to_string();
                    final_harness_error = base_summary;
                }
            }
        }

        // Step 2: Pack smoke test & deterministic-first repair loop (HARD CAP: 10 boots including baseline & bisect)
        if !hit_harness_error {
            let mut repair_iter = 0u32;
            while attempt_counter < MAX_SMOKE_ATTEMPTS_PER_GEN && repair_iter < max_iters {
                check_cancelled(&cancel)?;
                repair_iter += 1;
                emit_stage(
                    app,
                    "test",
                    "running",
                    &format!(
                        "Test launch (boot {}/{MAX_SMOKE_ATTEMPTS_PER_GEN})",
                        attempt_counter + 1
                    ),
                );

                let lv_opt = if resolved_loader_version.is_empty() {
                    None
                } else {
                    Some(resolved_loader_version.as_str())
                };
                let mut failed_attempt: Option<SmokeTestAttempt> = None;

                if run_s1 && attempt_counter < MAX_SMOKE_ATTEMPTS_PER_GEN {
                    attempt_counter += 1;
                    let att = run_server_smoke_test_s1(
                        client,
                        config,
                        clean_mc,
                        canon_loader,
                        lv_opt,
                        &verified_content,
                        &auto_libraries,
                        jar_cache_dir,
                        &log_session_dir,
                        attempt_counter,
                        "S1_server",
                        Some(&current_class_index),
                        &cancel,
                        app,
                    )
                    .await?;
                    last_s1_class = att.classification.clone();
                    last_s1_summary = att.summary.clone();
                    let cls = att.classification.clone();
                    all_smoke_attempts.push(att.clone());
                    if cls == "HARNESS_ERROR" {
                        hit_harness_error = true;
                        final_smoke_class = "HARNESS_ERROR".to_string();
                        final_harness_error = att.summary.clone();
                        break;
                    } else if cls == "PACK_ERROR" {
                        failed_attempt = Some(att);
                    }
                }

                if failed_attempt.is_none()
                    && !hit_harness_error
                    && run_s2
                    && attempt_counter < MAX_SMOKE_ATTEMPTS_PER_GEN
                {
                    attempt_counter += 1;
                    let att = run_client_deep_check_s2(
                        client,
                        config,
                        clean_mc,
                        canon_loader,
                        lv_opt,
                        &verified_content,
                        &auto_libraries,
                        jar_cache_dir,
                        &log_session_dir,
                        attempt_counter,
                        Some(&current_class_index),
                        &cancel,
                        app,
                    )
                    .await?;
                    last_s2_class = att.classification.clone();
                    last_s2_summary = att.summary.clone();
                    let cls = att.classification.clone();
                    all_smoke_attempts.push(att.clone());
                    if cls == "HARNESS_ERROR" {
                        hit_harness_error = true;
                        final_smoke_class = "HARNESS_ERROR".to_string();
                        final_harness_error = att.summary.clone();
                        break;
                    } else if cls == "PACK_ERROR" {
                        failed_attempt = Some(att);
                    }
                }

                if hit_harness_error {
                    break;
                }

                if failed_attempt.is_none() {
                    smoke_passed_final = true;
                    final_smoke_class = "PASS".to_string();
                    all_timeline.push(RepairTimelineEntry {
                        iteration: repair_iter,
                        failure_signature: String::new(),
                        suspected_mods: Vec::new(),
                        evidence: Vec::new(),
                        action: "Smoke test passed".to_string(),
                        result: "PASS".to_string(),
                        why_no_action: String::new(),
                    });
                    break;
                }

                let fail = failed_attempt.unwrap();
                final_smoke_class = "PACK_ERROR".to_string();
                for cf in &fail.parsed_constraints {
                    all_constraint_log.push(cf.clone());
                }

                let mut evidence: Vec<String> = fail.failure_markers.clone();
                evidence.extend(fail.exception_chain.iter().take(3).cloned());

                // Guard 1: Repeated identical signature twice in a row -> stop
                if !fail.failure_signature.is_empty()
                    && prev_failure_sig.as_deref() == Some(fail.failure_signature.as_str())
                {
                    let msg = format!(
                        "Stopped repair loop: identical failure signature ({}) repeated twice in a row.",
                        fail.failure_signature
                    );
                    report.warnings.push(msg);
                    all_timeline.push(RepairTimelineEntry {
                        iteration: repair_iter,
                        failure_signature: fail.failure_signature.clone(),
                        suspected_mods: fail.culprit_mod_ids.clone(),
                        evidence,
                        action: "Stopped (duplicate signature)".to_string(),
                        result: "STOPPED".to_string(),
                        why_no_action: "no-progress guard stopped it (repeated failure signature)".to_string(),
                    });
                    break;
                }
                prev_failure_sig = Some(fail.failure_signature.clone());

                if attempt_counter >= MAX_SMOKE_ATTEMPTS_PER_GEN || repair_iter >= max_iters {
                    all_timeline.push(RepairTimelineEntry {
                        iteration: repair_iter,
                        failure_signature: fail.failure_signature.clone(),
                        suspected_mods: fail.culprit_mod_ids.clone(),
                        evidence,
                        action: "Boot/iteration cap reached".to_string(),
                        result: "FAILED".to_string(),
                        why_no_action: "reached smoke boot or repair iteration limit".to_string(),
                    });
                    break;
                }

                // Resolve suspected project_ids from log attribution (`culprit_mod_ids` + `parsed_constraints`)
                let mut suspected_pids: Vec<String> = Vec::new();
                for cf in &fail.parsed_constraints {
                    if !cf.project_id.is_empty() && !suspected_pids.contains(&cf.project_id) {
                        suspected_pids.push(cf.project_id.clone());
                    }
                }
                for cid in &fail.culprit_mod_ids {
                    let low = cid.to_ascii_lowercase();
                    if let Some(m) = verified_content.iter().find(|m| {
                        m.slug.eq_ignore_ascii_case(&low)
                            || m.slug.replace('-', "_").eq_ignore_ascii_case(&low)
                            || m.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&low))
                    }) {
                        if !suspected_pids.contains(&m.project_id) {
                            suspected_pids.push(m.project_id.clone());
                        }
                    }
                }

                // Step 2a: If no culprit was attributed from the log -> ALWAYS run automatic delta-debugging bisect!
                let mut bisect_suspects: Vec<String> = Vec::new();
                if suspected_pids.is_empty() && run_s1 && attempt_counter + 1 < MAX_SMOKE_ATTEMPTS_PER_GEN {
                    let (isolated, b_attempts, bisect_harness_err) = run_automatic_bisect(
                        client,
                        config,
                        clean_mc,
                        canon_loader,
                        lv_opt,
                        &verified_content,
                        &auto_libraries,
                        jar_cache_dir,
                        &log_session_dir,
                        &mut attempt_counter,
                        MAX_SMOKE_ATTEMPTS_PER_GEN,
                        Some(&current_class_index),
                        &cancel,
                        app,
                    )
                    .await?;
                    if let Some(last_b) = b_attempts.last() {
                        if bisect_harness_err {
                            hit_harness_error = true;
                            final_smoke_class = "HARNESS_ERROR".to_string();
                            final_harness_error = last_b.summary.clone();
                        }
                    }
                    all_smoke_attempts.extend(b_attempts);
                    if hit_harness_error {
                        break;
                    }
                    bisect_suspects = isolated;
                    for bpid in &bisect_suspects {
                        if !suspected_pids.contains(bpid) {
                            suspected_pids.push(bpid.clone());
                        }
                    }
                    if bisect_suspects.len() == 2 {
                        if let (Some(ma), Some(mb)) = (
                            verified_content.iter().find(|m| m.project_id == bisect_suspects[0]),
                            verified_content.iter().find(|m| m.project_id == bisect_suspects[1]),
                        ) {
                            total_ai_rules_added += persist_learned_bisect_rule(
                                &config.game_dir,
                                &mut rules_mut,
                                &ma.slug,
                                &ma.mod_version,
                                &mb.slug,
                                &mb.mod_version,
                                clean_mc,
                                loader_slug,
                                &format!("Discovered via bisect ({})", fail.summary),
                            );
                        }
                    }
                    if !bisect_suspects.is_empty() {
                        all_repair_logs.push(RepairIterationLog {
                            iteration: repair_iter,
                            source: "bisect".to_string(),
                            actions_applied: bisect_suspects.clone(),
                            notes: format!(
                                "Delta-debugging bisect isolated {} culprit mod(s).",
                                bisect_suspects.len()
                            ),
                        });
                    }
                }

                // Step 2b: Deterministic repair strategies FIRST:
                // (a) Pin/switch library or addon version to satisfy ranges
                // (b) Drop lowest-priority implicated mod & backfill (Agent 3 picks catalog replacement)
                let before_pids: HashSet<String> =
                    verified_content.iter().map(|m| m.project_id.clone()).collect();
                let mut applied_desc: Vec<String> = Vec::new();
                let mut dropped_roles: Vec<String> = Vec::new();

                if let Some(first_pid) = suspected_pids.first().cloned() {
                    if let Some(idx) = verified_content.iter().position(|m| m.project_id == first_pid) {
                        let req_ranges: Vec<String> = fail
                            .parsed_constraints
                            .iter()
                            .filter(|c| c.project_id == first_pid)
                            .map(|c| c.required_range.clone())
                            .collect();
                        if !req_ranges.is_empty() {
                            let target_dep = fail
                                .parsed_constraints
                                .iter()
                                .find(|c| c.project_id == first_pid)
                                .map(|c| c.dependency.clone())
                                .unwrap_or_default();
                            if let Some(lib_idx) = auto_libraries.iter().position(|l| {
                                l.real_mod_ids.iter().any(|r| r.eq_ignore_ascii_case(&target_dep))
                                    || l.slug.eq_ignore_ascii_case(&target_dep)
                            }) {
                                if let Ok(Some((old_v, new_v))) = try_solve_target_mod_version(
                                    client,
                                    &mut auto_libraries[lib_idx],
                                    &target_dep,
                                    &req_ranges,
                                    clean_mc,
                                    loader_slug,
                                    &resolved_loader_version,
                                    jar_cache_dir,
                                    &cancel,
                                )
                                .await
                                {
                                    applied_desc.push(format!(
                                        "Pinned library {} ({old_v} -> {new_v})",
                                        auto_libraries[lib_idx].title
                                    ));
                                }
                            } else {
                                let target_mod_id = verified_content[idx]
                                    .real_mod_ids
                                    .first()
                                    .cloned()
                                    .unwrap_or_default();
                                if let Ok(Some((old_v, new_v))) = try_solve_target_mod_version(
                                    client,
                                    &mut verified_content[idx],
                                    &target_mod_id,
                                    &["*".to_string()],
                                    clean_mc,
                                    loader_slug,
                                    &resolved_loader_version,
                                    jar_cache_dir,
                                    &cancel,
                                )
                                .await
                                {
                                    applied_desc.push(format!(
                                        "Switched {} version ({old_v} -> {new_v})",
                                        verified_content[idx].title
                                    ));
                                }
                            }
                        }
                    }
                }

                if applied_desc.is_empty() && !suspected_pids.is_empty() {
                    let mut drop_candidates: Vec<(i32, usize)> = Vec::new();
                    for pid in &suspected_pids {
                        if let Some(idx) = verified_content.iter().position(|m| &m.project_id == pid && !m.locked) {
                            drop_candidates.push((mod_drop_priority(&verified_content[idx], 0), idx));
                        }
                    }
                    if drop_candidates.is_empty() {
                        for pid in &suspected_pids {
                            if let Some(idx) = verified_content.iter().position(|m| &m.project_id == pid) {
                                drop_candidates.push((mod_drop_priority(&verified_content[idx], 0), idx));
                            }
                        }
                    }
                    drop_candidates.sort_by_key(|x| x.0);
                    if let Some((_, victim_idx)) = drop_candidates.into_iter().next() {
                        let victim = verified_content.remove(victim_idx);
                        removed_history.insert(victim.project_id.clone());
                        dropped_roles.push(victim.role.clone());
                        applied_desc.push(format!(
                            "Dropped {} ({})",
                            victim.title,
                            if !bisect_suspects.is_empty() {
                                "isolated by bisect"
                            } else {
                                "attributed in smoke log"
                            }
                        ));
                        report.actions.push(ValidationAction {
                            stage: if !bisect_suspects.is_empty() { "Bisect" } else { "Repair" }.to_string(),
                            op: "removed".to_string(),
                            mod_title: victim.title,
                            project_id: victim.project_id,
                            reason: fail.summary.clone(),
                        });
                    }
                }

                if !dropped_roles.is_empty() && verified_content.len() < min_mods {
                    let added = pick_replacements_for_dropped_roles(
                        client,
                        config,
                        clean_mc,
                        canon_loader,
                        min_mods,
                        &dropped_roles,
                        &mut verified_content,
                        &catalog,
                        &rules_mut,
                        &removed_history,
                    )
                    .await;
                    for title in added {
                        applied_desc.push(format!("Backfilled replacement: {title}"));
                    }
                }

                let suspected_names: Vec<String> = suspected_pids
                    .iter()
                    .map(|pid| {
                        verified_content
                            .iter()
                            .find(|m| &m.project_id == pid)
                            .map(|m| m.title.clone())
                            .unwrap_or_else(|| pid.clone())
                    })
                    .collect();

                all_repair_logs.push(RepairIterationLog {
                    iteration: repair_iter,
                    source: if !bisect_suspects.is_empty() { "bisect" } else { "validator" }.to_string(),
                    actions_applied: applied_desc.clone(),
                    notes: if applied_desc.is_empty() {
                        "No repair action could be applied.".to_string()
                    } else {
                        applied_desc.join("; ")
                    },
                });

                let after_pids: HashSet<String> =
                    verified_content.iter().map(|m| m.project_id.clone()).collect();
                let changed = !applied_desc.is_empty()
                    && (before_pids != after_pids
                        || applied_desc.iter().any(|s| s.starts_with("Pinned") || s.starts_with("Switched")));

                all_timeline.push(RepairTimelineEntry {
                    iteration: repair_iter,
                    failure_signature: fail.failure_signature.clone(),
                    suspected_mods: if suspected_names.is_empty() {
                        fail.culprit_mod_ids.clone()
                    } else {
                        suspected_names
                    },
                    evidence,
                    action: if applied_desc.is_empty() {
                        "None".to_string()
                    } else {
                        applied_desc.join("; ")
                    },
                    result: if changed { "RETRIED" } else { "STALLED" }.to_string(),
                    why_no_action: if changed {
                        String::new()
                    } else if suspected_pids.is_empty() {
                        "unknown error signature and bisect budget exhausted".to_string()
                    } else {
                        "actions rejected by locks/constraints".to_string()
                    },
                });

                if !changed {
                    break;
                }

                // Re-run V1..V7 deterministic validators after every repair!
                let (re_content, re_libs, re_rep) = run_deterministic_validators(
                    client,
                    verified_content,
                    &catalog,
                    &rules_mut,
                    clean_mc,
                    canon_loader,
                    min_mods,
                    &removed_history,
                    Some(jar_cache_dir),
                    &cancel,
                    app,
                )
                .await?;
                verified_content = re_content;
                auto_libraries = re_libs;
                for act in &re_rep.actions {
                    if act.op == "removed" {
                        removed_history.insert(act.project_id.clone());
                    }
                }
                let (re_lv, re_v6_rem, re_v6_res, _) = run_deterministic_v6_solver(
                    client,
                    &mut verified_content,
                    &mut auto_libraries,
                    clean_mc,
                    canon_loader,
                    &available_loader_versions,
                    jar_cache_dir,
                    &mut removed_history,
                    &mut report.actions,
                    &cancel,
                    app,
                )
                .await?;
                resolved_loader_version = re_lv;
                unresolved_v6_failures = re_v6_rem;
                all_constraint_log.extend(re_v6_res);

                let (re_v7, re_idx, _) = evaluate_v7_static_checks(
                    &mut verified_content,
                    &auto_libraries,
                    jar_cache_dir,
                    loader_slug,
                    &mut removed_history,
                    &mut report.actions,
                );
                current_class_index = re_idx;
                all_v7_findings = re_v7;

                report.checks = re_rep.checks;
                let v6_ok_now = unresolved_v6_failures.is_empty();
                report.checks.push(ValidatorCheckResult {
                    code: "V6".to_string(),
                    name: "Loader & Mod-to-Mod Version Constraints".to_string(),
                    passed: v6_ok_now,
                    status: if v6_ok_now { "pass" } else { "fail" }.to_string(),
                    summary: if v6_ok_now {
                        format!("All loader ({canon_loader} {resolved_loader_version}) & mod constraints satisfied.")
                    } else {
                        format!("{} unresolved V6 constraint(s).", unresolved_v6_failures.len())
                    },
                    details: unresolved_v6_failures
                        .iter()
                        .map(|f| format!("{} requires {} {} (actual: {})", f.mod_title, f.dependency, f.required_range, f.actual_version))
                        .collect(),
                });
                let v7_ok_now = !all_v7_findings.iter().any(|f| f.severity == "high" && f.action_taken == "warning");
                report.checks.push(ValidatorCheckResult {
                    code: "V7".to_string(),
                    name: "Duplicate Classes, Mixin Collisions & Environment".to_string(),
                    passed: v7_ok_now,
                    status: if v7_ok_now { "pass" } else { "fail" }.to_string(),
                    summary: format!("V7 re-check: {} finding(s).", all_v7_findings.len()),
                    details: all_v7_findings
                        .iter()
                        .map(|f| format!("[{}] {} vs {} -> {}", f.kind, f.mod_a, f.mod_b, f.action_taken))
                        .collect(),
                });
                det_all_passed = report.checks.iter().all(|c| c.passed);
                report.actions.extend(re_rep.actions);

                if det_all_passed && verified_content.len() >= min_acceptable_shortfall {
                    best_known_content = verified_content.clone();
                    best_known_libs = auto_libraries.clone();
                    best_known_loader_ver = resolved_loader_version.clone();
                }
            }
        }

        if run_s1 {
            let s1_status = match last_s1_class.as_str() {
                "PASS" => "pass",
                "PACK_ERROR" => "fail",
                _ => "warn",
            };
            report.checks.push(ValidatorCheckResult {
                code: "S1".to_string(),
                name: "Headless Server Smoke Test (Boot + 35s Soak)".to_string(),
                passed: last_s1_class == "PASS",
                status: s1_status.to_string(),
                summary: if last_s1_summary.is_empty() {
                    "NOT TESTED".to_string()
                } else {
                    last_s1_summary
                },
                details: all_smoke_attempts
                    .iter()
                    .filter(|a| a.kind == "S1_server" || a.kind == "S1_baseline" || a.kind == "bisect")
                    .map(|a| format!("Attempt #{} [{}]: {}", a.attempt, a.classification, a.summary))
                    .collect(),
            });
        }
        if run_s2 && !last_s2_summary.is_empty() {
            let s2_status = match last_s2_class.as_str() {
                "PASS" => "pass",
                "PACK_ERROR" => "fail",
                _ => "warn",
            };
            report.checks.push(ValidatorCheckResult {
                code: "S2".to_string(),
                name: "Deep Client Boot + QuickPlay World Join (240s)".to_string(),
                passed: last_s2_class == "PASS",
                status: s2_status.to_string(),
                summary: last_s2_summary,
                details: all_smoke_attempts
                    .iter()
                    .filter(|a| a.kind == "S2_client")
                    .map(|a| format!("Attempt #{} [{}]: {}", a.attempt, a.classification, a.summary))
                    .collect(),
            });
        }

        if det_all_passed && smoke_passed_final {
            verification_status = "verified".to_string();
            emit_stage(app, "test", "done", "Smoke test passed!");
        } else if hit_harness_error {
            if verified_content.len() != best_known_content.len() || !det_all_passed {
                verified_content = best_known_content;
                auto_libraries = best_known_libs;
                resolved_loader_version = best_known_loader_ver;
                best_known_restored = true;
            }
            verification_status = "unverified".to_string();
            report.warnings.push(format!(
                "Test environment problem (HARNESS_ERROR): {final_harness_error}. Pack passed V1-V7 and was NOT modified."
            ));
            emit_stage(app, "test", "warn", "Test environment problem (HARNESS_ERROR)");
        } else {
            if !det_all_passed || verified_content.len() < min_acceptable_shortfall {
                verified_content = best_known_content;
                auto_libraries = best_known_libs;
                resolved_loader_version = best_known_loader_ver;
                best_known_restored = true;
            }
            verification_status = "failed".to_string();
            emit_stage(
                app,
                "test",
                "error",
                &format!("PACK_ERROR remained after {attempt_counter} smoke boot(s)"),
            );
        }
    }

    if verified_content.len() < min_mods {
        report.min_mods_shortfall_banner = format!(
            "Min mods could not be met after conflict repair: {} of {}",
            verified_content.len(),
            min_mods
        );
    }

    // 6. Single-Source-of-Truth Quests: scan REAL items from the cached verified JARs BEFORE dropping jar_cache_guard,
    //    so preview quest count in the UI header matches installed FTB Quests count 1:1!
    let chapters = if include_quests {
        let mut chs = sanitize_chapters(build_smart_curator_plan(&brief.theme, true).chapters, false);
        let max_mod_chapters = (verified_content.len() / 4).clamp(4, 30);
        let scanned_mod_chs =
            scan_installed_mods_for_quest_chapters(jar_cache_dir, loader_slug, false, max_mod_chapters);
        if !scanned_mod_chs.is_empty() {
            for (mi, mch) in scanned_mod_chs.into_iter().enumerate() {
                let safe_slug = sanitize_quest_id(&mch.mod_id, mi + 1);
                let mut qs = Vec::new();
                qs.push(AiQuestItem {
                    id: format!("m{mi}_start"),
                    title: format!("Exploring {}", mch.display_name),
                    description: format!(
                        "Begin progression in {}. Check recipes in JEI/REI and craft key items.",
                        mch.display_name
                    ),
                    task_type: "starter".to_string(),
                    target: String::new(),
                    icon: mch
                        .items
                        .first()
                        .map(|(id, _)| id.clone())
                        .unwrap_or_else(|| "minecraft:book".to_string()),
                    reward_xp: 25,
                });
                for (ii, (item_id, item_label)) in mch.items.into_iter().take(10).enumerate() {
                    qs.push(AiQuestItem {
                        id: format!("m{mi}_i{ii}"),
                        title: item_label.clone(),
                        description: format!("Craft or obtain {item_label} from {}.", mch.display_name),
                        task_type: "obtain".to_string(),
                        target: item_id.clone(),
                        icon: item_id,
                        reward_xp: if ii == 9 { 120 } else { 40 + (ii as u32) * 15 },
                    });
                }
                chs.push(AiQuestChapter {
                    id: format!("mod_{safe_slug}"),
                    title: mch.display_name,
                    description: format!("Progression tree for {}", mch.mod_id),
                    quests: qs,
                });
            }
        } else {
            chs = expand_quests_for_mod_count(chs, &verified_content);
        }
        chs
    } else {
        Vec::new()
    };

    drop(jar_cache_guard);

    if !compat.ftb_quests_likely && include_quests {
        arch_warnings.push(format!(
            "FTB Quests is likely unavailable for {canon_loader} {clean_mc}; consider NeoForge/Fabric 1.21.1 or Forge 1.20.1."
        ));
    }

    let mut all_constraints_for_ui = unresolved_v6_failures;
    all_constraints_for_ui.extend(all_constraint_log);

    report.warnings.extend(arch_warnings);
    report.content_mods_count = verified_content.len();
    report.libraries_count = auto_libraries.len();
    report.resolved_loader_version = resolved_loader_version.clone();
    report.constraint_failures = all_constraints_for_ui;
    report.v7_findings = all_v7_findings;
    report.smoke_attempts = all_smoke_attempts;
    report.repair_history = all_repair_logs;
    report.timeline = all_timeline;
    report.ai_rules_added = total_ai_rules_added;
    report.smoke_classification = final_smoke_class.clone();
    report.harness_error = final_harness_error.clone();
    report.best_known_restored = best_known_restored;
    report.verification_status = verification_status.clone();
    report.passed = verification_status != "failed";

    let smoke_text = if final_smoke_class == "HARNESS_ERROR" {
        format!("Test environment problem ({} attempt(s))", report.smoke_attempts.len())
    } else if report.smoke_attempts.is_empty() {
        "Not tested".to_string()
    } else {
        format!("{} smoke attempt(s)", report.smoke_attempts.len())
    };
    report.summary = format!(
        "{} — {canon_loader} {} ({clean_mc}) • {} content mods + {} libraries ({smoke_text}, {} repair step(s)).",
        match verification_status.as_str() {
            "verified" => "VERIFIED",
            "failed" => "FAILED",
            _ => "UNVERIFIED (V1-V7 PASSED)",
        },
        if resolved_loader_version.is_empty() { "latest" } else { &resolved_loader_version },
        verified_content.len(),
        auto_libraries.len(),
        report.repair_history.len()
    );

    let conflicts_resolved = report
        .actions
        .iter()
        .filter(|a| a.op == "removed" || a.op == "replaced")
        .count();
    let audit_summary = report.summary.clone();
    let enhanced_prompt = format_brief_summary(&brief);
    let pack_name = brief.title.clone();
    let summary = format!(
        "{} — {} ({} playstyle, {} difficulty).",
        brief.theme, brief.tone, brief.playstyle, brief.difficulty
    );
    let engine_used = format!("3-Agent Pipeline ({arch_engine} / {enh_engine})");
    let can_install_anyway = verification_status == "unverified";

    emit_progress(
        app,
        &format!(
            "{}: {pack_name} ({} content mods + {} libraries)",
            if verification_status == "verified" {
                "Verified modpack ready"
            } else if verification_status == "failed" {
                "Validation FAILED — install blocked"
            } else {
                "Validated (unverified — not smoke-tested)"
            },
            verified_content.len(),
            auto_libraries.len()
        ),
        1.0,
    );

    Ok(AiModpackBlueprint {
        pack_name,
        summary,
        mc_version: clean_mc.to_string(),
        loader: canon_loader.to_string(),
        loader_version: resolved_loader_version,
        include_quests,
        engine_used,
        brief: Some(brief),
        enhanced_prompt,
        conflicts_resolved,
        audit_summary,
        verification_status,
        can_install_anyway,
        validation_report: Some(report),
        mods: verified_content,
        libraries: auto_libraries,
        chapters,
    })
}

// ----------------------------------------------------------------------
// In-Game Minecraft Quest Datapack Generator (1.16.5 - 1.21.x / 26.x)
// ----------------------------------------------------------------------

fn datapack_format_for_mc(mc_version: &str) -> u32 {
    let t = parse_mc_tuple(mc_version);
    if t == (0, 0, 0) || t.0 >= 26 {
        return 88;
    }
    if t >= (1, 21, 9) {
        88
    } else if t >= (1, 21, 5) {
        71
    } else if t >= (1, 21, 4) {
        61
    } else if t >= (1, 21, 2) {
        57
    } else if t >= (1, 21, 0) {
        48
    } else if t >= (1, 20, 5) {
        41
    } else if t >= (1, 20, 3) {
        26
    } else if t >= (1, 20, 2) {
        18
    } else if t >= (1, 20, 0) {
        15
    } else if t >= (1, 19, 4) {
        12
    } else if t >= (1, 19, 0) {
        10
    } else if t >= (1, 18, 2) {
        9
    } else if t >= (1, 18, 0) {
        8
    } else if t >= (1, 17, 0) {
        7
    } else {
        6
    }
}

fn build_datapack_mcmeta(mc_version: &str, pack_name: &str) -> String {
    let t = parse_mc_tuple(mc_version);
    let pf = datapack_format_for_mc(mc_version);
    let desc = format!("flyLauncher AI Quests — {pack_name}");

    let meta = if t.0 >= 26 || t >= (1, 21, 9) || t == (0, 0, 0) {
        json!({
            "pack": {
                "min_format": 88,
                "max_format": 999,
                "description": desc
            }
        })
    } else if t >= (1, 20, 2) {
        json!({
            "pack": {
                "pack_format": pf,
                "supported_formats": {
                    "min_inclusive": 18,
                    "max_inclusive": 87
                },
                "description": desc
            }
        })
    } else {
        json!({
            "pack": {
                "pack_format": pf,
                "description": desc
            }
        })
    };
    serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".to_string())
}

fn build_icon_json(mc_version: &str, item_id: &str) -> Value {
    let t = parse_mc_tuple(mc_version);
    let uses_id_field = t.0 >= 26 || t >= (1, 20, 5) || t == (0, 0, 0);
    if uses_id_field {
        json!({ "id": item_id })
    } else {
        json!({ "item": item_id })
    }
}

fn build_root_background(mc_version: &str) -> &'static str {
    let t = parse_mc_tuple(mc_version);
    if t.0 >= 26 || t >= (1, 21, 5) || t == (0, 0, 0) {
        "minecraft:gui/advancements/backgrounds/adventure"
    } else {
        "minecraft:textures/gui/advancements/backgrounds/adventure.png"
    }
}

fn build_quest_criteria(quest: &AiQuestItem) -> Value {
    match quest.task_type.as_str() {
        "starter" => json!({
            "auto_unlock": {
                "trigger": "minecraft:tick"
            }
        }),
        "kill" => {
            let entity = sanitize_mc_id(&quest.target, VALID_VANILLA_ENTITIES, "minecraft:zombie");
            json!({
                "slay_target": {
                    "trigger": "minecraft:player_killed_entity",
                    "conditions": {
                        "entity": { "type": entity }
                    }
                }
            })
        }
        "dimension" => {
            let dim = sanitize_mc_id(&quest.target, VALID_VANILLA_DIMENSIONS, "minecraft:the_nether");
            json!({
                "enter_dim": {
                    "trigger": "minecraft:changed_dimension",
                    "conditions": {
                        "to": dim
                    }
                }
            })
        }
        _ => {
            let item = sanitize_mc_id(&quest.target, VALID_VANILLA_ITEMS, "minecraft:iron_ingot");
            json!({
                "obtain_item": {
                    "trigger": "minecraft:inventory_changed",
                    "conditions": {
                        "items": [{
                            "items": [item]
                        }]
                    }
                }
            })
        }
    }
}

/// Generate a complete, version-compatible Minecraft Quest Datapack ZIP
/// (`advancement(s)` tree + `function(s)` welcome/guide commands).
fn generate_quest_datapack_zip(
    dest_zip: &Path,
    pack_name: &str,
    summary: &str,
    mc_version: &str,
    chapters: &[AiQuestChapter],
) -> Result<usize, String> {
    if let Some(parent) = dest_zip.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating datapack folder: {e}"))?;
    }

    let t = parse_mc_tuple(mc_version);
    let singular_folders = t.0 >= 26 || t >= (1, 21, 0) || t == (0, 0, 0);
    let adv_dir = if singular_folders { "advancement" } else { "advancements" };
    let fn_dir = if singular_folders { "function" } else { "functions" };

    let tmp_zip = dest_zip.with_extension("zip.tmp");
    let file = File::create(&tmp_zip)
        .map_err(|e| format!("Failed creating quest datapack: {e}"))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. pack.mcmeta
    let mcmeta = build_datapack_mcmeta(mc_version, pack_name);
    zip.start_file("pack.mcmeta", opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(mcmeta.as_bytes())
        .map_err(|e| format!("ZIP write error: {e}"))?;

    // 2. Root quest tab advancement (`flyquests:root`)
    let root_adv = json!({
        "display": {
            "icon": build_icon_json(mc_version, "minecraft:writable_book"),
            "title": { "text": pack_name },
            "description": { "text": summary },
            "background": build_root_background(mc_version),
            "frame": "task",
            "show_toast": true,
            "announce_to_chat": false,
            "hidden": false
        },
        "criteria": {
            "joined": {
                "trigger": "minecraft:tick"
            }
        }
    });
    zip.start_file(format!("data/flyquests/{adv_dir}/root.json"), opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(
        serde_json::to_string_pretty(&root_adv)
            .unwrap_or_default()
            .as_bytes(),
    )
    .map_err(|e| format!("ZIP write error: {e}"))?;

    // 3. Branching chapters & quests
    let mut total_quests = 0usize;
    let mut guide_lines: Vec<String> = Vec::new();
    let header_msg = json!([
        { "text": "=== ", "color": "dark_red" },
        { "text": format!("flyLauncher Quests: {pack_name}"), "color": "gold", "bold": true },
        { "text": " ===", "color": "dark_red" }
    ]);
    guide_lines.push(format!("tellraw @a {header_msg}"));

    for (ci, ch) in chapters.iter().enumerate() {
        let ch_line = json!([
            { "text": format!("\n[{}] ", ci + 1), "color": "red", "bold": true },
            { "text": &ch.title, "color": "yellow", "bold": true }
        ]);
        guide_lines.push(format!("tellraw @a {ch_line}"));

        let mut parent_id = "flyquests:root".to_string();

        for (qi, quest) in ch.quests.iter().enumerate() {
            total_quests += 1;
            let is_last_in_chapter = qi + 1 == ch.quests.len();
            let frame = if is_last_in_chapter {
                "challenge"
            } else if qi > 0 {
                "goal"
            } else {
                "task"
            };

            let adv_json = json!({
                "parent": parent_id,
                "display": {
                    "icon": build_icon_json(mc_version, &quest.icon),
                    "title": { "text": &quest.title },
                    "description": { "text": format!("{} (+{} XP)", quest.description, quest.reward_xp) },
                    "frame": frame,
                    "show_toast": true,
                    "announce_to_chat": true,
                    "hidden": false
                },
                "criteria": build_quest_criteria(quest),
                "rewards": {
                    "experience": quest.reward_xp
                }
            });

            let q_id = sanitize_quest_id(&quest.id, total_quests);
            zip.start_file(format!("data/flyquests/{adv_dir}/{q_id}.json"), opts)
                .map_err(|e| format!("ZIP error: {e}"))?;
            zip.write_all(
                serde_json::to_string_pretty(&adv_json)
                    .unwrap_or_default()
                    .as_bytes(),
            )
            .map_err(|e| format!("ZIP write error: {e}"))?;

            let q_line = json!([
                { "text": " • ", "color": "gray" },
                { "text": &quest.title, "color": "white", "bold": true },
                { "text": format!(": {} (+{} XP)", quest.description, quest.reward_xp), "color": "gray" }
            ]);
            guide_lines.push(format!("tellraw @a {q_line}"));

            parent_id = format!("flyquests:{q_id}");
        }
    }

    let footer_msg = json!([
        { "text": "\nPress ", "color": "gray" },
        { "text": "[L]", "color": "gold", "bold": true },
        { "text": " to open the Quests tab in Minecraft!", "color": "gray" }
    ]);
    guide_lines.push(format!("tellraw @a {footer_msg}"));

    // 4. Functions: `flyquests:load` and `flyquests:guide`
    let load_banner = json!([
        { "text": "[flyLauncher] ", "color": "red", "bold": true },
        { "text": format!("Quests for \"{pack_name}\" ({total_quests}) loaded! Press "), "color": "white" },
        { "text": "[L]", "color": "gold", "bold": true },
        { "text": " or run ", "color": "white" },
        { "text": "/function flyquests:guide", "color": "aqua" }
    ]);
    let load_fn = format!("tellraw @a {load_banner}\n");
    zip.start_file(format!("data/flyquests/{fn_dir}/load.mcfunction"), opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(load_fn.as_bytes())
        .map_err(|e| format!("ZIP write error: {e}"))?;

    zip.start_file(format!("data/flyquests/{fn_dir}/guide.mcfunction"), opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(guide_lines.join("\n").as_bytes())
        .map_err(|e| format!("ZIP write error: {e}"))?;

    // 5. Register `flyquests:load` in `minecraft:load` function tag
    let load_tag = json!({ "values": ["flyquests:load"] });
    zip.start_file(format!("data/minecraft/tags/{fn_dir}/load.json"), opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(
        serde_json::to_string_pretty(&load_tag)
            .unwrap_or_default()
            .as_bytes(),
    )
    .map_err(|e| format!("ZIP write error: {e}"))?;

    zip.finish().map_err(|e| format!("ZIP finish error: {e}"))?;
    if fs::rename(&tmp_zip, dest_zip).is_err() {
        let _ = fs::remove_file(dest_zip);
        fs::rename(&tmp_zip, dest_zip)
            .map_err(|e| format!("Failed finalizing quest datapack: {e}"))?;
    }

    Ok(total_quests)
}

/// Automatically copy `<profile_dir>/flylauncher_quests.zip` into every existing world's
/// `datapacks/` folder right before launching Minecraft so quests always work out-of-the-box.
pub fn sync_modpack_quests_to_saves(profile_dir: &Path) {
    let master = profile_dir.join(QUEST_DATAPACK_FILENAME);
    if !master.is_file() {
        return;
    }
    let saves_dir = profile_dir.join("saves");
    let Ok(entries) = fs::read_dir(&saves_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let world_dir = entry.path();
        if !world_dir.is_dir() || !world_dir.join("level.dat").is_file() {
            continue;
        }
        let dp_dir = world_dir.join("datapacks");
        let _ = fs::create_dir_all(&dp_dir);
        let target = dp_dir.join(QUEST_DATAPACK_FILENAME);
        let _ = fs::copy(&master, &target);
    }
}

// ----------------------------------------------------------------------
// Full Modpack Download & Installer (Selected Mods + Deps + Quests + Loader)
// ----------------------------------------------------------------------

async fn fetch_compatible_modrinth_version(
    client: &Client,
    project_id_or_slug: &str,
    mc_version: &str,
    loader_slug: &str,
) -> Option<Value> {
    let versions_param = serde_json::to_string(&vec![mc_version]).ok()?;
    let loaders_param = serde_json::to_string(&vec![loader_slug]).ok()?;
    let resp = client
        .get(format!("{MODRINTH_API}/project/{project_id_or_slug}/version"))
        .query(&[
            ("game_versions", versions_param.as_str()),
            ("loaders", loaders_param.as_str()),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let arr: Vec<Value> = resp.json().await.ok()?;
    arr.into_iter().next()
}

fn extract_primary_file(ver: &Value) -> Option<(String, String, Option<String>, Option<u64>)> {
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

#[derive(Debug, Clone, Default)]
struct PrimaryFileInfo {
    url: String,
    filename: String,
    sha1: Option<String>,
    sha512: Option<String>,
    size: Option<u64>,
}

fn extract_primary_file_full(ver: &Value) -> Option<PrimaryFileInfo> {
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
    let sha512 = chosen
        .pointer("/hashes/sha512")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let size = chosen.get("size").and_then(|v| v.as_u64());
    Some(PrimaryFileInfo {
        url,
        filename,
        sha1,
        sha512,
        size,
    })
}

fn verify_file_hashes_v5(
    path: &Path,
    expected_sha1: Option<&str>,
    expected_sha512: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("File missing: {e}"))?;
    if let Some(exp_sz) = expected_size {
        if exp_sz > 0 && meta.len() != exp_sz {
            return Err(format!("Size mismatch: got {} bytes, expected {exp_sz}", meta.len()));
        }
    }
    let bytes = fs::read(path).map_err(|e| format!("Read error: {e}"))?;
    if let Some(exp1) = expected_sha1.filter(|s| !s.trim().is_empty()) {
        let mut h = <Sha1 as sha1::Digest>::new();
        <Sha1 as sha1::Digest>::update(&mut h, &bytes);
        let got = format!("{:x}", <Sha1 as sha1::Digest>::finalize(h));
        if !got.eq_ignore_ascii_case(exp1.trim()) {
            return Err(format!("SHA-1 mismatch (expected {exp1}, got {got})"));
        }
    }
    if let Some(exp5) = expected_sha512.filter(|s| !s.trim().is_empty()) {
        let mut h5 = <Sha512 as sha2::Digest>::new();
        <Sha512 as sha2::Digest>::update(&mut h5, &bytes);
        let got5 = format!("{:x}", <Sha512 as sha2::Digest>::finalize(h5));
        if !got5.eq_ignore_ascii_case(exp5.trim()) {
            return Err("SHA-512 hash mismatch".to_string());
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// JAR Metadata Pre-Flight Verifier & Missing-Dependency Auto-Repair
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ModFixReport {
    pub added_deps: usize,
    pub removed_broken: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JarDepKind {
    Required,
    Incompatible,
    Optional,
}

#[derive(Debug, Clone)]
struct JarDepConstraint {
    mod_id: String,
    version_range: String,
    kind: JarDepKind,
    side: String, // "BOTH" | "CLIENT" | "SERVER"
}

#[derive(Debug, Clone, Default)]
struct JarModMetadata {
    provided_ids: HashSet<String>,
    own_ids: HashSet<String>,
    mod_versions: HashMap<String, String>,
    mc_version_ranges: Vec<String>,
    required_deps: HashSet<String>,
    conflicts_with: HashSet<String>,
    constraints: Vec<JarDepConstraint>,
}

fn is_builtin_or_ignored_dep(id: &str) -> bool {
    matches!(
        id,
        "" | "minecraft"
            | "forge"
            | "neoforge"
            | "fml"
            | "java"
            | "fabricloader"
            | "fabric-loader"
            | "quilt_loader"
            | "mixinextras"
            | "sinytra_connector"
            | "connector"
            | "optifine"
    )
}

fn normalize_dep_id(raw: &str, is_fabric_or_quilt: bool) -> Option<String> {
    let id = raw.trim().to_ascii_lowercase();
    if is_builtin_or_ignored_dep(&id) {
        return None;
    }
    if is_fabric_or_quilt {
        if id == "fabric"
            || (id.starts_with("fabric-")
                && id != "fabric-api"
                && id != "fabric-language-kotlin"
                && id != "fabric-language-scala")
        {
            return Some("fabric-api".to_string());
        }
        if id == "quilted_fabric_api" || id.starts_with("qsl") {
            return Some("qsl".to_string());
        }
    }
    Some(id)
}

fn normalize_constraint_mod_id(raw: &str, is_fabric_or_quilt: bool) -> String {
    let id = raw.trim().to_ascii_lowercase();
    if is_fabric_or_quilt {
        if id == "fabric"
            || (id.starts_with("fabric-")
                && id != "fabric-api"
                && id != "fabric-loader"
                && id != "fabric-language-kotlin"
                && id != "fabric-language-scala")
        {
            return "fabric-api".to_string();
        }
        if id == "quilted_fabric_api" || id.starts_with("qsl") {
            return "qsl".to_string();
        }
    }
    id
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_bs = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' && !in_single && !prev_bs {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_single && !in_double {
            return &line[..idx];
        }
        prev_bs = ch == '\\' && !prev_bs;
    }
    line
}

fn parse_toml_kv(line: &str) -> Option<(String, String)> {
    let clean = strip_toml_comment(line).trim();
    if clean.is_empty() || clean.starts_with('[') {
        return None;
    }
    let (k, v) = clean.split_once('=')?;
    let key = k.trim().to_ascii_lowercase();
    let val = v.trim();
    let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
        || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
    {
        val[1..val.len() - 1].trim().to_string()
    } else {
        val.to_string()
    };
    Some((key, unquoted))
}

fn read_manifest_impl_version<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>) -> Option<String> {
    let mut f = archive.by_name("META-INF/MANIFEST.MF").ok()?;
    let mut raw = String::new();
    f.read_to_string(&mut raw).ok()?;
    let mut spec_ver: Option<String> = None;
    for line in raw.replace("\r\n", "\n").lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if val.is_empty() || val.contains("${") {
                continue;
            }
            if key == "implementation-version" {
                return Some(val.to_string());
            } else if key == "specification-version" && spec_ver.is_none() {
                spec_ver = Some(val.to_string());
            }
        }
    }
    spec_ver
}

fn parse_forge_mods_toml(
    toml_text: &str,
    is_neoforge_toml: bool,
    manifest_ver: Option<&str>,
    out: &mut JarModMetadata,
    collect_reqs: bool,
) {
    #[derive(PartialEq)]
    enum Sec {
        Other,
        ModDef,
        DepDef,
    }
    #[derive(Default)]
    struct DepBlock {
        mod_id: String,
        mandatory: Option<bool>,
        dep_type: Option<String>,
        side: String,
        version_range: String,
    }

    let mut sec = Sec::Other;
    let mut cur_dep = DepBlock::default();
    let mut cur_mod_id = String::new();
    let mut cur_mod_ver = String::new();

    let flush_mod = |mid: &mut String, mver: &mut String, out: &mut JarModMetadata| {
        if !mid.is_empty() {
            let id = mid.to_ascii_lowercase();
            out.provided_ids.insert(id.clone());
            out.own_ids.insert(id.clone());
            let resolved_ver = if !mver.is_empty() && !mver.contains("${") {
                Some(mver.clone())
            } else {
                manifest_ver.map(|s| s.to_string())
            };
            if let Some(rv) = resolved_ver {
                if !rv.is_empty() {
                    out.mod_versions.insert(id, rv);
                }
            }
        }
        mid.clear();
        mver.clear();
    };

    let flush_dep = |dep: &mut DepBlock, out: &mut JarModMetadata| {
        if !collect_reqs || dep.mod_id.is_empty() {
            *dep = DepBlock::default();
            return;
        }
        let dep_type_low = dep.dep_type.as_deref().unwrap_or("");
        let is_incompat = dep_type_low == "incompatible";
        let is_req = if is_incompat {
            false
        } else if is_neoforge_toml && dep.mandatory.is_none() && dep.dep_type.is_none() {
            true
        } else {
            dep.mandatory == Some(true) || dep_type_low == "required"
        };
        let side = if dep.side.is_empty() {
            "BOTH".to_string()
        } else {
            dep.side.to_ascii_uppercase()
        };
        let is_server_only = side == "SERVER";
        let range = if dep.version_range.contains("${") {
            String::new()
        } else {
            dep.version_range.trim().to_string()
        };

        if dep.mod_id == "minecraft" && !range.is_empty() {
            out.mc_version_ranges.push(range.clone());
        }

        let norm_all = normalize_constraint_mod_id(&dep.mod_id, false);
        if is_incompat {
            out.constraints.push(JarDepConstraint {
                mod_id: norm_all,
                version_range: range,
                kind: JarDepKind::Incompatible,
                side: side.clone(),
            });
            if !is_server_only {
                if let Some(norm) = normalize_dep_id(&dep.mod_id, false) {
                    out.conflicts_with.insert(norm);
                }
            }
        } else if is_req {
            out.constraints.push(JarDepConstraint {
                mod_id: norm_all,
                version_range: range,
                kind: JarDepKind::Required,
                side: side.clone(),
            });
            if !is_server_only {
                if let Some(norm) = normalize_dep_id(&dep.mod_id, false) {
                    out.required_deps.insert(norm);
                }
            }
        } else if !range.is_empty() && range != "*" && dep_type_low != "discouraged" {
            // Optional dependency with an explicit versionRange: NeoForge/Forge enforces this if target IS installed!
            out.constraints.push(JarDepConstraint {
                mod_id: norm_all,
                version_range: range,
                kind: JarDepKind::Optional,
                side,
            });
        }
        *dep = DepBlock::default();
    };

    for raw_line in toml_text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if sec == Sec::ModDef {
                flush_mod(&mut cur_mod_id, &mut cur_mod_ver, out);
            } else if sec == Sec::DepDef {
                flush_dep(&mut cur_dep, out);
            }
            let inner = line.trim_matches(|c| c == '[' || c == ']').trim().to_ascii_lowercase();
            if inner == "mods" {
                sec = Sec::ModDef;
            } else if inner.starts_with("dependencies.") || inner == "dependencies" {
                sec = Sec::DepDef;
            } else {
                sec = Sec::Other;
            }
            continue;
        }

        let Some((k, v)) = parse_toml_kv(line) else {
            continue;
        };
        match sec {
            Sec::ModDef => {
                if k == "modid" && !v.is_empty() {
                    cur_mod_id = v.to_ascii_lowercase();
                } else if k == "version" && !v.is_empty() {
                    cur_mod_ver = v;
                }
            }
            Sec::DepDef => match k.as_str() {
                "modid" => cur_dep.mod_id = v.to_ascii_lowercase(),
                "versionrange" => cur_dep.version_range = v.clone(),
                "mandatory" => {
                    if v.eq_ignore_ascii_case("true") {
                        cur_dep.mandatory = Some(true);
                    } else if v.eq_ignore_ascii_case("false") {
                        cur_dep.mandatory = Some(false);
                    }
                }
                "type" => cur_dep.dep_type = Some(v.to_ascii_lowercase()),
                "side" => cur_dep.side = v.to_ascii_uppercase(),
                _ => {}
            },
            Sec::Other => {}
        }
    }

    if sec == Sec::ModDef {
        flush_mod(&mut cur_mod_id, &mut cur_mod_ver, out);
    } else if sec == Sec::DepDef {
        flush_dep(&mut cur_dep, out);
    }
}

fn fabric_range_value_to_string(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = v.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        return parts.join(" || ");
    }
    String::new()
}

fn parse_fabric_mod_json(json_text: &str, out: &mut JarModMetadata, collect_reqs: bool) -> Vec<String> {
    let mut embedded_paths = Vec::new();
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return embedded_paths;
    };

    let side = match val
        .get("environment")
        .and_then(|v| v.as_str())
        .unwrap_or("*")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "client" => "CLIENT".to_string(),
        "server" => "SERVER".to_string(),
        _ => "BOTH".to_string(),
    };

    let mod_ver_str = val
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
        let low = id.trim().to_ascii_lowercase();
        if !low.is_empty() {
            out.provided_ids.insert(low.clone());
            out.own_ids.insert(low.clone());
            if !mod_ver_str.is_empty() {
                out.mod_versions.insert(low.clone(), mod_ver_str.clone());
            }
            if low == "fabric" {
                out.provided_ids.insert("fabric-api".to_string());
                if !mod_ver_str.is_empty() {
                    out.mod_versions.entry("fabric-api".to_string()).or_insert_with(|| mod_ver_str.clone());
                }
            } else if low == "fabric-api" {
                out.provided_ids.insert("fabric".to_string());
                if !mod_ver_str.is_empty() {
                    out.mod_versions.entry("fabric".to_string()).or_insert_with(|| mod_ver_str.clone());
                }
            }
        }
    }
    if let Some(provides) = val.get("provides").and_then(|v| v.as_array()) {
        for p in provides {
            if let Some(s) = p.as_str() {
                let low = s.trim().to_ascii_lowercase();
                if !low.is_empty() {
                    out.provided_ids.insert(low.clone());
                    if !mod_ver_str.is_empty() {
                        out.mod_versions.entry(low).or_insert_with(|| mod_ver_str.clone());
                    }
                }
            }
        }
    }
    if collect_reqs {
        if let Some(deps) = val.get("depends").and_then(|v| v.as_object()) {
            for (dep_key, dep_val) in deps {
                let range_str = fabric_range_value_to_string(dep_val);
                let norm_all = normalize_constraint_mod_id(dep_key, true);
                if dep_key.eq_ignore_ascii_case("minecraft") && !range_str.is_empty() {
                    out.mc_version_ranges.push(range_str.clone());
                }
                if !norm_all.is_empty() {
                    out.constraints.push(JarDepConstraint {
                        mod_id: norm_all,
                        version_range: range_str,
                        kind: JarDepKind::Required,
                        side: side.clone(),
                    });
                }
                if let Some(norm) = normalize_dep_id(dep_key, true) {
                    out.required_deps.insert(norm);
                }
            }
        }
        for field in ["breaks", "conflicts"] {
            if let Some(c_map) = val.get(field).and_then(|v| v.as_object()) {
                for (c_key, c_val) in c_map {
                    let range_str = fabric_range_value_to_string(c_val);
                    let norm_all = normalize_constraint_mod_id(c_key, true);
                    if !norm_all.is_empty() && norm_all != "fabric-api" && norm_all != "qsl" {
                        out.constraints.push(JarDepConstraint {
                            mod_id: norm_all,
                            version_range: range_str.clone(),
                            kind: JarDepKind::Incompatible,
                            side: side.clone(),
                        });
                    }
                    let is_wildcard = range_str == "*" || range_str.is_empty();
                    if is_wildcard {
                        if let Some(norm) = normalize_dep_id(c_key, true) {
                            if norm != "fabric-api" && norm != "qsl" {
                                out.conflicts_with.insert(norm);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(jars) = val.get("jars").and_then(|v| v.as_array()) {
        for j in jars {
            if let Some(fp) = j.get("file").and_then(|v| v.as_str()) {
                embedded_paths.push(fp.trim().to_string());
            }
        }
    }
    embedded_paths
}

fn parse_quilt_mod_json(json_text: &str, out: &mut JarModMetadata, collect_reqs: bool) -> Vec<String> {
    let mut embedded_paths = Vec::new();
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return embedded_paths;
    };
    let Some(ql) = val.get("quilt_loader") else {
        return embedded_paths;
    };
    let mod_ver = ql
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Some(id) = ql.get("id").and_then(|x| x.as_str()) {
        let low = id.trim().to_ascii_lowercase();
        if !low.is_empty() {
            out.provided_ids.insert(low.clone());
            out.own_ids.insert(low.clone());
            if !mod_ver.is_empty() {
                out.mod_versions.insert(low, mod_ver.clone());
            }
        }
    }
    if let Some(provides) = ql.get("provides").and_then(|v| v.as_array()) {
        for p in provides {
            if let Some(id) = p.get("id").and_then(|x| x.as_str()).or_else(|| p.as_str()) {
                let low = id.trim().to_ascii_lowercase();
                if !low.is_empty() {
                    out.provided_ids.insert(low.clone());
                    let pv = p.get("version").and_then(|x| x.as_str()).unwrap_or(&mod_ver);
                    if !pv.is_empty() {
                        out.mod_versions.entry(low).or_insert_with(|| pv.to_string());
                    }
                }
            }
        }
    }
    if collect_reqs {
        if let Some(deps) = ql.get("depends").and_then(|v| v.as_array()) {
            for d in deps {
                let is_opt = d.get("optional").and_then(|b| b.as_bool()) == Some(true);
                let Some(id) = d.get("id").and_then(|x| x.as_str()).or_else(|| d.as_str()) else {
                    continue;
                };
                let rng = d
                    .get("versions")
                    .map(fabric_range_value_to_string)
                    .unwrap_or_default();
                let norm_all = normalize_constraint_mod_id(id, true);
                if id.eq_ignore_ascii_case("minecraft") && !rng.is_empty() {
                    out.mc_version_ranges.push(rng.clone());
                }
                out.constraints.push(JarDepConstraint {
                    mod_id: norm_all,
                    version_range: rng,
                    kind: if is_opt { JarDepKind::Optional } else { JarDepKind::Required },
                    side: "BOTH".to_string(),
                });
                if !is_opt {
                    if let Some(norm) = normalize_dep_id(id, true) {
                        out.required_deps.insert(norm);
                    }
                }
            }
        }
        if let Some(breaks) = ql.get("breaks").and_then(|v| v.as_array()) {
            for b in breaks {
                let Some(id) = b.get("id").and_then(|x| x.as_str()).or_else(|| b.as_str()) else {
                    continue;
                };
                let rng = b
                    .get("versions")
                    .map(fabric_range_value_to_string)
                    .unwrap_or_default();
                let norm_all = normalize_constraint_mod_id(id, true);
                if !norm_all.is_empty() {
                    out.constraints.push(JarDepConstraint {
                        mod_id: norm_all,
                        version_range: rng,
                        kind: JarDepKind::Incompatible,
                        side: "BOTH".to_string(),
                    });
                }
            }
        }
    }
    if let Some(jars) = ql.get("jars").and_then(|v| v.as_array()) {
        for j in jars {
            if let Some(fp) = j.as_str() {
                embedded_paths.push(fp.trim().to_string());
            }
        }
    }
    embedded_paths
}

fn inspect_archive_metadata<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    loader_slug: &str,
    out: &mut JarModMetadata,
    collect_reqs: bool,
    depth: u8,
) {
    let is_forge_family = loader_slug == "forge" || loader_slug == "neoforge";
    let mut embedded_jars: HashSet<String> = HashSet::new();
    let manifest_ver = read_manifest_impl_version(archive);

    if is_forge_family {
        if let Ok(mut f) = archive.by_name("META-INF/neoforge.mods.toml") {
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                parse_forge_mods_toml(&s, true, manifest_ver.as_deref(), out, collect_reqs);
            }
        }
        if let Ok(mut f) = archive.by_name("META-INF/mods.toml") {
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                parse_forge_mods_toml(&s, false, manifest_ver.as_deref(), out, collect_reqs);
            }
        }
        if depth == 0 {
            if let Ok(mut f) = archive.by_name("META-INF/jarjar/metadata.json") {
                let mut s = String::new();
                if f.read_to_string(&mut s).is_ok() {
                    if let Ok(v) = serde_json::from_str::<Value>(&s) {
                        if let Some(arr) = v.get("jars").and_then(|a| a.as_array()) {
                            for item in arr {
                                if let Some(p) = item.get("path").and_then(|x| x.as_str()) {
                                    embedded_jars.insert(p.trim().to_string());
                                }
                                if let Some(art) = item
                                    .pointer("/identifier/artifact")
                                    .and_then(|x| x.as_str())
                                {
                                    let low = art.trim().to_ascii_lowercase();
                                    if !low.is_empty() {
                                        out.provided_ids.insert(low.clone());
                                        if let Some(av) = item
                                            .pointer("/version/artifactVersion")
                                            .and_then(|x| x.as_str())
                                        {
                                            if !av.trim().is_empty() {
                                                out.mod_versions.entry(low).or_insert_with(|| av.trim().to_string());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        if let Ok(mut f) = archive.by_name("fabric.mod.json") {
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                for ep in parse_fabric_mod_json(&s, out, collect_reqs) {
                    embedded_jars.insert(ep);
                }
            }
        }
        if let Ok(mut f) = archive.by_name("quilt.mod.json") {
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                for ep in parse_quilt_mod_json(&s, out, collect_reqs) {
                    embedded_jars.insert(ep);
                }
            }
        }
    }

    // Inspect nested jars inside META-INF/jars/ or META-INF/jarjar/ (depth 1).
    // IMPORTANT: pass `collect_reqs = true` for `constraints` so embedded API mods
    // (like `ae2wtlib_api` inside `ae2wtlib`) have their mod-to-mod version ranges checked by V6!
    if depth == 0 {
        for i in 0..archive.len() {
            let Ok(e) = archive.by_index(i) else { continue };
            let name = e.name();
            if !e.is_dir()
                && name.ends_with(".jar")
                && (name.starts_with("META-INF/jars/") || name.starts_with("META-INF/jarjar/"))
            {
                embedded_jars.insert(name.to_string());
            }
        }

        for emb_path in embedded_jars {
            let Ok(mut entry) = archive.by_name(&emb_path) else {
                continue;
            };
            if entry.size() > 16 * 1024 * 1024 {
                continue;
            }
            let mut buf = Vec::new();
            if entry.read_to_end(&mut buf).is_ok() {
                if let Ok(mut nested) = ZipArchive::new(Cursor::new(buf)) {
                    let mut nested_meta = JarModMetadata::default();
                    inspect_archive_metadata(&mut nested, loader_slug, &mut nested_meta, true, 1);
                    out.provided_ids.extend(nested_meta.provided_ids);
                    out.own_ids.extend(nested_meta.own_ids);
                    for (k, v) in nested_meta.mod_versions {
                        out.mod_versions.entry(k).or_insert(v);
                    }
                    out.constraints.extend(nested_meta.constraints);
                }
            }
        }
    }
}

fn inspect_mod_jar_metadata(jar_path: &Path, loader_slug: &str) -> JarModMetadata {
    let mut meta = JarModMetadata::default();
    let Ok(file) = File::open(jar_path) else {
        return meta;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return meta;
    };
    inspect_archive_metadata(&mut archive, loader_slug, &mut meta, true, 0);
    // Fallback version from JAR filename for any own modId lacking an explicit version
    let fname_ver = jar_path
        .file_name()
        .map(|n| extract_version_from_filename(&n.to_string_lossy()))
        .unwrap_or_default();
    if !fname_ver.is_empty() {
        for own in &meta.own_ids {
            meta.mod_versions
                .entry(own.clone())
                .or_insert_with(|| fname_ver.clone());
        }
    }
    // Remove self-dependencies
    for own in &meta.own_ids {
        meta.required_deps.remove(own);
    }
    meta.constraints.retain(|c| !meta.own_ids.contains(&c.mod_id));
    meta
}

fn known_modrinth_slugs_for_mod_id(mod_id: &str) -> Vec<String> {
    let mut slugs: Vec<String> = match mod_id {
        "irons_lib" => vec!["irons-lib".into()],
        "lithostitched" => vec!["lithostitched".into()],
        "spell_power" => vec!["spell-power".into()],
        "spell_engine" => vec!["spell-engine".into()],
        "architectury" => vec!["architectury-api".into()],
        "cloth_config" | "cloth-config2" | "cloth-config" => vec!["cloth-config".into()],
        "puzzleslib" => vec!["puzzles-lib".into()],
        "yungsapi" => vec!["yungs-api".into()],
        "fabric-api" | "fabric" => vec!["fabric-api".into()],
        "curios" => vec!["curios".into()],
        "caelus" => vec!["caelus".into()],
        "geckolib" | "geckolib3" => vec!["geckolib".into()],
        "playeranimator" => vec!["playeranimator".into()],
        "citadel" => vec!["citadel".into()],
        "moonlight" => vec!["moonlight".into()],
        "balm" => vec!["balm".into()],
        "bookshelf" => vec!["bookshelf-lib".into(), "bookshelf".into()],
        "patchouli" => vec!["patchouli".into()],
        "collective" => vec!["collective".into()],
        "kotlinforforge" => vec!["kotlin-for-forge".into()],
        "fabric-language-kotlin" => vec!["fabric-language-kotlin".into()],
        "trinkets" => vec!["trinkets".into()],
        "resourcefullib" => vec!["resourceful-lib".into()],
        "resourcefulconfig" => vec!["resourceful-config".into()],
        "azurelib" => vec!["azurelib".into()],
        "azurelibarmor" => vec!["azurelib-armor".into()],
        "smartbrainlib" => vec!["smartbrainlib".into()],
        "terrablender" => vec!["terrablender".into()],
        "cristellib" => vec!["cristel-lib".into()],
        "cupboard" => vec!["cupboard".into()],
        "coroutil" => vec!["coroutil".into()],
        "creativecore" => vec!["creativecore".into()],
        "framework" => vec!["framework".into()],
        "fusion" => vec!["fusion-connected-textures".into()],
        "supermartijn642corelib" => vec!["supermartijn642s-core-lib".into()],
        "supermartijn642configlib" => vec!["supermartijn642s-config-lib".into()],
        "owo" => vec!["owo-lib".into()],
        "cardinal-components" => vec!["cardinal-components-api".into()],
        "forgeconfigapiport" => vec!["forge-config-api-port".into()],
        "iceberg" => vec!["iceberg".into()],
        "prism" => vec!["prism-lib".into()],
        "placebo" => vec!["placebo".into()],
        "attributeslib" => vec!["apothic-attributes".into()],
        "corgilib" => vec!["corgilib".into()],
        "glitchcore" => vec!["glitchcore".into()],
        "octolib" => vec!["octo-lib".into()],
        "fzzy_config" => vec!["fzzy-config".into()],
        "yet_another_config_lib_v3" | "yacl" => vec!["yacl".into()],
        "structure_pool_api" => vec!["structure-pool-api".into()],
        "ranged_weapon_api" => vec!["ranged-weapon-api".into()],
        "bettercombat" => vec!["better-combat".into()],
        "runes" => vec!["runes".into()],
        "sophisticatedcore" => vec!["sophisticated-core".into()],
        "lionfishapi" => vec!["lionfish-api".into()],
        "pehkui" => vec!["pehkui".into()],
        "polylib" => vec!["polylib".into()],
        "kuma_api" => vec!["kuma-api".into()],
        "mr_dungeons_andtaverns" => vec!["dungeons-and-taverns".into()],
        _ => Vec::new(),
    };

    let hyphen = mod_id.replace('_', "-");
    if !slugs.iter().any(|s| s == &hyphen) {
        slugs.push(hyphen);
    }
    if !slugs.iter().any(|s| s == mod_id) {
        slugs.push(mod_id.to_string());
    }
    slugs
}

/// Try to resolve and download a Modrinth mod JAR that genuinely provides `missing_mod_id`.
async fn try_download_missing_dep_jar(
    client: &Client,
    missing_mod_id: &str,
    mc_version: &str,
    loader_slug: &str,
    mods_dir: &Path,
) -> Option<PathBuf> {
    let mut candidate_ids: Vec<String> = known_modrinth_slugs_for_mod_id(missing_mod_id);

    // Append top Modrinth search hits as fallback candidates
    let search_q = missing_mod_id.replace('_', " ");
    let search_hits = search_modrinth_for_ai(client, &search_q, mc_version, loader_slug, 4).await;
    for h in search_hits {
        if !candidate_ids.iter().any(|c| c.eq_ignore_ascii_case(&h.slug)) {
            candidate_ids.push(h.slug);
        }
    }

    let tmp_dir = std::env::temp_dir().join("flylauncher_depcheck");
    let _ = fs::create_dir_all(&tmp_dir);

    for cand in candidate_ids.into_iter().take(6) {
        let Some(ver) =
            fetch_compatible_modrinth_version(client, &cand, mc_version, loader_slug).await
        else {
            continue;
        };
        let Some((url, filename, sha1, size)) = extract_primary_file(&ver) else {
            continue;
        };

        let tmp_file = tmp_dir.join(format!("{}_{filename}", uuid::Uuid::new_v4().simple()));
        if download_file_atomic(client, &url, &tmp_file, sha1.as_deref(), size, 1)
            .await
            .is_err()
        {
            let _ = fs::remove_file(&tmp_file);
            continue;
        }

        // Verify the downloaded JAR genuinely provides `missing_mod_id`
        let meta = inspect_mod_jar_metadata(&tmp_file, loader_slug);
        if meta.provided_ids.contains(missing_mod_id) {
            let dest = mods_dir.join(&filename);
            let _ = fs::create_dir_all(mods_dir);
            if fs::rename(&tmp_file, &dest).is_err() {
                let _ = fs::copy(&tmp_file, &dest);
                let _ = fs::remove_file(&tmp_file);
            }
            return Some(dest);
        }

        let _ = fs::remove_file(&tmp_file);
    }

    None
}

/// Scan every `.jar` in `mods_dir` (`mods.toml` / `neoforge.mods.toml` / `fabric.mod.json`
/// + embedded Jar-in-Jar), automatically download any missing mandatory library mods from
/// Modrinth, and (when `remove_unresolvable` is true) remove orphan addons whose required
/// parent mod does not exist on Modrinth so Minecraft boots cleanly.
pub async fn verify_and_repair_mods_dir(
    client: &Client,
    mods_dir: &Path,
    mc_version: &str,
    loader: &str,
    remove_unresolvable: bool,
    app: Option<&AppHandle>,
) -> ModFixReport {
    let mut report = ModFixReport::default();
    if !mods_dir.is_dir() {
        return report;
    }
    let low_loader = loader.trim().to_ascii_lowercase();
    if low_loader == "vanilla" || low_loader == "optifine" {
        return report;
    }
    let loader_slug = modrinth_loader_slug(loader);
    let mut attempted_deps: HashSet<String> = HashSet::new();

    // Up to 3 passes to resolve transitive library chains discovered via JAR inspection
    for pass in 0..3 {
        let mut provided: HashSet<String> = HashSet::new();
        let mut all_reqs: HashSet<String> = HashSet::new();

        if let Ok(entries) = fs::read_dir(mods_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !fname.ends_with(".jar") {
                    continue;
                }
                let meta = inspect_mod_jar_metadata(&p, loader_slug);
                provided.extend(meta.provided_ids);
                all_reqs.extend(meta.required_deps);
            }
        }

        let missing: Vec<String> = all_reqs
            .into_iter()
            .filter(|dep| !provided.contains(dep) && !attempted_deps.contains(dep))
            .collect();

        if missing.is_empty() {
            break;
        }

        emit_progress(
            app,
            &format!(
                "Fixing {} missing mod dependencies (pass {})...",
                missing.len(),
                pass + 1
            ),
            0.54 + (pass as f64) * 0.03,
        );

        let mut downloaded_any = false;
        for dep_id in missing {
            attempted_deps.insert(dep_id.clone());
            if try_download_missing_dep_jar(client, &dep_id, mc_version, loader_slug, mods_dir)
                .await
                .is_some()
            {
                report.added_deps += 1;
                downloaded_any = true;
            }
        }

        if !downloaded_any {
            break;
        }
    }

    // Hard JAR conflict & duplicate modId guard for AI modpacks
    if remove_unresolvable {
        let mut scanned: Vec<(PathBuf, String, u64, JarModMetadata)> = Vec::new();
        if let Ok(entries) = fs::read_dir(mods_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                if !fname.to_ascii_lowercase().ends_with(".jar") {
                    continue;
                }
                let fsize = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let meta = inspect_mod_jar_metadata(&p, loader_slug);
                scanned.push((p, fname, fsize, meta));
            }
        }
        // Sort deterministically so larger/core libraries are preserved first
        scanned.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));

        let mut kept_own_ids: HashSet<String> = HashSet::new();
        let mut active_conflicts: HashSet<String> = HashSet::new();
        for (path, fname, _, meta) in scanned {
            let is_ftb_core = meta
                .own_ids
                .iter()
                .any(|id| matches!(id.as_str(), "ftbquests" | "ftblibrary" | "ftbteams" | "architectury" | "fabric-api" | "fabric"));
            if !is_ftb_core {
                let has_dup = meta.own_ids.iter().any(|id| kept_own_ids.contains(id));
                let breaks_existing = meta.conflicts_with.iter().any(|cid| kept_own_ids.contains(cid));
                let broken_by_existing = meta.own_ids.iter().any(|id| active_conflicts.contains(id));
                if has_dup || breaks_existing || broken_by_existing {
                    if fs::remove_file(&path).is_ok() {
                        report.removed_broken.push(fname);
                        continue;
                    }
                }
            }
            for id in &meta.own_ids {
                kept_own_ids.insert(id.clone());
            }
            for cid in &meta.conflicts_with {
                active_conflicts.insert(cid.clone());
            }
        }
    }

    // Final cleanup pass for AI modpacks: remove any orphan mod whose mandatory parent
    // is unavailable on Modrinth (e.g. a Twilight Forest addon when Twilight Forest isn't on Modrinth)
    if remove_unresolvable {
        for _ in 0..4 {
            let mut provided: HashSet<String> = HashSet::new();
            let mut scanned: Vec<(PathBuf, String, JarModMetadata)> = Vec::new();

            if let Ok(entries) = fs::read_dir(mods_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if !p.is_file() {
                        continue;
                    }
                    let fname = entry.file_name().to_string_lossy().to_string();
                    if !fname.to_ascii_lowercase().ends_with(".jar") {
                        continue;
                    }
                    let meta = inspect_mod_jar_metadata(&p, loader_slug);
                    provided.extend(meta.provided_ids.iter().cloned());
                    scanned.push((p, fname, meta));
                }
            }

            let mut removed_this_round = false;
            for (path, fname, meta) in scanned {
                let has_missing = meta
                    .required_deps
                    .iter()
                    .any(|req| !provided.contains(req) && !meta.own_ids.contains(req));
                if has_missing {
                    if fs::remove_file(&path).is_ok() {
                        report.removed_broken.push(fname);
                        removed_this_round = true;
                    }
                }
            }

            if !removed_this_round {
                break;
            }
        }
    }

    report
}

// ----------------------------------------------------------------------
// FTB Quests Mod Suite Installer & Native SNBT Quest Tree Generator
// (Press `E` -> Green Quest Book "Quest Progress" in Minecraft!)
// ----------------------------------------------------------------------

const FTB_MAVEN_BASES: &[&str] = &[
    "https://maven.ftb.dev/releases",
    "https://maven.saps.dev/releases",
    "https://maven.saps.dev/minecraft",
];
const CURSEFORGE_API_BASE: &str = "https://api.curseforge.com/v1";

fn ftb_loader_suffix(loader: &str) -> &'static str {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" | "quilt" => "fabric",
        "neoforge" => "neoforge",
        _ => "forge",
    }
}

fn curseforge_loader_id(loader: &str) -> u32 {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => 4,
        "quilt" => 5,
        "neoforge" => 6,
        _ => 1, // Forge
    }
}

fn parse_numeric_ver_tuple(ver: &str) -> Vec<u64> {
    ver.split(|c: char| c == '.' || c == '-' || c == '+')
        .filter_map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse::<u64>().ok()
            }
        })
        .collect()
}

fn parse_maven_xml_versions(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<version>") {
        let after = &rest[start + 9..];
        let Some(end) = after.find("</version>") else {
            break;
        };
        let v = after[..end].trim();
        if !v.is_empty() {
            out.push(v.to_string());
        }
        rest = &after[end + 10..];
    }
    out
}

fn pick_best_ftb_version(versions: &[String], mc_version: &str) -> Option<String> {
    let (major, minor, patch) = parse_mc_tuple(mc_version);
    if major != 1 || minor < 16 {
        return None;
    }

    let mut prefixes = vec![format!("{minor}{patch:02}.")];
    if patch > 0 {
        prefixes.push(format!("{minor}00."));
    }

    for prefix in prefixes {
        let mut matches: Vec<&String> = versions
            .iter()
            .filter(|v| v.starts_with(&prefix) && !v.to_ascii_lowercase().contains("snapshot"))
            .collect();
        if matches.is_empty() {
            continue;
        }
        let stable: Vec<&String> = matches
            .iter()
            .copied()
            .filter(|v| {
                let low = v.to_ascii_lowercase();
                !low.contains("alpha") && !low.contains("beta")
            })
            .collect();
        if !stable.is_empty() {
            matches = stable;
        }
        matches.sort_by(|a, b| parse_numeric_ver_tuple(a).cmp(&parse_numeric_ver_tuple(b)));
        if let Some(best) = matches.last() {
            return Some((*best).clone());
        }
    }
    None
}

fn is_valid_jar_zip(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == [0x50, 0x4B, 0x03, 0x04]
}

async fn try_download_ftb_maven_artifact(
    client: &Client,
    group_path: &str,
    artifact: &str,
    mc_version: &str,
    loader_slug: &str,
    expected_mod_id: &str,
    mods_dir: &Path,
) -> Option<PathBuf> {
    let tmp_dir = std::env::temp_dir().join("flylauncher_ftb");
    let _ = fs::create_dir_all(&tmp_dir);

    for base in FTB_MAVEN_BASES {
        let meta_url = format!("{base}/{group_path}/{artifact}/maven-metadata.xml");
        let Ok(resp) = client
            .get(&meta_url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(xml) = resp.text().await else {
            continue;
        };
        let versions = parse_maven_xml_versions(&xml);
        let Some(chosen_ver) = pick_best_ftb_version(&versions, mc_version) else {
            continue;
        };

        let filename = format!("{artifact}-{chosen_ver}.jar");
        let jar_url = format!("{base}/{group_path}/{artifact}/{chosen_ver}/{filename}");
        let tmp_file = tmp_dir.join(format!("{}_{filename}", uuid::Uuid::new_v4().simple()));

        if download_file_atomic(client, &jar_url, &tmp_file, None, None, 1)
            .await
            .is_err()
        {
            let _ = fs::remove_file(&tmp_file);
            continue;
        }

        if is_valid_jar_zip(&tmp_file) {
            let meta = inspect_mod_jar_metadata(&tmp_file, loader_slug);
            if meta.provided_ids.is_empty() || meta.provided_ids.contains(expected_mod_id) {
                let dest = mods_dir.join(&filename);
                let _ = fs::create_dir_all(mods_dir);
                if fs::rename(&tmp_file, &dest).is_err() {
                    let _ = fs::copy(&tmp_file, &dest);
                    let _ = fs::remove_file(&tmp_file);
                }
                return Some(dest);
            }
        }
        let _ = fs::remove_file(&tmp_file);
    }

    None
}

async fn try_download_curseforge_mod(
    client: &Client,
    project_id: u32,
    mc_version: &str,
    loader: &str,
    api_key: &str,
    mods_dir: &Path,
) -> Option<PathBuf> {
    if api_key.trim().is_empty() {
        return None;
    }
    let lt_str = curseforge_loader_id(loader).to_string();
    let resp = client
        .get(format!("{CURSEFORGE_API_BASE}/mods/{project_id}/files"))
        .header("x-api-key", api_key.trim())
        .query(&[
            ("gameVersion", mc_version),
            ("modLoaderType", lt_str.as_str()),
            ("pageSize", "5"),
        ])
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let first = body.get("data")?.as_array()?.first()?;
    let filename = first.get("fileName")?.as_str()?;
    let dl_url = first
        .get("downloadUrl")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())?;
    let dest = mods_dir.join(filename);
    download_file_atomic(client, dl_url, &dest, None, None, 1)
        .await
        .ok()?;
    if is_valid_jar_zip(&dest) {
        Some(dest)
    } else {
        let _ = fs::remove_file(&dest);
        None
    }
}

fn scan_provided_mod_ids(mods_dir: &Path, loader_slug: &str) -> HashSet<String> {
    let mut provided = HashSet::new();
    if let Ok(entries) = fs::read_dir(mods_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".jar")
            {
                let meta = inspect_mod_jar_metadata(&p, loader_slug);
                provided.extend(meta.provided_ids);
            }
        }
    }
    provided
}

/// Download and install the full FTB Quests suite (`ftb-quests`, `ftb-library`, `ftb-teams`,
/// `architectury-api`, plus `item-filters` if declared mandatory) into `mods_dir`.
/// Returns `newly_installed_count` (or `0` if already installed or unavailable for `mc_version`).
pub async fn ensure_ftb_quests_suite(
    client: &Client,
    mods_dir: &Path,
    mc_version: &str,
    loader: &str,
    curseforge_api_key: &str,
    app: Option<&AppHandle>,
) -> usize {
    let low_loader = loader.trim().to_ascii_lowercase();
    if low_loader == "vanilla" || low_loader == "optifine" {
        return 0;
    }
    let loader_slug = modrinth_loader_slug(loader);
    let ftb_suffix = ftb_loader_suffix(loader);

    let existing = scan_provided_mod_ids(mods_dir, loader_slug);
    if existing.contains("ftbquests")
        && existing.contains("ftblibrary")
        && existing.contains("ftbteams")
        && existing.contains("architectury")
    {
        return 0;
    }

    emit_progress(
        app,
        &format!("Installing FTB Quests ({loader} {mc_version})..."),
        0.58,
    );

    let mut newly_added: Vec<PathBuf> = Vec::new();
    let specs: &[(&str, &str, u32)] = &[
        ("ftblibrary", "ftb-library", 404465),
        ("ftbteams", "ftb-teams", 404468),
        ("ftbquests", "ftb-quests", 289412),
    ];

    let mut all_ok = true;
    for &(mod_id, base_name, cf_id) in specs {
        if existing.contains(mod_id) {
            continue;
        }
        let artifact = format!("{base_name}-{ftb_suffix}");
        let downloaded = try_download_ftb_maven_artifact(
            client,
            "dev/ftb/mods",
            &artifact,
            mc_version,
            loader_slug,
            mod_id,
            mods_dir,
        )
        .await;

        let path_opt = match downloaded {
            Some(p) => Some(p),
            None => {
                try_download_curseforge_mod(
                    client,
                    cf_id,
                    mc_version,
                    loader,
                    curseforge_api_key,
                    mods_dir,
                )
                .await
            }
        };

        if let Some(p) = path_opt {
            newly_added.push(p);
        } else {
            all_ok = false;
            break;
        }
    }

    // Architectury API (required by all FTB mods)
    if all_ok && !existing.contains("architectury") {
        let mut arch_path: Option<PathBuf> = None;
        if let Some(ver) =
            fetch_compatible_modrinth_version(client, "architectury-api", mc_version, loader_slug)
                .await
        {
            if let Some((url, filename, sha1, size)) = extract_primary_file(&ver) {
                let dest = mods_dir.join(&filename);
                if download_file_atomic(client, &url, &dest, sha1.as_deref(), size, 2)
                    .await
                    .is_ok()
                {
                    arch_path = Some(dest);
                }
            }
        }
        if arch_path.is_none() {
            arch_path = try_download_curseforge_mod(
                client,
                419699,
                mc_version,
                loader,
                curseforge_api_key,
                mods_dir,
            )
            .await;
        }
        if let Some(p) = arch_path {
            newly_added.push(p);
        } else {
            all_ok = false;
        }
    }

    // Check if the installed `ftb-quests` JAR declares `itemfilters` as mandatory (e.g. 1.18.2 / 1.19.2)
    if all_ok {
        let mut needs_itemfilters = false;
        for p in &newly_added {
            let meta = inspect_mod_jar_metadata(p, loader_slug);
            if meta.required_deps.contains("itemfilters") {
                needs_itemfilters = true;
                break;
            }
        }
        if needs_itemfilters && !existing.contains("itemfilters") {
            let artifact = format!("item-filters-{ftb_suffix}");
            let if_path = try_download_ftb_maven_artifact(
                client,
                "dev/latvian/mods",
                &artifact,
                mc_version,
                loader_slug,
                "itemfilters",
                mods_dir,
            )
            .await;
            let if_path = match if_path {
                Some(p) => Some(p),
                None => {
                    try_download_curseforge_mod(
                        client,
                        309674,
                        mc_version,
                        loader,
                        curseforge_api_key,
                        mods_dir,
                    )
                    .await
                }
            };
            if let Some(p) = if_path {
                newly_added.push(p);
            } else {
                all_ok = false;
            }
        }
    }

    if !all_ok {
        // Roll back partial FTB downloads so the game never crashes with missing FTB libs
        for p in newly_added {
            let _ = fs::remove_file(&p);
        }
        return 0;
    }

    // Also ensure Fabric API is present on Fabric/Quilt
    if (loader_slug == "fabric" || loader_slug == "quilt") && !existing.contains("fabric-api") {
        if let Some(ver) =
            fetch_compatible_modrinth_version(client, "fabric-api", mc_version, loader_slug).await
        {
            if let Some((url, filename, sha1, size)) = extract_primary_file(&ver) {
                let dest = mods_dir.join(&filename);
                if download_file_atomic(client, &url, &dest, sha1.as_deref(), size, 2)
                    .await
                    .is_ok()
                {
                    newly_added.push(dest);
                }
            }
        }
    }

    newly_added.len()
}

pub fn has_ftb_quests_installed(mods_dir: &Path, loader: &str) -> bool {
    let loader_slug = modrinth_loader_slug(loader);
    let ids = scan_provided_mod_ids(mods_dir, loader_slug);
    ids.contains("ftbquests") && ids.contains("ftblibrary") && ids.contains("ftbteams")
}

// ----------------------------------------------------------------------
// Real Modded Craftable Item Scanner (for Mod-Specific FTB Quest Chapters)
// ----------------------------------------------------------------------

fn is_library_or_utility_mod(mod_id: &str) -> bool {
    matches!(
        mod_id,
        "ftbquests"
            | "ftblibrary"
            | "ftbteams"
            | "ftbultimine"
            | "ftbchunks"
            | "architectury"
            | "itemfilters"
            | "curios"
            | "caelus"
            | "geckolib"
            | "geckolib3"
            | "playeranimator"
            | "citadel"
            | "moonlight"
            | "balm"
            | "bookshelf"
            | "collective"
            | "kotlinforforge"
            | "fabric"
            | "fabric-api"
            | "fabric-language-kotlin"
            | "trinkets"
            | "resourcefullib"
            | "resourcefulconfig"
            | "azurelib"
            | "azurelibarmor"
            | "smartbrainlib"
            | "terrablender"
            | "cristellib"
            | "cupboard"
            | "coroutil"
            | "creativecore"
            | "framework"
            | "fusion"
            | "owo"
            | "iceberg"
            | "prism"
            | "placebo"
            | "attributeslib"
            | "corgilib"
            | "glitchcore"
            | "octolib"
            | "fzzy_config"
            | "yet_another_config_lib_v3"
            | "yacl"
            | "sophisticatedcore"
            | "lionfishapi"
            | "pehkui"
            | "polylib"
            | "kuma_api"
            | "irons_lib"
            | "lithostitched"
            | "puzzleslib"
            | "yungsapi"
            | "cloth_config"
            | "cloth-config"
            | "jei"
            | "roughlyenoughitems"
            | "rei"
            | "emi"
            | "journeymap"
            | "xaerominimap"
            | "xaeroworldmap"
            | "jade"
            | "wthit"
            | "appleskin"
            | "sodium"
            | "embeddium"
            | "rubidium"
            | "oculus"
            | "iris"
            | "lithium"
            | "ferritecore"
            | "entityculling"
            | "immediatelyfast"
            | "modernfix"
            | "starlight"
            | "mousetweaks"
            | "inventoryprofilesnext"
            | "clumps"
            | "sound_physics_remastered"
            | "ambientsounds"
            | "presencefootsteps"
            | "globalpacks"
            | "paxi"
            | "corpse"
            | "gravestone"
            | "carryon"
            | "fallingtree"
            | "bettercombat"
            | "visualworkbench"
            | "lootr"
            | "patchouli"
            | "spell_power"
            | "spell_engine"
            | "structure_pool_api"
            | "ranged_weapon_api"
            | "supermartijn642corelib"
            | "supermartijn642configlib"
            | "forgeconfigapiport"
            | "cardinal-components"
            | "mixinextras"
    )
}

fn is_noisy_item_stem(stem: &str) -> bool {
    const NOISY_SUFFIXES: &[&str] = &[
        "_slab",
        "_stairs",
        "_wall",
        "_button",
        "_pressure_plate",
        "_fence",
        "_fence_gate",
        "_trapdoor",
        "_door",
        "_sign",
        "_hanging_sign",
        "_carpet",
        "_banner",
        "_nugget",
        "_bricks",
        "_brick",
        "_tiles",
        "_tile",
        "_pillar",
        "_planks",
        "_wood",
        "_log",
        "_leaves",
        "_sapling",
        "_wool",
        "_glass",
        "_pane",
        "_spawn_egg",
        "_dye",
        "_powder",
        "_dust",
        "_bars",
        "_concrete",
        "_terracotta",
        "_bed",
        "_boat",
        "_chest_boat",
        "_music_disc",
        "_banner_pattern",
    ];
    let low = stem.to_ascii_lowercase();
    low.starts_with("stripped_")
        || low.starts_with("waxed_")
        || low.contains("spawn_egg")
        || NOISY_SUFFIXES.iter().any(|suf| low.ends_with(suf))
}

fn score_progression_item_stem(stem: &str) -> i32 {
    let low = stem.to_ascii_lowercase();
    let mut score = 0i32;
    let high_value = [
        "table", "bench", "station", "altar", "anvil", "forge", "furnace", "press", "mixer",
        "crusher", "mill", "engine", "generator", "reactor", "battery", "controller", "terminal",
        "backpack", "waystone", "scroll", "spell", "wand", "staff", "book", "grimoire", "tome",
        "sword", "blade", "katana", "hammer", "axe", "pickaxe", "bow", "crossbow", "shield",
        "helmet", "chestplate", "boots", "armor", "ring", "amulet", "pendant", "relic", "totem",
        "pot", "stove", "skillet", "kettle", "cauldron", "crucible", "pedestal", "beacon",
        "rocket", "launchpad", "oxygen", "suit", "jetpack", "alloy", "ingot", "crystal", "gem",
        "compass", "lantern", "crate", "chest", "drawer", "bag", "pouch", "core", "orb",
    ];
    for kw in high_value {
        if low.contains(kw) {
            score += 20;
        }
    }
    if low.len() <= 24 {
        score += 5;
    }
    score
}

fn prettify_item_stem(stem: &str) -> String {
    stem.split('_')
        .filter(|s| !s.is_empty())
        .map(|w| {
            let mut ch = w.chars();
            match ch.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), ch.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_mod_display_name<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    loader_slug: &str,
    fallback_id: &str,
) -> String {
    if loader_slug == "forge" || loader_slug == "neoforge" {
        for name in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
            if let Ok(mut f) = archive.by_name(name) {
                let mut s = String::new();
                if f.read_to_string(&mut s).is_ok() {
                    for line in s.lines() {
                        if let Some((k, v)) = parse_toml_kv(line) {
                            if k == "displayname" && !v.is_empty() && !v.contains("${") {
                                return v;
                            }
                        }
                    }
                }
            }
        }
    } else if let Ok(mut f) = archive.by_name("fabric.mod.json") {
        let mut s = String::new();
        if f.read_to_string(&mut s).is_ok() {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if let Some(n) = v.get("name").and_then(|x| x.as_str()) {
                    if !n.trim().is_empty() {
                        return n.trim().to_string();
                    }
                }
            }
        }
    }
    prettify_item_stem(fallback_id)
}

fn extract_recipe_result_item(val: &Value) -> Option<String> {
    // Skip conditional recipes (may require uninstalled compat mods)
    if val.get("conditions").is_some()
        || val.get("forge:conditions").is_some()
        || val.get("neoforge:conditions").is_some()
        || val.get("fabric:load_conditions").is_some()
    {
        return None;
    }
    if let Some(r) = val.get("result") {
        if let Some(s) = r.as_str() {
            return Some(s.trim().to_ascii_lowercase());
        }
        if let Some(s) = r.get("item").and_then(|v| v.as_str()) {
            return Some(s.trim().to_ascii_lowercase());
        }
        if let Some(s) = r.get("id").and_then(|v| v.as_str()) {
            return Some(s.trim().to_ascii_lowercase());
        }
    }
    if let Some(arr) = val.get("results").and_then(|v| v.as_array()) {
        if let Some(first) = arr.first() {
            if let Some(s) = first.get("item").and_then(|v| v.as_str()) {
                return Some(s.trim().to_ascii_lowercase());
            }
            if let Some(s) = first.get("id").and_then(|v| v.as_str()) {
                return Some(s.trim().to_ascii_lowercase());
            }
        }
    }
    None
}

struct ScannedModQuestChapter {
    mod_id: String,
    display_name: String,
    /// `(full_item_id, localized_display_name)`
    items: Vec<(String, String)>,
}

fn scan_installed_mods_for_quest_chapters(
    mods_dir: &Path,
    loader_slug: &str,
    prefer_ru: bool,
    max_chapters: usize,
) -> Vec<ScannedModQuestChapter> {
    let mut chapters = Vec::new();
    let Ok(entries) = fs::read_dir(mods_dir) else {
        return chapters;
    };

    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if !entry
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".jar")
        {
            continue;
        }
        let meta = inspect_mod_jar_metadata(&p, loader_slug);
        let Some(mod_id) = meta
            .own_ids
            .iter()
            .find(|id| !is_library_or_utility_mod(id))
            .cloned()
        else {
            continue;
        };

        let Ok(file) = File::open(&p) else { continue };
        let Ok(mut archive) = ZipArchive::new(file) else {
            continue;
        };

        let display_name = extract_mod_display_name(&mut archive, loader_slug, &mod_id);
        let model_prefix = format!("assets/{mod_id}/models/item/");
        let recipe_prefix_old = format!("data/{mod_id}/recipes/");
        let recipe_prefix_new = format!("data/{mod_id}/recipe/");

        let mut model_stems: HashSet<String> = HashSet::new();
        let mut recipe_entries: Vec<String> = Vec::new();

        for i in 0..archive.len() {
            let Ok(e) = archive.by_index(i) else { continue };
            if e.is_dir() {
                continue;
            }
            let name = e.name();
            if let Some(rest) = name.strip_prefix(&model_prefix) {
                if let Some(stem) = rest.strip_suffix(".json") {
                    if !stem.contains('/') {
                        model_stems.insert(stem.to_ascii_lowercase());
                    }
                }
            } else if (name.starts_with(&recipe_prefix_old) || name.starts_with(&recipe_prefix_new))
                && name.ends_with(".json")
                && recipe_entries.len() < 160
            {
                recipe_entries.push(name.to_string());
            }
        }

        if model_stems.is_empty() || recipe_entries.is_empty() {
            continue;
        }

        // Load lang maps for nice item names
        let mut lang_en: HashMap<String, String> = HashMap::new();
        let mut lang_ru: HashMap<String, String> = HashMap::new();
        if let Ok(mut lf) = archive.by_name(&format!("assets/{mod_id}/lang/en_us.json")) {
            let mut s = String::new();
            if lf.read_to_string(&mut s).is_ok() {
                if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&s) {
                    lang_en = map;
                }
            }
        }
        if prefer_ru {
            if let Ok(mut lf) = archive.by_name(&format!("assets/{mod_id}/lang/ru_ru.json")) {
                let mut s = String::new();
                if lf.read_to_string(&mut s).is_ok() {
                    if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&s) {
                        lang_ru = map;
                    }
                }
            }
        }

        let expected_ns = format!("{mod_id}:");
        let mut found_stems: HashSet<String> = HashSet::new();
        for rname in recipe_entries {
            let Ok(mut rf) = archive.by_name(&rname) else {
                continue;
            };
            if rf.size() > 64 * 1024 {
                continue;
            }
            let mut raw = String::new();
            if rf.read_to_string(&mut raw).is_err() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(res_item) = extract_recipe_result_item(&val) else {
                continue;
            };
            let Some(stem) = res_item.strip_prefix(&expected_ns) else {
                continue;
            };
            if model_stems.contains(stem) && !is_noisy_item_stem(stem) {
                found_stems.insert(stem.to_string());
            }
        }

        if found_stems.len() < 2 {
            continue;
        }

        let mut scored: Vec<(i32, String)> = found_stems
            .into_iter()
            .map(|st| (score_progression_item_stem(&st), st))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let items: Vec<(String, String)> = scored
            .into_iter()
            .take(10)
            .map(|(_, stem)| {
                let item_key = format!("item.{mod_id}.{stem}");
                let block_key = format!("block.{mod_id}.{stem}");
                let label = lang_ru
                    .get(&item_key)
                    .or_else(|| lang_ru.get(&block_key))
                    .or_else(|| lang_en.get(&item_key))
                    .or_else(|| lang_en.get(&block_key))
                    .cloned()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| prettify_item_stem(&stem));
                (format!("{mod_id}:{stem}"), label)
            })
            .collect();

        chapters.push(ScannedModQuestChapter {
            mod_id,
            display_name,
            items,
        });
    }

    chapters.sort_by(|a, b| {
        b.items
            .len()
            .cmp(&a.items.len())
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    chapters.truncate(max_chapters.clamp(4, 36));
    chapters
}

// ----------------------------------------------------------------------
// FTB Quests SNBT Files Writer (`config/ftbquests/quests/`)
// ----------------------------------------------------------------------

fn snbt_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', " ")
        .replace('\n', " ")
}

fn snbt_item_value(item_id: &str, is_1_21_plus: bool) -> String {
    let clean = snbt_escape(item_id);
    if is_1_21_plus {
        format!("{{ count: 1, id: \"{clean}\" }}")
    } else {
        format!("\"{clean}\"")
    }
}

fn snbt_icon_value(item_id: &str, is_1_21_plus: bool) -> String {
    let clean = snbt_escape(item_id);
    if is_1_21_plus {
        format!("{{ id: \"{clean}\" }}")
    } else {
        format!("\"{clean}\"")
    }
}

fn ftb_hex_id(prefix: u8, counter: &mut u64) -> String {
    *counter += 1;
    // Always 16 uppercase hex chars with top nibble in 1..=7 (valid positive signed 64-bit long)
    let p = (prefix.clamp(1, 7)) as u64;
    format!("{:016X}", (p << 60) | (*counter & 0x0FFF_FFFF_FFFF_FFFF))
}

fn render_ftb_quest_snbt(
    id: &str,
    deps: &[String],
    title: &str,
    desc: &str,
    icon_id: &str,
    shape: &str,
    size: f64,
    x: f64,
    y: f64,
    task_snbt: &str,
    reward_xp: u32,
    reward_id: &str,
    is_1_21_plus: bool,
) -> String {
    let deps_block = if deps.is_empty() {
        "[ ]".to_string()
    } else {
        let inner = deps
            .iter()
            .map(|d| format!("\t\t\t\t\"{d}\""))
            .collect::<Vec<_>>()
            .join("\n");
        format!("[\n{inner}\n\t\t\t]")
    };

    format!(
        "\t\t{{\n\
\t\t\tdependencies: {deps_block}\n\
\t\t\tdescription: [\n\
\t\t\t\t\"{}\"\n\
\t\t\t]\n\
\t\t\ticon: {}\n\
\t\t\tid: \"{id}\"\n\
\t\t\trewards: [\n\
\t\t\t\t{{\n\
\t\t\t\t\tid: \"{reward_id}\"\n\
\t\t\t\t\ttype: \"xp\"\n\
\t\t\t\t\txp: {reward_xp}\n\
\t\t\t\t}}\n\
\t\t\t]\n\
\t\t\tshape: \"{shape}\"\n\
\t\t\tsize: {size:.2}d\n\
\t\t\ttasks: [\n\
{task_snbt}\n\
\t\t\t]\n\
\t\t\ttitle: \"{}\"\n\
\t\t\tx: {x:.2}d\n\
\t\t\ty: {y:.2}d\n\
\t\t}}",
        snbt_escape(desc),
        snbt_icon_value(icon_id, is_1_21_plus),
        snbt_escape(title),
    )
}

fn render_ftb_task_snbt(quest: &AiQuestItem, task_id: &str, is_1_21_plus: bool, ru: bool) -> String {
    match quest.task_type.as_str() {
        "starter" => {
            let lbl = if ru {
                "Нажать галочку для старта"
            } else {
                "Click checkmark to begin"
            };
            format!(
                "\t\t\t\t{{\n\
\t\t\t\t\tid: \"{task_id}\"\n\
\t\t\t\t\ttitle: \"{}\"\n\
\t\t\t\t\ttype: \"checkmark\"\n\
\t\t\t\t}}",
                snbt_escape(lbl)
            )
        }
        "kill" => {
            let entity = sanitize_mc_id(&quest.target, VALID_VANILLA_ENTITIES, "minecraft:zombie");
            format!(
                "\t\t\t\t{{\n\
\t\t\t\t\tentity: \"{}\"\n\
\t\t\t\t\ticon: {}\n\
\t\t\t\t\tid: \"{task_id}\"\n\
\t\t\t\t\ttype: \"kill\"\n\
\t\t\t\t\tvalue: 1L\n\
\t\t\t\t}}",
                snbt_escape(&entity),
                snbt_icon_value(&quest.icon, is_1_21_plus)
            )
        }
        "dimension" => {
            let dim = sanitize_mc_id(&quest.target, VALID_VANILLA_DIMENSIONS, "minecraft:the_nether");
            format!(
                "\t\t\t\t{{\n\
\t\t\t\t\tdimension: \"{}\"\n\
\t\t\t\t\ticon: {}\n\
\t\t\t\t\tid: \"{task_id}\"\n\
\t\t\t\t\ttype: \"dimension\"\n\
\t\t\t\t}}",
                snbt_escape(&dim),
                snbt_icon_value(&quest.icon, is_1_21_plus)
            )
        }
        _ => {
            let trimmed = quest.target.trim();
            let item = if trimmed.contains(':') && !trimmed.starts_with("minecraft:") {
                trimmed.to_string()
            } else {
                sanitize_mc_id(trimmed, VALID_VANILLA_ITEMS, "minecraft:iron_ingot")
            };
            format!(
                "\t\t\t\t{{\n\
\t\t\t\t\tid: \"{task_id}\"\n\
\t\t\t\t\titem: {}\n\
\t\t\t\t\ttype: \"item\"\n\
\t\t\t\t}}",
                snbt_item_value(&item, is_1_21_plus)
            )
        }
    }
}

/// Generate native FTB Quests SNBT files in `<profile_dir>/config/ftbquests/quests/`:
/// - `data.snbt`, `chapter_groups.snbt`
/// - Thematic AI chapters (`chapters/chapter_*.snbt`) in branching progression layout
/// - Automatic Mod-Specific chapters (`chapters/mod_*.snbt`) scanned directly from the
///   installed mod JARs in `mods/`, laid out in a clean radial tree like classic modpacks.
///
/// Returns `(total_quests, mod_chapters_count)`.
pub fn generate_ftb_quests_files(
    profile_dir: &Path,
    pack_name: &str,
    mc_version: &str,
    loader: &str,
    ai_chapters: &[AiQuestChapter],
) -> Result<(usize, usize), String> {
    let t = parse_mc_tuple(mc_version);
    let is_1_21_plus = t.0 >= 26 || t >= (1, 21, 0);
    let ru = prompt_is_cyrillic(pack_name)
        || ai_chapters
            .first()
            .is_some_and(|c| prompt_is_cyrillic(&c.title));
    let loader_slug = modrinth_loader_slug(loader);

    let quests_root = profile_dir.join("config").join("ftbquests").join("quests");
    let chapters_dir = quests_root.join("chapters");
    let reward_tables_dir = quests_root.join("reward_tables");

    // Clean any old chapter files before writing fresh ones
    if chapters_dir.is_dir() {
        let _ = fs::remove_dir_all(&chapters_dir);
    }
    fs::create_dir_all(&chapters_dir)
        .map_err(|e| format!("Failed creating FTB Quests chapters dir: {e}"))?;
    let _ = fs::create_dir_all(&reward_tables_dir);

    // 1. data.snbt
    let data_snbt = format!(
        "{{\n\
\tdefault_autoclaim_rewards: \"disabled\"\n\
\tdefault_consume_items: false\n\
\tdefault_quest_disable_jei: false\n\
\tdefault_quest_shape: \"rsquare\"\n\
\tdefault_reward_team: false\n\
\tdetection_delay: 20\n\
\tdisable_gui: false\n\
\tdrop_book_on_death: false\n\
\tdrop_loot_crates: false\n\
\temergency_items_cooldown: 300\n\
\tgrid_scale: 0.5d\n\
\ticon: {}\n\
\tlock_message: \"\"\n\
\tloot_crate_no_drop: {{\n\
\t\tboss: 0\n\
\t\tmonster: 600\n\
\t\tpassive: 4000\n\
\t}}\n\
\tpause_game: false\n\
\tprogression_mode: \"linear\"\n\
\ttitle: \"{}\"\n\
\tversion: 13\n\
}}\n",
        snbt_icon_value("minecraft:writable_book", is_1_21_plus),
        snbt_escape(pack_name)
    );
    fs::write(quests_root.join("data.snbt"), data_snbt)
        .map_err(|e| format!("Failed writing FTB Quests data.snbt: {e}"))?;

    // 2. chapter_groups.snbt
    fs::write(
        quests_root.join("chapter_groups.snbt"),
        "{\n\tchapter_groups: [ ]\n}\n",
    )
    .map_err(|e| format!("Failed writing FTB Quests chapter_groups.snbt: {e}"))?;

    let mut id_counter: u64 = 0;
    let mut order_index: usize = 0;
    let mut total_quests: usize = 0;

    // 3. Write AI Thematic Chapters (spine + branching progression)
    let effective_ai_chapters: Vec<AiQuestChapter> = if ai_chapters.is_empty() {
        sanitize_chapters(build_smart_curator_plan(pack_name, true).chapters, ru)
    } else {
        ai_chapters.to_vec()
    };

    // If `ai_chapters` already includes the generated mod chapters from the blueprint,
    // treat it as the single source of truth so preview count == installed count!
    let blueprint_has_mod_chapters = ai_chapters.iter().any(|c| c.id.starts_with("mod_"));
    let mod_chapters = if blueprint_has_mod_chapters {
        Vec::new()
    } else {
        let installed_jar_count = fs::read_dir(profile_dir.join("mods"))
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".jar"))
                    .count()
            })
            .unwrap_or(0);
        let max_mod_chapters = (installed_jar_count / 4).clamp(5, 36);
        scan_installed_mods_for_quest_chapters(
            &profile_dir.join("mods"),
            loader_slug,
            ru,
            max_mod_chapters,
        )
    };
    let scanned_mod_keys: HashSet<String> = mod_chapters
        .iter()
        .flat_map(|m| {
            vec![
                m.mod_id.to_ascii_lowercase(),
                m.display_name.to_ascii_lowercase(),
                sanitize_quest_id(&m.mod_id, 0),
            ]
        })
        .collect();

    for (ci, ch) in effective_ai_chapters.iter().enumerate() {
        if ch.quests.is_empty() {
            continue;
        }
        // Skip blueprint placeholder mod chapter if we have a real JAR-scanned chapter for that mod
        if ch.id.starts_with("mod_") {
            let slug_part = ch.id.trim_start_matches("mod_").to_ascii_lowercase();
            if scanned_mod_keys.contains(&slug_part)
                || scanned_mod_keys.contains(&ch.title.to_ascii_lowercase())
            {
                continue;
            }
        }
        let ch_id = ftb_hex_id(1, &mut id_counter);
        let filename = format!("chapter_{}", ci + 1);
        let ch_icon = ch
            .quests
            .first()
            .map(|q| q.icon.as_str())
            .unwrap_or("minecraft:writable_book");

        let mut quest_blocks: Vec<String> = Vec::new();
        let mut prev_id: Option<String> = None;
        let mut spine_ids: Vec<String> = Vec::new();

        for (qi, q) in ch.quests.iter().enumerate() {
            total_quests += 1;
            let q_id = ftb_hex_id(2, &mut id_counter);
            let task_id = ftb_hex_id(3, &mut id_counter);
            let rew_id = ftb_hex_id(4, &mut id_counter);

            // Clean branching geometry: first 4 quests form main spine, extras branch up/down
            let (x, y, deps, shape, size) = if qi == 0 {
                (0.0, 0.0, Vec::new(), "hexagon", 1.35)
            } else if qi <= 3 {
                let x_pos = (qi as f64) * 2.25;
                let y_pos = if qi == 2 { 0.0 } else if qi == 1 { -0.5 } else { 0.5 };
                let dep_vec: Vec<String> = prev_id.clone().into_iter().collect();
                let is_last = qi + 1 == ch.quests.len();
                (
                    x_pos,
                    y_pos,
                    dep_vec,
                    if is_last { "octagon" } else { "rsquare" },
                    if is_last { 1.25 } else { 1.0 },
                )
            } else {
                let branch_idx = qi - 4;
                let anchor_idx = (branch_idx % spine_ids.len().max(1)).min(spine_ids.len() - 1);
                let tier = (branch_idx / spine_ids.len().max(1)) as f64;
                let x_pos = (anchor_idx as f64) * 2.25 + 0.8 + tier * 1.6;
                let y_pos = if branch_idx % 2 == 0 {
                    -2.25 - tier * 1.25
                } else {
                    2.25 + tier * 1.25
                };
                let dep_vec = vec![spine_ids[anchor_idx].clone()];
                (x_pos, y_pos, dep_vec, "circle", 1.0)
            };

            let task_snbt = render_ftb_task_snbt(q, &task_id, is_1_21_plus, ru);
            quest_blocks.push(render_ftb_quest_snbt(
                &q_id,
                &deps,
                &q.title,
                &q.description,
                &q.icon,
                shape,
                size,
                x,
                y,
                &task_snbt,
                q.reward_xp,
                &rew_id,
                is_1_21_plus,
            ));

            if qi <= 3 {
                spine_ids.push(q_id.clone());
                prev_id = Some(q_id);
            }
        }

        let chapter_snbt = format!(
            "{{\n\
\tdefault_hide_dependency_lines: false\n\
\tdefault_quest_shape: \"rsquare\"\n\
\tfilename: \"{filename}\"\n\
\tgroup: \"\"\n\
\ticon: {}\n\
\tid: \"{ch_id}\"\n\
\torder_index: {order_index}\n\
\tquest_links: [ ]\n\
\tquests: [\n\
{}\n\
\t]\n\
\ttitle: \"{}\"\n\
}}\n",
            snbt_icon_value(ch_icon, is_1_21_plus),
            quest_blocks.join("\n"),
            snbt_escape(&ch.title)
        );
        fs::write(chapters_dir.join(format!("{filename}.snbt")), chapter_snbt)
            .map_err(|e| format!("Failed writing {filename}.snbt: {e}"))?;
        order_index += 1;
    }

    // 4. Write Automatic Mod-Specific Chapters (radial tree around central hub like classic modpacks!)
    let mod_chapters_count = if blueprint_has_mod_chapters {
        effective_ai_chapters.iter().filter(|c| c.id.starts_with("mod_")).count()
    } else {
        mod_chapters.len()
    };

    // Clean 10-slot inner + outer radial coordinates around (0.0, 0.0)
    const RADIAL_SLOTS: &[(f64, f64, &str)] = &[
        (-2.5, -1.5, "circle"),
        (0.0, -2.5, "circle"),
        (2.5, -1.5, "circle"),
        (2.5, 1.5, "circle"),
        (0.0, 2.5, "circle"),
        (-2.5, 1.5, "circle"),
        (4.75, -1.5, "rsquare"),
        (4.75, 1.5, "rsquare"),
        (-4.75, 0.0, "rsquare"),
        (6.75, 0.0, "gear"),
    ];

    for mch in &mod_chapters {
        let ch_id = ftb_hex_id(1, &mut id_counter);
        let safe_slug = sanitize_quest_id(&mch.mod_id, order_index + 1);
        let filename = format!("mod_{safe_slug}");
        let ch_icon = mch
            .items
            .first()
            .map(|(id, _)| id.as_str())
            .unwrap_or("minecraft:book");

        let mut quest_blocks: Vec<String> = Vec::new();

        // Central Hub Node at (0.0, 0.0)
        let hub_id = ftb_hex_id(2, &mut id_counter);
        let hub_task_id = ftb_hex_id(3, &mut id_counter);
        let hub_rew_id = ftb_hex_id(4, &mut id_counter);
        total_quests += 1;

        let hub_title = if ru {
            format!("Изучение: {}", mch.display_name)
        } else {
            format!("Exploring {}", mch.display_name)
        };
        let hub_desc = if ru {
            format!(
                "Ветка квестов по моду {}. Откройте предметы и рецепты в JEI/REI и соберите ключевое снаряжение.",
                mch.display_name
            )
        } else {
            format!(
                "Progression quest tree for {}. Check recipes in JEI/REI and craft key items from this mod.",
                mch.display_name
            )
        };
        let hub_check_lbl = if ru { "Начать ветку мода" } else { "Start mod chapter" };
        let hub_task_snbt = format!(
            "\t\t\t\t{{\n\
\t\t\t\t\tid: \"{hub_task_id}\"\n\
\t\t\t\t\ttitle: \"{}\"\n\
\t\t\t\t\ttype: \"checkmark\"\n\
\t\t\t\t}}",
            snbt_escape(hub_check_lbl)
        );
        quest_blocks.push(render_ftb_quest_snbt(
            &hub_id,
            &[],
            &hub_title,
            &hub_desc,
            ch_icon,
            "hexagon",
            1.4,
            0.0,
            0.0,
            &hub_task_snbt,
            25,
            &hub_rew_id,
            is_1_21_plus,
        ));

        let mut spoke_ids: Vec<String> = Vec::new();
        for (idx, (item_id, item_label)) in mch.items.iter().take(RADIAL_SLOTS.len()).enumerate() {
            total_quests += 1;
            let q_id = ftb_hex_id(2, &mut id_counter);
            let task_id = ftb_hex_id(3, &mut id_counter);
            let rew_id = ftb_hex_id(4, &mut id_counter);

            let (x, y, shape) = RADIAL_SLOTS[idx];
            let is_mastery = idx == 9;
            let deps = if is_mastery && spoke_ids.len() >= 8 {
                vec![spoke_ids[6].clone(), spoke_ids[7].clone()]
            } else if idx == 6 && spoke_ids.len() >= 3 {
                vec![spoke_ids[2].clone()]
            } else if idx == 7 && spoke_ids.len() >= 4 {
                vec![spoke_ids[3].clone()]
            } else if idx == 8 && spoke_ids.len() >= 6 {
                vec![spoke_ids[0].clone(), spoke_ids[5].clone()]
            } else {
                vec![hub_id.clone()]
            };

            let q_desc = if ru {
                format!("Скрафтите или получите «{item_label}» из мода {}.", mch.display_name)
            } else {
                format!("Craft or obtain {item_label} from {}.", mch.display_name)
            };
            let task_snbt = format!(
                "\t\t\t\t{{\n\
\t\t\t\t\tid: \"{task_id}\"\n\
\t\t\t\t\titem: {}\n\
\t\t\t\t\ttype: \"item\"\n\
\t\t\t\t}}",
                snbt_item_value(item_id, is_1_21_plus)
            );
            let xp = if is_mastery { 120 } else { 40 + (idx as u32) * 15 };
            quest_blocks.push(render_ftb_quest_snbt(
                &q_id,
                &deps,
                item_label,
                &q_desc,
                item_id,
                shape,
                if is_mastery { 1.25 } else { 1.0 },
                x,
                y,
                &task_snbt,
                xp,
                &rew_id,
                is_1_21_plus,
            ));
            spoke_ids.push(q_id);
        }

        let chapter_snbt = format!(
            "{{\n\
\tdefault_hide_dependency_lines: false\n\
\tdefault_quest_shape: \"circle\"\n\
\tfilename: \"{filename}\"\n\
\tgroup: \"\"\n\
\ticon: {}\n\
\tid: \"{ch_id}\"\n\
\torder_index: {order_index}\n\
\tquest_links: [ ]\n\
\tquests: [\n\
{}\n\
\t]\n\
\ttitle: \"{}\"\n\
}}\n",
            snbt_icon_value(ch_icon, is_1_21_plus),
            quest_blocks.join("\n"),
            snbt_escape(&mch.display_name)
        );
        fs::write(chapters_dir.join(format!("{filename}.snbt")), chapter_snbt)
            .map_err(|e| format!("Failed writing {filename}.snbt: {e}"))?;
        order_index += 1;
    }

    Ok((total_quests, mod_chapters_count))
}

pub async fn install_ai_modpack(
    client: &Client,
    blueprint: AiModpackBlueprint,
    game_dir: &str,
    config: &mut LauncherConfig,
    app: Option<&AppHandle>,
) -> Result<AiInstallModpackResult, String> {
    if blueprint.verification_status.eq_ignore_ascii_case("failed") {
        return Err(
            "Install blocked: this modpack FAILED validation (V1-V6 or smoke test). Fix the errors or click 'Try again'."
                .to_string(),
        );
    }

    let mut selected_mods: Vec<AiModCandidate> = blueprint
        .mods
        .into_iter()
        .filter(|m| m.selected)
        .collect();
    let mut existing_pids: HashSet<String> = selected_mods.iter().map(|m| m.project_id.clone()).collect();
    for lib in blueprint.libraries {
        if existing_pids.insert(lib.project_id.clone()) {
            selected_mods.push(lib);
        }
    }
    if selected_mods.is_empty() {
        return Err("Select at least one mod before downloading the modpack.".to_string());
    }

    let pack_name = if blueprint.pack_name.trim().is_empty() {
        "AI Modpack".to_string()
    } else {
        blueprint.pack_name.trim().to_string()
    };
    let mc_version = blueprint.mc_version.trim().to_string();
    let loader = canonical_loader_name(&blueprint.loader).to_string();
    let loader_slug = modrinth_loader_slug(&loader);

    let folder_name = sanitize_instance_name(&pack_name);
    let pack_dir = PathBuf::from(game_dir).join("instances").join(&folder_name);
    ensure_profile_dirs(&pack_dir);
    let mods_dir = pack_dir.join("mods");
    // When regenerating/updating an existing AI pack, clear stale JARs so old incompatible builds cannot linger
    if let Ok(entries) = fs::read_dir(&mods_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".jar")
            {
                let _ = fs::remove_file(&p);
            }
        }
    }

    // 1. Resolve all selected mods + their required dependencies on Modrinth
    emit_progress(
        app,
        &format!("Resolving {} mods & dependencies on Modrinth...", selected_mods.len()),
        0.05,
    );

    let mut download_jobs: Vec<(String, DownloadJob)> = Vec::new();
    let mut seen_projects: HashSet<String> = HashSet::new();
    let mut seen_filenames: HashSet<String> = HashSet::new();
    let mut incompatible_projects: HashSet<String> = HashSet::new();
    let mut dep_queue: Vec<(Option<String>, Option<String>)> = Vec::new();

    let total_selected = selected_mods.len();
    let resolve_sem = Arc::new(Semaphore::new(12));
    let mut resolve_set: JoinSet<(String, Option<Value>)> = JoinSet::new();

    for m in &selected_mods {
        seen_projects.insert(m.project_id.clone());
        if !m.download_url.trim().is_empty() && !m.filename.trim().is_empty() {
            if seen_filenames.insert(m.filename.to_ascii_lowercase()) {
                download_jobs.push((
                    m.project_id.clone(),
                    DownloadJob {
                        url: m.download_url.clone(),
                        dest: mods_dir.join(&m.filename),
                        sha1: if m.sha1.trim().is_empty() { None } else { Some(m.sha1.clone()) },
                        size: if m.file_size == 0 { None } else { Some(m.file_size) },
                    },
                ));
            }
            continue;
        }
        let p_sem = resolve_sem.clone();
        let http = client.clone();
        let pid = m.project_id.clone();
        let mc = mc_version.clone();
        resolve_set.spawn(async move {
            let Ok(_permit) = p_sem.acquire_owned().await else {
                return (pid, None);
            };
            let ver = fetch_compatible_modrinth_version(&http, &pid, &mc, loader_slug).await;
            (pid, ver)
        });
    }

    let mut resolved_cnt = 0usize;
    while let Some(res) = resolve_set.join_next().await {
        resolved_cnt += 1;
        if total_selected >= 30 && (resolved_cnt % 10 == 0 || resolved_cnt == total_selected) {
            let ratio = 0.04 + 0.08 * (resolved_cnt as f64 / total_selected as f64);
            emit_progress(
                app,
                &format!("Resolving mod versions ({resolved_cnt}/{total_selected})..."),
                ratio,
            );
        }
        if let Ok((mod_pid, Some(ver))) = res {
            if incompatible_projects.contains(&mod_pid) {
                continue;
            }
            if let Some((url, filename, sha1, size)) = extract_primary_file(&ver) {
                if seen_filenames.insert(filename.to_ascii_lowercase()) {
                    download_jobs.push((
                        mod_pid.clone(),
                        DownloadJob {
                            url,
                            dest: mods_dir.join(&filename),
                            sha1,
                            size,
                        },
                    ));
                }
            }
            if let Some(deps) = ver.get("dependencies").and_then(|v| v.as_array()) {
                for dep in deps {
                    let dtype = dep.get("dependency_type").and_then(|v| v.as_str());
                    if dtype == Some("incompatible") {
                        if let Some(bad_pid) = dep
                            .get("project_id")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                        {
                            incompatible_projects.insert(bad_pid);
                        }
                        continue;
                    }
                    if dtype == Some("required") {
                        let dep_pid = dep
                            .get("project_id")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let dep_vid = dep
                            .get("version_id")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        if let Some(ref p) = dep_pid {
                            if !seen_projects.insert(p.clone()) {
                                continue;
                            }
                        }
                        if dep_pid.is_some() || dep_vid.is_some() {
                            dep_queue.push((dep_pid, dep_vid));
                        }
                    }
                }
            }
        }
    }

    // Resolve required dependencies recursively (up to 4 levels deep)
    for depth in 0..4 {
        if dep_queue.is_empty() {
            break;
        }
        let batch = std::mem::take(&mut dep_queue);
        emit_progress(
            app,
            &format!(
                "Resolving {} required dependencies (level {})...",
                batch.len(),
                depth + 1
            ),
            0.12 + (depth as f64) * 0.02,
        );
        let mut dep_set: JoinSet<Option<Value>> = JoinSet::new();
        for (dpid, dvid) in batch {
            let p_sem = resolve_sem.clone();
            let http = client.clone();
            let mc = mc_version.clone();
            dep_set.spawn(async move {
                let Ok(_permit) = p_sem.acquire_owned().await else {
                    return None;
                };
                if let Some(vid) = dvid {
                    if let Ok(resp) = http
                        .get(format!("{MODRINTH_API}/version/{vid}"))
                        .timeout(Duration::from_secs(12))
                        .send()
                        .await
                    {
                        if resp.status().is_success() {
                            if let Ok(v) = resp.json::<Value>().await {
                                let loader_ok = v
                                    .get("loaders")
                                    .and_then(|l| l.as_array())
                                    .is_some_and(|a| {
                                        a.iter().any(|x| x.as_str() == Some(loader_slug))
                                    });
                                let ver_ok = v
                                    .get("game_versions")
                                    .and_then(|g| g.as_array())
                                    .is_some_and(|a| {
                                        a.iter().any(|x| x.as_str() == Some(mc.as_str()))
                                    });
                                if loader_ok && ver_ok {
                                    return Some(v);
                                }
                            }
                        }
                    }
                }
                if let Some(pid) = dpid {
                    return fetch_compatible_modrinth_version(&http, &pid, &mc, loader_slug).await;
                }
                None
            });
        }
        while let Some(res) = dep_set.join_next().await {
            if let Ok(Some(dv)) = res {
                if let Some(pid) = dv.get("project_id").and_then(|v| v.as_str()) {
                    seen_projects.insert(pid.to_string());
                }
                let dep_proj_id = dv
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some((url, filename, sha1, size)) = extract_primary_file(&dv) {
                    if seen_filenames.insert(filename.to_ascii_lowercase()) {
                        download_jobs.push((
                            dep_proj_id,
                            DownloadJob {
                                url,
                                dest: mods_dir.join(&filename),
                                sha1,
                                size,
                            },
                        ));
                    }
                }
                if let Some(sub_deps) = dv.get("dependencies").and_then(|v| v.as_array()) {
                    for dep in sub_deps {
                        if dep.get("dependency_type").and_then(|v| v.as_str()) == Some("required") {
                            let dep_pid = dep
                                .get("project_id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                            let dep_vid = dep
                                .get("version_id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                            if let Some(ref p) = dep_pid {
                                if !seen_projects.insert(p.clone()) {
                                    continue;
                                }
                            }
                            if dep_pid.is_some() || dep_vid.is_some() {
                                dep_queue.push((dep_pid, dep_vid));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut global_packs_installed = false;

    // Filter out any mod marked `incompatible` on Modrinth by another mod in this pack
    let download_jobs: Vec<DownloadJob> = download_jobs
        .into_iter()
        .filter(|(pid, _)| pid.is_empty() || !incompatible_projects.contains(pid))
        .map(|(_, job)| job)
        .collect();

    // 3. Download all mod JARs in parallel
    let total_files = download_jobs.len();
    if total_files == 0 {
        return Err(format!(
            "No downloadable JARs were resolved for {mc_version} ({loader})."
        ));
    }

    let dl_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MOD_DOWNLOADS));
    let done = Arc::new(AtomicUsize::new(0));
    let mut dl_set: JoinSet<Result<(), String>> = JoinSet::new();

    for job in download_jobs {
        let p_sem = dl_sem.clone();
        let http = client.clone();
        let done_ctr = done.clone();
        let app_clone = app.cloned();
        let title_clone = pack_name.clone();

        dl_set.spawn(async move {
            let _permit = p_sem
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
            let ratio = 0.22 + 0.38 * (completed as f64 / total_files as f64);
            emit_progress(
                app_clone.as_ref(),
                &format!("Downloading {title_clone} mods ({completed}/{total_files})..."),
                ratio,
            );
            Ok(())
        });
    }

    let mut downloaded_ok = 0usize;
    while let Some(res) = dl_set.join_next().await {
        if let Ok(Ok(())) = res {
            downloaded_ok += 1;
        }
    }

    if downloaded_ok == 0 {
        return Err("All mod downloads failed. Check your internet connection.".to_string());
    }

    // 3.5 Inspect every downloaded JAR (`mods.toml` / `fabric.mod.json` + Jar-in-Jar),
    // auto-download any missing library mods, and remove unresolvable orphan addons.
    let fix_report = verify_and_repair_mods_dir(
        client,
        &mods_dir,
        &mc_version,
        &loader,
        true,
        app,
    )
    .await;
    downloaded_ok = downloaded_ok
        .saturating_add(fix_report.added_deps)
        .saturating_sub(fix_report.removed_broken.len());

    // 4. Install FTB Quests mod suite (E -> Green Quest Book "Quest Progress")
    //    and generate full SNBT quest trees (thematic chapters + real mod-item chapters).
    //    Falls back to vanilla Advancement Datapack only on MC versions where FTB Quests has no release.
    let mut quests_count = 0usize;
    let mut mod_chapters_count = 0usize;
    let mut ftb_quests_installed = false;

    if blueprint.include_quests && !blueprint.chapters.is_empty() {
        let ftb_added = ensure_ftb_quests_suite(
            client,
            &mods_dir,
            &mc_version,
            &loader,
            &config.curseforge_api_key,
            app,
        )
        .await;
        downloaded_ok = downloaded_ok.saturating_add(ftb_added);
        ftb_quests_installed = has_ftb_quests_installed(&mods_dir, &loader);

        if ftb_quests_installed {
            emit_progress(
                app,
                "Generating FTB Quests chapters for your mods...",
                0.64,
            );
            let (q_total, m_ch) = generate_ftb_quests_files(
                &pack_dir,
                &pack_name,
                &mc_version,
                &loader,
                &blueprint.chapters,
            )?;
            quests_count = q_total;
            mod_chapters_count = m_ch;
        } else {
            // Fallback for bleeding-edge MC versions (e.g. 26.x) without FTB Quests yet
            if let Some(gp_ver) =
                fetch_compatible_modrinth_version(client, "global-packs", &mc_version, loader_slug)
                    .await
            {
                if let Some((url, filename, sha1, size)) = extract_primary_file(&gp_ver) {
                    if download_file_atomic(client, &url, &mods_dir.join(&filename), sha1.as_deref(), size, 2)
                        .await
                        .is_ok()
                    {
                        global_packs_installed = true;
                        downloaded_ok += 1;
                    }
                }
            }
            emit_progress(app, "Building in-game Minecraft Quest Datapack...", 0.64);
            let master_zip = pack_dir.join(QUEST_DATAPACK_FILENAME);
            quests_count = generate_quest_datapack_zip(
                &master_zip,
                &pack_name,
                &blueprint.summary,
                &mc_version,
                &blueprint.chapters,
            )?;
            for rel_dir in [
                "global_packs/required_data",
                "config/paxi/datapacks",
                "datapacks",
            ] {
                let dst_dir = pack_dir.join(rel_dir);
                let _ = fs::create_dir_all(&dst_dir);
                let _ = fs::copy(&master_zip, dst_dir.join(QUEST_DATAPACK_FILENAME));
            }
            sync_modpack_quests_to_saves(&pack_dir);
        }

        // Write a readable text guide inside the instance folder
        let open_hint = if ftb_quests_installed {
            "In-game: Press [E] and click the green Quest Book (Quest Progress) in the top-left corner!"
        } else {
            "In-game: Press [L] to open the Quests tab, or run /function flyquests:guide"
        };
        let mut guide = format!(
            "=== {pack_name} — AI Quest Guide ===\n{}\n\n{open_hint}\n\n",
            blueprint.summary
        );
        for (ci, ch) in blueprint.chapters.iter().enumerate() {
            guide.push_str(&format!("{}. {} — {}\n", ci + 1, ch.title, ch.description));
            for q in &ch.quests {
                guide.push_str(&format!(
                    "   - {} (+{} XP): {}\n",
                    q.title, q.reward_xp, q.description
                ));
            }
            guide.push('\n');
        }
        let _ = fs::write(pack_dir.join("QUESTS_GUIDE.txt"), guide);
    }

    // 5. Install Minecraft + EXACT computed mod loader version (upgrade/reinstall if existing pack stored a different one)
    let desired_loader_ver = blueprint.loader_version.trim().to_string();
    let existing_pack_key: Option<String> = config
        .installed_modpacks
        .iter()
        .find(|(_, meta)| {
            meta.get("folder_name")
                .and_then(|v| v.as_str())
                .is_some_and(|f| f.eq_ignore_ascii_case(&folder_name))
        })
        .map(|(k, _)| k.clone());

    let prev_loader_ver = existing_pack_key
        .as_ref()
        .and_then(|k| config.installed_modpacks.get(k))
        .and_then(|m| m.get("loader_version").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    let prev_installed_id = existing_pack_key
        .as_ref()
        .and_then(|k| config.installed_modpacks.get(k))
        .and_then(|m| m.get("installed_version_id").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();

    let loader_changed = !desired_loader_ver.is_empty()
        && ((!prev_loader_ver.is_empty() && prev_loader_ver != desired_loader_ver)
            || (!prev_installed_id.is_empty()
                && !prev_installed_id
                    .to_ascii_lowercase()
                    .contains(&desired_loader_ver.to_ascii_lowercase())));

    emit_progress(
        app,
        &format!(
            "Installing {loader}{} for Minecraft {mc_version}...",
            if desired_loader_ver.is_empty() {
                String::new()
            } else {
                format!(" {desired_loader_ver}")
            }
        ),
        0.68,
    );
    let installed_version_id = install_profile(
        client,
        game_dir,
        &mc_version,
        &loader,
        if desired_loader_ver.is_empty() {
            None
        } else {
            Some(desired_loader_ver.as_str())
        },
        config,
        false,
        loader_changed,
        app,
    )
    .await?;

    // 6. Register or update AI modpack in `launcher_config.json` (storing exact `loader_version`)
    let pack_key = existing_pack_key.unwrap_or_else(|| {
        sanitize_instance_name(&format!(
            "ai_{}_{}",
            folder_name,
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ))
    });
    config.installed_modpacks.insert(
        pack_key.clone(),
        json!({
            "name": pack_name,
            "folder_name": folder_name,
            "mc_version": mc_version,
            "loader": loader,
            "loader_version": desired_loader_ver,
            "installed_version_id": installed_version_id,
            "source": "ai_modpack",
            "has_quests": quests_count > 0,
            "quests_count": quests_count,
        }),
    );
    save_config(config)?;

    emit_progress(app, &format!("Installed AI modpack \"{pack_name}\" — ready to play!"), 1.0);

    Ok(AiInstallModpackResult {
        pack_key,
        pack_name,
        folder_name,
        mc_version,
        loader,
        mods_installed: downloaded_ok,
        quests_count,
        mod_chapters_count,
        ftb_quests_installed,
        global_packs_installed,
    })
}

// ----------------------------------------------------------------------
// Unit Tests: Version-Range Parser, V6 Regression Cases & Smoke Log Parser
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn test_maven_version_ordering() {
        assert_eq!(compare_maven_versions("21.0.167", "21.1.205"), Ordering::Less);
        assert_eq!(compare_maven_versions("21.1.205", "21.1.228"), Ordering::Less);
        assert_eq!(compare_maven_versions("6.3.1", "6.4"), Ordering::Less);
        assert_eq!(compare_maven_versions("6.4", "6.4.0"), Ordering::Equal);
        assert_eq!(compare_maven_versions("6.4", "6.6.0"), Ordering::Less);
        assert_eq!(compare_maven_versions("0.10.55", "1.5.36"), Ordering::Less);
        assert_eq!(compare_maven_versions("19.0.19-beta", "19.0.22-beta"), Ordering::Less);
        assert_eq!(compare_maven_versions("19.0.22-beta", "19.0.22"), Ordering::Less);
        assert_eq!(compare_maven_versions("19.0.22", "20.0.0"), Ordering::Less);
    }

    #[test]
    fn test_version_range_parser_table() {
        let cases: &[(&str, &str, bool, bool)] = &[
            // [21.1.228,)
            ("21.0.167", "[21.1.228,)", false, false),
            ("21.1.227", "[21.1.228,)", false, false),
            ("21.1.228", "[21.1.228,)", false, true),
            ("21.1.250", "[21.1.228,)", false, true),
            // [6.3.1,6.4)
            ("6.3.0", "[6.3.1,6.4)", false, false),
            ("6.3.1", "[6.3.1,6.4)", false, true),
            ("6.3.9", "[6.3.1,6.4)", false, true),
            ("6.4", "[6.3.1,6.4)", false, false),
            ("6.4.0", "[6.3.1,6.4)", false, false),
            ("6.6.0", "[6.3.1,6.4)", false, false),
            // (,20.0.0)
            ("19.0.22-beta", "(,20.0.0)", false, true),
            ("19.9.9", "(,20.0.0)", false, true),
            ("20.0.0", "(,20.0.0)", false, false),
            // [19.0.22-beta,20.0.0)
            ("19.0.19-beta", "[19.0.22-beta,20.0.0)", false, false),
            ("19.0.22-beta", "[19.0.22-beta,20.0.0)", false, true),
            ("19.0.22", "[19.0.22-beta,20.0.0)", false, true),
            ("20.0.0", "[19.0.22-beta,20.0.0)", false, false),
            // [1.21.1,1.22)
            ("1.21", "[1.21.1,1.22)", false, false),
            ("1.21.1", "[1.21.1,1.22)", false, true),
            ("1.21.4", "[1.21.1,1.22)", false, true),
            ("1.22", "[1.21.1,1.22)", false, false),
            // Maven unions (,1.0],[1.2,)
            ("0.9", "(,1.0],[1.2,)", false, true),
            ("1.0", "(,1.0],[1.2,)", false, true),
            ("1.1", "(,1.0],[1.2,)", false, false),
            ("1.2", "(,1.0],[1.2,)", false, true),
            // Exact [1.21.1]
            ("1.21.1", "[1.21.1]", false, true),
            ("1.21", "[1.21.1]", false, false),
            // Fabric ">=0.15.0 <0.16"
            ("0.14.9", ">=0.15.0 <0.16", true, false),
            ("0.15.0", ">=0.15.0 <0.16", true, true),
            ("0.15.11", ">=0.15.0 <0.16", true, true),
            ("0.16.0", ">=0.15.0 <0.16", true, false),
            // Fabric "~1.21"
            ("1.20.6", "~1.21", true, false),
            ("1.21", "~1.21", true, true),
            ("1.21.1", "~1.21", true, true),
            ("1.22.0", "~1.21", true, false),
            // Fabric "1.21.x"
            ("1.20.1", "1.21.x", true, false),
            ("1.21", "1.21.x", true, true),
            ("1.21.1", "1.21.x", true, true),
            ("1.21.4", "1.21.x", true, true),
            ("1.22.0", "1.21.x", true, false),
            // Fabric OR `||` and caret `^`
            ("1.20.1", "1.20.1 || 1.21.1", true, true),
            ("1.21.1", "1.20.1 || 1.21.1", true, true),
            ("1.20.4", "1.20.1 || 1.21.1", true, false),
            ("1.21.4", "^1.21.1", true, true),
            ("2.0.0", "^1.21.1", true, false),
        ];

        for &(ver, rng, is_fab, expected) in cases {
            assert_eq!(
                version_matches_range(ver, rng, is_fab),
                expected,
                "Failed for version='{ver}', range='{rng}', is_fabric={is_fab}"
            );
        }
    }

    fn make_v6_entry(
        mod_id: &str,
        ver: &str,
        constraints: Vec<(&str, &str, JarDepKind)>,
    ) -> V6ModEntry {
        let mut own = HashSet::new();
        own.insert(mod_id.to_string());
        let mut vers = HashMap::new();
        vers.insert(mod_id.to_string(), ver.to_string());
        V6ModEntry {
            project_id: format!("pid_{mod_id}"),
            title: mod_id.to_string(),
            slug: mod_id.to_string(),
            side: "both".to_string(),
            is_library: false,
            locked: false,
            role: "adventure".to_string(),
            own_ids: own.clone(),
            provided_ids: own,
            mod_versions: vers,
            constraints: constraints
                .into_iter()
                .map(|(dep, rng, kind)| JarDepConstraint {
                    mod_id: dep.to_string(),
                    version_range: rng.to_string(),
                    kind,
                    side: "BOTH".to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn test_v6_reproduces_all_five_real_neoforge_121_failures() {
        let entries = vec![
            make_v6_entry("moredelight", "25.1.0", vec![("neoforge", "[21.1.228,)", JarDepKind::Required)]),
            make_v6_entry("snowyspirit", "3.0.1", vec![("neoforge", "[21.1.205,)", JarDepKind::Required)]),
            make_v6_entry("inventoryprofilesnext", "2.1.0", vec![("libipn", "[6.3.1,6.4)", JarDepKind::Required)]),
            make_v6_entry("libipn", "6.6.0", vec![]),
            make_v6_entry("toms_storage", "2.0.9", vec![("sophisticatedstorage", "[1.5.36,)", JarDepKind::Optional)]),
            make_v6_entry("sophisticatedstorage", "0.10.55", vec![]),
            make_v6_entry("ae2wtlib_api", "19.0.0", vec![("ae2", "[19.0.22-beta,20.0.0)", JarDepKind::Required)]),
            make_v6_entry("ae2", "19.0.19-beta", vec![]),
        ];

        let failures = evaluate_v6_constraints(&entries, "1.21", "neoforge", "21.0.167", 21, "CLIENT");
        assert_eq!(failures.len(), 5, "Expected all 5 real failures to be flagged, got: {failures:?}");
        assert!(failures.iter().any(|f| f.mod_id == "moredelight" && f.dependency == "neoforge"));
        assert!(failures.iter().any(|f| f.mod_id == "snowyspirit" && f.dependency == "neoforge"));
        assert!(failures.iter().any(|f| f.mod_id == "inventoryprofilesnext" && f.dependency == "libipn"));
        assert!(failures.iter().any(|f| f.mod_id == "toms_storage" && f.dependency == "sophisticatedstorage"));
        assert!(failures.iter().any(|f| f.mod_id == "ae2wtlib_api" && f.dependency == "ae2"));
    }

    #[test]
    fn test_v6_passes_when_loader_and_versions_solved() {
        let entries = vec![
            make_v6_entry("moredelight", "25.1.0", vec![("neoforge", "[21.1.228,)", JarDepKind::Required)]),
            make_v6_entry("snowyspirit", "3.0.1", vec![("neoforge", "[21.1.205,)", JarDepKind::Required)]),
            make_v6_entry("inventoryprofilesnext", "2.1.0", vec![("libipn", "[6.3.1,6.4)", JarDepKind::Required)]),
            make_v6_entry("libipn", "6.3.5", vec![]),
            make_v6_entry("toms_storage", "2.0.9", vec![("sophisticatedstorage", "[1.5.36,)", JarDepKind::Optional)]),
            make_v6_entry("sophisticatedstorage", "1.5.40", vec![]),
            make_v6_entry("ae2wtlib_api", "19.0.0", vec![("ae2", "[19.0.22-beta,20.0.0)", JarDepKind::Required)]),
            make_v6_entry("ae2", "19.0.25-beta", vec![]),
        ];

        let avail = vec!["21.1.100".to_string(), "21.1.205".to_string(), "21.1.228".to_string(), "21.1.235".to_string()];
        let (picked_loader, failing) = solve_loader_version(&avail, "neoforge", &entries);
        assert_eq!(picked_loader, "21.1.235");
        assert!(failing.is_empty());

        let failures = evaluate_v6_constraints(&entries, "1.21.1", "neoforge", &picked_loader, 21, "CLIENT");
        assert!(failures.is_empty(), "Expected zero V6 failures, got: {failures:?}");
    }

    #[test]
    fn test_parse_loader_errors_from_log() {
        let sample = "\
Mod moredelight requires neoforge 21.1.228 or above; currently neoforge is 21.0.167\n\
Mod toms_storage only supports sophisticatedstorage 1.5.36 or above\n\
Currently, sophisticatedstorage is 0.10.55\n";
        let parsed = parse_loader_errors_from_log(sample, &[]);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].mod_id, "moredelight");
        assert_eq!(parsed[0].dependency, "neoforge");
        assert_eq!(parsed[0].actual_version, "21.0.167");
        assert_eq!(parsed[1].mod_id, "toms_storage");
        assert_eq!(parsed[1].dependency, "sophisticatedstorage");
        assert_eq!(parsed[1].actual_version, "0.10.55");
    }

    #[test]
    fn test_strip_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\Test\server")),
            PathBuf::from(r"C:\Users\Test\server")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\fileserver\share\mc")),
            PathBuf::from(r"\\fileserver\share\mc")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new("/tmp/test-server")),
            PathBuf::from("/tmp/test-server")
        );
    }

    #[test]
    fn test_classify_s1_result_harness_vs_pack_vs_pass() {
        // 1. 0.3s early exit without loader output -> HARNESS_ERROR (never PACK_ERROR!)
        let (cls, msg) = classify_s1_result(
            false,
            false,
            0.3,
            Some(1),
            "",
            "Error: could not open `libraries/net/neoforged/neoforge/21.1.268/win_args.txt'",
            false,
            &[],
            &[],
            50,
            "S1_server",
        );
        assert_eq!(cls, "HARNESS_ERROR");
        assert!(msg.starts_with("Test environment problem"));

        // 2. Broken Java / JVM error -> HARNESS_ERROR
        let (cls2, _) = classify_s1_result(
            false,
            false,
            0.2,
            Some(1),
            "",
            "Error: Could not find or load main class net.neoforged.fml.startup.Server",
            false,
            &[],
            &[],
            50,
            "S1_server",
        );
        assert_eq!(cls2, "HARNESS_ERROR");

        // 3. Timeout with empty output -> HARNESS_ERROR
        let (cls3, _) = classify_s1_result(
            false,
            true,
            180.0,
            None,
            "",
            "",
            false,
            &[],
            &[],
            50,
            "S1_server",
        );
        assert_eq!(cls3, "HARNESS_ERROR");

        // 4. Missing required dependency -> PACK_ERROR
        let (cls4, _) = classify_s1_result(
            false,
            false,
            8.4,
            Some(1),
            "[12:00:01] [main/INFO]: ModLauncher running\nMod loading has failed\nMod foo requires bar 1.0 or above; currently bar is not installed",
            "",
            false,
            &["Mod loading has failed".to_string()],
            &[],
            50,
            "S1_server",
        );
        assert_eq!(cls4, "PACK_ERROR");

        // 5. Clean Done boot -> PASS
        let (cls5, _) = classify_s1_result(
            true,
            false,
            14.2,
            Some(0),
            "[12:00:14] [Server thread/INFO]: Done (3.412s)! For help, type \"help\"",
            "",
            false,
            &[],
            &[],
            50,
            "S1_server",
        );
        assert_eq!(cls5, "PASS");
    }

    #[test]
    fn test_build_s1_launch_args_never_uses_jar_for_modern_argfile() {
        let neo_args = build_s1_launch_args(
            &CachedServerLaunch::ArgFile {
                rel_arg_file: "libraries/net/neoforged/neoforge/21.1.268/win_args.txt".to_string(),
            },
            3072,
        );
        assert_eq!(
            neo_args,
            vec![
                "@user_jvm_args.txt",
                "@libraries/net/neoforged/neoforge/21.1.268/win_args.txt",
                "nogui"
            ]
        );
        assert!(!neo_args.iter().any(|a| a == "-jar"));

        let fab_args = build_s1_launch_args(
            &CachedServerLaunch::Jar {
                rel_jar_name: "fabric-server-launch.jar".to_string(),
            },
            3072,
        );
        assert!(fab_args.contains(&"-jar".to_string()));
        assert!(fab_args.contains(&"fabric-server-launch.jar".to_string()));
        assert_eq!(fab_args.last().map(|s| s.as_str()), Some("nogui"));
    }

    #[test]
    fn test_failure_signature_normalizes_timestamps() {
        let s1 = compute_failure_signature(
            "PACK_ERROR",
            &["Mod loading has failed".to_string()],
            &["[12:01:02] Caused by: java.lang.RuntimeException@1a2b3c (Foo.java:42)".to_string()],
            &["foo".to_string()],
            &[],
            &[],
        );
        let s2 = compute_failure_signature(
            "PACK_ERROR",
            &["Mod loading has failed".to_string()],
            &["[14:59:59] Caused by: java.lang.RuntimeException@9f8e7d (Foo.java:42)".to_string()],
            &["foo".to_string()],
            &[],
            &[],
        );
        assert_eq!(s1, s2);
    }

    #[test]
    fn test_v7_duplicate_class_mixin_and_env_mismatch() {
        let dir = TempDirGuard::create("flylauncher_v7_test").unwrap();
        let make_jar = |fname: &str, files: &[(&str, &[u8])]| {
            let p = dir.path().join(fname);
            let f = File::create(&p).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for (name, data) in files {
                z.start_file(*name, opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        };

        make_jar(
            "pid_a__moda.jar",
            &[
                ("com/shared/Same.class", b"identical_bytecode_v1"),
                ("com/shaded/Lib.class", b"bytecode_version_1"),
                ("shared.mixins.json", br#"{"package":"com.a.mixin","mixins":["MixinMinecraft"]}"#),
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
            ],
        );
        make_jar(
            "pid_b__modb.jar",
            &[
                ("com/shared/Same.class", b"identical_bytecode_v1"),
                ("com/shaded/Lib.class", b"bytecode_version_2_different"),
                ("shared.mixins.json", br#"{"package":"com.b.mixin","mixins":["MixinMinecraft"]}"#),
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
            ],
        );

        let mk_cand = |pid: &str, slug: &str, fname: &str, locked: bool| AiModCandidate {
            project_id: pid.to_string(),
            slug: slug.to_string(),
            title: slug.to_string(),
            description: String::new(),
            author: String::new(),
            downloads: 1000,
            icon_url: String::new(),
            reason: String::new(),
            selected: true,
            role: "technology".to_string(),
            side: "both".to_string(),
            is_library: false,
            locked,
            version_id: "v1".to_string(),
            filename: fname.to_string(),
            download_url: String::new(),
            sha1: String::new(),
            sha512: String::new(),
            file_size: 100,
            mod_version: "1.0.0".to_string(),
            real_mod_ids: vec![slug.to_string()],
        };

        let mut mods = vec![
            mk_cand("pid_a", "moda", "moda.jar", true),
            mk_cand("pid_b", "modb", "modb.jar", false),
        ];
        let mut removed = HashSet::new();
        let mut actions = Vec::new();
        let (findings, cls_idx, _) = evaluate_v7_static_checks(
            &mut mods,
            &[],
            dir.path(),
            "neoforge",
            &mut removed,
            &mut actions,
        );

        assert!(findings.iter().any(|f| f.kind == "duplicate_class" && f.target == "com/shaded/Lib.class"));
        assert!(!findings.iter().any(|f| f.target == "com/shared/Same.class"));
        assert!(findings.iter().any(|f| f.kind == "mixin_collision" && f.target == "shared.mixins.json"));
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].project_id, "pid_a");

        let owners = cls_idx.lookup_stacktrace_class("com.shaded.Lib");
        assert!(owners.contains(&"moda".to_string()));

        // Nested Jar-in-Jar differing copies must be marked `loader_keeps_newest` (low) and NOT drop mods!
        let make_nested_jar_bytes = |cls_data: &[u8]| -> Vec<u8> {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut nz = ZipWriter::new(&mut cursor);
                let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                nz.start_file("com/jij/SharedLib.class", opts).unwrap();
                nz.write_all(cls_data).unwrap();
                nz.finish().unwrap();
            }
            cursor.into_inner()
        };
        let jij1 = make_nested_jar_bytes(b"jij_v1");
        let jij2 = make_nested_jar_bytes(b"jij_v2");
        make_jar("pid_c__modc.jar", &[("META-INF/jarjar/shared-1.0.jar", &jij1)]);
        make_jar("pid_d__modd.jar", &[("META-INF/jarjar/shared-1.1.jar", &jij2)]);
        let mut jij_mods = vec![
            mk_cand("pid_c", "modc", "modc.jar", false),
            mk_cand("pid_d", "modd", "modd.jar", false),
        ];
        let mut rem2 = HashSet::new();
        let mut act2 = Vec::new();
        let (f2, _, _) = evaluate_v7_static_checks(&mut jij_mods, &[], dir.path(), "neoforge", &mut rem2, &mut act2);
        assert_eq!(jij_mods.len(), 2, "Nested JiJ duplicates must NOT drop mods");
        assert!(f2.iter().all(|f| f.severity != "high"));
    }

    #[test]
    fn test_log_severity_table_and_attribution() {
        let mut idx = ClassIndex::default();
        idx.register_class(
            "com/example/techmod/MachineBlock.class",
            &ClassOwner {
                jar_name: "techmod.jar".to_string(),
                project_id: "pid_tech".to_string(),
                mod_id: "techmod".to_string(),
                mod_title: "TechMod".to_string(),
                is_library: false,
                locked: false,
            },
        );
        let log = "\
[12:00:10] [Server thread/ERROR]: java.lang.NoSuchMethodError: 'void com.example.techmod.MachineBlock.tick()'\n\
\tat com.example.techmod.MachineBlock.tick(MachineBlock.java:42)\n\
[12:00:11] [Server thread/ERROR]: Parsing error loading recipe techmod:gear\n\
[12:00:12] [Server thread/WARN]: Unknown tag minecraft:logs\n";

        let (hits, crit_markers, attr_mods, crit_cnt, major_cnt) =
            scan_log_severity_and_attribute(log, &[], &idx);
        assert_eq!(crit_cnt, 1);
        assert_eq!(major_cnt, 1);
        assert!(crit_markers.contains(&"NoSuchMethodError".to_string()));
        assert!(attr_mods.contains(&"techmod".to_string()));
        assert!(hits.iter().any(|h| h.severity == LogSeverity::Minor));
    }

    #[test]
    fn test_learned_bisect_rule_version_invalidation() {
        let mut rules = default_conflict_rules();
        rules.bad_pairs.push(BadPairRule {
            a: "create".to_string(),
            b: "create-steam-n-rails".to_string(),
            reason: "Bisected runtime crash".to_string(),
            source: "bisect".to_string(),
            enabled: true,
            mc_version: "1.21.1".to_string(),
            loader: "neoforge".to_string(),
            a_version: "6.0.4".to_string(),
            b_version: "1.6.4".to_string(),
        });

        assert!(find_bad_pair_reason_versioned(
            "create", "6.0.4", "create-steam-n-rails", "1.6.4", "1.21.1", "neoforge", &rules
        ).is_some());

        assert!(find_bad_pair_reason_versioned(
            "create", "6.0.4", "create-steam-n-rails", "1.7.0", "1.21.1", "neoforge", &rules
        ).is_none());

        assert!(find_bad_pair_reason_versioned(
            "create", "6.0.4", "create-steam-n-rails", "1.6.4", "1.20.1", "neoforge", &rules
        ).is_none());
    }

    #[test]
    fn test_delta_debug_bisect_single_and_pair() {
        let res_single = delta_debug_bisect_indices(10, 10, |subset| !subset.contains(&5));
        assert_eq!(res_single, vec![5]);

        let res_pair = delta_debug_bisect_indices(10, 12, |subset| {
            !(subset.contains(&2) && subset.contains(&7))
        });
        assert_eq!(res_pair, vec![2, 7]);
    }

    #[test]
    fn test_version_family_guard() {
        assert!(is_major_version_family_mismatch("6.0.4", "[0.5.1,0.6)", false));
        assert!(!is_major_version_family_mismatch("6.0.4", "[6.0.0,7.0.0)", false));
    }
}
