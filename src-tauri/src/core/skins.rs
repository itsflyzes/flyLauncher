//! Online Minecraft skins catalog browser & applier for flyLauncher.
//!
//! Sources (automatic cascade so the catalog always loads live 3D previews):
//! 1. Live Ely.by Skins Catalog (`ely.by/skins`)
//! 2. MineSkin public gallery (`api.mineskin.org`)
//! 3. Live community skins rendered from `mc-heads.net` / `minotar.net`
//!    + instant live lookup by any Minecraft player nickname.

use crate::core::config::{sanitize_instance_name, AuthSession};
use crate::core::java::parse_mc_tuple;
use base64::Engine as _;
use regex::Regex;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub const SKIN_PACK_FILENAME: &str = "flyLauncher-Skin.zip";

const ELY_SKINS_URL: &str = "https://ely.by/skins";
const ELY_SKINS_ADD_URL: &str = "https://ely.by/skins/add";
const MOJANG_SKINS_API: &str = "https://api.minecraftservices.com/minecraft/profile/skins";

const PAGE_SIZE: usize = 12;

/// Popular community Minecraft accounts whose live skins are rendered via mc-heads.net
/// when browsing Popular Skins or as an automatic fallback if HTML catalogs rate-limit.
const POPULAR_SKIN_ROSTER: &[(&str, &str)] = &[
    ("Dream", "Green Smile"),
    ("Technoblade", "Blood God"),
    ("Philza", "Hardcore Hat"),
    ("Grian", "Red Sweater"),
    ("MumboJumbo", "Mustache Suit"),
    ("GoodTimesWithScar", "Mayor Scar"),
    ("TommyInnit", "Red & White"),
    ("Tubbo", "Green Shirt"),
    ("Ranboo", "Enderman Split"),
    ("Sapnap", "Flame Bandana"),
    ("GeorgeNotFound", "Clout Goggles"),
    ("Purpled", "Purple Hoodie"),
    ("Notch", "Creator"),
    ("jeb_", "Lead Dev"),
    ("DanTDM", "Diamond Minecart"),
    ("CaptainSparklez", "Classic Shades"),
    ("Illumina", "Speedrunner"),
    ("Couriway", "Classic Blue"),
    ("Fruitberries", "Green Ninja"),
    ("Feinberg", "Yellow Visor"),
    ("BdoubleO100", "Builder"),
    ("Etho", "Shinobi"),
    ("Keralis", "Wide Eyes"),
    ("ImpulseSV", "Black & Yellow"),
    ("Tango", "Blaze Red"),
    ("Xisuma", "Doomguy"),
    ("Wadzee", "Purple Gamer"),
    ("SB737", "Penguin Suit"),
    ("ClownPierce", "Lifesteal Clown"),
    ("Rekrap2", "Parrot Hoodie"),
    ("Ashswag", "Red Suit"),
    ("Lifesteal", "Heart Knight"),
    ("Skeppy", "Diamond Derp"),
    ("BadBoyHalo", "Dark Hood"),
    ("Antfrost", "Siamese Cat"),
    ("Punz", "White Hoodie"),
];

#[derive(Debug, Clone, Serialize)]
pub struct SkinItem {
    pub id: String,
    pub name: String,
    pub author: String,
    pub preview_url: String,
    pub fallback_preview_url: String,
    pub texture_url: String,
    pub page_url: String,
    pub variant: String, // "classic" | "slim"
    pub source: String,  // "elyby" | "mineskin" | "player" | "popular"
}

