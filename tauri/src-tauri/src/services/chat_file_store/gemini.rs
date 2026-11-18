use std::collections::HashSet;
use std::path::Path;
use rusqlite::Connection;
use crate::commands::chat_file::validate_user_path;
use crate::services::chat_file_store::{
    self, find_or_create_folder, parse_gemini_takeout, write_session_file, ChatCryptoKey,
};

pub fn preview_gemini_takeout(file_path: &str) -> Result<serde_json::Value, String> {
    let html_file = validate_user_path(file_path, true)?;
    if !html_file.is_file() {
        return Err(format!("{} is not a file", file_path));
    }

    let html_bytes =
        std::fs::read(&html_file).map_err(|e| format!("Failed to read file: {}", e))?;
    let html = String::from_utf8_lossy(&html_bytes).to_string();

    let sessions = parse_gemini_takeout(&html)?;
    if sessions.is_empty() {
        let has_outer_cell = html.contains("outer-cell");
        let has_prompted = html.contains("Prompted") || html.contains("prompted");
        let has_content_cell = html.contains("content-cell");
        let file_len = html.len();
        return Err(format!(
            "No conversations found in the selected HTML file. \
             (file size: {} bytes, has outer-cell: {}, has content-cell: {}, has Prompted: {})",
            file_len, has_outer_cell, has_content_cell, has_prompted
        ));
    }

    let previews: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let first_user = s
                .messages
                .iter()
                .find(|m| m.role == "user")
                .map(|m| {
                    let chars: String = m.content.chars().take(280).collect();
                    chars
                })
                .unwrap_or_default();
            let messages: Vec<serde_json::Value> = s
                .messages
                .iter()
                .map(|m| serde_json::json!({ "role": m.role, "content": m.content }))
                .collect();
            serde_json::json!({
                "uuid": s.id,
                "name": s.title,
                "message_count": s.messages.len(),
                "created_at": s.created_at,
                "updated_at": s.updated_at,
                "first_user_message": first_user,
                "messages": messages,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "conversations": previews,
        "total": previews.len(),
    }))
}

pub fn import_gemini_takeout(
    conn: &Connection,
    file_path: &str,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    chats_dir: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<serde_json::Value, String> {
    let html_file = validate_user_path(file_path, true)?;
    if !html_file.is_file() {
        return Err(format!("{} is not a file", file_path));
    }

    let html_bytes =
        std::fs::read(&html_file).map_err(|e| format!("Failed to read file: {}", e))?;
    let html = String::from_utf8_lossy(&html_bytes).to_string();

    let sessions = parse_gemini_takeout(&html)?;
    if sessions.is_empty() {
        let has_outer_cell = html.contains("outer-cell");
        let has_prompted = html.contains("Prompted") || html.contains("prompted");
        let has_content_cell = html.contains("content-cell");
        let file_len = html.len();
        return Err(format!(
            "No Gemini conversations found in the selected HTML file. \
             (file size: {} bytes, has outer-cell: {}, has content-cell: {}, has Prompted: {})",
            file_len, has_outer_cell, has_content_cell, has_prompted
        ));
    }

    // Filter to selected IDs if provided
    let id_filter: Option<HashSet<&str>> = selected_ids
        .as_ref()
        .map(|ids| ids.iter().map(|s| s.as_str()).collect());

    let workspace_name = workspace_name.unwrap_or_else(|| "Gemini Apps".to_string());
    let now = chrono::Utc::now().to_rfc3339();

    let existing_workspace_id = conn
        .query_row(
            "SELECT id FROM workspaces WHERE lower(trim(name)) = lower(trim(?1)) LIMIT 1",
            rusqlite::params![workspace_name.trim()],
            |row| row.get::<_, String>(0),
        )
        .ok();

    let workspace_id = if let Some(id) = existing_workspace_id {
        id
    } else {
        let new_id = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO workspaces (id, name, description, prompt_instructions, topic_signature, created_at, updated_at)
             VALUES (?1, ?2, '', '', '{}', ?3, ?3)",
            rusqlite::params![new_id, workspace_name, now],
        ).map_err(|e| e.to_string())?;
        new_id
    };

    // Find or create subworkspace (folder) "Gemini"
    let folder_name = "Gemini";
    let folder_id = find_or_create_folder(conn, &workspace_id, folder_name, &now)?;

    let mut session_ids = Vec::new();
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    const BATCH_SIZE: usize = 200;
    let mut uncommitted = 0usize;
    let mut tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;

    for data in &sessions {
        // Skip if not in selection
        if let Some(ref filter) = id_filter {
            if !filter.contains(data.id.as_str()) {
                continue;
            }
        }

        // Duplicate detection: same title + created_at in same workspace & folder
        let duplicate: bool = tx.query_row(
            "SELECT 1 FROM chat_sessions WHERE workspace_id = ?1 AND folder_id = ?2 AND title = ?3 AND created_at = ?4 AND is_imported = 1 LIMIT 1",
            rusqlite::params![workspace_id, folder_id, data.title, data.created_at],
            |_| Ok(true),
        ).unwrap_or(false);

        if duplicate {
            skipped += 1;
            continue;
        }

        match chat_file_store::import_chat_data(&tx, data, &workspace_id, &folder_id) {
            Ok(sid) => session_ids.push(sid),
            Err(e) => errors.push(format!("{}: {e}", data.title)),
        }

        uncommitted += 1;
        if uncommitted >= BATCH_SIZE {
            tx.commit().map_err(|e| e.to_string())?;
            tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            uncommitted = 0;
        }
    }

    if uncommitted > 0 {
        tx.commit().map_err(|e| e.to_string())?;
    } else {
        let _ = tx.commit();
    }

    // Write to disk for file-based consistency
    for id in &session_ids {
        let _ = write_session_file(conn, chats_dir, id, crypto_key);
    }

    Ok(serde_json::json!({
        "imported_sessions": session_ids.len(),
        "imported_messages": sessions.iter().map(|s| s.messages.len()).sum::<usize>(),
        "skipped": skipped,
        "workspace_id": workspace_id,
        "workspace_name": workspace_name,
        "folder_id": folder_id,
        "errors": errors.len(),
        "error_messages": errors.iter().take(10).cloned().collect::<Vec<_>>(),
    }))
}
