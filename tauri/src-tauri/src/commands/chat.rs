use tauri::State;

use crate::commands::chat_file::{ChatCryptoState, ChatsDirState};
use crate::commands::quick_search::QuickSearchRuntimeState;
use crate::commands::security::{require_auth_for_destructive_ops, AuthState};
use crate::db::DbState;
use crate::logging;
use crate::models::chat::{AddMessageRequest, ChatSession, CreateChatSessionRequest, Message};
use crate::services::chat_service;
use crate::services::chat_move_sync::{self, FileSyncStatus};
use crate::services::quick_search_service::{self, QuickSearchResult};

#[derive(Debug, serde::Deserialize)]
pub struct SearchChatSessionsRequest {
    pub workspace_id: String,
    pub query: String,
    pub folder_id: Option<String>,
    pub include_descendants: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
pub struct ListHistorySessionsRequest {
    /// `None` lists across every visible workspace.
    pub workspace_id: Option<String>,
    pub query: Option<String>,
    pub filter: Option<chat_service::HistoryFilter>,
    pub include_descendants: Option<bool>,
    pub limit: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
pub struct GetRelatedChatsRequest {
    pub workspace_id: String,
    pub session_id: Option<String>,
    pub tags: Vec<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, serde::Serialize)]
pub struct TokenUsageByDate {
    pub day: String,
    pub total_tokens: i64,
}

#[tauri::command]
pub async fn create_chat_session(
    state: State<'_, DbState>,
    req: CreateChatSessionRequest,
) -> Result<ChatSession, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::create_session(&conn, req)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_chat_sessions(
    state: State<'_, DbState>,
    workspace_id: String,
    folder_id: String,
    limit: Option<i64>,
    offset: Option<i64>,
    include_descendants: Option<bool>,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let conn = pool.get().map_err(|e| e.to_string())?;
        let result = chat_service::list_sessions(
            &conn,
            &workspace_id,
            &folder_id,
            limit,
            offset,
            include_descendants.unwrap_or(false),
        );
        let ms = started.elapsed().as_millis();
        if ms >= 16 {
            logging::log_debug(
                "perf",
                format!(
                    "list_chat_sessions {}ms count={}",
                    ms,
                    result.as_ref().map(|v| v.len()).unwrap_or(0)
                ),
            );
        }
        result
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn search_chat_sessions(
    state: State<'_, DbState>,
    req: SearchChatSessionsRequest,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::search_sessions(
            &conn,
            &req.workspace_id,
            req.folder_id.as_deref(),
            &req.query,
            req.include_descendants.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_history_sessions(
    state: State<'_, DbState>,
    req: ListHistorySessionsRequest,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::list_history_sessions(
            &conn,
            req.workspace_id.as_deref(),
            req.include_descendants.unwrap_or(false),
            req.query.as_deref().unwrap_or(""),
            req.filter.unwrap_or(chat_service::HistoryFilter::All),
            req.limit,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_chat_session(
    state: State<'_, DbState>,
    workspace_id: String,
    id: String,
) -> Result<Option<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::get_session(&conn, &workspace_id, &id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_chat_session_by_id(
    state: State<'_, DbState>,
    id: String,
) -> Result<Option<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::get_session_by_id(&conn, &id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_related_chats(
    state: State<'_, DbState>,
    req: GetRelatedChatsRequest,
) -> Result<Vec<QuickSearchResult>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let limit = req.limit.unwrap_or(5).clamp(1, 20);

        if req.tags.is_empty() {
            return Ok(vec![]);
        }

        // Quote every tag as an FTS5 phrase so multi-word tags (e.g. "state
        // management") and tags containing special chars (e.g. "c++") are safe.
        let fts_query: String = req
            .tags
            .iter()
            .filter_map(|tag| {
                let cleaned = tag.trim().replace('"', "");
                if cleaned.is_empty() {
                    None
                } else {
                    Some(format!("\"{}\"", cleaned))
                }
            })
            .collect::<Vec<_>>()
            .join(" OR ");

        if fts_query.is_empty() {
            return Ok(vec![]);
        }

        let workspace_ids = vec![req.workspace_id.clone()];
        quick_search_service::query_filtered(
            &conn,
            &fts_query,
            limit,
            Some(&workspace_ids),
            req.session_id.as_deref(),
            // Match on the chat title (kind "conversation") plus the AI-generated
            // conversation summary (kind "summary", whose body holds the summary
            // text). The conversation document's body is empty, so title-only
            // matching surfaced loosely-related chats; summaries are high-signal.
            // query_filtered dedups by session_id, so a chat matching via both its
            // title and summary still returns once.
            Some(&["conversation".to_string(), "summary".to_string()]),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_chat_session(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    workspace_id: String,
    id: String,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::soft_delete(&conn, &workspace_id, &id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn hard_delete_chat_session(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    workspace_id: String,
    id: String,
    chats_dir_state: State<'_, ChatsDirState>,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    let chats_dir = chats_dir_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::hard_delete(&conn, &workspace_id, &id, &chats_dir)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_deleted_chat_sessions(
    state: State<'_, DbState>,
    workspace_id: String,
    include_descendants: Option<bool>,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::list_deleted(&conn, &workspace_id, include_descendants.unwrap_or(false))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn restore_chat_session(
    state: State<'_, DbState>,
    workspace_id: String,
    id: String,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::restore(&conn, &workspace_id, &id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn empty_recycle_bin(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    workspace_id: String,
    chats_dir_state: State<'_, ChatsDirState>,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    let chats_dir = chats_dir_state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::empty_recycle_bin(&conn, &workspace_id, &chats_dir)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn move_chat_sessions(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    session_ids: Vec<String>,
    target_workspace_id: String,
    target_folder_id: Option<String>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
) -> Result<FileSyncStatus, String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::move_sessions(
            &conn,
            &session_ids,
            &target_workspace_id,
            target_folder_id.as_deref(),
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Request for batch cross-workspace move with optional folder structure preservation.
#[derive(Debug, serde::Deserialize)]
pub struct BatchMoveSessionsRequest {
    pub session_ids: Vec<String>,
    pub target_workspace_id: String,
    pub preserve_folder_structure: bool,
}

/// Maps source folder ID to newly created/matched destination folder ID.
#[derive(Debug, serde::Serialize, Default)]
pub struct BatchMoveSessionsResult {
    pub sessions_moved: usize,
    pub folders_created: Vec<String>,
    /// Map from source project ID to destination folder ID
    pub folder_mapping: std::collections::HashMap<String, String>,
    #[serde(flatten)]
    pub file_sync: FileSyncStatus,
}

/// Batch move sessions across workspaces in a single transaction.
/// When preserve_folder_structure is true, creates matching folders in the target workspace.
#[tauri::command]
pub async fn batch_move_sessions(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    req: BatchMoveSessionsRequest,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
) -> Result<BatchMoveSessionsResult, String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::batch_move_sessions(
            &conn,
            &req.session_ids,
            &req.target_workspace_id,
            req.preserve_folder_structure,
            &chats_dir,
            crypto_key.as_ref(),
        )
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(BatchMoveSessionsResult {
        sessions_moved: outcome.sessions_moved,
        folders_created: outcome.folders_created,
        folder_mapping: outcome.folder_mapping,
        file_sync: outcome.file_sync,
    })
}

#[tauri::command]
pub async fn retry_chat_file_sync(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    chats_dir_state: State<'_, ChatsDirState>,
    crypto: State<'_, ChatCryptoState>,
) -> Result<FileSyncStatus, String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    let chats_dir = chats_dir_state.0.clone();
    let crypto_key = crypto.0.lock().map_err(|e| e.to_string())?.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let _relocation = chat_move_sync::lock_relocations()?;
        Ok(chat_move_sync::sync_pending(&conn, &chats_dir, crypto_key.as_ref()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn add_message(
    state: State<'_, DbState>,
    quick_search_state: State<'_, QuickSearchRuntimeState>,
    req: AddMessageRequest,
) -> Result<Message, String> {
    let pool = state.0.clone();
    let workspace_id = req.workspace_id.clone();
    let message = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::add_message(&conn, req)
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Ok(mut preferred_workspace_id) = quick_search_state.preferred_workspace_id.lock() {
        *preferred_workspace_id = Some(workspace_id);
    }

    Ok(message)
}

#[tauri::command]
pub async fn get_messages(
    state: State<'_, DbState>,
    session_id: String,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Vec<Message>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let conn = pool.get().map_err(|e| e.to_string())?;
        let result = chat_service::get_messages(&conn, &session_id, limit, offset);
        let ms = started.elapsed().as_millis();
        if ms >= 16 {
            logging::log_debug(
                "perf",
                format!(
                    "get_messages {}ms count={}",
                    ms,
                    result.as_ref().map(|v| v.len()).unwrap_or(0)
                ),
            );
        }
        result
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn update_chat_session(
    state: State<'_, DbState>,
    workspace_id: String,
    id: String,
    title: Option<String>,
    is_pinned: Option<bool>,
    system_prompt: Option<String>,
    model_name: Option<String>,
    exclude_from_analytics: Option<bool>,
    is_unread: Option<bool>,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::update_session(
            &conn,
            &workspace_id,
            &id,
            title,
            is_pinned,
            system_prompt,
            model_name,
            exclude_from_analytics,
            is_unread,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_token_usage_by_date(
    state: State<'_, DbState>,
    workspace_id: String,
    days: Option<i64>,
) -> Result<Vec<TokenUsageByDate>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let rows = chat_service::get_token_usage_by_date(&conn, &workspace_id, days)?;
        Ok(rows
            .into_iter()
            .map(|(day, total_tokens)| TokenUsageByDate { day, total_tokens })
            .collect())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn touch_session_accessed(
    state: State<'_, DbState>,
    session_id: String,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::touch_accessed(&conn, &session_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_recent_sessions(
    state: State<'_, DbState>,
    workspace_id: String,
    limit: Option<i64>,
    include_descendants: Option<bool>,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::get_recent(
            &conn,
            &workspace_id,
            limit,
            include_descendants.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn refresh_message(
    state: State<'_, DbState>,
    session_id: String,
    message_id: String,
    model_id: String,
) -> Result<Message, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::refresh_message(&conn, &session_id, &message_id, &model_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_message_and_following(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    session_id: String,
    message_id: String,
) -> Result<usize, String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::delete_message_and_following(&conn, &session_id, &message_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_message_variants(
    state: State<'_, DbState>,
    message_id: String,
) -> Result<Vec<Message>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::get_message_variants(&conn, &message_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn count_sessions_per_child_workspace(
    state: State<'_, DbState>,
    parent_workspace_id: String,
) -> Result<std::collections::HashMap<String, i64>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::count_sessions_per_child_workspace(&conn, &parent_workspace_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Forks a session at `message_id` into a new session containing every message
/// before that point. Purely additive — the source session is left untouched,
/// so this does not go through the destructive-ops auth gate.
#[tauri::command]
pub async fn branch_chat_session(
    state: State<'_, DbState>,
    workspace_id: String,
    session_id: String,
    message_id: String,
    title: Option<String>,
) -> Result<ChatSession, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::branch_session(&mut conn, &workspace_id, &session_id, &message_id, title)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_session_branches(
    state: State<'_, DbState>,
    workspace_id: String,
    session_id: String,
) -> Result<Vec<ChatSession>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        chat_service::list_branches(&conn, &workspace_id, &session_id)
    })
    .await
    .map_err(|e| e.to_string())?
}
