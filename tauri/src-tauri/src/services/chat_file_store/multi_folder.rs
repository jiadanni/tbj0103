use std::collections::HashMap;
use std::path::Path;
use rusqlite::Connection;
use crate::commands::chat_file::validate_user_path;
use crate::services::chat_file_store::{
    self, discover_lmstudio_conversations, find_or_create_folder, parse_lmstudio_conversation,
    write_session_file, ChatCryptoKey,
};

pub fn import_multiple_folders(
    conn: &Connection,
    folder_paths: &[String],
    chats_dir: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<serde_json::Value, String> {
    if folder_paths.is_empty() {
        return Err("No folders selected".to_string());
    }

    let total_folder_count = folder_paths.len();
    let mut results = Vec::new();
    let mut total_imported = 0;
    let mut total_skipped = 0;
    let mut total_errors = 0;

    for folder_path in folder_paths {
        let folder = match validate_user_path(folder_path, true) {
            Ok(p) => p,
            Err(e) => {
                results.push(serde_json::json!({
                    "folder_path": folder_path,
                    "status": "error",
                    "message": e,
                }));
                total_errors += 1;
                continue;
            }
        };
        if !folder.is_dir() {
            results.push(serde_json::json!({
                "folder_path": folder_path,
                "status": "error",
                "message": format!("{} is not a directory", folder_path),
            }));
            continue;
        }

        // Use folder name as workspace name
        let workspace_name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Imported Chats")
            .to_string();

        // Try to discover .conversation.json files
        match discover_lmstudio_conversations(&folder) {
            Ok(conversations) => {
                if conversations.is_empty() {
                    results.push(serde_json::json!({
                        "folder_path": folder_path,
                        "workspace_name": workspace_name,
                        "status": "warning",
                        "message": "No .conversation.json files found",
                        "imported": 0,
                    }));
                    continue;
                }

                let now = chrono::Utc::now().to_rfc3339();
                let normalized_workspace_name = workspace_name.trim();

                // Check if workspace already exists
                let existing_workspace_id = conn
                    .query_row(
                        "SELECT id FROM workspaces WHERE lower(trim(name)) = lower(trim(?1)) LIMIT 1",
                        rusqlite::params![normalized_workspace_name],
                        |row| row.get::<_, String>(0),
                    )
                    .ok();

                let workspace_id = if let Some(id) = existing_workspace_id {
                    id
                } else {
                    let new_id = uuid::Uuid::new_v4().to_string();
                    if let Err(e) = conn.execute(
                        "INSERT INTO workspaces (id, name, description, prompt_instructions, topic_signature, created_at, updated_at)
                         VALUES (?1, ?2, '', '', '{}', ?3, ?3)",
                        rusqlite::params![new_id, workspace_name, now],
                    ) {
                        results.push(serde_json::json!({
                            "folder_path": folder_path,
                            "workspace_name": workspace_name,
                            "status": "error",
                            "message": format!("Failed to create workspace: {}", e),
                        }));
                        continue;
                    }
                    new_id
                };

                let mut folder_map: HashMap<String, String> = HashMap::new();
                let mut session_ids = Vec::new();
                let mut import_errors = Vec::new();
                let mut skipped = 0usize;

                const BATCH_SIZE: usize = 200;
                let mut uncommitted = 0usize;
                let mut tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;

                for conv in &conversations {
                    match std::fs::read(&conv.path) {
                        Ok(bytes) => match parse_lmstudio_conversation(&bytes) {
                            Ok(data) => {
                                let folder_id = if conv.subfolder.is_empty() {
                                    String::new()
                                } else if let Some(existing_folder_id) =
                                    folder_map.get(&conv.subfolder)
                                {
                                    existing_folder_id.clone()
                                } else {
                                    let folder_id = match find_or_create_folder(&tx, &workspace_id, &conv.subfolder, &now) {
                                        Ok(id) => id,
                                        Err(e) => {
                                            import_errors.push(format!("{}: Failed to create folder: {e}", conv.path.display()));
                                            continue;
                                        }
                                    };
                                    folder_map.insert(conv.subfolder.clone(), folder_id.clone());
                                    folder_id
                                };

                                // Check for duplicates
                                let duplicate: bool = tx.query_row(
                                    "SELECT 1 FROM chat_sessions WHERE workspace_id = ?1 AND folder_id = ?2 AND title = ?3 AND created_at = ?4 AND is_imported = 1 LIMIT 1",
                                    rusqlite::params![workspace_id, folder_id, data.title, data.created_at],
                                    |_| Ok(true),
                                ).unwrap_or(false);

                                if duplicate {
                                    skipped += 1;
                                    continue;
                                }

                                match chat_file_store::import_chat_data(
                                    &tx,
                                    &data,
                                    &workspace_id,
                                    &folder_id,
                                ) {
                                    Ok(sid) => session_ids.push(sid),
                                    Err(e) => import_errors.push(format!(
                                        "{}: {}",
                                        conv.path.display(),
                                        e
                                    )),
                                }

                                uncommitted += 1;
                                if uncommitted >= BATCH_SIZE {
                                    tx.commit().map_err(|e| e.to_string())?;
                                    tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                                    uncommitted = 0;
                                }
                            }
                            Err(e) => import_errors.push(format!("{}: {}", conv.path.display(), e)),
                        },
                        Err(e) => import_errors.push(format!("{}: {}", conv.path.display(), e)),
                    }
                }

                if uncommitted > 0 {
                    tx.commit().map_err(|e| e.to_string())?;
                } else {
                    let _ = tx.commit();
                }

                // Sync imported sessions to chat files
                for id in &session_ids {
                    let _ = write_session_file(
                        conn,
                        chats_dir,
                        id,
                        crypto_key,
                    );
                }

                total_imported += session_ids.len();
                total_skipped += skipped;
                total_errors += import_errors.len();

                results.push(serde_json::json!({
                    "folder_path": folder_path,
                    "workspace_id": workspace_id,
                    "workspace_name": workspace_name,
                    "status": "success",
                    "imported": session_ids.len(),
                    "skipped": skipped,
                    "folders_created": folder_map.len(),
                    "errors": import_errors.len(),
                }));
            }
            Err(e) => {
                results.push(serde_json::json!({
                    "folder_path": folder_path,
                    "status": "error",
                    "message": format!("Failed to scan folder: {}", e),
                }));
            }
        }
    }

    Ok(serde_json::json!({
        "total_folders": total_folder_count,
        "successful": results.iter().filter(|r| r.get("status").and_then(|s| s.as_str()) == Some("success")).count(),
        "total_imported": total_imported,
        "total_skipped": total_skipped,
        "total_errors": total_errors,
        "results": results,
    }))
}
