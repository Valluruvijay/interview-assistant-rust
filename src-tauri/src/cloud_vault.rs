//! Per-user cloud vault sync (Google Drive appDataFolder / GitHub private repo).
//!
//! Enforces the 10-file cap and keeps resumes/study files synced two-way
//! between the web portal `/dashboard` and the desktop app's RAG Knowledge Base.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

use crate::docs_parser::{decode_base64_payload, parse_reference_bytes};
use crate::models::{AppSettings, ReferenceDocSummary};
use crate::AppState;

pub const MAX_VAULT_FILES: usize = 10;
pub const MAX_VAULT_FILE_BYTES: usize = 5 * 1024 * 1024;

fn portal_base(settings: &AppSettings) -> Option<String> {
    let base = settings.auth_portal_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    Some(base.to_string())
}

fn can_use_cloud_vault(settings: &AppSettings) -> bool {
    let prov = settings.auth_user_provider.trim().to_ascii_lowercase();
    (prov == "google" || prov == "github")
        && portal_base(settings).is_some()
        && !settings.auth_session_token.trim().is_empty()
}

#[tauri::command]
pub async fn list_cloud_files(state: State<'_, AppState>) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    let refs = state.storage.get_doc_summaries().1;
    let Some(base) = portal_base(&settings) else {
        return Ok(json!({
            "maxFiles": MAX_VAULT_FILES,
            "storage": {
                "provider": "local",
                "connected": false,
                "needsReauth": false,
                "appOnly": true,
                "label": "Local Only",
                "note": "Portal URL not configured. Up to 10 files stored locally."
            },
            "files": [],
            "refs": refs
        }));
    };
    let token = settings.auth_session_token.trim();
    if token.is_empty() {
        return Err("Please sign in first.".to_string());
    }
    let resp = state
        .ai
        .http
        .get(format!("{base}/api/user/files"))
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Portal unreachable: {e}"))?;
    let status = resp.status().as_u16();
    let mut body: Value = resp
        .json()
        .await
        .map_err(|e| format!("Bad portal response: {e}"))?;
    if status != 200 {
        return Err(body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Failed to list cloud files.")
            .to_string());
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("refs".to_string(), json!(refs));
    }
    Ok(body)
}

#[tauri::command]
pub async fn upload_cloud_file_base64(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    base64_data: String,
) -> Result<Value, String> {
    let clean_name = name.trim().to_string();
    if clean_name.is_empty() {
        return Err("Filename is empty.".to_string());
    }
    let bytes = decode_base64_payload(&base64_data)?;
    if bytes.is_empty() {
        return Err("File is empty.".to_string());
    }
    if bytes.len() > MAX_VAULT_FILE_BYTES {
        return Err("File exceeds the 5 MB per-file limit.".to_string());
    }

    let settings = state.storage.get_settings();
    let local_refs = state.storage.get_doc_summaries().1;
    let already_exists = local_refs
        .iter()
        .any(|r| r.name.eq_ignore_ascii_case(&clean_name));
    if !already_exists && local_refs.len() >= MAX_VAULT_FILES {
        return Err(format!(
            "Maximum {MAX_VAULT_FILES} files allowed. Delete a file to upload another."
        ));
    }

    // Upload to user's Google Drive appDataFolder or GitHub private repo when connected
    let mut cloud_payload: Option<Value> = None;
    let mut cloud_warning: Option<String> = None;
    if can_use_cloud_vault(&settings) {
        let base = portal_base(&settings).unwrap();
        let encoded = B64.encode(&bytes);
        let resp = state
            .ai
            .http
            .post(format!("{base}/api/user/files"))
            .bearer_auth(settings.auth_session_token.trim())
            .json(&json!({
                "filename": clean_name,
                "base64Data": encoded
            }))
            .timeout(std::time::Duration::from_secs(25))
            .send()
            .await;
        match resp {
            Ok(r) => {
                let code = r.status().as_u16();
                let body: Value = r.json().await.unwrap_or_default();
                if code == 200 || code == 201 {
                    cloud_payload = Some(body);
                } else {
                    let msg = body
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Cloud vault upload failed.")
                        .to_string();
                    if body.get("code").and_then(|v| v.as_str()) == Some("FILE_LIMIT_REACHED") {
                        return Err(msg);
                    }
                    cloud_warning = Some(msg);
                }
            }
            Err(e) => {
                cloud_warning = Some(format!("Saved locally (cloud sync offline: {e})"));
            }
        }
    }

    // Parse into local RAG Knowledge Base so it is immediately usable in interviews
    let _ = app.emit(
        "rag-index-status",
        json!({
            "parsing": true,
            "parsingNames": [clean_name.clone()],
            "message": format!("⏳ Extracting & indexing {clean_name}…")
        }),
    );
    let storage = Arc::clone(&state.storage);
    let parsed_name = clean_name.clone();
    let refs: Vec<ReferenceDocSummary> = tokio::task::spawn_blocking(move || {
        let parsed = parse_reference_bytes(&parsed_name, &bytes);
        storage.add_reference_docs(vec![parsed])
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit(
        "rag-index-status",
        json!({ "parsing": false, "parsingNames": Vec::<String>::new() }),
    );
    crate::spawn_rag_indexing(app.clone(), Arc::clone(&state.storage));

    let out = json!({
        "ok": true,
        "cloudSynced": cloud_payload.is_some(),
        "warning": cloud_warning,
        "maxFiles": MAX_VAULT_FILES,
        "files": cloud_payload.as_ref().and_then(|v| v.get("files")).cloned(),
        "storage": cloud_payload.as_ref().and_then(|v| v.get("storage")).cloned(),
        "refs": refs
    });
    let _ = app.emit("cloud-files-synced", &out);
    Ok(out)
}

#[tauri::command]
pub async fn delete_cloud_file(
    app: AppHandle,
    state: State<'_, AppState>,
    file_id: String,
    filename: Option<String>,
) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    let mut files_out: Option<Value> = None;
    if can_use_cloud_vault(&settings) && !file_id.trim().is_empty() {
        let base = portal_base(&settings).unwrap();
        let resp = state
            .ai
            .http
            .delete(format!(
                "{base}/api/user/files/{}",
                urlencoding::encode(file_id.trim())
            ))
            .bearer_auth(settings.auth_session_token.trim())
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("Portal unreachable: {e}"))?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or_default();
        if status != 200 && status != 404 {
            return Err(body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Failed to delete cloud file.")
                .to_string());
        }
        files_out = body.get("files").cloned();
    }

    // Remove matching local KB doc so interviews stop referencing deleted file
    if let Some(target_name) = filename.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        let current = state.storage.get_doc_summaries().1;
        if let Some(pos) = current
            .iter()
            .position(|r| r.name.eq_ignore_ascii_case(&target_name))
        {
            state.storage.remove_reference_doc(pos);
        }
    }
    let refs = state.storage.get_doc_summaries().1;
    let out = json!({
        "ok": true,
        "maxFiles": MAX_VAULT_FILES,
        "files": files_out,
        "refs": refs
    });
    let _ = app.emit("cloud-files-synced", &out);
    Ok(out)
}

