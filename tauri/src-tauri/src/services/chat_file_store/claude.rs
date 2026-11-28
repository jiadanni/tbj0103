use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use rusqlite::Connection;
use serde::Deserialize;
use crate::commands::chat_file::validate_user_path;
use crate::services::chat_file_store::{
    self, account_memory::account_link_key, claude_v2, claude_v2_match,
    import_links::{self, SOURCE_CLAUDE}, write_session_file, ChatCryptoKey,
};

#[derive(Debug, Clone, Deserialize)]
pub struct ClaudeImportDestination {
    #[serde(alias = "workspaceId")]
    pub workspace_id: String,
    #[serde(alias = "folderId")]
    pub folder_id: String,
}

pub fn detect_claude_format(folder_path: &str) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }
    let has_projects_dir = folder.join("projects").is_dir();
    let has_projects_json = folder.join("projects.json").is_file();
    let has_conversations = folder.join("conversations.json").is_file();

    let memories_source = claude_v2::find_memories_source(&folder);
    let has_memories_dir = matches!(
        memories_source,
        Some(claude_v2::MemoriesSource::Directory(_))
    );

    let format = if has_projects_dir && has_memories_dir {
        "v3"
    } else if has_projects_dir {
        "v2"
    } else if has_projects_json || has_conversations {
        "legacy"
    } else {
        return Err(
            "Selected folder is not a recognised Claude Desktop export. \
             Looking for conversations.json and either projects.json or a projects/ directory. \
             If you have a set of export .zip files, unpack them into a single folder first."
                .to_string(),
        );
    };

    let has_split_parts = std::fs::read_dir(&folder)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.rsplit_once('-'))
                    .and_then(|(_, tail)| tail.split('.').next())
                    .is_some_and(|part| part.len() == 3 && part.chars().all(|c| c.is_ascii_digit()) && part != "000")
            })
        })
        .unwrap_or(false);

    Ok(serde_json::json!({
        "format": format,
        "files_found": {
            "conversations": has_conversations,
            "projects": has_projects_json || has_projects_dir,
            "memories": memories_source.is_some(),
        },
        "has_split_parts": has_split_parts,
    }))
}

pub fn read_match_strictness(conn: &Connection) -> (String, f32) {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'import.match_strictness'",
            [],
            |row| row.get(0),
        )
        .ok();
    let strictness: String = raw
        .and_then(|v| serde_json::from_str::<String>(&v).ok())
        .unwrap_or_else(|| "balanced".to_string());
    let margin = claude_v2_match::margin_for_strictness(&strictness);
    (strictness, margin)
}

