use std::collections::HashSet;
use std::path::Path;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use crate::commands::chat_file::validate_user_path;
use crate::services::chat_file_store::{
    self, discover_chatgpt_files, parse_gpt_conversation, write_session_file,
    ChatCryptoKey, ChatFileMessage, GptConversation, GptConversationPreview,
    GptPreviewMessage, GptPreviewResponse,
};

pub fn compute_chat_content_hash(messages: &[ChatFileMessage]) -> String {
    let mut hasher = Sha256::new();
    for msg in messages {
        hasher.update(msg.role.as_bytes());
        hasher.update(msg.content.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub fn preview_chatgpt_folder(folder_path: &str) -> Result<GptPreviewResponse, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err(format!("{} is not a folder.", folder_path));
    }

    let file_paths = discover_chatgpt_files(&folder)?;
    if file_paths.is_empty() {
        return Err(
            "No conversations.json or conversations-*.json files found in the selected folder."
                .to_string(),
        );
    }

    let mut previews = Vec::new();
    for path in file_paths {
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        let conversations: Vec<GptConversation> =
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))?;

        for conv in conversations {
            if let Ok(chat_data) = parse_gpt_conversation(&conv) {
                let first_user = chat_data
                    .messages
                    .iter()
                    .find(|m| m.role == "user")
                    .map(|m| {
                        let chars: String = m.content.chars().take(280).collect();
                        chars
                    })
                    .unwrap_or_default();

                let messages: Vec<GptPreviewMessage> = chat_data
                    .messages
                    .iter()
                    .map(|m| GptPreviewMessage {
                        role: m.role.clone(),
                        content: m.content.clone(),
                    })
                    .collect();

                previews.push(GptConversationPreview {
                    uuid: conv.id.clone(),
                    name: chat_data.title,
                    message_count: chat_data.messages.len(),
                    created_at: chat_data.created_at,
                    updated_at: chat_data.updated_at,
                    first_user_message: first_user,
                    messages,
                });
            }
        }
    }

    let total = previews.len();
    Ok(GptPreviewResponse {
        conversations: previews,
        total,
    })
}