#[tauri::command]
pub async fn sync_cloud_files_to_kb(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let settings = state.storage.get_settings();
    let Some(base) = portal_base(&settings) else {
        return Ok(json!({
            "syncedCount": 0,
            "maxFiles": MAX_VAULT_FILES,
            "files": [],
            "refs": state.storage.get_doc_summaries().1
        }));
    };
    let token = settings.auth_session_token.trim();
    if token.is_empty() {
        return Err("Not signed in.".to_string());
    }
    let list_resp = state
        .ai
        .http
        .get(format!("{base}/api/user/files"))
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Portal unreachable: {e}"))?;
    let list_status = list_resp.status().as_u16();
    let list_body: Value = list_resp
        .json()
        .await
        .map_err(|e| format!("Bad portal response: {e}"))?;
    if list_status != 200 {
        return Err(list_body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Failed to fetch cloud vault.")
            .to_string());
    }

    let files = list_body
        .get("files")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let storage_info = list_body.get("storage").cloned().unwrap_or(json!({}));

    let mut local_names: Vec<String> = state
        .storage
        .get_doc_summaries()
        .1
        .into_iter()
        .map(|r| r.name.to_ascii_lowercase())
        .collect();
    for res_doc in state.storage.get_doc_summaries().0 {
        let low = res_doc.name.to_ascii_lowercase();
        if !local_names.contains(&low) {
            local_names.push(low);
        }
    }
    let mut synced_count = 0usize;
    let mut downloaded_resumes = Vec::new();
    let mut downloaded_docs = Vec::new();

    for f in files.iter().take(MAX_VAULT_FILES + crate::storage::MAX_RESUME_DOCS) {
        let Some(fid) = f.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(fname) = f.get("filename").and_then(|v| v.as_str()) else {
            continue;
        };
        let folder = f.get("folder").and_then(|v| v.as_str()).unwrap_or("doc");
        if local_names.contains(&fname.to_ascii_lowercase()) {
            continue;
        }
        let dl = state
            .ai
            .http
            .get(format!(
                "{base}/api/user/files/{}?format=json",
                urlencoding::encode(fid)
            ))
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(20))
            .send()
            .await;
        if let Ok(resp) = dl {
            if resp.status().is_success() {
                if let Ok(payload) = resp.json::<Value>().await {
                    if let Some(b64) = payload.get("base64Data").and_then(|v| v.as_str()) {
                        if let Ok(bytes) = decode_base64_payload(b64) {
                            if folder.eq_ignore_ascii_case("resume") {
                                downloaded_resumes.push((fname.to_string(), bytes));
                            } else {
                                downloaded_docs.push((fname.to_string(), bytes));
                            }
                        }
                    }
                }
            }
        }
    }

    if !downloaded_resumes.is_empty() || !downloaded_docs.is_empty() {
        let storage = Arc::clone(&state.storage);
        let parsed_count = downloaded_resumes.len() + downloaded_docs.len();
        let _ = tokio::task::spawn_blocking(move || {
            for (n, b) in downloaded_resumes {
                let parsed = parse_reference_bytes(&n, &b);
                if storage.add_resume_doc(parsed).is_ok() {
                    storage.save_resume_file_bytes(&n, &b);
                }
            }
            if !downloaded_docs.is_empty() {
                let docs = downloaded_docs
                    .into_iter()
                    .map(|(n, b)| parse_reference_bytes(&n, &b))
                    .collect();
                let _ = storage.add_reference_docs(docs);
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        synced_count = parsed_count;
        crate::spawn_rag_indexing(app.clone(), Arc::clone(&state.storage));
    }

    let refs = state.storage.get_doc_summaries().1;
    let out = json!({
        "syncedCount": synced_count,
        "maxFiles": MAX_VAULT_FILES,
        "storage": storage_info,
        "files": files,
        "refs": refs
    });
    let _ = app.emit("cloud-files-synced", &out);
    Ok(out)
}

pub(crate) fn spawn_vault_upload(
    app: AppHandle,
    storage: Arc<crate::storage::StorageManager>,
    http: reqwest::Client,
    name: String,
    bytes: Vec<u8>,
    folder: &'static str,
) {
    let settings = storage.get_settings();
    if !can_use_cloud_vault(&settings) || bytes.is_empty() || bytes.len() > MAX_VAULT_FILE_BYTES {
        return;
    }
    let Some(base) = portal_base(&settings) else { return; };
    let token = settings.auth_session_token.trim().to_string();
    tauri::async_runtime::spawn(async move {
        let encoded = B64.encode(&bytes);
        let resp = http
            .post(format!("{base}/api/user/files"))
            .bearer_auth(&token)
            .json(&json!({ "filename": name, "folder": folder, "base64Data": encoded }))
            .timeout(std::time::Duration::from_secs(25))
            .send()
            .await;
        if let Ok(r) = resp {
            if let Ok(mut body) = r.json::<Value>().await {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("refs".to_string(), json!(storage.get_doc_summaries().1));
                }
                let _ = app.emit("cloud-files-synced", &body);
            }
        }
    });
}

pub(crate) fn spawn_vault_delete_by_names(
    app: AppHandle,
    storage: Arc<crate::storage::StorageManager>,
    http: reqwest::Client,
    names: Vec<String>,
) {
    let settings = storage.get_settings();
    if !can_use_cloud_vault(&settings) || names.is_empty() {
        return;
    }
    let Some(base) = portal_base(&settings) else { return; };
    let token = settings.auth_session_token.trim().to_string();
    let targets: Vec<String> = names.into_iter().map(|n| n.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
    if targets.is_empty() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let Ok(list_resp) = http
            .get(format!("{base}/api/user/files"))
            .bearer_auth(&token)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        else {
            return;
        };
        let Ok(list_body) = list_resp.json::<Value>().await else {
            return;
        };
        if let Some(files) = list_body.get("files").and_then(|v| v.as_array()) {
            for f in files {
                let fid = f.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let fname = f.get("filename").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
                if !fid.is_empty() && targets.iter().any(|t| t == &fname) {
                    let _ = http
                        .delete(format!("{base}/api/user/files/{}", urlencoding::encode(fid)))
                        .bearer_auth(&token)
                        .timeout(std::time::Duration::from_secs(15))
                        .send()
                        .await;
                }
            }
        }
        if let Ok(r2) = http.get(format!("{base}/api/user/files")).bearer_auth(&token).timeout(std::time::Duration::from_secs(10)).send().await {
            if let Ok(mut b2) = r2.json::<Value>().await {
                if let Some(obj) = b2.as_object_mut() {
                    obj.insert("refs".to_string(), json!(storage.get_doc_summaries().1));
                }
                let _ = app.emit("cloud-files-synced", &b2);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_cap_is_ten_files() {
        assert_eq!(MAX_VAULT_FILES, 10);
        assert_eq!(MAX_VAULT_FILE_BYTES, 5 * 1024 * 1024);
    }
}