pub fn preview_claude_files(
    conn: &Connection,
    folder_path: &str,
    include_conversations: bool,
    include_projects: bool,
    include_memories: bool,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let all_links = import_links::load_links(conn, SOURCE_CLAUDE)?;
    let known_destinations = import_links::load_destinations(conn, SOURCE_CLAUDE)?;
    let (match_strictness, match_margin) = read_match_strictness(conn);
    let orphans_dest = known_destinations.get(import_links::ORPHANS_KEY);

    let is_v2 = folder.join("projects").is_dir();
    let scan_started = std::time::Instant::now();

    if is_v2 {
        let project_name_map = claude_v2::load_v2_project_name_map(&folder);

        let (convs_by_project, design_skips) = if include_conversations || include_projects {
            claude_v2::preview_v2_design_chats(&folder)?
        } else {
            (HashMap::new(), claude_v2::DesignChatSkips::default())
        };

        let convs_started = std::time::Instant::now();
        let (orphan_conversations, skipped_empty_orphans) =
            if include_conversations && folder.join("conversations.json").is_file() {
                let bytes = std::fs::read(folder.join("conversations.json"))
                    .map_err(|e| format!("Failed to read conversations.json: {e}"))?;
                chat_file_store::preview_claude_conversations(&bytes)?
            } else {
                (Vec::new(), 0)
            };
        let skipped_empty = design_skips.empty + skipped_empty_orphans;
        let skipped_unreadable = design_skips.unreadable;
        let convs_ms = convs_started.elapsed().as_millis();

        let (memory_uuids, memories) = {
            let (uuids, preview) = claude_v2::parse_v2_memories(&folder, &project_name_map)?;
            if include_memories {
                (uuids, preview)
            } else {
                (
                    uuids,
                    chat_file_store::ClaudeMemoryPreview {
                        conversations_memory: String::new(),
                        folder_memories: Vec::new(),
                    },
                )
            }
        };

        let projects = if include_projects {
            claude_v2::preview_v2_projects(&folder, &memory_uuids, &convs_by_project)?
        } else {
            Vec::new()
        };

        let orphan_count = orphan_conversations.len();
        let memories_by_project: HashMap<String, String> = memories
            .folder_memories
            .iter()
            .map(|m| (m.project_uuid.clone(), m.memory.clone()))
            .collect();

        let mut linked_conversations = HashMap::new();
        let mut linked_unassigned = HashMap::new();
        for conv in &orphan_conversations {
            if let Some(info) = all_links.get(&conv.uuid) {
                if import_links::is_unassigned_location(info, orphans_dest) {
                    linked_unassigned.insert(conv.uuid.clone(), info.clone());
                } else {
                    linked_conversations.insert(conv.uuid.clone(), info.clone());
                }
            }
        }
        for convs in convs_by_project.values() {
            for conv in convs {
                if let Some(info) = all_links.get(&conv.uuid) {
                    linked_conversations.insert(conv.uuid.clone(), info.clone());
                }
            }
        }

        let unlinked_orphans: Vec<_> = orphan_conversations
            .iter()
            .filter(|c| !linked_conversations.contains_key(&c.uuid))
            .cloned()
            .collect();
        let suggestions = if include_conversations && !projects.is_empty() {
            let match_projects = claude_v2_match::recap_textless_projects(
                &projects,
                &memories_by_project,
                &convs_by_project,
            );
            claude_v2_match::suggest_project_for_conversations_with_options(
                &unlinked_orphans,
                &match_projects,
                &memories_by_project,
                &HashMap::new(),
                match_margin,
            )
        } else {
            Vec::new()
        };

        eprintln!(
            "[import] claude scan: {} conversations parsed in {}ms, {} projects, total {}ms",
            orphan_count,
            convs_ms,
            projects.len(),
            scan_started.elapsed().as_millis()
        );

        Ok(serde_json::json!({
            "format": if matches!(
                claude_v2::find_memories_source(&folder),
                Some(claude_v2::MemoriesSource::Directory(_))
            ) { "v3" } else { "v2" },
            "folders": projects,
            "conversations_by_project": convs_by_project,
            "orphan_conversations": orphan_conversations,
            "orphan_count": orphan_count,
            "skipped_empty": skipped_empty,
            "skipped_unreadable": skipped_unreadable,
            "memories": if include_memories { Some(memories) } else { None },
            "memories_by_project": if include_memories { Some(memories_by_project) } else { None },
            "suggestions": suggestions,
            "linked_conversations": linked_conversations,
            "linked_unassigned": linked_unassigned,
            "known_destinations": known_destinations,
            "match_strictness": match_strictness,
            "files_found": {
                "conversations": folder.join("conversations.json").is_file(),
                "projects": folder.join("projects").is_dir(),
                "memories": folder.join("memories.json").is_file(),
            }
        }))
    } else {
        let read_file = |name: &str| -> Result<Option<Vec<u8>>, String> {
            let p = folder.join(name);
            if p.is_file() {
                std::fs::read(&p)
                    .map(Some)
                    .map_err(|e| format!("Failed to read {}: {}", p.display(), e))
            } else {
                Ok(None)
            }
        };

        let convs_started = std::time::Instant::now();
        let (conversations, skipped_empty) = if include_conversations {
            if let Some(bytes) = read_file("conversations.json")? {
                chat_file_store::preview_claude_conversations(&bytes)?
            } else {
                (Vec::new(), 0)
            }
        } else {
            (Vec::new(), 0)
        };
        let convs_ms = convs_started.elapsed().as_millis();

        let projects_raw = if include_projects {
            read_file("projects.json")?
        } else {
            None
        };
        let projects = if let Some(bytes) = &projects_raw {
            chat_file_store::preview_claude_projects(bytes)?
        } else {
            Vec::new()
        };

        let memories_raw = if include_memories {
            read_file("memories.json")?
        } else {
            None
        };
        let memories = if let Some(bytes) = &memories_raw {
            Some(chat_file_store::preview_claude_memories(
                bytes,
                projects_raw.as_deref(),
            )?)
        } else {
            None
        };

        let memories_by_project: HashMap<String, String> = memories
            .as_ref()
            .map(|m| {
                m.folder_memories
                    .iter()
                    .map(|fm| (fm.project_uuid.clone(), fm.memory.clone()))
                    .collect()
            })
            .unwrap_or_default();

        let mut linked_conversations = HashMap::new();
        let mut linked_unassigned = HashMap::new();
        for conv in &conversations {
            if let Some(info) = all_links.get(&conv.uuid) {
                if import_links::is_unassigned_location(info, orphans_dest) {
                    linked_unassigned.insert(conv.uuid.clone(), info.clone());
                } else {
                    linked_conversations.insert(conv.uuid.clone(), info.clone());
                }
            }
        }

        let unlinked_conversations: Vec<_> = conversations
            .iter()
            .filter(|c| !linked_conversations.contains_key(&c.uuid))
            .cloned()
            .collect();
        let suggestions = if include_conversations && !projects.is_empty() {
            claude_v2_match::suggest_project_for_conversations_with_options(
                &unlinked_conversations,
                &projects,
                &memories_by_project,
                &HashMap::new(),
                match_margin,
            )
        } else {
            Vec::new()
        };

        eprintln!(
            "[import] claude scan (legacy): {} conversations parsed in {}ms, {} projects, total {}ms",
            conversations.len(),
            convs_ms,
            projects.len(),
            scan_started.elapsed().as_millis()
        );

        Ok(serde_json::json!({
            "format": "legacy",
            "folders": projects,
            "conversations_by_project": serde_json::json!({}),
            "orphan_conversations": conversations,
            "orphan_count": conversations.len(),
            "skipped_empty": skipped_empty,
            "skipped_unreadable": 0,
            "memories": memories,
            "memories_by_project": if include_memories { Some(memories_by_project) } else { None },
            "suggestions": suggestions,
            "linked_conversations": linked_conversations,
            "linked_unassigned": linked_unassigned,
            "known_destinations": known_destinations,
            "match_strictness": match_strictness,
            "files_found": {
                "conversations": folder.join("conversations.json").is_file(),
                "projects": folder.join("projects.json").is_file(),
                "memories": folder.join("memories.json").is_file(),
            }
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn import_claude_files(
    conn: &mut Connection,
    folder_path: &str,
    folder_mappings: HashMap<String, ClaudeImportDestination>,
    project_memory_targets: HashMap<String, ClaudeImportDestination>,
    orphans_destination: Option<ClaudeImportDestination>,
    selected_conversation_ids: Option<Vec<String>>,
    selected_project_ids: Option<Vec<String>>,
    chat_project_overrides: Option<HashMap<String, String>>,
    merge_existing: bool,
    clone_edited: bool,
    restore_destinations: bool,
    project_name_overrides: Option<HashMap<String, String>>,
    chats_dir: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let is_v2 = folder.join("projects").is_dir();
    let now = chrono::Utc::now().to_rfc3339();

    let links = import_links::load_links(conn, SOURCE_CLAUDE)?;

    let mut session_ids = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = 0usize;
    let mut appended_sessions = 0usize;
    let mut appended_messages = 0usize;
    let mut cloned = 0usize;
    let mut linked = 0usize;
    let mut moved_back = 0usize;
    let mut reassigned = 0usize;

    let overrides = chat_project_overrides.unwrap_or_default();

    let mut all_chats: Vec<(chat_file_store::ChatFileData, Option<String>)> = Vec::new();
    if is_v2 {
        let proj_ids: Vec<String> =
            selected_project_ids.unwrap_or_else(|| folder_mappings.keys().cloned().collect());
        let design_chats = claude_v2::parse_v2_design_chats_filtered(&folder, &[])?;
        for (data, project_uuid) in design_chats {
            if let Some(uuid) = project_uuid.as_deref() {
                if !proj_ids.contains(&uuid.to_string()) {
                    continue;
                }
            }
            all_chats.push((data, project_uuid));
        }

        let conv_path = folder.join("conversations.json");
        if conv_path.is_file()
            && (orphans_destination.is_some() || !overrides.is_empty() || !links.is_empty())
        {
            let bytes = std::fs::read(&conv_path)
                .map_err(|e| format!("Failed to read conversations.json: {e}"))?;
            let orphans = chat_file_store::parse_claude_conversations_filtered(
                &bytes,
                selected_conversation_ids.as_deref().unwrap_or(&[]),
            )?;
            for (data, _) in orphans {
                all_chats.push((data, None));
            }
        }
    } else {
        let conv_path = folder.join("conversations.json");
        if conv_path.is_file() {
            let bytes = std::fs::read(&conv_path)
                .map_err(|e| format!("Failed to read conversations.json: {e}"))?;
            let convs = chat_file_store::parse_claude_conversations_filtered(
                &bytes,
                selected_conversation_ids.as_deref().unwrap_or(&[]),
            )?;
            all_chats.extend(convs);
        }
    }

    type DedupCandidates = HashMap<(String, String), Vec<(String, String, String)>>;
    let mut candidates: DedupCandidates = HashMap::new();
    {
        let unlinked_times: Vec<&str> = {
            let mut set = BTreeSet::new();
            for (data, _) in &all_chats {
                if !links.contains_key(&data.id) {
                    set.insert(data.created_at.as_str());
                }
            }
            set.into_iter().collect()
        };
        for chunk in unlinked_times.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, workspace_id, folder_id, title, created_at FROM chat_sessions
                 WHERE is_imported = 1 AND is_deleted = 0 AND created_at IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (sid, ws, fid, title, created) = row.map_err(|e| e.to_string())?;
                candidates.entry((title, created)).or_default().push((sid, ws, fid));
            }
        }
    }

    const BATCH_SIZE: usize = 200;
    let mut uncommitted = 0usize;
    let mut tx = conn.transaction().map_err(|e| e.to_string())?;

    for (data, project_uuid) in &all_chats {
        let dest = if let Some(uuid) = project_uuid.as_deref() {
            folder_mappings.get(uuid)
        } else if let Some(target_project) = overrides.get(&data.id) {
            folder_mappings.get(target_project)
        } else {
            orphans_destination.as_ref()
        };

        if let Some(link) = links.get(&data.id) {
            linked += 1;
            let explicit_override = project_uuid.is_none() && overrides.contains_key(&data.id);
            if explicit_override {
                if let Some(dest) = dest {
                    if link.workspace_id != dest.workspace_id || link.folder_id != dest.folder_id {
                        tx.execute(
                            "UPDATE chat_sessions SET workspace_id = ?1, folder_id = ?2, updated_at = ?3 WHERE id = ?4",
                            rusqlite::params![dest.workspace_id, dest.folder_id, now, link.session_id],
                        )
                        .map_err(|e| e.to_string())?;
                        reassigned += 1;
                    }
                }
            } else if restore_destinations {
                if let Some(dest) = dest {
                    if link.workspace_id != dest.workspace_id || link.folder_id != dest.folder_id {
                        tx.execute(
                            "UPDATE chat_sessions SET workspace_id = ?1, folder_id = ?2, updated_at = ?3 WHERE id = ?4",
                            rusqlite::params![dest.workspace_id, dest.folder_id, now, link.session_id],
                        )
                        .map_err(|e| e.to_string())?;
                        moved_back += 1;
                    }
                }
            }
            match chat_file_store::reconcile_chat_data(&tx, data, &link.session_id) {
                Ok(chat_file_store::ReconcileOutcome::Identical) => {}
                Ok(chat_file_store::ReconcileOutcome::Appended { new }) => {
                    appended_messages += new;
                    appended_sessions += 1;
                    session_ids.push(link.session_id.clone());
                }
                Ok(chat_file_store::ReconcileOutcome::Edited) => {
                    if !clone_edited {
                        skipped += 1;
                    } else {
                        cloned += 1;
                        let (ws, fid) = match dest {
                            Some(d) => (d.workspace_id.clone(), d.folder_id.clone()),
                            None => (link.workspace_id.clone(), link.folder_id.clone()),
                        };
                        match chat_file_store::import_chat_data(&tx, data, &ws, &fid) {
                            Ok(sid) => {
                                import_links::upsert_link(&tx, SOURCE_CLAUDE, &data.id, &sid, &now)?;
                                session_ids.push(sid);
                            }
                            Err(e) => errors.push(format!("{}: {e}", data.title)),
                        }
                    }
                }
                Err(e) => {
                    errors.push(format!("{}: reconcile failed: {e}", data.title));
                }
            }
        } else if let Some(dest) = dest {
            let workspace_id = dest.workspace_id.clone();
            let folder_id = dest.folder_id.clone();

            let existing_session_id: Option<String> = candidates
                .get(&(data.title.clone(), data.created_at.clone()))
                .and_then(|cands| {
                    import_links::pick_dedup_candidate(cands, &workspace_id, &folder_id)
                })
                .map(str::to_string);

            let mut should_import_fresh = existing_session_id.is_none();

            if let Some(existing) = existing_session_id {
                import_links::upsert_link(&tx, SOURCE_CLAUDE, &data.id, &existing, &now)?;
                if !merge_existing {
                    skipped += 1;
                } else {
                    match chat_file_store::reconcile_chat_data(&tx, data, &existing) {
                        Ok(chat_file_store::ReconcileOutcome::Identical) => {
                            skipped += 1;
                        }
                        Ok(chat_file_store::ReconcileOutcome::Appended { new }) => {
                            appended_messages += new;
                            appended_sessions += 1;
                            session_ids.push(existing);
                        }
                        Ok(chat_file_store::ReconcileOutcome::Edited) => {
                            if !clone_edited {
                                skipped += 1;
                            } else {
                                cloned += 1;
                                should_import_fresh = true;
                            }
                        }
                        Err(e) => {
                            errors.push(format!("{}: reconcile failed: {e}", data.title));
                        }
                    }
                }
            }

            if should_import_fresh {
                match chat_file_store::import_chat_data(&tx, data, &workspace_id, &folder_id) {
                    Ok(sid) => {
                        import_links::upsert_link(&tx, SOURCE_CLAUDE, &data.id, &sid, &now)?;
                        session_ids.push(sid);
                    }
                    Err(e) => errors.push(format!("{}: {e}", data.title)),
                }
            }
        }

        uncommitted += 1;
        if uncommitted >= BATCH_SIZE {
            tx.commit().map_err(|e| e.to_string())?;
            tx = conn.transaction().map_err(|e| e.to_string())?;
            uncommitted = 0;
        }
    }

    // Memories import
    let mut memories_imported = 0usize;
    let mut memories_updated = 0usize;
    let mut memories_skipped = 0usize;
    if !project_memory_targets.is_empty() {
        let has_memories = if is_v2 {
            claude_v2::find_memories_source(&folder).is_some()
        } else {
            folder.join("memories.json").is_file()
        };
        if has_memories {
            let mem_links = import_links::load_memory_links(&tx, SOURCE_CLAUDE)?;

            let mut import_memory = |project_uuid: &str,
                                     memory: &str,
                                     dest: &ClaudeImportDestination|
             -> Result<(), String> {
                let hash = import_links::memory_content_hash(memory);

                let summary_id = uuid::Uuid::new_v4().to_string();
                let _ = tx.execute(
                    "INSERT INTO memory_summaries (id, scope, workspace_id, content, is_auto_generated, generated_at, edited_at)
                     VALUES (?1, 'workspace', ?2, ?3, 0, ?4, ?4)
                     ON CONFLICT(scope, workspace_id) DO UPDATE SET content = ?3, edited_at = ?4, is_auto_generated = 0",
                    rusqlite::params![summary_id, dest.workspace_id, memory, now],
                );

                match mem_links.get(project_uuid) {
                    Some((_, prior)) if *prior == hash => memories_skipped += 1,
                    Some((mem_id, _)) => {
                        tx.execute(
                            "UPDATE memories SET content = ?1, updated_at = ?2 WHERE id = ?3",
                            rusqlite::params![memory, now, mem_id],
                        )
                        .map_err(|e| e.to_string())?;
                        import_links::upsert_memory_link(
                            &tx, SOURCE_CLAUDE, project_uuid, mem_id, &hash, &now,
                        )?;
                        memories_updated += 1;
                    }
                    None => {
                        let mem_id = uuid::Uuid::new_v4().to_string();
                        tx.execute(
                            "INSERT INTO memories (id, workspace_id, folder_id, content, memory_type, scope, is_pinned, is_active, created_at, updated_at)
                             VALUES (?1, ?2, ?3, ?4, 'fact', 'workspace', 0, 1, ?5, ?5)",
                            rusqlite::params![mem_id, dest.workspace_id, dest.folder_id, memory, now],
                        )
                        .map_err(|e| e.to_string())?;
                        import_links::upsert_memory_link(
                            &tx, SOURCE_CLAUDE, project_uuid, &mem_id, &hash, &now,
                        )?;
                        memories_imported += 1;
                    }
                }
                Ok(())
            };

            if is_v2 {
                let name_map = claude_v2::load_v2_project_name_map(&folder);
                let (_, preview) = claude_v2::parse_v2_memories(&folder, &name_map)?;
                for pm in &preview.folder_memories {
                    if let Some(dest) = project_memory_targets.get(&pm.project_uuid) {
                        import_memory(&pm.project_uuid, &pm.memory, dest)?;
                    }
                }
            } else {
                let mem_path = folder.join("memories.json");
                if let Ok(mem_bytes) = std::fs::read(&mem_path) {
                    let proj_bytes = folder
                        .join("projects.json")
                        .is_file()
                        .then(|| std::fs::read(folder.join("projects.json")).ok())
                        .flatten();
                    if let Ok(preview) =
                        chat_file_store::preview_claude_memories(&mem_bytes, proj_bytes.as_deref())
                    {
                        for pm in &preview.folder_memories {
                            if let Some(dest) = project_memory_targets.get(&pm.project_uuid) {
                                import_memory(&pm.project_uuid, &pm.memory, dest)?;
                            }
                        }
                    }
                }
            }
        }
    }

    {
        let project_names: HashMap<String, String> = if is_v2 {
            claude_v2::load_v2_project_name_map(&folder)
        } else {
            let mut map = HashMap::new();
            if let Ok(bytes) = std::fs::read(folder.join("projects.json")) {
                if let Ok(vals) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes) {
                    for v in vals {
                        if let (Some(uuid), Some(name)) = (
                            v.get("uuid").and_then(|x| x.as_str()),
                            v.get("name").and_then(|x| x.as_str()),
                        ) {
                            map.insert(uuid.to_string(), name.to_string());
                        }
                    }
                }
            }
            map
        };
        let name_overrides = project_name_overrides.unwrap_or_default();
        for (project_uuid, dest) in &folder_mappings {
            let name = name_overrides
                .get(project_uuid)
                .or_else(|| project_names.get(project_uuid))
                .map(String::as_str)
                .unwrap_or("");
            import_links::upsert_destination(
                &tx, SOURCE_CLAUDE, project_uuid, name,
                &dest.workspace_id, &dest.folder_id, &now,
            )?;
        }
        if let Some(dest) = orphans_destination.as_ref() {
            import_links::upsert_destination(
                &tx, SOURCE_CLAUDE, import_links::ORPHANS_KEY, "",
                &dest.workspace_id, &dest.folder_id, &now,
            )?;
        }
    }

    tx.commit().map_err(|e| e.to_string())?;

    for id in &session_ids {
        let _ = write_session_file(conn, chats_dir, id, crypto_key);
    }

    Ok(serde_json::json!({
        "imported": session_ids.len(),
        "skipped": skipped,
        "appended_sessions": appended_sessions,
        "appended_messages": appended_messages,
        "cloned": cloned,
        "linked": linked,
        "moved_back": moved_back,
        "reassigned": reassigned,
        "memories_imported": memories_imported,
        "memories_updated": memories_updated,
        "memories_skipped": memories_skipped,
        "errors": errors.len(),
        "error_messages": errors.iter().take(10).cloned().collect::<Vec<_>>(),
    }))
}

pub fn preview_claude_account_memories(
    conn: &Connection,
    folder_path: &str,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let memories = claude_v2::parse_v2_account_memories(&folder)?;
    let links = import_links::load_memory_links(conn, SOURCE_CLAUDE)?;

    let entries: Vec<serde_json::Value> = memories
        .iter()
        .map(|m| {
            let hash = import_links::memory_content_hash(&m.content);
            let status = match links.get(&account_link_key(&m.key)) {
                Some((_, prior)) if *prior == hash => "unchanged",
                Some(_) => "updated",
                None => "new",
            };
            serde_json::json!({
                "key": m.key,
                "category": m.category,
                "label": m.label,
                "content": m.content,
                "kind": m.kind.as_db_value(),
                "updated_at": m.updated_at,
                "status": status,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "total": entries.len(),
        "memories": entries,
    }))
}

pub fn import_claude_account_memories(
    conn: &mut Connection,
    folder_path: &str,
    selected_keys: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let memories = claude_v2::parse_v2_account_memories(&folder)?;
    let selected: Option<HashSet<String>> = selected_keys.map(|v| v.into_iter().collect());

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let links = import_links::load_memory_links(&tx, SOURCE_CLAUDE)?;
    let now = chrono::Utc::now().to_rfc3339();

    let (mut imported, mut updated, mut skipped) = (0usize, 0usize, 0usize);

    for m in &memories {
        if selected.as_ref().is_some_and(|s| !s.contains(&m.key)) {
            continue;
        }
        let link_key = account_link_key(&m.key);
        let hash = import_links::memory_content_hash(&m.content);

        match links.get(&link_key) {
            Some((_, prior)) if *prior == hash => skipped += 1,
            Some((mem_id, _)) => {
                tx.execute(
                    "UPDATE memories SET content = ?1, memory_type = ?2, updated_at = ?3 WHERE id = ?4",
                    rusqlite::params![m.content, m.kind.as_db_value(), now, mem_id],
                )
                .map_err(|e| e.to_string())?;
                import_links::upsert_memory_link(
                    &tx, SOURCE_CLAUDE, &link_key, mem_id, &hash, &now,
                )?;
                updated += 1;
            }
            None => {
                let mem_id = uuid::Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO memories (id, workspace_id, folder_id, content, memory_type, scope, is_pinned, is_active, created_at, updated_at)
                     VALUES (?1, NULL, '', ?2, ?3, 'global', 0, 1, ?4, ?4)",
                    rusqlite::params![mem_id, m.content, m.kind.as_db_value(), now],
                )
                .map_err(|e| e.to_string())?;
                import_links::upsert_memory_link(
                    &tx, SOURCE_CLAUDE, &link_key, &mem_id, &hash, &now,
                )?;
                imported += 1;
            }
        }
    }

    tx.commit().map_err(|e| e.to_string())?;

    Ok(serde_json::json!({
        "imported": imported,
        "updated": updated,
        "skipped": skipped,
    }))
}

pub fn preview_claude_projects_fast(folder_path: &str) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    if !folder.join("projects").is_dir() {
        return Ok(serde_json::json!({ "available": false, "folders": [] }));
    }

    let started = std::time::Instant::now();
    let name_map = claude_v2::load_v2_project_name_map(&folder);
    let (memory_uuids, _) = claude_v2::parse_v2_memories(&folder, &name_map)?;
    let (convs_by_project, _) = claude_v2::preview_v2_design_chats(&folder)?;
    let projects = claude_v2::preview_v2_projects(&folder, &memory_uuids, &convs_by_project)?;

    Ok(serde_json::json!({
        "available": true,
        "folders": projects,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

pub fn preview_claude_project_memories(
    conn: &Connection,
    folder_path: &str,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let is_v2 = folder.join("projects").is_dir();
    let links = import_links::load_memory_links(conn, SOURCE_CLAUDE)?;

    let folder_memories = if is_v2 {
        if claude_v2::find_memories_source(&folder).is_some() {
            let name_map = claude_v2::load_v2_project_name_map(&folder);
            let (_, preview) = claude_v2::parse_v2_memories(&folder, &name_map)?;
            preview.folder_memories
        } else {
            Vec::new()
        }
    } else {
        let mem_path = folder.join("memories.json");
        if mem_path.is_file() {
            let mem_bytes = std::fs::read(&mem_path).map_err(|e| e.to_string())?;
            let proj_bytes = folder
                .join("projects.json")
                .is_file()
                .then(|| std::fs::read(folder.join("projects.json")).ok())
                .flatten();
            chat_file_store::preview_claude_memories(&mem_bytes, proj_bytes.as_deref())
                .map(|p| p.folder_memories)
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };

    let entries: Vec<serde_json::Value> = folder_memories
        .into_iter()
        .map(|pm| {
            let hash = import_links::memory_content_hash(&pm.memory);
            let status = match links.get(&pm.project_uuid) {
                Some((_, prior)) if *prior == hash => "unchanged",
                Some(_) => "updated",
                None => "new",
            };
            serde_json::json!({
                "project_uuid": pm.project_uuid,
                "project_name": pm.folder_name,
                "memory": pm.memory,
                "status": status,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "total": entries.len(),
        "memories": entries,
    }))
}

pub fn import_claude_project_memories(
    conn: &mut Connection,
    folder_path: &str,
    targets: HashMap<String, ClaudeImportDestination>,
) -> Result<serde_json::Value, String> {
    let folder = validate_user_path(folder_path, true)?;
    if !folder.is_dir() {
        return Err("Selected path is not a folder.".to_string());
    }

    let is_v2 = folder.join("projects").is_dir();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let links = import_links::load_memory_links(&tx, SOURCE_CLAUDE)?;
    let now = chrono::Utc::now().to_rfc3339();

    let folder_memories = if is_v2 {
        if claude_v2::find_memories_source(&folder).is_some() {
            let name_map = claude_v2::load_v2_project_name_map(&folder);
            let (_, preview) = claude_v2::parse_v2_memories(&folder, &name_map)?;
            preview.folder_memories
        } else {
            Vec::new()
        }
    } else {
        let mem_path = folder.join("memories.json");
        if mem_path.is_file() {
            let mem_bytes = std::fs::read(&mem_path).map_err(|e| e.to_string())?;
            let proj_bytes = folder
                .join("projects.json")
                .is_file()
                .then(|| std::fs::read(folder.join("projects.json")).ok())
                .flatten();
            chat_file_store::preview_claude_memories(&mem_bytes, proj_bytes.as_deref())
                .map(|p| p.folder_memories)
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };

    let (mut imported, mut updated, mut skipped) = (0usize, 0usize, 0usize);

    for pm in &folder_memories {
        let Some(dest) = targets.get(&pm.project_uuid) else {
            continue;
        };
        let hash = import_links::memory_content_hash(&pm.memory);

        let summary_id = uuid::Uuid::new_v4().to_string();
        let _ = tx.execute(
            "INSERT INTO memory_summaries (id, scope, workspace_id, content, is_auto_generated, generated_at, edited_at)
             VALUES (?1, 'workspace', ?2, ?3, 0, ?4, ?4)
             ON CONFLICT(scope, workspace_id) DO UPDATE SET content = ?3, edited_at = ?4, is_auto_generated = 0",
            rusqlite::params![summary_id, dest.workspace_id, pm.memory, now],
        );

        match links.get(&pm.project_uuid) {
            Some((_, prior)) if *prior == hash => skipped += 1,
            Some((mem_id, _)) => {
                tx.execute(
                    "UPDATE memories SET content = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![pm.memory, now, mem_id],
                )
                .map_err(|e| e.to_string())?;
                import_links::upsert_memory_link(&tx, SOURCE_CLAUDE, &pm.project_uuid, mem_id, &hash, &now)?;
                updated += 1;
            }
            None => {
                let mem_id = uuid::Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO memories (id, workspace_id, folder_id, content, memory_type, scope, is_pinned, is_active, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'fact', 'workspace', 0, 1, ?5, ?5)",
                    rusqlite::params![mem_id, dest.workspace_id, dest.folder_id, pm.memory, now],
                )
                .map_err(|e| e.to_string())?;
                import_links::upsert_memory_link(&tx, SOURCE_CLAUDE, &pm.project_uuid, &mem_id, &hash, &now)?;
                imported += 1;
            }
        }
    }

    tx.commit().map_err(|e| e.to_string())?;

    Ok(serde_json::json!({
        "imported": imported,
        "updated": updated,
        "skipped": skipped,
    }))
}
