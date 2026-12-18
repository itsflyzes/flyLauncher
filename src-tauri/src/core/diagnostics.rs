//! Crash log analyzer, crash-report finder, and mod-folder utilities
//! for flyLauncher (Stage 2).

use regex::Regex;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Serialize)]
pub struct CrashAnalysis {
    pub category: String,
    pub summary: String,
    pub suggestions: Vec<String>,
    pub details: Vec<String>,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub crash_report_path: Option<String>,
}

/// Search `<profile_dir>/crash-reports` and `<game_dir>/crash-reports` for the
/// newest crash report file modified within `max_age_secs` (if specified).
pub fn find_newest_crash_report(
    profile_dir: &Path,
    game_dir: &Path,
    max_age_secs: Option<u64>,
) -> Option<PathBuf> {
    let mut dirs = vec![profile_dir.join("crash-reports")];
    let game_cr = game_dir.join("crash-reports");
    if game_cr != dirs[0] {
        dirs.push(game_cr);
    }

    let now = SystemTime::now();
    let mut newest: Option<(SystemTime, PathBuf)> = None;

    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            if let Some(limit) = max_age_secs {
                if let Ok(age) = now.duration_since(mtime) {
                    if age > Duration::from_secs(limit) {
                        continue;
                    }
                }
            }
            match &newest {
                Some((best_t, _)) if mtime <= *best_t => {}
                _ => newest = Some((mtime, path)),
            }
        }
    }

    newest.map(|(_, p)| p)
}

fn extract_relevant_lines(combined: &str) -> Vec<String> {
    let mut picked: Vec<String> = Vec::new();
    let keywords = [
        "Caused by:",
        "Exception",
        "Error:",
        "ERROR",
        "FATAL",
        "ModResolutionException",
        "Incompatible mod",
        "Missing or unsupported",
        "MixinApplyError",
        "OutOfMemoryError",
        "UnsupportedClassVersionError",
        "GLFW error",
        "Pixel format not accelerated",
        "Could not find or load main class",
        "ClassNotFoundException",
        "NoClassDefFoundError",
    ];

    for raw in combined.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("at ") || line.starts_with("Command:") {
            continue;
        }
        if keywords.iter().any(|k| line.contains(k)) {
            let clean: String = line.chars().take(240).collect();
            if !picked.contains(&clean) {
                picked.push(clean);
            }
        }
    }

    if picked.len() > 14 {
        picked = picked.split_off(picked.len() - 14);
    }

    if picked.is_empty() {
        let tail: Vec<String> = combined
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with("Command:"))
            .rev()
            .take(10)
            .map(|l| l.chars().take(240).collect())
            .collect();
        picked = tail.into_iter().rev().collect();
    }

    picked
}