pub fn import_chatgpt_folder(
    conn: &Connection,
    folder_path: &str,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    chats_dir: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err(format!("{} is not a folder.", folder_path));
    }

    let file_paths = discover_chatgpt_files(&folder)?;
    if file_paths.is_empty() {
        return Err("No conversations.json or conversations-*.json files found in the selected folder.".to_string());
    }

    let id_filter: Option<HashSet<String>> = selected_ids.map(|ids| ids.into_iter().collect());

    let mut all_conversations = Vec::new();
    for path in file_paths {
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        let conversations: Vec<GptConversation> = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))?;
        all_conversations.extend(conversations);
    }

    let resolved_workspace_id = if let Some(wid) = workspace_id {
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM workspaces WHERE id = ?1",
                rusqlite::params![wid],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !exists {
            return Err(format!("Workspace {} not found", wid));
        }
        wid
    } else if let Some(wname) = workspace_name {
        let wname_trimmed = wname.trim();
        if wname_trimmed.is_empty() {
            return Err("Workspace name cannot be empty".to_string());
        }
        let existing_id: Option<String> = conn
            .query_row(
                "SELECT id FROM workspaces WHERE lower(trim(name)) = lower(trim(?1)) LIMIT 1",
                rusqlite::params![wname_trimmed],
                |row| row.get(0),
            )
            .ok();

        if let Some(id) = existing_id {
            id
        } else {
            let new_id = uuid::Uuid::new_v4().to_string();
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO workspaces (id, name, description, prompt_instructions, topic_signature, created_at, updated_at)
                 VALUES (?1, ?2, '', '', '{}', ?3, ?3)",
                rusqlite::params![new_id, wname_trimmed, now],
            )
            .map_err(|e| e.to_string())?;
            new_id
        }
    } else {
        return Err("Either workspace_id or workspace_name must be provided".to_string());
    };

    let mut session_ids = Vec::new();
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    let mut existing_title_created: HashSet<(String, String)> = HashSet::new();
    let mut existing_title_hashes: HashSet<(String, String)> = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT cs.id, cs.title, cs.created_at, m.role, m.content
                 FROM chat_sessions cs
                 LEFT JOIN messages m ON m.session_id = cs.id
                 WHERE cs.workspace_id = ?1 AND cs.is_imported = 1
                 ORDER BY cs.id, m.created_at ASC",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![resolved_workspace_id])
            .map_err(|e| e.to_string())?;

        let mut current_sid: Option<String> = None;
        let mut current_title = String::new();
        let mut current_msgs: Vec<ChatFileMessage> = Vec::new();

        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let sid: String = row.get(0).map_err(|e| e.to_string())?;
            let title: String = row.get(1).map_err(|e| e.to_string())?;
            let created_at: String = row.get(2).map_err(|e| e.to_string())?;
            let role: Option<String> = row.get(3).map_err(|e| e.to_string())?;
            let content: Option<String> = row.get(4).map_err(|e| e.to_string())?;

            if current_sid.as_deref() != Some(sid.as_str()) {
                if current_sid.is_some() {
                    let h = compute_chat_content_hash(&current_msgs);
                    existing_title_hashes.insert((current_title.clone(), h));
                    current_msgs.clear();
                }
                existing_title_created.insert((title.clone(), created_at));
                current_sid = Some(sid);
                current_title = title;
            }
            if let (Some(role), Some(content)) = (role, content) {
                current_msgs.push(ChatFileMessage {
                    id: String::new(),
                    role,
                    content,
                    model: None,
                    tokens_used: None,
                    duration_ms: None,
                    timestamp: String::new(),
                });
            }
        }
        if current_sid.is_some() {
            let h = compute_chat_content_hash(&current_msgs);
            existing_title_hashes.insert((current_title, h));
        }
    }

    const BATCH_SIZE: usize = 200;
    let mut uncommitted = 0usize;
    let mut tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;

    for conv in all_conversations {
        if let Some(ref filter) = id_filter {
            if !filter.contains(&conv.id) {
                continue;
            }
        }

        match parse_gpt_conversation(&conv) {
            Ok(chat_data) => {
                let incoming_hash = compute_chat_content_hash(&chat_data.messages);
                let duplicate = existing_title_created
                    .contains(&(chat_data.title.clone(), chat_data.created_at.clone()))
                    || existing_title_hashes
                        .contains(&(chat_data.title.clone(), incoming_hash.clone()));

                if duplicate {
                    skipped += 1;
                    continue;
                }

                match chat_file_store::import_chat_data(&tx, &chat_data, &resolved_workspace_id, "") {
                    Ok(sid) => {
                        existing_title_created
                            .insert((chat_data.title.clone(), chat_data.created_at.clone()));
                        existing_title_hashes.insert((chat_data.title.clone(), incoming_hash));
                        session_ids.push(sid);
                    }
                    Err(e) => {
                        errors.push(format!("{}: {e}", chat_data.title));
                    }
                }

                uncommitted += 1;
                if uncommitted >= BATCH_SIZE {
                    tx.commit().map_err(|e| e.to_string())?;
                    tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                    uncommitted = 0;
                }
            }
            Err(e) => {
                errors.push(format!("{}: {e}", conv.title.unwrap_or_else(|| "Untitled".to_string())));
            }
        }
    }

    if uncommitted > 0 {
        tx.commit().map_err(|e| e.to_string())?;
    } else {
        let _ = tx.commit();
    }

    // Write to disk for file-based consistency (best-effort)
    for id in &session_ids {
        let _ = write_session_file(conn, chats_dir, id, crypto_key);
    }

    Ok(serde_json::json!({
        "imported_sessions": session_ids.len(),
        "skipped": skipped,
        "workspace_id": resolved_workspace_id,
        "errors": errors.len(),
        "error_messages": errors.iter().take(10).cloned().collect::<Vec<_>>(),
    }))
}
