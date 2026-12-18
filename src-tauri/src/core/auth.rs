//! Multi-account authentication for flyLauncher:
//! - Ely.by (Yggdrasil authenticate / validate / refresh / invalidate)
//! - Microsoft OAuth2 Device Code (Xbox Live -> XSTS -> Minecraft Services)
//! - Guest (offline UUIDv3)
//! - Avatar fetcher returning a base64 data URI for the Tauri WebView.

use crate::core::config::{
    clear_session, load_session, save_session, AuthSession, USER_AGENT,
};
use base64::Engine;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use uuid::Uuid;

const ELY_AUTH_BASE: &str = "https://authserver.ely.by/auth";
const MS_DEVICE_CODE_URL: &str =
    "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const MS_TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const XBL_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTH_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MC_LOGIN_XBOX_URL: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const MS_SCOPE: &str = "XboxLive.signin offline_access";

#[derive(Debug, Clone, Serialize)]
pub struct SessionResponse {
    pub session: AuthSession,
    pub badge: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MsDeviceCodePayload {
    pub user_code: String,
    pub verification_uri: String,
}

pub fn build_http_client() -> Client {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| Client::new())
}

// ----------------------------------------------------------------------
// Guest (Offline) Authentication
// ----------------------------------------------------------------------

pub fn generate_offline_uuid(username: &str) -> String {
    Uuid::new_v3(
        &Uuid::NAMESPACE_DNS,
        format!("OfflinePlayer:{username}").as_bytes(),
    )
    .simple()
    .to_string()
}

pub fn authenticate_guest(username: &str) -> Result<SessionResponse, String> {
    let clean = username.trim();
    if clean.is_empty() {
        return Err("Please enter a nickname to continue as Guest.".to_string());
    }
    let re = Regex::new(r"^[A-Za-z0-9_]{3,16}$").expect("valid regex");
    if !re.is_match(clean) {
        return Err(
            "Nickname must be 3-16 characters (English letters, numbers, and _ only).".to_string(),
        );
    }

    let session = AuthSession {
        access_token: "0".to_string(),
        client_token: Uuid::new_v4().simple().to_string(),
        username: clean.to_string(),
        uuid: generate_offline_uuid(clean),
        auth_type: "guest".to_string(),
        client_id: String::new(),
        xuid: String::new(),
        refresh_token: String::new(),
    };
    save_session(&session)?;

    Ok(SessionResponse {
        badge: "Guest".to_string(),
        note: None,
        session,
    })
}

// ----------------------------------------------------------------------
// Ely.by Authentication
// ----------------------------------------------------------------------

#[derive(Deserialize)]
struct ElyAuthResp {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "clientToken")]
    client_token: String,
    #[serde(rename = "selectedProfile")]
    selected_profile: ElyProfile,
}

#[derive(Deserialize)]
struct ElyProfile {
    id: String,
    name: String,
}

pub async fn authenticate_ely(
    client: &Client,
    username: &str,
    password: &str,
) -> Result<SessionResponse, String> {
    let user = username.trim();
    if user.is_empty() || password.is_empty() {
        return Err("Please enter both your login/email and password.".to_string());
    }

    let client_token = Uuid::new_v4().simple().to_string();
    let payload = json!({
        "username": user,
        "password": password,
        "clientToken": client_token,
        "requestUser": true
    });

    let resp = client
        .post(format!("{ELY_AUTH_BASE}/authenticate"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Network error connecting to Ely.by: {e}"))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
        let err_msg = parsed
            .get("errorMessage")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if err_msg.to_ascii_lowercase().contains("two factor")
            || err_msg.to_ascii_lowercase().contains("totp")
        {
            return Err(
                "2FA is enabled on this account. Enter password as: your_password:123456"
                    .to_string(),
            );
        }
        if !err_msg.is_empty() {
            return Err(err_msg.to_string());
        }
        return Err(format!("Ely.by login failed (HTTP {}).", status.as_u16()));
    }

    let data: ElyAuthResp = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid response from Ely.by: {e}"))?;

    let session = AuthSession {
        access_token: data.access_token,
        client_token: data.client_token,
        username: data.selected_profile.name,
        uuid: data.selected_profile.id.replace('-', ""),
        auth_type: "elyby".to_string(),
        client_id: String::new(),
        xuid: String::new(),
        refresh_token: String::new(),
    };
    save_session(&session)?;

    Ok(SessionResponse {
        badge: "Ely.by".to_string(),
        note: None,
        session,
    })
}

async fn restore_ely_session(
    client: &Client,
    saved: AuthSession,
) -> Option<SessionResponse> {
    let validate_payload = json!({
        "accessToken": saved.access_token,
        "clientToken": saved.client_token,
    });

    match client
        .post(format!("{ELY_AUTH_BASE}/validate"))
        .json(&validate_payload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            return Some(SessionResponse {
                badge: "Ely.by".to_string(),
                note: None,
                session: saved,
            });
        }
        Ok(_) => {
            // Try refresh
            if let Ok(r) = client
                .post(format!("{ELY_AUTH_BASE}/refresh"))
                .json(&validate_payload)
                .send()
                .await
            {
                if r.status().is_success() {
                    if let Ok(data) = r.json::<ElyAuthResp>().await {
                        let refreshed = AuthSession {
                            access_token: data.access_token,
                            client_token: data.client_token,
                            username: data.selected_profile.name,
                            uuid: data.selected_profile.id.replace('-', ""),
                            auth_type: "elyby".to_string(),
                            client_id: String::new(),
                            xuid: String::new(),
                            refresh_token: String::new(),
                        };
                        let _ = save_session(&refreshed);
                        return Some(SessionResponse {
                            badge: "Ely.by".to_string(),
                            note: None,
                            session: refreshed,
                        });
                    }
                }
            }
            None
        }
        Err(_) => {
            // Offline fallback with saved valid session
            Some(SessionResponse {
                badge: "Ely.by (offline)".to_string(),
                note: Some("Offline mode".to_string()),
                session: saved,
            })
        }
    }
}

