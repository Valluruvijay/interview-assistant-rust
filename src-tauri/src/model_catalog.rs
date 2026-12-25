//! Admin-curated LLM model catalog.
//!
//! The auth portal (Node `portal/` or Cloudflare `portal-cf/`) is the single
//! source of truth for which LLM providers/models regular users may see and
//! pick in the desktop app:
//!
//! * Admins see every catalog entry with its ON/OFF toggle state and can
//!   flip visibility, add custom models, and push freshly discovered models
//!   from the live provider APIs ("Sync Latest Models").
//! * Regular users only ever receive the enabled entries (the portal filters
//!   server-side), cached locally in `AppSettings::llm_catalog` so the app
//!   keeps working offline.
//! * At answer time `enforce_catalog` guarantees a non-admin user whose saved
//!   model was disabled is silently routed to an enabled one.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, State};

use crate::ai_stream::resolve_provider_key;
use crate::models::{AppSettings, LlmCatalogEntry};
use crate::AppState;

const PORTAL_MODELS_PATH: &str = "/api/desktop/llm-models";
const ADMIN_MODELS_PATH: &str = "/api/admin/llm-models";
const ADMIN_DISCOVERED_PATH: &str = "/api/admin/llm-models/discovered";
const DISCOVERY_TIMEOUT_SECS: u64 = 6;
const MAX_DISCOVERED_PER_PROVIDER: usize = 24;

/// Wire format of the portal catalog payload (heartbeat piggyback and the
/// dedicated `/api/desktop/llm-models` endpoint share the same shape).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPayload {
    #[serde(default)]
    pub admin_view: bool,
    #[serde(default = "default_true")]
    pub auto_enable_new: bool,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub models: Vec<LlmCatalogEntry>,
}

fn default_true() -> bool {
    true
}

/// Parse the `llmModels` object from a portal response. Returns `None` for
/// missing/empty payloads (older portals, offline) so callers keep their cache.
pub fn parse_catalog_value(v: Option<&Value>) -> Option<CatalogPayload> {
    let obj = v?;
    let parsed: CatalogPayload = serde_json::from_value(obj.clone()).ok()?;
    if parsed.models.is_empty() {
        return None;
    }
    Some(parsed)
}

/// Build the settings patch that caches a catalog payload locally. Keys are
/// snake_case to match the `#[serde(rename)]` wire names on AppSettings.
pub fn catalog_patch(payload: &CatalogPayload) -> Value {
    json!({
        "llm_catalog": payload.models,
        "llm_catalog_updated_at": payload.updated_at,
        "llm_auto_enable_new": payload.auto_enable_new,
    })
}

/// Same as [`catalog_patch`] but merges into an existing patch object (used by
/// the heartbeat handler which also persists `isAdmin`).
pub fn merge_catalog_into_patch(patch: &mut Value, payload: &CatalogPayload) {
    if let Some(obj) = patch.as_object_mut() {
        let mut merged: Map<String, Value> = obj.clone();
        if let Some(cat) = catalog_patch(payload).as_object() {
            merged.extend(cat.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        *obj = merged;
    }
}

fn portal_base(settings: &AppSettings) -> Option<String> {
    let base = settings.auth_portal_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    Some(base.to_string())
}

// ── Portal client ───────────────────────────────────────────────────────────

async fn fetch_catalog_from_portal(
    http: &reqwest::Client,
    settings: &AppSettings,
) -> Result<CatalogPayload, String> {
    let base = portal_base(settings).ok_or("Auth Portal URL is not configured.")?;
    let token = settings.auth_session_token.trim();
    if token.is_empty() {
        return Err("Not signed in.".to_string());
    }
    let resp = http
        .get(format!("{base}{PORTAL_MODELS_PATH}"))
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| format!("Portal unreachable: {e}"))?;
    match resp.status().as_u16() {
        200 => {}
        401 => return Err("Session expired. Please sign in again.".to_string()),
        403 => return Err("Your account is blocked by the administrator.".to_string()),
        code => return Err(format!("Portal returned HTTP {code}.")),
    }
    let body: Value = resp.json().await.map_err(|e| format!("Bad portal response: {e}"))?;
    parse_catalog_value(body.get("llmModels")).ok_or_else(|| "Portal returned an empty catalog.".to_string())
}

async fn save_catalog_to_portal(
    http: &reqwest::Client,
    settings: &AppSettings,
    models: &[LlmCatalogEntry],
    remove: &[LlmCatalogEntry],
    auto_enable_new: Option<bool>,
) -> Result<CatalogPayload, String> {
    let base = portal_base(settings).ok_or("Auth Portal URL is not configured.")?;
    let token = settings.auth_session_token.trim();
    if token.is_empty() {
        return Err("Not signed in.".to_string());
    }
    let mut body = json!({ "models": models, "remove": remove });
    if let Some(flag) = auto_enable_new {
        body["autoEnableNew"] = json!(flag);
    }
    let resp = http
        .put(format!("{base}{ADMIN_MODELS_PATH}"))
        .bearer_auth(token)
        .json(&body)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Portal unreachable: {e}"))?;
    match resp.status().as_u16() {
        200 => {}
        401 => return Err("Session expired. Please sign in again.".to_string()),
        403 => return Err("Admin access required by the portal.".to_string()),
        code => {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("Portal returned HTTP {code}: {}", txt.chars().take(200).collect::<String>()));
        }
    }
    let parsed: Value = resp.json().await.map_err(|e| format!("Bad portal response: {e}"))?;
    parse_catalog_value(parsed.get("llmModels")).ok_or_else(|| "Portal returned an empty catalog.".to_string())
}

