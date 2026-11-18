//! Tauri commands for file-based chat storage and optional encryption.

use crate::commands::security::{require_auth, require_auth_for_destructive_ops, AuthState};
use crate::db::DbState;
use crate::models::chat::ChatSession;
use crate::services::chat_file_store::{self, claude::read_match_strictness};
use std::process::Command;
use tauri::{AppHandle, Emitter, Runtime, State};

/// In-memory crypto key state — populated at startup from keyring if
/// encryption is enabled, or when the user calls `setup_chat_encryption`.
pub struct ChatCryptoState(pub std::sync::Mutex<Option<chat_file_store::ChatCryptoKey>>);

/// Immutable path to the chats directory (app_data/chats/).
pub struct ChatsDirState(pub std::path::PathBuf);

fn contains_sensitive_dot_dir(path: &std::path::Path) -> bool {
    // Credential/key stores only. `.config` / `.local` are deliberately absent:
    // they are the standard XDG data dirs on Linux and hold legitimate export
    // sources and destinations.
    const SENSITIVE_DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube"];
    for comp in path.components() {
        if let std::path::Component::Normal(os) = comp {
            if let Some(s) = os.to_str() {
                if SENSITIVE_DIRS.iter().any(|d| s.eq_ignore_ascii_case(d)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validates and canonicalizes a user-provided file path.
/// Resolves symlinks and `..` components to prevent path traversal attacks.
/// For read operations: the file must exist.
/// For write operations: the parent directory must exist (or be creatable).
pub(crate) fn validate_user_path(raw: &str, must_exist: bool) -> Result<std::path::PathBuf, String> {
    let path = std::path::Path::new(raw);

    // Reject obviously suspicious patterns before canonicalization
    let normalized = raw.replace('\\', "/");
    if normalized.contains("/../") || normalized.ends_with("/..") || normalized.starts_with("../") {
        return Err("Path traversal is not allowed.".to_string());
    }
    if !must_exist && contains_sensitive_dot_dir(path) {
        return Err("Access to sensitive system or configuration directories is not allowed.".to_string());
    }

    if must_exist {
        // Canonicalize resolves symlinks and `..`. Reads (import sources) are not
        // restricted by the credential-dir blocklist — only write targets are.
        let canon = std::fs::canonicalize(path)
            .map_err(|e| format!("Invalid path '{}': {}", raw, e))?;
        Ok(canon)
    } else {
        // For write targets: walk up to the nearest existing ancestor to canonicalize
        // and verify it is safe BEFORE creating any directories.
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let mut existing_ancestor = parent;
                while !existing_ancestor.as_os_str().is_empty() && !existing_ancestor.exists() {
                    existing_ancestor = existing_ancestor.parent().unwrap_or(std::path::Path::new(""));
                }
                if !existing_ancestor.as_os_str().is_empty() {
                    let canon_ancestor = std::fs::canonicalize(existing_ancestor)
                        .map_err(|e| format!("Invalid ancestor path '{}': {}", raw, e))?;
                    if contains_sensitive_dot_dir(&canon_ancestor) {
                        return Err("Access to sensitive system or configuration directories is not allowed.".to_string());
                    }
                }
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Cannot create directory for '{}': {}", raw, e))?;
                let canon_parent = std::fs::canonicalize(parent)
                    .map_err(|e| format!("Invalid parent path '{}': {}", raw, e))?;
                if contains_sensitive_dot_dir(&canon_parent) {
                    return Err("Access to sensitive system or configuration directories is not allowed.".to_string());
                }
                if let Some(filename) = path.file_name() {
                    Ok(canon_parent.join(filename))
                } else {
                    Err("Path has no filename component.".to_string())
                }
            } else {
                Ok(path.to_path_buf())
            }
        } else {
            Ok(path.to_path_buf())
        }
    }
}

// ── Keyring helpers ─────────────────────────────────────────────────────────

const KEYRING_SERVICE: &str = "aetherium";
const KEYRING_USER: &str = "chat_encryption";

fn keyring_store(passphrase: &str) -> Result<(), String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| e.to_string())?
        .set_password(passphrase)
        .map_err(|e| e.to_string())
}

fn keyring_load() -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .ok()?
        .get_password()
        .ok()
}

fn keyring_delete() {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
        let _ = entry.delete_credential();
    }
}

#[cfg(target_os = "linux")]
fn try_linux_file_selection(reveal_path: &std::path::Path) -> Result<(), String> {
    let abs_path = std::fs::canonicalize(reveal_path).map_err(|e| e.to_string())?;
    let file_uri = reqwest::Url::from_file_path(abs_path)
        .map_err(|_| "Failed to create file URI".to_string())?
        .to_string();

    // Escape for GVariant string literal: backslash and double quote
    let escaped_uri = file_uri.replace('\\', "\\\\").replace('"', "\\\"");

    let gdbus_status = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("[\"{escaped_uri}\"]"),
            "\"\"",
        ])
        .status();

    if matches!(gdbus_status, Ok(status) if status.success()) {
        return Ok(());
    }

    let dolphin_status = Command::new("dolphin")
        .arg("--select")
        .arg(reveal_path)
        .status();

    if matches!(dolphin_status, Ok(status) if status.success()) {
        return Ok(());
    }

    let parent = reveal_path
        .parent()
        .ok_or_else(|| "Chat folder not found".to_string())?;

    Command::new("xdg-open")
        .arg(parent)
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

// ── Commands ─────────────────────────────────────────────────────────────────

/// Return information about the chat file store.
#[tauri::command(async)]
pub fn get_chat_file_info(
    chats_dir_state: State<ChatsDirState>,
    crypto: State<ChatCryptoState>,
) -> Result<serde_json::Value, String> {
    let encrypted = crypto.0.lock().map_err(|e| e.to_string())?.is_some();
    let chats_dir = chats_dir_state.0.to_string_lossy().to_string();
    Ok(serde_json::json!({
        "chats_dir": chats_dir,
        "encryption_enabled": encrypted,
    }))
}