// ----------------------------------------------------------------------
// Microsoft OAuth2 Device Code Flow
// ----------------------------------------------------------------------

fn xsts_error_message(xerr: u64) -> Option<&'static str> {
    match xerr {
        2148916233 => Some("This Microsoft account has no Xbox profile. Sign in at xbox.com once to create one."),
        2148916235 => Some("Xbox Live is not available in your account's region."),
        2148916236 | 2148916237 => Some("Adult verification is required on this Microsoft account."),
        2148916238 => Some("Child accounts must be added to a Microsoft Family before playing Minecraft."),
        _ => None,
    }
}

fn extract_xuid_from_jwt(jwt: &str) -> String {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() < 2 {
        return String::new();
    }
    if let Ok(decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1]) {
        if let Ok(val) = serde_json::from_slice::<Value>(&decoded) {
            return val
                .get("xuid")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }
    }
    String::new()
}

async fn exchange_ms_token_for_mc_session(
    client: &Client,
    ms_access_token: &str,
    ms_refresh_token: &str,
    client_id: &str,
) -> Result<AuthSession, String> {
    // 1. Xbox Live (XBL)
    let xbl_resp = client
        .post(XBL_AUTH_URL)
        .json(&json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("d={ms_access_token}"),
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        }))
        .send()
        .await
        .map_err(|e| format!("Network error (Xbox Live): {e}"))?;

    let xbl_status = xbl_resp.status();
    let xbl_json: Value = xbl_resp.json().await.unwrap_or_default();
    let xbl_token = xbl_json
        .get("Token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("Xbox Live authentication failed (HTTP {}).", xbl_status.as_u16()))?;
    let userhash = xbl_json
        .pointer("/DisplayClaims/xui/0/uhs")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Xbox Live did not return a user hash (uhs).".to_string())?;

    // 2. XSTS
    let xsts_resp = client
        .post(XSTS_AUTH_URL)
        .json(&json!({
            "Properties": {
                "SandboxId": "RETAIL",
                "UserTokens": [xbl_token]
            },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .await
        .map_err(|e| format!("Network error (XSTS): {e}"))?;

    let xsts_status = xsts_resp.status();
    let xsts_json: Value = xsts_resp.json().await.unwrap_or_default();
    let xsts_token = match xsts_json.get("Token").and_then(|v| v.as_str()) {
        Some(t) if xsts_status.is_success() => t,
        _ => {
            if let Some(xerr) = xsts_json.get("XErr").and_then(|v| v.as_u64()) {
                if let Some(msg) = xsts_error_message(xerr) {
                    return Err(msg.to_string());
                }
                return Err(format!(
                    "Xbox XSTS authorization failed (HTTP {}, XErr={xerr}).",
                    xsts_status.as_u16()
                ));
            }
            return Err(format!(
                "Xbox XSTS authorization failed (HTTP {}).",
                xsts_status.as_u16()
            ));
        }
    };
    let uhs = xsts_json
        .pointer("/DisplayClaims/xui/0/uhs")
        .and_then(|v| v.as_str())
        .unwrap_or(userhash);
    let mut xuid = xsts_json
        .pointer("/DisplayClaims/xui/0/xid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // 3. Minecraft Services Login
    let mc_resp = client
        .post(MC_LOGIN_XBOX_URL)
        .json(&json!({
            "identityToken": format!("XBL3.0 x={uhs};{xsts_token}")
        }))
        .send()
        .await
        .map_err(|e| format!("Network error (Minecraft Services): {e}"))?;

    let mc_status = mc_resp.status();
    let mc_json: Value = mc_resp.json().await.unwrap_or_default();
    let mc_token = mc_json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|_| mc_status.is_success())
        .ok_or_else(|| {
            format!(
                "Minecraft Services login failed (HTTP {}).",
                mc_status.as_u16()
            )
        })?;
    if xuid.is_empty() {
        xuid = extract_xuid_from_jwt(mc_token);
    }

    // 4. Minecraft Java Profile
    let prof_resp = client
        .get(MC_PROFILE_URL)
        .bearer_auth(mc_token)
        .send()
        .await
        .map_err(|e| format!("Network error (Minecraft profile): {e}"))?;

    let prof_status = prof_resp.status();
    if prof_status.as_u16() == 404 {
        return Err("This Microsoft account does not own Minecraft: Java Edition.".to_string());
    }
    let prof_json: Value = prof_resp.json().await.unwrap_or_default();
    let prof_id = prof_json
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|_| prof_status.is_success())
        .ok_or_else(|| {
            format!(
                "Could not fetch Minecraft profile (HTTP {}).",
                prof_status.as_u16()
            )
        })?;
    let prof_name = prof_json
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Minecraft profile missing username.".to_string())?;

    let session = AuthSession {
        access_token: mc_token.to_string(),
        client_token: Uuid::new_v4().simple().to_string(),
        username: prof_name.to_string(),
        uuid: prof_id.replace('-', ""),
        auth_type: "microsoft".to_string(),
        client_id: client_id.to_string(),
        xuid,
        refresh_token: ms_refresh_token.to_string(),
    };
    save_session(&session)?;
    Ok(session)
}

pub async fn authenticate_microsoft_device_code(
    app: &AppHandle,
    client: &Client,
    client_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<SessionResponse, String> {
    let clean_id = client_id.trim();
    if clean_id.is_empty() {
        return Err("Enter an Azure App Client ID to sign in with Microsoft.".to_string());
    }

    let _ = app.emit("ms-status", "Requesting Microsoft sign-in code...");

    let dc_resp = client
        .post(MS_DEVICE_CODE_URL)
        .form(&[("client_id", clean_id), ("scope", MS_SCOPE)])
        .send()
        .await
        .map_err(|e| format!("Network error requesting Microsoft code: {e}"))?;

    let dc_status = dc_resp.status();
    let dc_json: Value = dc_resp.json().await.unwrap_or_default();
    let device_code = match dc_json.get("device_code").and_then(|v| v.as_str()) {
        Some(dc) if dc_status.is_success() => dc.to_string(),
        _ => {
            let desc = dc_json
                .get("error_description")
                .or_else(|| dc_json.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown error")
                .lines()
                .next()
                .unwrap_or("Unknown error");
            return Err(format!("Microsoft login setup failed: {desc}"));
        }
    };

    let user_code = dc_json
        .get("user_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let verification_uri = dc_json
        .get("verification_uri")
        .and_then(|v| v.as_str())
        .unwrap_or("https://www.microsoft.com/link")
        .to_string();
    let mut interval = dc_json
        .get("interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .max(2);
    let expires_in = dc_json
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(900)
        .max(60);

    let _ = app.emit(
        "ms-device-code",
        MsDeviceCodePayload {
            user_code,
            verification_uri,
        },
    );

    let deadline = Instant::now() + Duration::from_secs(expires_in);
    while Instant::now() < deadline {
        // Interruptible sleep
        let step_count = interval * 4;
        for _ in 0..step_count {
            if cancel.load(Ordering::Relaxed) {
                return Err("Microsoft sign-in cancelled.".to_string());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        let t_resp = client
            .post(MS_TOKEN_URL)
            .form(&[
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:device_code",
                ),
                ("client_id", clean_id),
                ("device_code", device_code.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("Network error polling Microsoft login: {e}"))?;

        let t_status = t_resp.status();
        let t_json: Value = t_resp.json().await.unwrap_or_default();

        if t_status.is_success() {
            if let Some(ms_access) = t_json.get("access_token").and_then(|v| v.as_str()) {
                let ms_refresh = t_json
                    .get("refresh_token")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let _ = app.emit("ms-status", "Finishing Xbox & Minecraft sign-in...");
                let session =
                    exchange_ms_token_for_mc_session(client, ms_access, ms_refresh, clean_id)
                        .await?;
                return Ok(SessionResponse {
                    badge: "Microsoft".to_string(),
                    note: None,
                    session,
                });
            }
        }

        let err_code = t_json.get("error").and_then(|v| v.as_str()).unwrap_or("");
        match err_code {
            "authorization_pending" => continue,
            "slow_down" => {
                interval += 5;
                continue;
            }
            "authorization_declined" => {
                return Err("Microsoft sign-in was declined.".to_string());
            }
            "expired_token" => {
                return Err("The Microsoft code expired. Try again.".to_string());
            }
            _ => {
                let desc = t_json
                    .get("error_description")
                    .and_then(|v| v.as_str())
                    .unwrap_or(err_code)
                    .lines()
                    .next()
                    .unwrap_or("Microsoft sign-in failed.");
                return Err(format!("Microsoft sign-in failed: {desc}"));
            }
        }
    }

    Err("Microsoft sign-in timed out. Please try again.".to_string())
}

async fn restore_ms_session(client: &Client, saved: AuthSession) -> Option<SessionResponse> {
    if saved.refresh_token.is_empty() || saved.client_id.is_empty() {
        return Some(SessionResponse {
            badge: "Microsoft (cached)".to_string(),
            note: None,
            session: saved,
        });
    }

    let resp = client
        .post(MS_TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", saved.client_id.as_str()),
            ("refresh_token", saved.refresh_token.as_str()),
            ("scope", MS_SCOPE),
        ])
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            if let Ok(t_json) = r.json::<Value>().await {
                if let Some(ms_access) = t_json.get("access_token").and_then(|v| v.as_str()) {
                    let new_refresh = t_json
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .unwrap_or(saved.refresh_token.as_str());
                    if let Ok(refreshed) = exchange_ms_token_for_mc_session(
                        client,
                        ms_access,
                        new_refresh,
                        &saved.client_id,
                    )
                    .await
                    {
                        return Some(SessionResponse {
                            badge: "Microsoft".to_string(),
                            note: None,
                            session: refreshed,
                        });
                    }
                }
            }
            None
        }
        Ok(_) => None,
        Err(_) => Some(SessionResponse {
            badge: "Microsoft (offline)".to_string(),
            note: Some("Offline mode".to_string()),
            session: saved,
        }),
    }
}

// ----------------------------------------------------------------------
// Unified Restore / Logout / Avatar
// ----------------------------------------------------------------------

pub async fn restore_saved_session(client: &Client) -> Option<SessionResponse> {
    let saved = load_session();
    if !saved.is_valid_structure() {
        return None;
    }
    match saved.auth_type.trim().to_ascii_lowercase().as_str() {
        "guest" | "offline" => Some(SessionResponse {
            badge: "Guest".to_string(),
            note: None,
            session: saved,
        }),
        "microsoft" => restore_ms_session(client, saved).await,
        _ => restore_ely_session(client, saved).await,
    }
}

pub async fn logout_session(client: &Client, session: Option<AuthSession>) {
    if let Some(s) = session {
        if s.auth_type.eq_ignore_ascii_case("elyby") && !s.access_token.is_empty() {
            let _ = client
                .post(format!("{ELY_AUTH_BASE}/invalidate"))
                .json(&json!({
                    "accessToken": s.access_token,
                    "clientToken": s.client_token,
                }))
                .send()
                .await;
        }
    }
    clear_session();
}

pub async fn fetch_avatar_data_uri(client: &Client, session: &AuthSession) -> Option<String> {
    let mut urls: Vec<String> = Vec::new();
    let norm = session.auth_type.trim().to_ascii_lowercase();
    if norm == "microsoft" && !session.uuid.is_empty() {
        urls.push(format!("https://mc-heads.net/avatar/{}/32", session.uuid));
        urls.push(format!(
            "https://crafatar.com/avatars/{}?size=32&overlay",
            session.uuid
        ));
    } else if norm == "elyby" && !session.username.is_empty() {
        urls.push(format!("https://mc-heads.net/avatar/{}/32", session.username));
    }

    for url in urls {
        if let Ok(resp) = client.get(&url).timeout(Duration::from_secs(6)).send().await {
            if resp.status().is_success() {
                if let Ok(bytes) = resp.bytes().await {
                    if !bytes.is_empty() {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        return Some(format!("data:image/png;base64,{b64}"));
                    }
                }
            }
        }
    }
    None
}