async fn push_discovered_to_portal(
    http: &reqwest::Client,
    settings: &AppSettings,
    discovered: &[LlmCatalogEntry],
) -> Result<(usize, CatalogPayload), String> {
    let base = portal_base(settings).ok_or("Auth Portal URL is not configured.")?;
    let token = settings.auth_session_token.trim();
    if token.is_empty() {
        return Err("Not signed in.".to_string());
    }
    let resp = http
        .post(format!("{base}{ADMIN_DISCOVERED_PATH}"))
        .bearer_auth(token)
        .json(&json!({ "models": discovered }))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Portal unreachable: {e}"))?;
    match resp.status().as_u16() {
        200 => {}
        401 => return Err("Session expired. Please sign in again.".to_string()),
        403 => return Err("Admin access required by the portal.".to_string()),
        code => {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("Portal returned HTTP {code}: {}", txt.chars().take(200).collect::<String>()));
        }
    }
    let parsed: Value = resp.json().await.map_err(|e| format!("Bad portal response: {e}"))?;
    let added = parsed.get("added").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let payload = parse_catalog_value(parsed.get("llmModels"))
        .ok_or_else(|| "Portal returned an empty catalog.".to_string())?;
    Ok((added, payload))
}

// ── Live model discovery from provider APIs ─────────────────────────────────

/// Filter out non-chat models (embeddings, TTS, transcription, image, guard…)
/// so the admin catalog stays clean and actionable.
pub fn is_chat_capable_model_id(id: &str) -> bool {
    const EXCLUDE: &[&str] = &[
        "embedding", "embed-", "whisper", "tts", "dall-e", "babbage", "moderation",
        "transcribe", "realtime", "guard", "rerank", "playai", "distil", "imagen",
        "veo", "aqa", "learnlm", "-live", "speech", "voice-cloning",
    ];
    let lower = id.to_lowercase();
    !lower.is_empty()
        && lower.len() <= 80
        && !EXCLUDE.iter().any(|x| lower.contains(x))
}