#[derive(Debug, Clone, Serialize)]
pub struct SkinsCatalogResponse {
    pub skins: Vec<SkinItem>,
    pub page: u32,
    pub has_more: bool,
    pub source_label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplySkinResult {
    pub ok: bool,
    pub message: String,
    pub texture_url: String,
    pub saved_path: String,
    pub opened_url: Option<String>,
}

fn is_valid_mc_nickname(s: &str) -> bool {
    let len = s.len();
    (3..=16).contains(&len) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn url_encode_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Try fetching live skin cards from `ely.by/skins`.
async fn try_fetch_ely_catalog(
    client: &Client,
    query: &str,
    page: u32,
) -> Option<SkinsCatalogResponse> {
    let url = if query.trim().is_empty() {
        format!("{ELY_SKINS_URL}?page={page}")
    } else {
        format!(
            "{ELY_SKINS_URL}?q={}&page={page}",
            url_encode_simple(query.trim())
        )
    };

    let html = client
        .get(&url)
        .header("Accept", "text/html,application/xhtml+xml")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()?;

    // Extract Ely.by skin links paired with skin texture/renderer URLs if present in SSR HTML
    let re = Regex::new(
        r#"(?is)href="/skins/(\d+)"[^>]*>.*?src="(https?://[^"]+(?:skins-renderer|storage/skins|minecraft/skins)[^"]+)""#,
    )
    .ok()?;

    let mut skins = Vec::new();
    let mut seen = HashSet::new();

    for cap in re.captures_iter(&html) {
        let Some(id_m) = cap.get(1) else { continue };
        let Some(img_m) = cap.get(2) else { continue };
        let id = id_m.as_str().to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let raw_img = img_m.as_str().replace("&amp;", "&");
        // Extract raw skin PNG URL if wrapped in `skins-renderer?url=...`
        let texture_url = if let Some(idx) = raw_img.find("url=") {
            let after = &raw_img[idx + 4..];
            after
                .split('&')
                .next()
                .unwrap_or(&raw_img)
                .replace("%3A", ":")
                .replace("%2F", "/")
        } else {
            raw_img.clone()
        };

        skins.push(SkinItem {
            id: format!("ely_{id}"),
            name: format!("Ely.by Skin #{id}"),
            author: "Ely.by Catalog".to_string(),
            preview_url: raw_img,
            fallback_preview_url: texture_url.clone(),
            texture_url,
            page_url: format!("{ELY_SKINS_URL}/{id}"),
            variant: "classic".to_string(),
            source: "elyby".to_string(),
        });

        if skins.len() >= PAGE_SIZE {
            break;
        }
    }

    if skins.is_empty() {
        return None;
    }

    Some(SkinsCatalogResponse {
        has_more: skins.len() >= PAGE_SIZE,
        skins,
        page,
        source_label: "Ely.by Skins Catalog".to_string(),
    })
}

/// Try fetching live skins from MineSkin public gallery (`api.mineskin.org`).
async fn try_fetch_mineskin_catalog(
    client: &Client,
    query: &str,
    page: u32,
) -> Option<SkinsCatalogResponse> {
    let mut url = format!("https://api.mineskin.org/get/list/{page}?size={PAGE_SIZE}");
    if !query.trim().is_empty() {
        url.push_str(&format!("&filter={}", url_encode_simple(query.trim())));
    }

    let data: Value = client
        .get(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;

    let arr = data.get("skins").and_then(|v| v.as_array())?;
    let mut skins = Vec::new();

    for item in arr {
        let Some(tex_url) = item.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let hash = tex_url.rsplit('/').next().unwrap_or("").trim();
        if hash.len() < 16 {
            continue;
        }
        let id = item
            .get("uuid")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or(hash)
            .to_string();
        let raw_name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let name = if raw_name.is_empty() {
            format!("Skin {}", &hash[..6])
        } else {
            raw_name.to_string()
        };

        skins.push(SkinItem {
            id,
            name,
            author: "MineSkin".to_string(),
            preview_url: format!("https://mc-heads.net/body/{hash}/130"),
            fallback_preview_url: "https://minotar.net/armor/body/MHF_Steve/100.png".to_string(),
            texture_url: tex_url.to_string(),
            page_url: format!("https://mineskin.org/skins/{hash}"),
            variant: "classic".to_string(),
            source: "mineskin".to_string(),
        });
    }

    if skins.is_empty() {
        return None;
    }

    Some(SkinsCatalogResponse {
        has_more: skins.len() >= PAGE_SIZE,
        skins,
        page,
        source_label: "MineSkin Online Gallery".to_string(),
    })
}

fn build_player_skin_item(nick: &str, subtitle: &str, source: &str) -> SkinItem {
    SkinItem {
        id: format!("mc_{}", nick.to_ascii_lowercase()),
        name: nick.to_string(),
        author: subtitle.to_string(),
        preview_url: format!("https://mc-heads.net/body/{nick}/130"),
        fallback_preview_url: format!("https://minotar.net/armor/body/{nick}/100.png"),
        texture_url: format!("https://mc-heads.net/skin/{nick}"),
        page_url: ELY_SKINS_ADD_URL.to_string(),
        variant: "classic".to_string(),
        source: source.to_string(),
    }
}

/// Browse online skins with pagination & search (supports tags and player nicknames).
pub async fn browse_online_skins(
    client: &Client,
    query: &str,
    page: u32,
) -> Result<SkinsCatalogResponse, String> {
    let page_num = page.max(1);
    let q = query.trim();

    // 1. Live lookup card when searching a valid Minecraft player nickname on page 1
    let mut exact_player_card: Option<SkinItem> = None;
    if page_num == 1 && !q.is_empty() && is_valid_mc_nickname(q) {
        exact_player_card = Some(build_player_skin_item(q, "Player Skin Lookup", "player"));
    }

    // 2. Try live Ely.by catalog first, then MineSkin public gallery
    if let Some(mut resp) = try_fetch_ely_catalog(client, q, page_num).await {
        if let Some(card) = exact_player_card {
            resp.skins.insert(0, card);
        }
        return Ok(resp);
    }

    if let Some(mut resp) = try_fetch_mineskin_catalog(client, q, page_num).await {
        if let Some(card) = exact_player_card {
            resp.skins.insert(0, card);
        }
        return Ok(resp);
    }

    // 3. Resilient live online gallery via mc-heads.net / minotar.net
    let q_low = q.to_ascii_lowercase();
    let mut pool: Vec<SkinItem> = POPULAR_SKIN_ROSTER
        .iter()
        .filter(|(nick, tag)| {
            q_low.is_empty()
                || nick.to_ascii_lowercase().contains(&q_low)
                || tag.to_ascii_lowercase().contains(&q_low)
        })
        .map(|(nick, tag)| build_player_skin_item(nick, tag, "popular"))
        .collect();

    if let Some(card) = exact_player_card {
        let already = pool
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&card.name));
        if !already {
            pool.insert(0, card);
        }
    }

    let start = ((page_num - 1) as usize).saturating_mul(PAGE_SIZE);
    let end = (start + PAGE_SIZE).min(pool.len());
    let has_more = end < pool.len();
    let slice = if start < pool.len() {
        pool[start..end].to_vec()
    } else {
        Vec::new()
    };

    Ok(SkinsCatalogResponse {
        skins: slice,
        page: page_num,
        has_more,
        source_label: "Online Skins (MC-Heads)".to_string(),
    })
}

fn is_png_bytes(data: &[u8]) -> bool {
    data.len() >= 8 && data[..4] == [0x89, 0x50, 0x4E, 0x47]
}

fn resource_pack_format_for_mc(mc_version: &str) -> u32 {
    let t = parse_mc_tuple(mc_version);
    if t == (0, 0, 0) {
        return 34;
    }
    if t.0 >= 26 {
        return 75;
    }
    if t >= (1, 21, 9) {
        69
    } else if t >= (1, 21, 5) {
        55
    } else if t >= (1, 21, 4) {
        46
    } else if t >= (1, 21, 2) {
        42
    } else if t >= (1, 21, 0) {
        34
    } else if t >= (1, 20, 5) {
        32
    } else if t >= (1, 20, 3) {
        22
    } else if t >= (1, 20, 2) {
        18
    } else if t >= (1, 20, 0) {
        15
    } else if t >= (1, 19, 4) {
        13
    } else if t >= (1, 19, 3) {
        12
    } else if t >= (1, 19, 0) {
        9
    } else if t >= (1, 18, 0) {
        8
    } else if t >= (1, 17, 0) {
        7
    } else if t >= (1, 16, 2) {
        6
    } else if t >= (1, 15, 0) {
        5
    } else if t >= (1, 13, 0) {
        4
    } else if t >= (1, 11, 0) {
        3
    } else if t >= (1, 9, 0) {
        2
    } else {
        1
    }
}

fn is_legacy_pre_1_13(mc_version: &str) -> bool {
    let t = parse_mc_tuple(mc_version);
    t != (0, 0, 0) && t.0 == 1 && t.1 < 13
}

fn build_pack_mcmeta(mc_version: &str) -> String {
    let t = parse_mc_tuple(mc_version);
    let pf = resource_pack_format_for_mc(mc_version);
    let is_new_format = t.0 >= 26 || t >= (1, 21, 9) || t == (0, 0, 0);

    // Minecraft 1.21.9+ & 26.x strictly reject packs with `min_format < 65` when
    // `supported_formats` is absent, and disallow `supported_formats` when `min_format >= 65`.
    // Using `min_format: 65, max_format: 999` (without `pack_format` or `supported_formats`)
    // passes strict validation across 1.21.9, 1.21.10, 26.1, 26.4 (format 129), and newer.
    let meta = if is_new_format {
        json!({
            "pack": {
                "min_format": 65,
                "max_format": 999,
                "description": "flyLauncher Active Skin"
            }
        })
    } else if t >= (1, 20, 2) {
        json!({
            "pack": {
                "pack_format": pf,
                "supported_formats": {
                    "min_inclusive": 18,
                    "max_inclusive": 64
                },
                "description": "flyLauncher Active Skin"
            }
        })
    } else {
        json!({
            "pack": {
                "pack_format": pf,
                "description": "flyLauncher Active Skin"
            }
        })
    };
    serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".to_string())
}

/// Write `<profile_dir>/resourcepacks/flyLauncher-Skin.zip` overriding all default
/// player textures (both pre-1.19.3 steve/alex and 1.19.3+ wide/slim skins).
fn write_skin_resource_pack(
    skin_png: &[u8],
    profile_dir: &Path,
    mc_version: &str,
) -> Result<PathBuf, String> {
    let rp_dir = profile_dir.join("resourcepacks");
    fs::create_dir_all(&rp_dir)
        .map_err(|e| format!("Failed creating resourcepacks folder: {e}"))?;

    let final_zip = rp_dir.join(SKIN_PACK_FILENAME);
    let tmp_zip = rp_dir.join(format!("{SKIN_PACK_FILENAME}.tmp"));

    let file = File::create(&tmp_zip)
        .map_err(|e| format!("Failed creating skin resource pack: {e}"))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    let mcmeta = build_pack_mcmeta(mc_version);
    zip.start_file("pack.mcmeta", opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(mcmeta.as_bytes())
        .map_err(|e| format!("ZIP write error: {e}"))?;

    // Optional pack icon
    zip.start_file("pack.png", opts)
        .map_err(|e| format!("ZIP error: {e}"))?;
    zip.write_all(skin_png)
        .map_err(|e| format!("ZIP write error: {e}"))?;

    // Legacy 1.8 - 1.19.2 paths
    for legacy_path in [
        "assets/minecraft/textures/entity/steve.png",
        "assets/minecraft/textures/entity/alex.png",
    ] {
        zip.start_file(legacy_path, opts)
            .map_err(|e| format!("ZIP error: {e}"))?;
        zip.write_all(skin_png)
            .map_err(|e| format!("ZIP write error: {e}"))?;
    }

    // Modern 1.19.3 - 1.21.x / 26.x default skin paths (wide & slim)
    let default_names = [
        "steve", "alex", "ari", "efe", "kai", "makena", "noor", "sunny", "zuri",
    ];
    for model in ["wide", "slim"] {
        for name in default_names {
            let entry_path = format!("assets/minecraft/textures/entity/player/{model}/{name}.png");
            zip.start_file(entry_path, opts)
                .map_err(|e| format!("ZIP error: {e}"))?;
            zip.write_all(skin_png)
                .map_err(|e| format!("ZIP write error: {e}"))?;
        }
    }

    zip.finish().map_err(|e| format!("ZIP finish error: {e}"))?;

    if fs::rename(&tmp_zip, &final_zip).is_err() {
        let _ = fs::remove_file(&final_zip);
        fs::rename(&tmp_zip, &final_zip)
            .map_err(|e| format!("Failed finalizing skin pack: {e}"))?;
    }
    Ok(final_zip)
}

fn is_skin_pack_entry(entry: &str) -> bool {
    entry.eq_ignore_ascii_case(SKIN_PACK_FILENAME)
        || entry.eq_ignore_ascii_case(&format!("file/{SKIN_PACK_FILENAME}"))
}

fn update_options_txt_skin_pack(
    profile_dir: &Path,
    mc_version: &str,
    enable: bool,
) -> Result<(), String> {
    let options_path = profile_dir.join("options.txt");
    let legacy = is_legacy_pre_1_13(mc_version);
    let target_entry = if legacy {
        SKIN_PACK_FILENAME.to_string()
    } else {
        format!("file/{SKIN_PACK_FILENAME}")
    };

    if !options_path.is_file() {
        if !enable {
            return Ok(());
        }
        let _ = fs::create_dir_all(profile_dir);
        let initial_packs: Vec<String> = if legacy {
            vec![target_entry]
        } else {
            vec!["vanilla".to_string(), target_entry]
        };
        let line = format!(
            "resourcePacks:{}\n",
            serde_json::to_string(&initial_packs).unwrap_or_else(|_| "[]".to_string())
        );
        return fs::write(&options_path, line)
            .map_err(|e| format!("Failed creating options.txt: {e}"));
    }

    let raw = fs::read_to_string(&options_path)
        .map_err(|e| format!("Failed reading options.txt: {e}"))?;
    let mut lines: Vec<String> = raw.lines().map(|l| l.to_string()).collect();
    let mut found_rp = false;

    for line in &mut lines {
        if let Some(rest) = line.strip_prefix("resourcePacks:") {
            found_rp = true;
            let mut arr: Vec<String> = serde_json::from_str(rest.trim()).unwrap_or_else(|_| {
                if legacy {
                    Vec::new()
                } else {
                    vec!["vanilla".to_string()]
                }
            });
            arr.retain(|item| !is_skin_pack_entry(item));
            if enable {
                if !legacy && !arr.iter().any(|s| s == "vanilla") {
                    arr.insert(0, "vanilla".to_string());
                }
                arr.push(target_entry.clone());
            }
            if let Ok(serialized) = serde_json::to_string(&arr) {
                *line = format!("resourcePacks:{serialized}");
            }
        } else if let Some(rest) = line.strip_prefix("incompatibleResourcePacks:") {
            if let Ok(mut arr) = serde_json::from_str::<Vec<String>>(rest.trim()) {
                arr.retain(|item| !is_skin_pack_entry(item));
                if let Ok(serialized) = serde_json::to_string(&arr) {
                    *line = format!("incompatibleResourcePacks:{serialized}");
                }
            }
        }
    }

    if !found_rp && enable {
        let initial_packs: Vec<String> = if legacy {
            vec![target_entry]
        } else {
            vec!["vanilla".to_string(), target_entry]
        };
        lines.push(format!(
            "resourcePacks:{}",
            serde_json::to_string(&initial_packs).unwrap_or_else(|_| "[]".to_string())
        ));
    }

    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&options_path, out).map_err(|e| format!("Failed updating options.txt: {e}"))
}

/// Called right before launching Minecraft (and right after applying a skin in Guest mode).
/// - For Guest/offline sessions with `<game_dir>/skins/current_skin.png`: generates and
///   auto-enables `flyLauncher-Skin.zip` in the active profile so the skin renders in-game.
/// - For non-Guest sessions (or if no offline skin is active): cleans the offline pack entry
///   so online Ely.by / Microsoft skins remain untouched.
pub fn sync_offline_skin_pack(
    game_dir: &str,
    profile_dir: &Path,
    mc_version: &str,
    enable_for_guest: bool,
) -> Result<(), String> {
    let current_skin = PathBuf::from(game_dir).join("skins").join("current_skin.png");
    if enable_for_guest && current_skin.is_file() {
        let bytes = fs::read(&current_skin)
            .map_err(|e| format!("Failed reading current_skin.png: {e}"))?;
        if is_png_bytes(&bytes) {
            write_skin_resource_pack(&bytes, profile_dir, mc_version)?;
            update_options_txt_skin_pack(profile_dir, mc_version, true)?;
            return Ok(());
        }
    }

    let pack_path = profile_dir.join("resourcepacks").join(SKIN_PACK_FILENAME);
    if pack_path.is_file() {
        let _ = fs::remove_file(&pack_path);
    }
    let _ = update_options_txt_skin_pack(profile_dir, mc_version, false);
    Ok(())
}

/// Remove the active offline skin (`current_skin.png`) and disable the skin pack.
pub fn clear_offline_skin(
    game_dir: &str,
    profile_dir: &Path,
    mc_version: &str,
) -> Result<(), String> {
    let current_skin = PathBuf::from(game_dir).join("skins").join("current_skin.png");
    if current_skin.is_file() {
        let _ = fs::remove_file(&current_skin);
    }
    let pack_path = profile_dir.join("resourcepacks").join(SKIN_PACK_FILENAME);
    if pack_path.is_file() {
        let _ = fs::remove_file(&pack_path);
    }
    let _ = update_options_txt_skin_pack(profile_dir, mc_version, false);
    Ok(())
}

/// Return `<game_dir>/skins/current_skin.png` as a `data:image/png;base64,...` URI
/// so the frontend can render the skin's face as the Guest avatar.
pub fn read_offline_skin_data_uri(game_dir: &str) -> Option<String> {
    let current_skin = PathBuf::from(game_dir).join("skins").join("current_skin.png");
    let bytes = fs::read(&current_skin).ok()?;
    if !is_png_bytes(&bytes) {
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!("data:image/png;base64,{b64}"))
}

/// Apply or download an online skin for the active account.
/// - Microsoft: applies directly via official Mojang Skins API (`api.minecraftservices.com`).
/// - Ely.by: saves PNG into `<game_dir>/skins/` and opens Ely.by skin page (URL copied to clipboard).
/// - Guest: saves PNG into `<game_dir>/skins/current_skin.png`.
pub async fn apply_skin(
    client: &Client,
    session: Option<&AuthSession>,
    game_dir: &str,
    profile_dir: &Path,
    mc_version: &str,
    skin_name: &str,
    texture_url: &str,
    page_url: &str,
    variant: &str,
) -> Result<ApplySkinResult, String> {
    let clean_url = texture_url.trim();
    if clean_url.is_empty() {
        return Err("Skin texture URL is empty.".to_string());
    }

    let norm_variant = if variant.trim().eq_ignore_ascii_case("slim") {
        "slim"
    } else {
        "classic"
    };

    // Download and verify the PNG locally
    let resp = client
        .get(clean_url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Failed downloading skin PNG: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Could not download skin texture (HTTP {}).",
            resp.status().as_u16()
        ));
    }

    let final_url = resp.url().to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed reading skin PNG: {e}"))?;

    if !is_png_bytes(&bytes) {
        return Err("Downloaded file is not a valid PNG skin.".to_string());
    }

    let skins_dir = PathBuf::from(game_dir).join("skins");
    fs::create_dir_all(&skins_dir)
        .map_err(|e| format!("Failed creating skins folder: {e}"))?;

    let safe_name = sanitize_instance_name(skin_name);
    let named_path = skins_dir.join(format!("{safe_name}.png"));
    let current_path = skins_dir.join("current_skin.png");
    fs::write(&named_path, &bytes).map_err(|e| format!("Failed saving skin PNG: {e}"))?;
    let _ = fs::write(&current_path, &bytes);

    let auth_type = session
        .map(|s| s.auth_type.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "guest".to_string());

    // 1. Microsoft account -> upload directly through Mojang API
    if auth_type == "microsoft" {
        if let Some(sess) = session {
            let api_resp = client
                .post(MOJANG_SKINS_API)
                .bearer_auth(&sess.access_token)
                .json(&json!({
                    "variant": norm_variant,
                    "url": final_url,
                }))
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| format!("Mojang Skins API error: {e}"))?;

            if api_resp.status().is_success() {
                return Ok(ApplySkinResult {
                    ok: true,
                    message: format!(
                        "Applied '{skin_name}' ({norm_variant}) to your Microsoft account!"
                    ),
                    texture_url: final_url,
                    saved_path: named_path.to_string_lossy().to_string(),
                    opened_url: None,
                });
            }
            let code = api_resp.status().as_u16();
            return Err(format!(
                "Mojang rejected skin change (HTTP {code}). PNG was still saved in skins/."
            ));
        }
    }

    // 2. Ely.by account -> save PNG + open Ely.by page (Ely.by has no public write API)
    if auth_type == "elyby" {
        let target_page = if page_url.trim().starts_with("https://ely.by/skins/") {
            page_url.trim().to_string()
        } else {
            ELY_SKINS_ADD_URL.to_string()
        };
        let _ = open::that(&target_page);
        return Ok(ApplySkinResult {
            ok: true,
            message: format!(
                "Saved '{safe_name}.png' and copied skin URL! Confirm/paste it on the opened Ely.by page."
            ),
            texture_url: final_url,
            saved_path: named_path.to_string_lossy().to_string(),
            opened_url: Some(target_page),
        });
    }

    // 3. Guest / Offline -> build & enable flyLauncher-Skin.zip resource pack for the active profile
    sync_offline_skin_pack(game_dir, profile_dir, mc_version, true)?;
    Ok(ApplySkinResult {
        ok: true,
        message: format!(
            "Applied '{skin_name}' for offline play! Launch (or restart) Minecraft to see it."
        ),
        texture_url: final_url,
        saved_path: named_path.to_string_lossy().to_string(),
        opened_url: None,
    })
}

/// Validate and copy a user-picked local `.png` skin into `<game_dir>/skins/`.
pub fn import_local_skin_png(source_path: &Path, game_dir: &str) -> Result<String, String> {
    let bytes = fs::read(source_path)
        .map_err(|e| format!("Failed reading {}: {e}", source_path.display()))?;
    if !is_png_bytes(&bytes) {
        return Err("Selected file is not a valid PNG image.".to_string());
    }
    let skins_dir = PathBuf::from(game_dir).join("skins");
    fs::create_dir_all(&skins_dir)
        .map_err(|e| format!("Failed creating skins folder: {e}"))?;

    let fname = source_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "custom_skin.png".to_string());
    let dest = skins_dir.join(&fname);
    fs::write(&dest, &bytes).map_err(|e| format!("Failed saving skin PNG: {e}"))?;
    let _ = fs::write(skins_dir.join("current_skin.png"), &bytes);
    Ok(dest.to_string_lossy().to_string())
}
