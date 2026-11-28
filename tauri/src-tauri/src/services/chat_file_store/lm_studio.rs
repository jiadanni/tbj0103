use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use rusqlite::Connection;
use serde::Serialize;
use crate::commands::chat_file::validate_user_path;
use crate::services::chat_file_store::{
    self, discover_lmstudio_conversations, find_or_create_folder, parse_lmstudio_conversation,
    reconcile_chat_data, write_session_file, ChatCryptoKey, ReconcileOutcome,
};

#[derive(Serialize)]
pub struct LmStudioConversationPreview {
    pub uuid: String,
    pub name: String,
    pub message_count: usize,
    pub created_at: String,
    pub updated_at: String,
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
    pub source_path: String,
}

#[derive(Serialize)]
pub struct LmStudioFolderPreview {
    pub uuid: String,
    pub name: String,
    pub conversation_count: usize,
    pub message_count: usize,
}

pub fn lmstudio_preview_id(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn lmstudio_selection_matches(
    preview_id: &str,
    subfolder: &str,
    selected_ids: Option<&HashSet<&str>>,
    selected_folder_ids: Option<&HashSet<&str>>,
) -> bool {
    if let Some(filter) = selected_ids {
        if !filter.contains(preview_id) {
            return false;
        }
    }

    if let Some(filter) = selected_folder_ids {
        if !subfolder.is_empty() && !filter.contains(subfolder) {
            return false;
        }
    }

    true
}

pub fn preview_lmstudio_folder(folder_path: &str) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err(format!("{} is not a directory", folder_path));
    }

    let conversations = discover_lmstudio_conversations(&folder)?;
    if conversations.is_empty() {
        return Err("No .conversation.json files found in the selected folder.".to_string());
    }

    let mut previews = Vec::new();
    let mut folder_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut errors = Vec::new();

    for conv in &conversations {
        let preview_id = lmstudio_preview_id(&folder, &conv.path);
        match std::fs::read(&conv.path) {
            Ok(bytes) => match parse_lmstudio_conversation(&bytes) {
                Ok(data) => {
                    let folder_id = (!conv.subfolder.is_empty()).then(|| conv.subfolder.clone());
                    let folder_name = folder_id.clone();
                    let message_count = data.messages.len();

                    if let Some(folder_key) = folder_id.as_ref() {
                        let entry = folder_counts.entry(folder_key.clone()).or_insert((0, 0));
                        entry.0 += 1;
                        entry.1 += message_count;
                    }

                    previews.push(LmStudioConversationPreview {
                        uuid: preview_id.clone(),
                        name: data.title,
                        message_count,
                        created_at: data.created_at,
                        updated_at: data.updated_at,
                        folder_id,
                        folder_name,
                        source_path: preview_id,
                    });
                }
                Err(e) => errors.push(format!("{preview_id}: {e}")),
            },
            Err(e) => errors.push(format!("{preview_id}: {e}")),
        }
    }

    if previews.is_empty() {
        let mut message =
            "LM Studio scan found conversation files, but none contained importable messages."
                .to_string();
        if !errors.is_empty() {
            let sample = errors
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            message.push_str("\n\nExamples:\n");
            message.push_str(&sample);
            if errors.len() > 3 {
                message.push_str(&format!("\n… and {} more.", errors.len() - 3));
            }
        }
        return Err(message);
    }

    previews.sort_by(|left, right| {
        left.folder_name
            .cmp(&right.folder_name)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.created_at.cmp(&right.created_at))
            .then_with(|| left.uuid.cmp(&right.uuid))
    });

    let folders = folder_counts
        .into_iter()
        .map(
            |(name, (conversation_count, message_count))| LmStudioFolderPreview {
                uuid: name.clone(),
                name,
                conversation_count,
                message_count,
            },
        )
        .collect::<Vec<_>>();

    Ok(serde_json::json!({
        "conversations": previews,
        "total": previews.len(),
        "folders": folders,
        "errors": errors.len(),
        "error_messages": errors.iter().take(10).cloned().collect::<Vec<_>>(),
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn import_lmstudio_folder(
    conn: &Connection,
    folder_path: &str,
    workspace_name: Option<String>,
    selected_ids: Option<Vec<String>>,
    selected_folder_ids: Option<Vec<String>>,
    merge_existing: bool,
    clone_edited: bool,
    chats_dir: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err(format!("{} is not a directory", folder_path));
    }

    // Use override name if provided, otherwise root folder name.
    let workspace_name = workspace_name.unwrap_or_else(|| {
        folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Imported Chats")
            .to_string()
    });

    // Discover all conversation files with their subfolder names
    let conversations = discover_lmstudio_conversations(&folder)?;
    if conversations.is_empty() {
        return Err("No .conversation.json files found in the selected folder.".to_string());
    }

    let selected_id_filter: Option<HashSet<&str>> = selected_ids
        .as_ref()
        .map(|ids| ids.iter().map(|id| id.as_str()).collect());
    let selected_folder_filter: Option<HashSet<&str>> = selected_folder_ids
        .as_ref()
        .map(|ids| ids.iter().map(|id| id.as_str()).collect());

    let now = chrono::Utc::now().to_rfc3339();
    let normalized_workspace_name = workspace_name.trim();
    let existing_workspace_id = conn
        .query_row(
            "SELECT id FROM workspaces WHERE lower(trim(name)) = lower(trim(?1)) LIMIT 1",
            rusqlite::params![normalized_workspace_name],
            |row| row.get::<_, String>(0),
        )
        .ok();

    let mut workspace_id: Option<String> = existing_workspace_id;
    let mut created_workspace = false;

    // Build folder map lazily: subfolder name -> folder ID.
    let mut folder_map: HashMap<String, String> = HashMap::new();

    let mut session_ids = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = 0usize;
    let mut appended_messages = 0usize;
    let mut appended_sessions = 0usize;
    let mut cloned = 0usize;
    let mut matched_selection = 0usize;

    const BATCH_SIZE: usize = 200;
    let mut uncommitted = 0usize;
    let mut tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;

    for conv in &conversations {
        let preview_id = lmstudio_preview_id(&folder, &conv.path);
        if !lmstudio_selection_matches(
            &preview_id,
            &conv.subfolder,
            selected_id_filter.as_ref(),
            selected_folder_filter.as_ref(),
        ) {
            continue;
        }

        matched_selection += 1;
        match std::fs::read(&conv.path) {
            Ok(bytes) => match parse_lmstudio_conversation(&bytes) {
                Ok(data) => {
                    let current_workspace_id = if let Some(id) = &workspace_id {
                        id.clone()
                    } else {
                        let new_workspace_id = uuid::Uuid::new_v4().to_string();
                        tx.execute(
                            "INSERT INTO workspaces (id, name, description, prompt_instructions, topic_signature, created_at, updated_at)
                             VALUES (?1, ?2, '', '', '{}', ?3, ?3)",
                            rusqlite::params![new_workspace_id, workspace_name, now],
                        ).map_err(|e| e.to_string())?;
                        created_workspace = true;
                        workspace_id = Some(new_workspace_id.clone());
                        new_workspace_id
                    };

                    let folder_id = if conv.subfolder.is_empty() {
                        String::new()
                    } else if let Some(existing_folder_id) = folder_map.get(&conv.subfolder) {
                        existing_folder_id.clone()
                    } else {
                        let folder_id = match find_or_create_folder(&tx, &current_workspace_id, &conv.subfolder, &now) {
                            Ok(id) => id,
                            Err(e) => {
                                errors.push(format!("{}: Failed to create folder: {e}", conv.path.display()));
                                continue;
                            }
                        };
                        folder_map.insert(conv.subfolder.clone(), folder_id.clone());
                        folder_id
                    };

                    // Find existing imported chat with same title + created_at in same workspace/folder.
                    let existing_session_id: Option<String> = tx.query_row(
                        "SELECT id FROM chat_sessions WHERE workspace_id = ?1 AND folder_id = ?2 AND title = ?3 AND created_at = ?4 AND is_imported = 1 LIMIT 1",
                        rusqlite::params![current_workspace_id, folder_id, data.title, data.created_at],
                        |row| row.get::<_, String>(0),
                    ).ok();

                    if let Some(existing) = existing_session_id {
                        if !merge_existing {
                            skipped += 1;
                            continue;
                        }
                        match reconcile_chat_data(&tx, &data, &existing) {
                            Ok(ReconcileOutcome::Identical) => {
                                skipped += 1;
                                continue;
                            }
                            Ok(ReconcileOutcome::Appended { new }) => {
                                appended_messages += new;
                                appended_sessions += 1;
                                session_ids.push(existing);
                                uncommitted += 1;
                                if uncommitted >= BATCH_SIZE {
                                    tx.commit().map_err(|e| e.to_string())?;
                                    tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                                    uncommitted = 0;
                                }
                                continue;
                            }
                            Ok(ReconcileOutcome::Edited) => {
                                if !clone_edited {
                                    skipped += 1;
                                    continue;
                                }
                                cloned += 1;
                            }
                            Err(e) => {
                                errors.push(format!("{}: reconcile failed: {e}", conv.path.display()));
                                continue;
                            }
                        }
                    }

                    match chat_file_store::import_chat_data(&tx, &data, &current_workspace_id, &folder_id) {
                        Ok(sid) => session_ids.push(sid),
                        Err(e) => errors.push(format!("{}: {e}", conv.path.display())),
                    }

                    uncommitted += 1;
                    if uncommitted >= BATCH_SIZE {
                        tx.commit().map_err(|e| e.to_string())?;
                        tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                        uncommitted = 0;
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", conv.path.display())),
            },
            Err(e) => errors.push(format!("{}: {e}", conv.path.display())),
        }
    }

    tx.commit().map_err(|e| e.to_string())?;

    if matched_selection == 0 {
        return Err("No conversations were selected for import.".to_string());
    }

    // Sync imported sessions to chat files (best-effort)
    for id in &session_ids {
        let _ = write_session_file(conn, chats_dir, id, crypto_key);
    }

    if session_ids.is_empty() && skipped == 0 {
        if created_workspace {
            if let Some(ref ws_id) = workspace_id {
                let _ = conn.execute(
                    "DELETE FROM workspaces WHERE id = ?1",
                    rusqlite::params![ws_id],
                );
            }
        }

        let mut message =
            "LM Studio import found conversation files, but none contained importable messages."
                .to_string();
        if !errors.is_empty() {
            let sample = errors
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            message.push_str("\n\nExamples:\n");
            message.push_str(&sample);
            if errors.len() > 3 {
                message.push_str(&format!("\n… and {} more.", errors.len() - 3));
            }
        }
        return Err(message);
    }

    Ok(serde_json::json!({
        "imported": session_ids.len(),
        "skipped": skipped,
        "appended_sessions": appended_sessions,
        "appended_messages": appended_messages,
        "cloned": cloned,
        "workspace_id": workspace_id.unwrap_or_default(),
        "workspace_name": workspace_name,
        "folders_created": folder_map.len(),
        "errors": errors.len(),
        "error_messages": errors.iter().take(10).cloned().collect::<Vec<_>>(),
    }))
}