async fn fetch_openai_style_model_ids(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    let resp = http
        .get(url)
        .bearer_auth(api_key)
        .timeout(std::time::Duration::from_secs(DISCOVERY_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let Some(data) = body.get("data").and_then(|d| d.as_array()) else {
        return Ok(Vec::new());
    };
    Ok(data
        .iter()
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
        .filter(|id| is_chat_capable_model_id(id))
        .map(|id| id.to_string())
        .take(MAX_DISCOVERED_PER_PROVIDER)
        .collect())
}

async fn fetch_gemini_model_ids(http: &reqwest::Client, api_key: &str) -> Result<Vec<String>, String> {
    let resp = http
        .get("https://generativelanguage.googleapis.com/v1beta/models")
        .header("x-goog-api-key", api_key)
        .timeout(std::time::Duration::from_secs(DISCOVERY_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let Some(models) = body.get("models").and_then(|m| m.as_array()) else {
        return Ok(Vec::new());
    };
    Ok(models
        .iter()
        .filter(|m| {
            m.get("supportedGenerationMethods")
                .and_then(|v| v.as_array())
                .map(|methods| methods.iter().any(|x| x == "generateContent"))
                .unwrap_or(false)
        })
        .filter_map(|m| m.get("name").and_then(|v| v.as_str()))
        .map(|name| name.trim_start_matches("models/").to_string())
        .filter(|id| is_chat_capable_model_id(id))
        .take(MAX_DISCOVERED_PER_PROVIDER)
        .collect())
}

/// Query every configured provider's public model-list endpoint in parallel
/// using the admin's stored API keys. Providers without a key or without a
/// documented models endpoint are skipped silently.
pub async fn discover_live_models(http: &reqwest::Client, settings: &AppSettings) -> Vec<LlmCatalogEntry> {
    let mut futures: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = (String, Vec<String>)> + Send>>> =
        Vec::new();

    for provider in ["chatgpt", "groq", "cerebras", "deepseek"] {
        let key = resolve_provider_key(settings, provider);
        if key.is_empty() {
            continue;
        }
        let url = match provider {
            "chatgpt" => "https://api.openai.com/v1/models",
            "groq" => "https://api.groq.com/openai/v1/models",
            "cerebras" => "https://api.cerebras.ai/v1/models",
            _ => "https://api.deepseek.com/models",
        }
        .to_string();
        let http = http.clone();
        futures.push(Box::pin(async move {
            let ids = fetch_openai_style_model_ids(&http, &url, &key).await.unwrap_or_default();
            (provider.to_string(), ids)
        }));
    }

    // One Gemini key covers both `gemini` and `gemini2`; discoveries land under
    // `gemini2` (the recommended default provider) to avoid duplicates.
    let gem_key = resolve_provider_key(settings, "gemini2");
    if !gem_key.is_empty() {
        let http = http.clone();
        futures.push(Box::pin(async move {
            let ids = fetch_gemini_model_ids(&http, &gem_key).await.unwrap_or_default();
            ("gemini2".to_string(), ids)
        }));
    }

    let results = futures_util::future::join_all(futures).await;
    results
        .into_iter()
        .flat_map(|(provider, ids)| {
            ids.into_iter()
                .map(move |id| LlmCatalogEntry {
                    provider: provider.clone(),
                    label: id.clone(),
                    id,
                    enabled: true,
                    tier_access: "all".to_string(),
                    locked: false,
                    source: "discovered".to_string(),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Merge discovered entries into a local catalog (offline / portal-less mode):
/// existing entries keep their admin-curated state, new ones follow the
/// auto-enable policy. Returns (merged, added).
pub fn merge_discovered_local(
    existing: &[LlmCatalogEntry],
    discovered: &[LlmCatalogEntry],
    auto_enable_new: bool,
) -> (Vec<LlmCatalogEntry>, usize) {
    let mut merged: Vec<LlmCatalogEntry> = existing.to_vec();
    let mut added = 0usize;
    for d in discovered {
        if merged
            .iter()
            .any(|e| e.provider == d.provider && e.id == d.id)
        {
            continue;
        }
        added += 1;
        merged.push(LlmCatalogEntry {
            provider: d.provider.clone(),
            id: d.id.clone(),
            label: if d.label.is_empty() { d.id.clone() } else { d.label.clone() },
            enabled: auto_enable_new,
            tier_access: if d.tier_access.is_empty() { "all".to_string() } else { d.tier_access.clone() },
            locked: false,
            source: "discovered".to_string(),
        });
    }
    (merged, added)
}

// ── Enforcement ─────────────────────────────────────────────────────────────

/// Returns `None` when the current selection is allowed (empty catalog, admin,
/// or the requested model is enabled). Otherwise returns `Some((provider,
/// model))` pointing at an admin-approved fallback: the first enabled model of
/// the same provider, else the first enabled model of any provider.
pub fn enforce_catalog(
    settings: &AppSettings,
    provider: &str,
    requested: Option<&str>,
) -> Option<(String, String)> {
    if settings.llm_catalog.is_empty() || settings.is_admin {
        return None;
    }
    let requested = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            settings
                .extra
                .get(format!("{provider}Model").as_str())
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
        });
    if let Some(req) = requested {
        let allowed = settings
            .llm_catalog
            .iter()
            .any(|e| e.provider == provider && e.id == req && e.enabled && !e.locked);
        if allowed {
            return None;
        }
    }
    if let Some(e) = settings
        .llm_catalog
        .iter()
        .find(|e| e.provider == provider && e.enabled && !e.locked)
    {
        return Some((provider.to_string(), e.id.clone()));
    }
    settings
        .llm_catalog
        .iter()
        .find(|e| e.enabled && !e.locked)
        .map(|e| (e.provider.clone(), e.id.clone()))
}

/// Returns a user-facing error message when a non-admin user tries to enter
/// interview mode / open the overlay while their selected model is locked
/// (or when all enabled catalog models require a paid plan).
pub fn selected_model_lock_error(settings: &AppSettings) -> Option<String> {
    if settings.is_admin || settings.llm_catalog.is_empty() {
        return None;
    }
    let prov = if settings.provider == "zai" {
        "cerebras"
    } else if settings.provider.trim().is_empty() {
        "chatgpt"
    } else {
        settings.provider.trim()
    };
    let req = settings
        .extra
        .get(format!("{prov}Model").as_str())
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let enabled_entries: Vec<&LlmCatalogEntry> = settings
        .llm_catalog
        .iter()
        .filter(|e| e.enabled)
        .collect();
    if enabled_entries.is_empty() {
        return None;
    }
    if !enabled_entries.iter().any(|e| !e.locked) {
        return Some(
            "🔒 All available AI models require a Paid / Plan account. Upgrade your plan before entering interview mode."
                .to_string(),
        );
    }

    let selected_entry = req
        .and_then(|m| enabled_entries.iter().copied().find(|e| e.provider == prov && e.id == m))
        .or_else(|| enabled_entries.iter().copied().find(|e| e.provider == prov));
    if let Some(entry) = selected_entry {
        if entry.locked {
            let label = if entry.label.trim().is_empty() {
                entry.id.as_str()
            } else {
                entry.label.as_str()
            };
            return Some(format!(
                "🔒 \"{label}\" is locked for Paid / Plan users. Choose an unlocked model or upgrade your plan before entering interview mode."
            ));
        }
    }
    None
}

// ── Tauri commands ──────────────────────────────────────────────────────────

fn cached_catalog_payload(settings: &AppSettings) -> Value {
    json!({
        "adminView": settings.is_admin,
        "autoEnableNew": settings.llm_auto_enable_new,
        "updatedAt": settings.llm_catalog_updated_at,
        "models": settings.llm_catalog,
    })
}

/// Cached catalog for the current user (already filtered by the portal for
/// non-admins; full toggle state for admins).
#[tauri::command]
pub fn get_llm_catalog(state: State<'_, AppState>) -> Value {
    cached_catalog_payload(&state.storage.get_settings())
}

/// Pull the latest catalog from the portal and cache it locally. Called on
/// app start, when connectivity returns, and after admin changes. Degrades
/// gracefully to the cached copy when offline or not signed in.
#[tauri::command]
pub async fn refresh_llm_catalog(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    let fetched = fetch_catalog_from_portal(&state.ai.http, &settings).await;
    match fetched {
        Ok(payload) => {
            let updated = state.storage.update_settings_patch(catalog_patch(&payload))?;
            let _ = app.emit("settings-updated", &updated);
            Ok(json!({ "synced": true, "llmModels": cached_catalog_payload(&updated) }))
        }
        Err(reason) => Ok(json!({
            "synced": false,
            "reason": reason,
            "llmModels": cached_catalog_payload(&settings),
        })),
    }
}

/// Admin-only: save toggle states / custom models / removals / the auto-enable
/// policy. Pushes to the portal when reachable, otherwise applies locally so a
/// standalone (portal-less) install still works.
#[tauri::command]
pub async fn admin_save_llm_catalog(
    app: AppHandle,
    state: State<'_, AppState>,
    models: Vec<LlmCatalogEntry>,
    remove: Option<Vec<LlmCatalogEntry>>,
    auto_enable_new: Option<bool>,
) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    if !settings.is_admin {
        return Err("Admin access required.".to_string());
    }
    let remove = remove.unwrap_or_default();

    let portal_result = if portal_base(&settings).is_some() && !settings.auth_session_token.trim().is_empty() {
        Some(save_catalog_to_portal(&state.ai.http, &settings, &models, &remove, auto_enable_new).await)
    } else {
        None
    };

    let mut portal_synced = false;
    let updated = match portal_result {
        Some(Ok(payload)) => {
            portal_synced = true;
            state.storage.update_settings_patch(catalog_patch(&payload))?
        }
        Some(Err(err)) => return Err(err),
        None => {
            // Local-only mode: merge the patch into the cached catalog.
            let mut merged = settings.llm_catalog.clone();
            for m in &models {
                if let Some(hit) = merged
                    .iter_mut()
                    .find(|e| e.provider == m.provider && e.id == m.id)
                {
                    hit.label = if m.label.is_empty() { hit.label.clone() } else { m.label.clone() };
                    hit.enabled = m.enabled;
                    let tier = m.tier_access.trim().to_ascii_lowercase();
                    hit.tier_access = match tier.as_str() {
                        "paid" | "free" => tier,
                        _ => "all".to_string(),
                    };
                    if hit.source != "builtin" && !m.source.is_empty() {
                        hit.source = m.source.clone();
                    }
                } else {
                    let mut entry = m.clone();
                    let tier = entry.tier_access.trim().to_ascii_lowercase();
                    entry.tier_access = match tier.as_str() {
                        "paid" | "free" => tier,
                        _ => "all".to_string(),
                    };
                    merged.push(entry);
                }
            }
            merged.retain(|e| {
                !remove
                    .iter()
                    .any(|r| r.provider == e.provider && r.id == e.id)
            });
            let mut patch = json!({ "llm_catalog": merged });
            if let Some(flag) = auto_enable_new {
                patch["llm_auto_enable_new"] = json!(flag);
            }
            state.storage.update_settings_patch(patch)?
        }
    };

    let _ = app.emit("settings-updated", &updated);
    Ok(json!({
        "portalSynced": portal_synced,
        "llmModels": cached_catalog_payload(&updated),
    }))
}

/// Admin-only "Sync Latest Models" button: discovers the newest model lists
/// from every provider that has a stored API key, registers them in the
/// portal catalog (new models follow the auto-enable policy), and refreshes
/// the local cache.
#[tauri::command]
pub async fn admin_sync_live_models(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    if !settings.is_admin {
        return Err("Admin access required.".to_string());
    }

    let discovered = discover_live_models(&state.ai.http, &settings).await;
    if discovered.is_empty() {
        return Ok(json!({
            "added": 0,
            "message": "No new models found. Add a provider API key in AI Models & STT first, or all providers are already up to date.".to_string(),
            "llmModels": cached_catalog_payload(&settings),
        }));
    }

    let (added, updated) = if portal_base(&settings).is_some() && !settings.auth_session_token.trim().is_empty() {
        match push_discovered_to_portal(&state.ai.http, &settings, &discovered).await {
            Ok((added, payload)) => (added, state.storage.update_settings_patch(catalog_patch(&payload))?),
            Err(err) => return Err(err),
        }
    } else {
        let (merged, added) = merge_discovered_local(
            &settings.llm_catalog,
            &discovered,
            settings.llm_auto_enable_new,
        );
        let updated = state.storage.update_settings_patch(json!({ "llm_catalog": merged }))?;
        (added, updated)
    };

    let _ = app.emit("settings-updated", &updated);
    Ok(json!({
        "added": added,
        "checked": discovered.len(),
        "message": if added > 0 {
            format!("Added {added} new model(s) from live provider catalogs.")
        } else {
            "All discovered models are already in the catalog.".to_string()
        },
        "llmModels": cached_catalog_payload(&updated),
    }))
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider: &str, id: &str, enabled: bool) -> LlmCatalogEntry {
        LlmCatalogEntry {
            provider: provider.to_string(),
            id: id.to_string(),
            label: id.to_string(),
            enabled,
            tier_access: "all".to_string(),
            locked: false,
            source: "builtin".to_string(),
        }
    }

    fn settings_with(catalog: &[LlmCatalogEntry], is_admin: bool) -> AppSettings {
        let mut s = AppSettings::default();
        s.llm_catalog = catalog.to_vec();
        s.is_admin = is_admin;
        s
    }

    #[test]
    fn parses_portal_catalog_payload() {
        let v = json!({
            "adminView": true,
            "autoEnableNew": false,
            "updatedAt": "2026-01-01T00:00:00Z",
            "models": [
                { "provider": "groq", "id": "llama-4", "label": "Llama 4", "enabled": false, "source": "builtin" }
            ]
        });
        let parsed = parse_catalog_value(Some(&v)).expect("payload parses");
        assert!(parsed.admin_view);
        assert!(!parsed.auto_enable_new);
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models[0].id, "llama-4");
        assert_eq!(parsed.models[0].tier_access, "all");

        let tier_json = json!({
            "provider": "chatgpt",
            "id": "gpt-6-luna",
            "label": "Talently Pro Brain",
            "enabled": true,
            "tierAccess": "paid",
            "source": "builtin"
        });
        let tier_entry: LlmCatalogEntry = serde_json::from_value(tier_json).expect("tierEntry parses");
        assert_eq!(tier_entry.label, "Talently Pro Brain");
        assert_eq!(tier_entry.tier_access, "paid");
        let rt = serde_json::to_value(&tier_entry).unwrap();
        assert_eq!(rt.get("tierAccess"), Some(&json!("paid")));

        assert!(parse_catalog_value(Some(&json!({ "models": [] }))).is_none());
        assert!(parse_catalog_value(None).is_none());

        let patch = catalog_patch(&parsed);
        assert!(patch.get("llm_catalog").is_some());
        assert_eq!(patch.get("llm_auto_enable_new"), Some(&json!(false)));

        // The cached settings payload must expose snake_case keys, exactly as
        // the WebView reads them (`settings.llm_catalog`, `settings.is_admin`).
        let mut s = AppSettings::default();
        s.is_admin = true;
        let wire = serde_json::to_value(&s).unwrap();
        assert!(wire.get("is_admin").is_some(), "is_admin must serialize snake_case for the UI");
        assert!(wire.get("enabled_providers").is_some());
        let patched = serde_json::from_value::<AppSettings>(
            serde_json::from_str::<Value>(
                r#"{"is_admin": true, "llm_catalog": [{"provider":"groq","id":"llama-4"}], "llm_auto_enable_new": false}"#
            )
            .unwrap(),
        )
        .unwrap();
        assert!(patched.is_admin);
        assert_eq!(patched.llm_catalog.len(), 1);
        assert!(!patched.llm_auto_enable_new);
    }

    #[test]
    fn enforcement_bypasses_admins_and_empty_catalogs() {
        let catalog = vec![entry("deepseek", "deepseek-flash", false)];
        assert!(enforce_catalog(&settings_with(&catalog, true), "deepseek", Some("deepseek-flash")).is_none());
        assert!(enforce_catalog(&settings_with(&[], false), "deepseek", Some("deepseek-flash")).is_none());
    }

    #[test]
    fn enforcement_skips_locked_paid_models() {
        let mut paid_locked = entry("gemini2", "gemini-4-hydrogen", true);
        paid_locked.tier_access = "paid".to_string();
        paid_locked.locked = true;
        let free_ok = entry("gemini", "gemini-3.5-flash-lite", true);
        let catalog = vec![paid_locked, free_ok];
        let s = settings_with(&catalog, false);
        assert_eq!(
            enforce_catalog(&s, "gemini2", Some("gemini-4-hydrogen")),
            Some(("gemini".to_string(), "gemini-3.5-flash-lite".to_string()))
        );
        // Admin still bypasses locked entries
        assert!(enforce_catalog(&settings_with(&catalog, true), "gemini2", Some("gemini-4-hydrogen")).is_none());
    }

    #[test]
    fn blocks_entering_interview_with_locked_model() {
        let mut paid_locked = entry("chatgpt", "gpt-6-luna", true);
        paid_locked.label = "GPT-6 Luna".to_string();
        paid_locked.tier_access = "paid".to_string();
        paid_locked.locked = true;
        let free_ok = entry("gemini", "gemini-3.5-flash-lite", true);

        // Free user with locked model selected -> blocked
        let mut s_locked = settings_with(&[paid_locked.clone(), free_ok.clone()], false);
        s_locked.provider = "chatgpt".to_string();
        s_locked.extra.insert("chatgptModel".into(), json!("gpt-6-luna"));
        let err = selected_model_lock_error(&s_locked).expect("must block locked model");
        assert!(err.contains("GPT-6 Luna") && err.contains("Paid / Plan users"));

        // Free user switched to unlocked model -> allowed
        let mut s_free = s_locked.clone();
        s_free.provider = "gemini".to_string();
        s_free.extra.insert("geminiModel".into(), json!("gemini-3.5-flash-lite"));
        assert!(selected_model_lock_error(&s_free).is_none());

        // Admin with locked model selected -> allowed
        let mut s_admin = s_locked.clone();
        s_admin.is_admin = true;
        assert!(selected_model_lock_error(&s_admin).is_none());

        // Only locked models in catalog -> blocked regardless of selection
        let s_all_locked = settings_with(&[paid_locked], false);
        assert!(selected_model_lock_error(&s_all_locked).is_some());
    }

    #[test]
    fn enforcement_allows_enabled_model() {
        let catalog = vec![entry("deepseek", "deepseek-flash", true), entry("groq", "llama-4", true)];
        let s = settings_with(&catalog, false);
        assert!(enforce_catalog(&s, "deepseek", Some("deepseek-flash")).is_none());
        // Saved model in extra counts as the requested model too.
        let mut s2 = s.clone();
        s2.extra.insert("groqModel".into(), json!("llama-4"));
        assert!(enforce_catalog(&s2, "groq", None).is_none());
    }

    #[test]
    fn enforcement_falls_back_within_provider_then_across() {
        let catalog = vec![
            entry("deepseek", "deepseek-flash", false),
            entry("deepseek", "deepseek-reasoner", true),
            entry("groq", "llama-4", true),
        ];
        let s = settings_with(&catalog, false);
        // Disabled model -> first enabled model of the same provider.
        assert_eq!(
            enforce_catalog(&s, "deepseek", Some("deepseek-flash")),
            Some(("deepseek".to_string(), "deepseek-reasoner".to_string()))
        );
        // Whole provider banned -> first enabled model of any provider (catalog order).
        assert_eq!(
            enforce_catalog(&s, "chatgpt", Some("gpt-6-luna")),
            Some(("deepseek".to_string(), "deepseek-reasoner".to_string()))
        );
        // Nothing enabled at all -> leave the request untouched.
        let all_off = vec![entry("deepseek", "deepseek-flash", false)];
        assert!(enforce_catalog(&settings_with(&all_off, false), "deepseek", Some("deepseek-flash")).is_none());
    }

    #[test]
    fn chat_capability_filter_excludes_non_chat_models() {
        assert!(is_chat_capable_model_id("gpt-6-luna"));
        assert!(is_chat_capable_model_id("qwen/qwen3.8-27b"));
        assert!(is_chat_capable_model_id("gemini-2.5-flash"));
        assert!(!is_chat_capable_model_id("text-embedding-3-small"));
        assert!(!is_chat_capable_model_id("whisper-large-v3"));
        assert!(!is_chat_capable_model_id("tts-1-hd"));
        assert!(!is_chat_capable_model_id("dall-e-3"));
        assert!(!is_chat_capable_model_id("gemini-2.0-flash-live"));
        assert!(!is_chat_capable_model_id("playai-tts"));
        assert!(!is_chat_capable_model_id(""));
    }

    #[test]
    fn local_merge_dedupes_and_respects_auto_enable() {
        let existing = vec![entry("deepseek", "deepseek-flash", false)];
        let discovered = vec![
            entry("deepseek", "deepseek-flash", true), // duplicate -> keep admin state
            entry("groq", "llama-5", true),            // new
        ];
        let (merged, added) = merge_discovered_local(&existing, &discovered, false);
        assert_eq!(added, 1);
        assert_eq!(merged.len(), 2);
        assert!(!merged.iter().find(|e| e.id == "deepseek-flash").unwrap().enabled);
        let llama = merged.iter().find(|e| e.id == "llama-5").unwrap();
        assert!(!llama.enabled, "auto-enable off means new models start hidden");
        assert_eq!(llama.source, "discovered");

        let (_, added_on) = merge_discovered_local(&existing, &discovered, true);
        assert_eq!(added_on, 1);
    }
}