/// Inspect captured stdout/stderr and optional crash report to classify why
/// Minecraft exited abnormally or closed within seconds of launch.
pub fn analyze_launch_log(
    log_text: &str,
    crash_report_text: &str,
    exit_code: Option<i32>,
    expected_java: u32,
    mc_version: &str,
    loader: &str,
    log_path: &Path,
    crash_report_path: Option<&Path>,
) -> CrashAnalysis {
    let combined = if crash_report_text.trim().is_empty() {
        log_text.to_string()
    } else {
        format!("{log_text}\n\n{crash_report_text}")
    };
    let low = combined.to_ascii_lowercase();
    let details = extract_relevant_lines(&combined);
    let log_str = log_path.to_string_lossy().to_string();
    let cr_str = crash_report_path.map(|p| p.to_string_lossy().to_string());

    // 1. Java version mismatch
    if low.contains("unsupportedclassversionerror")
        || low.contains("compiled by a more recent version of the java runtime")
        || low.contains("unrecognized option: --add-exports")
        || low.contains("unrecognized vm option")
    {
        return CrashAnalysis {
            category: "Java Version Mismatch".to_string(),
            summary: format!(
                "Minecraft {mc_version} ({loader}) requires Java {expected_java}, but an incompatible Java runtime was used."
            ),
            suggestions: vec![
                "Open Settings -> Java Path and switch back to Auto.".to_string(),
                "Click Repair on the Play tab to automatically download the matching Java runtime.".to_string(),
            ],
            details,
            exit_code,
            log_path: log_str,
            crash_report_path: cr_str,
        };
    }

    // 2. Out of Memory
    if low.contains("outofmemoryerror")
        || low.contains("java heap space")
        || low.contains("could not reserve enough space")
        || low.contains("there is insufficient memory for the java runtime")
    {
        return CrashAnalysis {
            category: "Out of Memory (RAM)".to_string(),
            summary: "Minecraft ran out of allocated memory or Windows could not reserve the configured RAM.".to_string(),
            suggestions: vec![
                "Open Settings and adjust Allocated RAM (2048-4096 MB for Vanilla, 4096-6144 MB for modded profiles).".to_string(),
                "Close heavy background apps (browsers/Discord streams) before launching.".to_string(),
            ],
            details,
            exit_code,
            log_path: log_str,
            crash_report_path: cr_str,
        };
    }

    // 3. Mod conflict / missing dependency
    let mod_re = Regex::new(
        r"(?i)(modresolutionexception|incompatible mod|missing or unsupported mandatory|mixinapplyerror|fml\.loading\.earlyloadingexception|modloadingexception|requires version|could not find required mod)",
    )
    .ok();
    if mod_re.as_ref().is_some_and(|r| r.is_match(&combined)) {
        return CrashAnalysis {
            category: "Mod Compatibility Error".to_string(),
            summary: format!(
                "One or more mods in your {mc_version} ({loader}) profile failed to load or are missing a dependency."
            ),
            suggestions: vec![
                "Check the relevant log lines below to see which mod or library is missing or incompatible.".to_string(),
                "Use 'Launch without mods' or 'Disable all mods' to verify the base profile starts cleanly.".to_string(),
            ],
            details,
            exit_code,
            log_path: log_str,
            crash_report_path: cr_str,
        };
    }

    // 4. GPU / OpenGL / Driver crash
    if low.contains("glfw error")
        || low.contains("pixel format not accelerated")
        || low.contains("nvoglv64.dll")
        || low.contains("atio6axx.dll")
        || low.contains("ig7icd64.dll")
        || low.contains("ig9icd64.dll")
        || low.contains("failed to create window")
    {
        return CrashAnalysis {
            category: "Graphics / OpenGL Error".to_string(),
            summary: "Minecraft could not initialize OpenGL or the graphics driver crashed.".to_string(),
            suggestions: vec![
                "Update your GPU drivers (NVIDIA / AMD / Intel).".to_string(),
                "On laptops with dual GPUs, make sure Java uses the dedicated GPU in Windows Graphics Settings.".to_string(),
            ],
            details,
            exit_code,
            log_path: log_str,
            crash_report_path: cr_str,
        };
    }

    // 5. Missing / corrupted loader or game files
    if low.contains("could not find or load main class")
        || low.contains("classnotfoundexception")
        || low.contains("noclassdeffounderror")
        || low.contains("invalid or corrupt jarfile")
        || low.contains("zipexception")
    {
        return CrashAnalysis {
            category: "Missing or Corrupted Files".to_string(),
            summary: format!(
                "Some libraries or {loader} loader files for Minecraft {mc_version} are missing or damaged."
            ),
            suggestions: vec![
                "Click Repair on the Play tab to re-verify all libraries and re-run loader installation.".to_string(),
                "Make sure your antivirus is not quarantining files inside .mylauncher.".to_string(),
            ],
            details,
            exit_code,
            log_path: log_str,
            crash_report_path: cr_str,
        };
    }

    // 6. Generic fallback
    let summary = match exit_code {
        Some(code) => format!(
            "Minecraft {mc_version} ({loader}) closed unexpectedly with exit code {code}."
        ),
        None => format!("Minecraft {mc_version} ({loader}) closed unexpectedly."),
    };

    CrashAnalysis {
        category: "Minecraft Launch Error".to_string(),
        summary,
        suggestions: vec![
            "Open the full log or crash report below for detailed stack traces.".to_string(),
            "If this is a modded profile, try 'Launch without mods' or click 'Repair'.".to_string(),
        ],
        details,
        exit_code,
        log_path: log_str,
        crash_report_path: cr_str,
    }
}

/// Rename every `.jar` file in `mods_dir` to `.jar.disabled`. Returns how many
/// files were disabled.
pub fn disable_all_mods(mods_dir: &Path) -> Result<usize, String> {
    if !mods_dir.is_dir() {
        return Ok(0);
    }
    let mut count = 0usize;
    let entries =
        fs::read_dir(mods_dir).map_err(|e| format!("Could not read mods folder: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_jar = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"));
        if !is_jar {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let mut target = path.with_file_name(format!("{fname}.disabled"));
        if target.exists() {
            let mut idx = 1u32;
            while target.exists() {
                target = path.with_file_name(format!("{fname}.disabled.{idx}"));
                idx += 1;
            }
        }
        fs::rename(&path, &target)
            .map_err(|e| format!("Failed disabling {}: {e}", path.display()))?;
        count += 1;
    }
    Ok(count)
}

/// Restore `mods._bak_nomods` if a previous "Launch without mods" session ended abruptly.
pub fn recover_temp_mods_backup(profile_dir: &Path) {
    let mods_dir = profile_dir.join("mods");
    let backup_dir = profile_dir.join("mods._bak_nomods");
    if backup_dir.is_dir() && !mods_dir.exists() {
        let _ = fs::rename(&backup_dir, &mods_dir);
    }
}