#[tauri::command]
pub async fn reveal_chat_file(
    session_id: String,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<(), String> {
    let chats_dir = chats_dir_state.0.clone();
    let encrypted = crypto.0.lock().map_err(|e| e.to_string())?.is_some();
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
    let conn = pool.get().map_err(|e| e.to_string())?;
    // Try the workspace/folder subdirectory path first
    let path = chat_file_store::session_file_path_for_session(
        &conn,
        &chats_dir,
        &session_id,
        encrypted,
    );
    let fallback_path = chat_file_store::session_file_path_for_session(
        &conn,
        &chats_dir,
        &session_id,
        !encrypted,
    );
    // Legacy flat-directory paths as final fallback
    let legacy_path =
        chat_file_store::session_file_path(&chats_dir, &session_id, encrypted);
    let legacy_fallback =
        chat_file_store::session_file_path(&chats_dir, &session_id, !encrypted);
    let reveal_path = if path.exists() {
        path
    } else if fallback_path.exists() {
        fallback_path
    } else if legacy_path.exists() {
        legacy_path
    } else {
        legacy_fallback
    };

    if !reveal_path.exists() {
        return Err("Chat file not found on disk".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(&reveal_path)
            .status()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg("/select,")
            .arg(&reveal_path)
            .status()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        try_linux_file_selection(&reveal_path)?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("Show in explorer is not supported on this platform".to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Enable (or rotate) encryption for all chat JSON files.
/// Stores the passphrase in the system keychain.
#[tauri::command]
pub async fn setup_chat_encryption(
    auth: State<'_, AuthState>,
    passphrase: String,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<usize, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    if passphrase.is_empty() {
        return Err("Passphrase must not be empty".to_string());
    }
    let chats_dir = chats_dir_state.0.clone();
    let old_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    let pool = db_state.0.clone();
    let passphrase_clone = passphrase.clone();
    let new_key = chat_file_store::ChatCryptoKey::from_passphrase(&passphrase);
    let new_key_clone = new_key.clone();

    let count = tokio::task::spawn_blocking(move || {
        // Re-encrypt / encrypt all existing files
        let count = chat_file_store::reencrypt_all_files(
            &chats_dir,
            old_key.as_ref(),
            Some(&new_key_clone),
        )?;

        // Persist new passphrase
        keyring_store(&passphrase_clone)?;

        // Persist flag in settings DB
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('chat_encryption_enabled', 'true')",
            [],
        )
        .map_err(|e| e.to_string())?;

        // Sync any sessions that don't yet have a file
        sync_all_to_files_internal(&conn, &chats_dir, Some(&new_key_clone))?;

        Ok::<usize, String>(count)
    })
    .await
    .map_err(|e| e.to_string())??;

    // Update in-memory state (must hold the lock briefly on the async task)
    *crypto.0.lock().map_err(|e| e.to_string())? = Some(new_key);

    Ok(count)
}

/// Disable encryption — decrypt all files and clear the keychain entry.
#[tauri::command]
pub async fn disable_chat_encryption(
    auth: State<'_, AuthState>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<usize, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let old_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    let pool = db_state.0.clone();

    let count = tokio::task::spawn_blocking(move || {
        let count = chat_file_store::reencrypt_all_files(&chats_dir, old_key.as_ref(), None)?;
        keyring_delete();

        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('chat_encryption_enabled', 'false')",
            [],
        )
        .map_err(|e| e.to_string())?;

        Ok::<usize, String>(count)
    })
    .await
    .map_err(|e| e.to_string())??;

    *crypto.0.lock().map_err(|e| e.to_string())? = None;

    Ok(count)
}

/// Export a single chat session to a specific file path (always plaintext).
#[tauri::command]
pub async fn export_chat_as_json(
    auth: State<'_, AuthState>,
    session_id: String,
    dest_path: String,
    db_state: State<'_, DbState>,
) -> Result<(), String> {
    require_auth(&auth, &db_state)?;
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let dest = validate_user_path(&dest_path, false)?;
        let is_valid_json_ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let has_non_dot_stem = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| !s.is_empty() && !s.starts_with('.'));
        if !is_valid_json_ext || !has_non_dot_stem {
            return Err("Export destination must be a valid .json file.".to_string());
        }
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::write_session_file(&conn, dest.parent().unwrap_or(&dest), &session_id, None)?;
        // The above writes to parent/<session_id>.json — rename to dest_path
        let auto_path = dest
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join(format!("{}.json", session_id));
        if auto_path != dest {
            std::fs::rename(&auto_path, &dest).map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import a chat JSON (plain or encrypted) into the database.
/// Returns the imported chat session.
#[tauri::command]
pub async fn import_chat_from_json(
    auth: State<'_, AuthState>,
    path: String,
    workspace_id: String,
    folder_id: Option<String>,
    passphrase: Option<String>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<ChatSession, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let app_crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let import_crypto_key = passphrase.as_deref().map(chat_file_store::ChatCryptoKey::from_passphrase);
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
    let validated_path = validate_user_path(&path, true)?;
    let conn = pool.get().map_err(|e| e.to_string())?;
    let session_id = chat_file_store::import_session_from_file(
        &conn,
        &validated_path,
        &workspace_id,
        folder_id.as_deref().unwrap_or(""),
        import_crypto_key.as_ref(),
    )?;

    let _ = chat_file_store::write_session_file(
        &conn,
        &chats_dir,
        &session_id,
        app_crypto_key.as_ref(),
    );

    conn.query_row(
        "SELECT id, workspace_id, folder_id, title, model_name, system_prompt, is_pinned, is_incognito, exclude_from_analytics, is_deleted, deleted_at, last_accessed_at, last_processed_message_count, is_imported, parent_session_id, branch_message_id, is_unread, created_at, updated_at
         FROM chat_sessions WHERE id = ?1",
        rusqlite::params![session_id],
        |row| {
            Ok(ChatSession {
                id: row.get(0)?,
                workspace_id: row.get(1)?,
                folder_id: row.get(2)?,
                title: row.get(3)?,
                model_name: row.get(4)?,
                system_prompt: row.get(5)?,
                is_pinned: row.get::<_, i32>(6)? != 0,
                is_incognito: row.get::<_, i32>(7)? != 0,
                exclude_from_analytics: row.get::<_, i32>(8)? != 0,
                is_deleted: row.get::<_, i32>(9)? != 0,
                deleted_at: row.get(10)?,
                last_accessed_at: row.get(11)?,
                last_processed_message_count: row.get(12)?,
                is_imported: row.get::<_, i32>(13)? != 0,
                parent_session_id: row.get(14)?,
                branch_message_id: row.get(15)?,
                is_unread: row.get::<_, i32>(16)? != 0,
                created_at: row.get(17)?,
                updated_at: row.get(18)?,
                message_count: 0,
            })
        },
    )
    .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import all LM Studio `.conversation.json` files from a folder (recursively).
/// Root folder name → workspace, subfolders → folders, conversations → sessions.
/// Returns the workspace ID and count of imported sessions.
#[tauri::command]
pub async fn preview_lmstudio_folder(folder_path: String) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        crate::services::chat_file_store::lm_studio::preview_lmstudio_folder(&folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn import_lmstudio_folder(
    auth: State<'_, AuthState>,
    folder_path: String,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    selected_folder_ids: Option<Vec<String>>,
    merge_existing: Option<bool>,
    clone_edited: Option<bool>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::lm_studio::import_lmstudio_folder(
            &conn,
            &folder_path,
            workspace_name,
            selected_ids,
            selected_folder_ids,
            merge_existing.unwrap_or(false),
            clone_edited.unwrap_or(false),
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import multiple folders as separate workspaces.
/// Each folder becomes its own workspace with the folder name.
#[tauri::command]
pub async fn import_multiple_folders(
    auth: State<'_, AuthState>,
    folder_paths: Vec<String>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    if folder_paths.is_empty() {
        return Err("No folders selected".to_string());
    }
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::multi_folder::import_multiple_folders(
            &conn,
            &folder_paths,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Preview a Gemini Takeout HTML file — returns conversation summaries for selection.
#[tauri::command]
pub async fn preview_gemini_takeout(file_path: String) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        crate::services::chat_file_store::gemini::preview_gemini_takeout(&file_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn import_gemini_takeout(
    auth: State<'_, AuthState>,
    file_path: String,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::gemini::import_gemini_takeout(
            &conn,
            &file_path,
            workspace_name,
            selected_ids,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Preview a ChatGPT export folder — returns conversation summaries for selection.
#[tauri::command]
pub async fn preview_chatgpt_folder(
    folder_path: String,
) -> Result<chat_file_store::GptPreviewResponse, String> {
    tokio::task::spawn_blocking(move || {
        crate::services::chat_file_store::chatgpt::preview_chatgpt_folder(&folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import conversations from a ChatGPT export folder into a new or existing workspace.
#[tauri::command]
pub async fn import_chatgpt_folder(
    auth: State<'_, AuthState>,
    folder_path: String,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let pool = db_state.0.clone();

    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::chatgpt::import_chatgpt_folder(
            &conn,
            &folder_path,
            workspace_id,
            workspace_name,
            selected_ids,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Preview a DeepSeek export folder — returns conversation summaries for selection.
#[tauri::command]
pub async fn preview_deepseek_folder(
    folder_path: String,
) -> Result<chat_file_store::deepseek::DeepSeekPreviewResponse, String> {
    tokio::task::spawn_blocking(move || {
        crate::services::chat_file_store::deepseek::preview_deepseek_folder(&folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import conversations from a DeepSeek export folder into a new or existing
/// workspace. Alternate paths through a conversation become linked branch chats.
#[tauri::command]
pub async fn import_deepseek_folder(
    auth: State<'_, AuthState>,
    folder_path: String,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let pool = db_state.0.clone();

    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::deepseek::import_deepseek_folder(
            &conn,
            &folder_path,
            workspace_id,
            workspace_name,
            selected_ids,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Detect the format of a Claude Desktop export folder.
/// Returns "legacy" if `projects.json` is present, "v2" if `projects/` directory is present.
#[tauri::command]
pub async fn detect_claude_format(folder_path: String) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        crate::services::chat_file_store::claude::detect_claude_format(&folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn preview_claude_files(
    folder_path: String,
    include_conversations: bool,
    include_projects: bool,
    include_memories: bool,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::services::chat_file_store::claude::preview_claude_files(
            &conn,
            &folder_path,
            include_conversations,
            include_projects,
            include_memories,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Propose tentative groups for chats that matched no project.
///
/// Embeds each chat title and clusters semantically, which catches groups that
/// share no vocabulary at all ("Post salah" / "Ju'mah prayer time" / "Mosque
/// prayer timing"). Falls back to lexical title clustering when no embedding
/// model is configured or Ollama is unreachable, so the feature still works
/// offline — just less well.
///
/// Returns `{ clusters, strategy }` where strategy is "embedding" or "lexical".
#[tauri::command]
pub async fn cluster_unmatched_claude_chats<R: Runtime>(
    app: AppHandle<R>,
    conversations: Vec<serde_json::Value>,
    unmatched_uuids: Vec<String>,
    model_override: Option<String>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    use chat_file_store::{claude_v2_cluster, ClaudeConversationPreview, ClaudeMessagePreview};

    let conv_previews: Vec<ClaudeConversationPreview> = conversations
        .iter()
        .filter_map(|v| {
            let messages = v["messages"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            Some(ClaudeMessagePreview {
                                role: m["role"].as_str()?.to_string(),
                                content: m["content"].as_str().unwrap_or("").to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ClaudeConversationPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                message_count: 0,
                created_at: String::new(),
                updated_at: String::new(),
                project_uuid: None,
                first_user_message: v["first_user_message"].as_str().unwrap_or("").to_string(),
                summary: v["summary"].as_str().unwrap_or("").to_string(),
                messages,
            })
        })
        .collect();

    let unmatched: std::collections::HashSet<String> = unmatched_uuids.into_iter().collect();
    let total_unmatched = conv_previews
        .iter()
        .filter(|c| unmatched.contains(&c.uuid))
        .count();

    emit_cluster_task(
        &app,
        "started",
        &format!("Grouping {total_unmatched} unassigned chats"),
        None,
        None,
        Some(total_unmatched as u32),
    );

    // Resolve the embedding model; absence is not an error — we fall back.
    // Also resolve a chat model for cluster naming (again optional).
    let (embed_model, naming_model) = {
        let conn = db_state.0.get().map_err(|e| e.to_string())?;
        let embed = if let Some(m) = model_override.filter(|s| !s.is_empty()) {
            Some(m)
        } else {
            crate::services::model_settings::get_embedding_model(&conn)
        };
        let naming = crate::services::model_settings::get_configured_background_model(&conn)
            .or_else(|| crate::services::model_settings::get_configured_chat_model(&conn));
        (embed, naming)
    };

    let mut strategy = "lexical";
    let mut embedded = 0usize;
    let mut failed = 0usize;
    let mut clusters: Vec<claude_v2_cluster::ChatCluster> = Vec::new();

    if let Some(model) = embed_model {
        if let Ok(ollama) = crate::ollama::client::OllamaClient::new(None) {
            let mut embeddings: std::collections::HashMap<String, Vec<f32>> =
                std::collections::HashMap::new();
            let mut failures = 0usize;
            let mut done = 0usize;
            for conv in conv_previews.iter().filter(|c| unmatched.contains(&c.uuid)) {
                let input = claude_v2_cluster::embedding_input(conv);
                if input.is_empty() {
                    continue;
                }
                match ollama
                    .generate_embedding_with_options(
                        "claude_import_cluster",
                        &model,
                        &input,
                        Some("5m"),
                    )
                    .await
                {
                    Ok(mut v) => {
                        // Normalise once here so clustering can use a plain dot product.
                        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                        if n > 0.0 {
                            for x in v.iter_mut() {
                                *x /= n;
                            }
                            embeddings.insert(conv.uuid.clone(), v);
                        }
                    }
                    Err(_) => {
                        failures += 1;
                        // A few transient failures are fine — those chats just
                        // sit out. A wholesale failure means fall back instead.
                        if failures > 20 && embeddings.is_empty() {
                            break;
                        }
                    }
                }
                done += 1;
                // One Ollama call per chat, serial — minutes at scale, so the
                // status bar must show movement.
                if done.is_multiple_of(10) {
                    emit_cluster_task(
                        &app,
                        "processing",
                        &format!("Embedding chats ({done} of {total_unmatched})"),
                        Some(model.clone()),
                        Some(done as u32),
                        Some(total_unmatched as u32),
                    );
                }
            }

            if !embeddings.is_empty() {
                let conv_previews_clone = conv_previews.clone();
                let unmatched_clone = unmatched.clone();
                let embeddings_clone = embeddings.clone();
                clusters = tokio::task::spawn_blocking(move || {
                    claude_v2_cluster::cluster_by_embedding(
                        &conv_previews_clone,
                        &unmatched_clone,
                        &embeddings_clone,
                    )
                })
                .await
                .map_err(|e| e.to_string())?;
                strategy = "embedding";
                embedded = embeddings.len();
                failed = failures;
            }
        }
    }

    if strategy == "lexical" {
        let conv_previews_clone = conv_previews.clone();
        let unmatched_clone = unmatched.clone();
        clusters = tokio::task::spawn_blocking(move || {
            claude_v2_cluster::cluster_unmatched(&conv_previews_clone, &unmatched_clone)
        })
        .await
        .map_err(|e| e.to_string())?;
    }

    // Name the proposed groups with one batched LLM call. Degrades, never
    // fails: any cluster the response doesn't cover keeps a lexical name.
    let mut names_generated = 0usize;
    for cluster in clusters.iter_mut() {
        cluster.label =
            claude_v2_cluster::workspace_name_from_terms(&cluster.terms, &cluster.label);
    }
    if !clusters.is_empty() {
        if let Some(model) = naming_model {
            if let Ok(ollama) = crate::ollama::client::OllamaClient::new(None) {
                emit_cluster_task(
                    &app,
                    "processing",
                    &format!("Naming {} proposed groups", clusters.len()),
                    Some(model.clone()),
                    None,
                    None,
                );
                let titles_by_uuid: std::collections::HashMap<String, &str> = conv_previews
                    .iter()
                    .map(|c| (c.uuid.clone(), c.name.as_str()))
                    .collect();
                let prompt = claude_v2_cluster::naming_prompt(&clusters, &titles_by_uuid);
                let messages = vec![crate::ollama::client::OllamaMessage {
                    role: "user".to_string(),
                    content: prompt,
                }];
                if let Ok(reply) = ollama
                    .send_message_with_options("claude_import_cluster", &model, messages, Some("5m"))
                    .await
                {
                    let names = claude_v2_cluster::parse_cluster_names(&reply, clusters.len());
                    for (cluster, name) in clusters.iter_mut().zip(names) {
                        if let Some(name) = name {
                            cluster.label = name;
                            names_generated += 1;
                        }
                    }
                }
            }
        }
    }

    emit_cluster_task(
        &app,
        "completed",
        &format!("Proposed {} groups from {total_unmatched} unassigned chats", clusters.len()),
        None,
        None,
        None,
    );

    Ok(serde_json::json!({
        "clusters": clusters,
        "strategy": strategy,
        "embedded": embedded,
        "failed": failed,
        "names_generated": names_generated,
    }))
}

/// Emit a `background-task` event for the clustering job (same shape as
/// `emit_match_task`, distinct task type so the status bar can label it).
fn emit_cluster_task<R: Runtime>(
    app: &AppHandle<R>,
    status: &str,
    message: &str,
    model: Option<String>,
    current: Option<u32>,
    total: Option<u32>,
) {
    let _ = app.emit(
        "background-task",
        crate::services::background_scheduler::BackgroundTaskEvent {
            task_type: "claude_import_cluster".to_string(),
            status: status.to_string(),
            message: message.to_string(),
            model,
            workspace_id: None,
            current,
            total,
            current_task_type: None,
            workspace_index: None,
            workspace_total: None,
        },
    );
}

/// Emit a `background-task` event for the import AI-matching job so the
/// status bar shows progress while the (potentially minutes-long) IPC call
/// runs. Both matching strategies share the `claude_import_match` task type.
fn emit_match_task<R: Runtime>(
    app: &AppHandle<R>,
    status: &str,
    message: &str,
    model: Option<String>,
    current: Option<u32>,
    total: Option<u32>,
) {
    let _ = app.emit(
        "background-task",
        crate::services::background_scheduler::BackgroundTaskEvent {
            task_type: "claude_import_match".to_string(),
            status: status.to_string(),
            message: message.to_string(),
            model,
            workspace_id: None,
            current,
            total,
            current_task_type: None,
            workspace_index: None,
            workspace_total: None,
        },
    );
}

/// Embed `(key, text)` pairs, returning unit-length vectors by key.
///
/// Entries whose text is empty are skipped, and individual failures drop that
/// key rather than aborting: per the enrichment-must-degrade rule, a chat that
/// fails to embed loses its semantic rescue and nothing else. Vectors are
/// normalised here so comparisons stay a plain dot product.
async fn embed_by_key(
    ollama: &crate::ollama::client::OllamaClient,
    model: &str,
    items: Vec<(String, String)>,
    mut on_progress: impl FnMut(usize, usize),
) -> std::collections::HashMap<String, Vec<f32>> {
    let total = items.len();
    let mut out = std::collections::HashMap::new();
    let mut failures = 0usize;
    for (i, (key, text)) in items.into_iter().enumerate() {
        if text.trim().is_empty() {
            continue;
        }
        match ollama
            .generate_embedding_with_options("claude_import_match", model, &text, Some("5m"))
            .await
        {
            Ok(mut v) => {
                let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if n > 0.0 {
                    v.iter_mut().for_each(|x| *x /= n);
                    out.insert(key, v);
                }
            }
            Err(_) => {
                failures += 1;
                // A wholesale outage should stop early rather than spend
                // minutes failing once per chat.
                if failures > 20 && out.is_empty() {
                    break;
                }
            }
        }
        if (i + 1).is_multiple_of(10) {
            on_progress(i + 1, total);
        }
    }
    out
}

/// Re-run deterministic project matching after distilling each project's
/// prompt/description/memory into a topic list with one LLM call per few projects.
///
/// This is the cheap path: inference cost scales with the number of *projects*
/// (~20) rather than conversations (~1000), and the per-chat matching stays
/// deterministic. Prefer this over `match_claude_with_llm` for large exports.
///
/// Returns `{ suggestions, topics_by_project, projects_with_topics }` so the UI
/// can report how many projects were successfully enriched.
#[tauri::command]
pub async fn match_claude_with_topics<R: Runtime>(
    app: AppHandle<R>,
    conversations: Vec<serde_json::Value>,
    projects: Vec<serde_json::Value>,
    memories_by_project: std::collections::HashMap<String, String>,
    model_override: Option<String>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    use crate::services::model_settings::{
        get_configured_background_model, get_configured_chat_model,
    };
    use chat_file_store::{ClaudeConversationPreview, ClaudeMessagePreview, ClaudeProjectPreview};

    let (model, match_margin) = {
        let conn = db_state.0.get().map_err(|e| e.to_string())?;
        let (_, margin) = read_match_strictness(&conn);
        let model = if let Some(m) = model_override.filter(|s| !s.is_empty()) {
            m
        } else {
            get_configured_background_model(&conn)
                .or_else(|| get_configured_chat_model(&conn))
                .ok_or("No AI model configured. Set one in Settings \u{2192} AI Models.")?
        };
        (model, margin)
    };

    let ollama = crate::ollama::client::OllamaClient::new(None)?;

    let conv_previews: Vec<ClaudeConversationPreview> = conversations
        .iter()
        .filter_map(|v| {
            // `messages` is optional — when present it widens the matchable text
            // beyond the first user turn.
            let messages = v["messages"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            Some(ClaudeMessagePreview {
                                role: m["role"].as_str()?.to_string(),
                                content: m["content"].as_str().unwrap_or("").to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ClaudeConversationPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                message_count: 0,
                created_at: String::new(),
                updated_at: String::new(),
                project_uuid: None,
                first_user_message: v["first_user_message"].as_str().unwrap_or("").to_string(),
                summary: v["summary"].as_str().unwrap_or("").to_string(),
                messages,
            })
        })
        .collect();

    let proj_previews: Vec<ClaudeProjectPreview> = projects
        .iter()
        .filter_map(|v| {
            Some(ClaudeProjectPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                description: v["description"].as_str().unwrap_or("").to_string(),
                has_prompt: false,
                doc_count: 0,
                conversation_count: 0,
                has_memory: false,
                prompt_template: v["prompt_template"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect();

    emit_match_task(
        &app,
        "started",
        "Generating project topics",
        Some(model.clone()),
        None,
        None,
    );

    let outcome = chat_file_store::claude_v2_match::generate_project_topics(
        &proj_previews,
        &memories_by_project,
        &ollama,
        &model,
        |done, total| {
            emit_match_task(
                &app,
                "processing",
                &format!("Generating project topics (batch {done} of {total})"),
                Some(model.clone()),
                Some(done as u32),
                Some(total as u32),
            );
        },
    )
    .await;

    // Semantic rescue inputs. Embedding the ~25 projects is cheap; chats are
    // embedded only where the lexical passes came up empty, which is where the
    // tier can actually change the outcome. Any failure here leaves the maps
    // empty and the match falls back to lexical-only.
    let (chat_embeddings, project_embeddings) = {
        let embed_model = {
            let conn = db_state.0.get().map_err(|e| e.to_string())?;
            crate::services::model_settings::get_embedding_model(&conn)
        };
        match embed_model {
            Some(embed_model) => {
                emit_match_task(
                    &app,
                    "processing",
                    "Embedding projects",
                    Some(embed_model.clone()),
                    None,
                    None,
                );
                let projects_input: Vec<(String, String)> = proj_previews
                    .iter()
                    .map(|p| {
                        let memory =
                            memories_by_project.get(&p.uuid).cloned().unwrap_or_default();
                        let text = chat_file_store::claude_v2_match::project_source_text(
                            &p.prompt_template,
                            &p.description,
                            &memory,
                            chat_file_store::claude_v2_match::PROJECT_EMBED_CHARS,
                        );
                        (p.uuid.clone(), format!("{} {}", p.name, text))
                    })
                    .collect();
                let project_embeddings =
                    embed_by_key(&ollama, &embed_model, projects_input, |_, _| {}).await;

                if project_embeddings.is_empty() {
                    (std::collections::HashMap::new(), project_embeddings)
                } else {
                    // Which chats the lexical passes leave unplaced.
                    let lexical =
                        chat_file_store::claude_v2_match::suggest_project_for_conversations_with_options(
                            &conv_previews,
                            &proj_previews,
                            &memories_by_project,
                            &outcome.topics,
                            match_margin,
                        );
                    let unplaced: Vec<(String, String)> = conv_previews
                        .iter()
                        .zip(&lexical)
                        .filter(|(_, s)| s.project_uuid.is_none())
                        .map(|(c, _)| {
                            (
                                c.uuid.clone(),
                                chat_file_store::claude_v2_match::chat_embedding_input(c),
                            )
                        })
                        .collect();
                    let total = unplaced.len();
                    let model_for_progress = embed_model.clone();
                    let chat_embeddings = embed_by_key(
                        &ollama,
                        &embed_model,
                        unplaced,
                        |done, _| {
                            emit_match_task(
                                &app,
                                "processing",
                                &format!("Embedding unmatched chats ({done} of {total})"),
                                Some(model_for_progress.clone()),
                                Some(done as u32),
                                Some(total as u32),
                            );
                        },
                    )
                    .await;
                    (chat_embeddings, project_embeddings)
                }
            }
            None => (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            ),
        }
    };

    // Deterministic re-match with the enriched vocabulary. Projects the model
    // failed on are simply absent from `topics` and score on base vocabulary.
    let suggestions =
        chat_file_store::claude_v2_match::suggest_project_for_conversations_with_embeddings(
            &conv_previews,
            &proj_previews,
            &memories_by_project,
            &outcome.topics,
            &chat_embeddings,
            &project_embeddings,
            match_margin,
        );

    if outcome.batches_failed > 0 && outcome.batches_failed == outcome.batches_total {
        emit_match_task(
            &app,
            "failed",
            &format!(
                "Topic generation failed for all {} batches: {}",
                outcome.batches_total,
                outcome.last_error.as_deref().unwrap_or("unknown error"),
            ),
            Some(model.clone()),
            None,
            None,
        );
    } else {
        emit_match_task(
            &app,
            "completed",
            &format!(
                "Matched {} chats using topics from {} of {} projects",
                suggestions.len(),
                outcome.topics.len(),
                proj_previews.len(),
            ),
            Some(model.clone()),
            None,
            None,
        );
    }

    Ok(serde_json::json!({
        "suggestions": suggestions,
        "topics_by_project": outcome.topics,
        "projects_with_topics": outcome.topics.len(),
        "projects_total": proj_previews.len(),
        "topic_batches_total": outcome.batches_total,
        "topic_batches_failed": outcome.batches_failed,
        "llm_error": outcome.last_error,
    }))
}

/// Generate short descriptions for Claude projects (typically ones the export
/// left blank) from their name, memory excerpt, and a sample of chat titles.
/// The review UI uses the result as matching input — a distilled substitute
/// for long narrative memories — and as the description of the workspace the
/// project imports into.
#[tauri::command]
pub async fn generate_claude_project_descriptions<R: Runtime>(
    app: AppHandle<R>,
    projects: Vec<serde_json::Value>,
    memories_by_project: std::collections::HashMap<String, String>,
    chat_titles_by_project: std::collections::HashMap<String, Vec<String>>,
    // Optional model override — uses the configured background/chat model if absent.
    model_override: Option<String>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    use crate::services::model_settings::{
        get_configured_background_model, get_configured_chat_model,
    };
    use chat_file_store::ClaudeProjectPreview;

    let model = {
        let conn = db_state.0.get().map_err(|e| e.to_string())?;
        if let Some(m) = model_override.filter(|s| !s.is_empty()) {
            m
        } else {
            get_configured_background_model(&conn)
                .or_else(|| get_configured_chat_model(&conn))
                .ok_or("No AI model configured. Set one in Settings \u{2192} AI Models.")?
        }
    };
    let ollama = crate::ollama::client::OllamaClient::new(None)?;

    let proj_previews: Vec<ClaudeProjectPreview> = projects
        .iter()
        .filter_map(|v| {
            Some(ClaudeProjectPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                description: v["description"].as_str().unwrap_or("").to_string(),
                has_prompt: false,
                doc_count: 0,
                conversation_count: 0,
                has_memory: false,
                prompt_template: v["prompt_template"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect();

    emit_match_task(
        &app,
        "started",
        "Generating project descriptions",
        Some(model.clone()),
        None,
        None,
    );

    let outcome = chat_file_store::claude_v2_match::generate_project_descriptions(
        &proj_previews,
        &memories_by_project,
        &chat_titles_by_project,
        &ollama,
        &model,
        |done, total| {
            emit_match_task(
                &app,
                "processing",
                &format!("Generating project descriptions (batch {done} of {total})"),
                Some(model.clone()),
                Some(done as u32),
                Some(total as u32),
            );
        },
    )
    .await;

    if outcome.batches_failed > 0 && outcome.batches_failed == outcome.batches_total {
        emit_match_task(
            &app,
            "failed",
            &format!(
                "Description generation failed for all {} batches: {}",
                outcome.batches_total,
                outcome.last_error.as_deref().unwrap_or("unknown error"),
            ),
            Some(model.clone()),
            None,
            None,
        );
    } else {
        emit_match_task(
            &app,
            "completed",
            &format!(
                "Generated descriptions for {} of {} projects",
                outcome.descriptions.len(),
                proj_previews.len(),
            ),
            Some(model.clone()),
            None,
            None,
        );
    }

    Ok(serde_json::json!({
        "descriptions": outcome.descriptions,
        "batches_total": outcome.batches_total,
        "batches_failed": outcome.batches_failed,
        "llm_error": outcome.last_error,
    }))
}

/// Re-run project matching for a set of orphan conversations using an LLM.
/// Called on demand from the import UI — the scan completes with keyword
/// suggestions first; the user can then request a more accurate LLM pass.
///
/// `conversations` is a list of `{ uuid, name, first_user_message }` objects.
/// `projects` is a list of `{ uuid, name, prompt_template, description }` objects.
/// `memories_by_project` maps project UUID → memory text.
#[tauri::command]
pub async fn match_claude_with_llm<R: Runtime>(
    app: AppHandle<R>,
    conversations: Vec<serde_json::Value>,
    projects: Vec<serde_json::Value>,
    memories_by_project: std::collections::HashMap<String, String>,
    // Optional model override -- uses the configured background/chat model if absent.
    model_override: Option<String>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    use crate::services::model_settings::{get_configured_background_model, get_configured_chat_model};
    use chat_file_store::{ClaudeConversationPreview, ClaudeProjectPreview};

    let (model, match_margin) = {
        let conn = db_state.0.get().map_err(|e| e.to_string())?;
        let (_, margin) = read_match_strictness(&conn);
        let model = if let Some(m) = model_override.filter(|s| !s.is_empty()) {
            m
        } else {
            get_configured_background_model(&conn)
                .or_else(|| get_configured_chat_model(&conn))
                .ok_or("No AI model configured. Set one in Settings \u{2192} AI Models.")?
        };
        (model, margin)
    };

    let ollama = crate::ollama::client::OllamaClient::new(None)?;

    // Deserialise lightweight conversation and project summaries from the frontend.
    let conv_previews: Vec<ClaudeConversationPreview> = conversations
        .iter()
        .filter_map(|v| {
            Some(ClaudeConversationPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                message_count: 0,
                created_at: String::new(),
                updated_at: String::new(),
                project_uuid: None,
                first_user_message: v["first_user_message"].as_str().unwrap_or("").to_string(),
                summary: v["summary"].as_str().unwrap_or("").to_string(),
                messages: Vec::new(),
            })
        })
        .collect();

    let proj_previews: Vec<ClaudeProjectPreview> = projects
        .iter()
        .filter_map(|v| {
            Some(ClaudeProjectPreview {
                uuid: v["uuid"].as_str()?.to_string(),
                name: v["name"].as_str().unwrap_or("").to_string(),
                description: v["description"].as_str().unwrap_or("").to_string(),
                has_prompt: false,
                doc_count: 0,
                conversation_count: 0,
                has_memory: false,
                prompt_template: v["prompt_template"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect();

    emit_match_task(
        &app,
        "started",
        &format!("Classifying {} chats", conv_previews.len()),
        Some(model.clone()),
        None,
        None,
    );

    let outcome = chat_file_store::claude_v2_match::suggest_project_with_llm(
        &conv_previews,
        &proj_previews,
        &memories_by_project,
        &ollama,
        &model,
        match_margin,
        |done, total| {
            emit_match_task(
                &app,
                "processing",
                &format!("Classifying chats (batch {done} of {total})"),
                Some(model.clone()),
                Some(done as u32),
                Some(total as u32),
            );
        },
    )
    .await;

    if let Some(err) = &outcome.llm_error {
        emit_match_task(
            &app,
            "failed",
            &format!(
                "AI matching stopped after batch {} of {} ({}) — remaining chats used keyword fallback",
                outcome.batches_completed, outcome.batches_total, err,
            ),
            Some(model.clone()),
            Some(outcome.batches_completed as u32),
            Some(outcome.batches_total as u32),
        );
    } else {
        emit_match_task(
            &app,
            "completed",
            &format!("Classified {} chats", outcome.suggestions.len()),
            Some(model.clone()),
            None,
            None,
        );
    }

    Ok(serde_json::json!({
        "suggestions": outcome.suggestions,
        "batches_total": outcome.batches_total,
        "batches_completed": outcome.batches_completed,
        "llm_error": outcome.llm_error,
    }))
}

pub use crate::services::chat_file_store::claude::ClaudeImportDestination;

/// Import Claude Desktop conversations and memories from a folder.
/// The frontend resolves destinations (creates workspaces/folders) before calling this —
/// the backend is a pure inserter that accepts pre-resolved workspace/folder IDs.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn import_claude_files(
    auth: State<'_, AuthState>,
    folder_path: String,
    folder_mappings: std::collections::HashMap<String, ClaudeImportDestination>,
    project_memory_targets: std::collections::HashMap<String, ClaudeImportDestination>,
    orphans_destination: Option<ClaudeImportDestination>,
    selected_conversation_ids: Option<Vec<String>>,
    selected_project_ids: Option<Vec<String>>,
    // chat_uuid → claude project_uuid. Routes an otherwise-orphan chat into
    // the folder mapped to that project (must also appear in folder_mappings).
    chat_project_overrides: Option<std::collections::HashMap<String, String>>,
    // Re-import behavior — see `import_lmstudio_folder` for the semantics.
    merge_existing: Option<bool>,
    clone_edited: Option<bool>,
    // When true, previously imported chats that were moved in-app are moved
    // back to their resolved import destination. Default: app state wins.
    restore_destinations: Option<bool>,
    // Display names for destinations whose key isn't a real Claude project —
    // e.g. proposed-group synthetic keys — so import_destinations rows stay
    // meaningful on re-import.
    project_name_overrides: Option<std::collections::HashMap<String, String>>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().ok().and_then(|g| g.clone());
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::claude::import_claude_files(
            &mut conn,
            &folder_path,
            folder_mappings,
            project_memory_targets,
            orphans_destination,
            selected_conversation_ids,
            selected_project_ids,
            chat_project_overrides,
            merge_existing.unwrap_or(false),
            clone_edited.unwrap_or(false),
            restore_destinations.unwrap_or(false),
            project_name_overrides,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Sync every session in the DB to the chats directory.
/// Useful after a cold start to ensure files are up to date.
#[tauri::command]
pub async fn sync_all_chats_to_files(
    auth: State<'_, AuthState>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
    db_state: State<'_, DbState>,
) -> Result<usize, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        sync_all_to_files_internal(&conn, &chats_dir, crypto_key.as_ref())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn sync_all_to_files_internal(
    conn: &rusqlite::Connection,
    chats_dir: &std::path::Path,
    crypto_key: Option<&chat_file_store::ChatCryptoKey>,
) -> Result<usize, String> {
    let mut stmt = conn
        .prepare("SELECT id FROM chat_sessions")
        .map_err(|e| e.to_string())?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let mut count = 0usize;
    for id in &ids {
        if chat_file_store::write_session_file(conn, chats_dir, id, crypto_key).is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

/// Called by lib.rs during app setup.
pub fn load_crypto_state_from_keyring(
    conn: &rusqlite::Connection,
) -> Option<chat_file_store::ChatCryptoKey> {
    // Check if encryption is marked as enabled in settings
    let enabled: bool = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'chat_encryption_enabled'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(|v| v == "true")
        .unwrap_or(false);

    if enabled {
        keyring_load().map(|pass| chat_file_store::ChatCryptoKey::from_passphrase(&pass))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_uri_escaping() {
        // Test with actual characters that need escaping in GVariant string literals
        let file_uri = "file:///tmp/test%20%22quote%22%20%5Cback.txt";
        let escaped_uri = file_uri.replace('\\', "\\\\").replace('"', "\\\"");

        assert_eq!(escaped_uri, "file:///tmp/test%20%22quote%22%20%5Cback.txt");

        let file_uri_with_special = "file:///path/with\"quote\\backslash";
        let escaped_uri = file_uri_with_special
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        assert_eq!(escaped_uri, "file:///path/with\\\"quote\\\\backslash");
    }
}

/// Preview the account-level memories in a Claude export (v3 `memory_files`).
#[tauri::command]
pub async fn preview_claude_account_memories(
    db_state: State<'_, DbState>,
    folder_path: String,
) -> Result<serde_json::Value, String> {
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::claude::preview_claude_account_memories(&conn, &folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import selected account-level memories from a Claude export.
#[tauri::command]
pub async fn import_claude_account_memories(
    auth: State<'_, AuthState>,
    db_state: State<'_, DbState>,
    folder_path: String,
    selected_keys: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::claude::import_claude_account_memories(&mut conn, &folder_path, selected_keys)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Fast pre-check: inspect projects in a Claude export folder without parsing all chats.
#[tauri::command]
pub async fn preview_claude_projects_fast(folder_path: String) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        chat_file_store::claude::preview_claude_projects_fast(&folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Preview the project-level memories in a Claude export without writing anything to the DB.
#[tauri::command]
pub async fn preview_claude_project_memories(
    db_state: State<'_, DbState>,
    folder_path: String,
) -> Result<serde_json::Value, String> {
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::claude::preview_claude_project_memories(&conn, &folder_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Import project-level memories from a Claude export directly into target workspaces.
#[tauri::command]
pub async fn import_claude_project_memories(
    auth: State<'_, AuthState>,
    db_state: State<'_, DbState>,
    folder_path: String,
    targets: std::collections::HashMap<String, ClaudeImportDestination>,
) -> Result<serde_json::Value, String> {
    require_auth_for_destructive_ops(&auth, &db_state)?;
    let pool = db_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        chat_file_store::claude::import_claude_project_memories(&mut conn, &folder_path, targets)
    })
    .await
    .map_err(|e| e.to_string())?
}
