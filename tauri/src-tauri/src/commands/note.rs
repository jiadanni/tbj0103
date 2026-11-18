use crate::commands::security::{require_auth_for_destructive_ops, AuthState};
use crate::db::DbState;
use crate::models::note::{
    CreateNoteRequest, GetOrCreateDailyNoteRequest, NoteTemplate, ProjectNote, UpdateNoteRequest,
};
use crate::services::workspace_hierarchy::workspace_filter_sql;
use crate::services::{linking_engine, note_template_engine};
use std::collections::HashMap;
use tauri::State;

#[tauri::command]
pub async fn create_note(
    state: State<'_, DbState>,
    req: CreateNoteRequest,
) -> Result<ProjectNote, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();
        let note = ProjectNote {
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: req.workspace_id,
            title: req.title,
            content: req.content.unwrap_or_default(),
            note_type: req.note_type.unwrap_or_else(|| "manual".to_string()),
            tags: req.tags.unwrap_or_default(),
            is_pinned: req.is_pinned.unwrap_or(false),
            created_at: now.clone(),
            updated_at: now,
            date: None,
            mood: None,
            productivity: None,
            template_id: None,
            folder: req.folder,
        };
        let tags_json = serde_json::to_string(&note.tags).unwrap_or_default();
        conn.execute(
            "INSERT INTO project_notes (id, workspace_id, title, content, note_type, tags, is_pinned, folder, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![note.id, note.workspace_id, note.title, note.content, note.note_type, tags_json, note.is_pinned as i32, note.folder, note.created_at, note.updated_at],
        ).map_err(|e| e.to_string())?;

        // Index [[wiki-links]] in the note content
        if !note.content.is_empty() {
            let _ = linking_engine::index_note_links(
                &conn,
                "note",
                &note.id,
                &note.workspace_id,
                &note.content,
            );
        }
        Ok(note)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_notes(
    state: State<'_, DbState>,
    workspace_id: String,
    limit: Option<i64>,
    offset: Option<i64>,
    include_descendants: Option<bool>,
) -> Result<Vec<ProjectNote>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let limit = limit.unwrap_or(200).clamp(1, 1000);
        let offset = offset.unwrap_or(0).max(0);
        let (cte, ws_cond) = workspace_filter_sql(include_descendants.unwrap_or(false));
        let sql = format!(
            "{cte}SELECT id, workspace_id, title, content, note_type, tags, is_pinned, folder, created_at, updated_at
             FROM project_notes WHERE workspace_id {ws_cond} ORDER BY is_pinned DESC, updated_at DESC LIMIT ?2 OFFSET ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(rusqlite::params![workspace_id, limit, offset], |row| {
                let tags_json: String = row.get(5)?;
                Ok(ProjectNote {
                    id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    title: row.get(2)?,
                    content: row.get(3)?,
                    note_type: row.get(4)?,
                    tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                    is_pinned: row.get::<_, i32>(6)? != 0,
                    folder: row.get(7)?,
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                    date: None,
                    mood: None,
                    productivity: None,
                    template_id: None,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(items)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_note(
    state: State<'_, DbState>,
    id: String,
) -> Result<Option<ProjectNote>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let result = conn.query_row(
            "SELECT id, workspace_id, title, content, note_type, tags, is_pinned, folder, created_at, updated_at FROM project_notes WHERE id = ?1",
            rusqlite::params![id],
            |row| {
                let tags_json: String = row.get(5)?;
                Ok(ProjectNote {
                    id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    title: row.get(2)?,
                    content: row.get(3)?,
                    note_type: row.get(4)?,
                    tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                    is_pinned: row.get::<_, i32>(6)? != 0,
                    folder: row.get(7)?,
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                    date: None,
                    mood: None,
                    productivity: None,
                    template_id: None,
                })
            },
        );
        match result {
            Ok(n) => Ok(Some(n)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn update_note(
    state: State<'_, DbState>,
    req: UpdateNoteRequest,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();
        let tags_json = req
            .tags
            .as_ref()
            .map(|t| serde_json::to_string(t).unwrap_or_default());
        conn.execute(
            "UPDATE project_notes SET title = COALESCE(?1, title), content = COALESCE(?2, content), tags = COALESCE(?3, tags), is_pinned = COALESCE(?4, is_pinned), folder = COALESCE(?5, folder), updated_at = ?6 WHERE id = ?7",
            rusqlite::params![req.title, req.content, tags_json, req.is_pinned.map(|value| value as i32), req.folder, now, req.id],
        ).map_err(|e| e.to_string())?;

        // Re-index [[wiki-links]] whenever content changes
        if let Some(ref content) = req.content {
            let row = conn.query_row(
                "SELECT workspace_id FROM project_notes WHERE id = ?1",
                rusqlite::params![req.id],
                |r| r.get::<_, String>(0),
            );
            if let Ok(workspace_id) = row {
                let _ =
                    linking_engine::index_note_links(&conn, "note", &req.id, &workspace_id, content);
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_note(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    id: String,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "DELETE FROM project_notes WHERE id = ?1",
            rusqlite::params![id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_or_create_daily_note(
    state: State<'_, DbState>,
    req: GetOrCreateDailyNoteRequest,
) -> Result<ProjectNote, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let date = req
            .date
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d").to_string());
        // Try to find existing note for this date
        let result = conn.query_row(
            "SELECT id, workspace_id, date, content, mood, productivity, template_id, created_at, updated_at FROM daily_notes WHERE workspace_id = ?1 AND date = ?2",
            rusqlite::params![req.workspace_id, date],
            |row| Ok(ProjectNote {
                id: row.get(0)?,
                workspace_id: row.get(1)?,
                title: row.get(2)?,
                content: row.get(3)?,
                note_type: "daily".to_string(),
                tags: vec![],
                is_pinned: false,
                folder: None,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
                date: row.get(2)?,
                mood: row.get(4)?,
                productivity: row.get(5)?,
                template_id: row.get(6)?,
            }),
        );
        match result {
            Ok(note) => Ok(note),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let note = ProjectNote::new_daily(req.workspace_id, date);
                conn.execute(
                    "INSERT INTO daily_notes (id, workspace_id, date, content, mood, productivity, template_id, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![note.id, note.workspace_id, note.date, note.content, note.mood, note.productivity, note.template_id, note.created_at, note.updated_at],
                ).map_err(|e| e.to_string())?;
                Ok(note)
            }
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_daily_notes_in_range(
    state: State<'_, DbState>,
    workspace_id: String,
    start_date: String,
    end_date: String,
    include_descendants: Option<bool>,
) -> Result<Vec<ProjectNote>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let (cte, ws_cond) = workspace_filter_sql(include_descendants.unwrap_or(false));
        let sql = format!(
            "{cte}SELECT id, workspace_id, date, content, mood, productivity, template_id, created_at, updated_at
             FROM daily_notes
             WHERE workspace_id {ws_cond} AND date BETWEEN ?2 AND ?3
             ORDER BY date ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(
                rusqlite::params![workspace_id, start_date, end_date],
                |row| {
                    Ok(ProjectNote {
                        id: row.get(0)?,
                        workspace_id: row.get(1)?,
                        title: row.get(2)?,
                        content: row.get(3)?,
                        note_type: "daily".to_string(),
                        tags: vec![],
                        is_pinned: false,
                        folder: None,
                        created_at: row.get(7)?,
                        updated_at: row.get(8)?,
                        date: row.get(2)?,
                        mood: row.get(4)?,
                        productivity: row.get(5)?,
                        template_id: row.get(6)?,
                    })
                },
            )
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(items)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_templates(
    state: State<'_, DbState>,
    workspace_id: String,
    include_descendants: Option<bool>,
) -> Result<Vec<NoteTemplate>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let (cte, ws_cond) = workspace_filter_sql(include_descendants.unwrap_or(false));
        let sql = format!(
            "{cte}SELECT id, workspace_id, name, template_description, content, icon, is_built_in, variables, created_at, updated_at
             FROM note_templates WHERE workspace_id {ws_cond} ORDER BY is_built_in DESC, name ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(rusqlite::params![workspace_id], |row| {
                let vars_json: String = row.get(7)?;
                Ok(NoteTemplate {
                    id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    name: row.get(2)?,
                    template_description: row.get(3)?,
                    content: row.get(4)?,
                    icon: row.get(5)?,
                    is_built_in: row.get::<_, i32>(6)? != 0,
                    variables: serde_json::from_str(&vars_json).unwrap_or_default(),
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(items)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn create_template(
    state: State<'_, DbState>,
    workspace_id: String,
    name: String,
    content: String,
    icon: Option<String>,
) -> Result<NoteTemplate, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();
        let t = NoteTemplate {
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id,
            name,
            template_description: String::new(),
            content,
            icon: icon.unwrap_or_else(|| "doc".to_string()),
            is_built_in: false,
            variables: vec![],
            created_at: now.clone(),
            updated_at: now,
        };
        let vars_json = "[]".to_string();
        conn.execute(
            "INSERT INTO note_templates (id, workspace_id, name, template_description, content, icon, is_built_in, variables, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![t.id, t.workspace_id, t.name, t.template_description, t.content, t.icon, t.is_built_in as i32, vars_json, t.created_at, t.updated_at],
        ).map_err(|e| e.to_string())?;
        Ok(t)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Apply a note template with variable substitution and return rendered content.
/// `extra_vars` overrides built-in date/time variables (e.g. `title`, `project`).
#[tauri::command]
pub async fn apply_template(
    state: State<'_, DbState>,
    template_id: String,
    extra_vars: HashMap<String, String>,
) -> Result<String, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let content: String = conn
            .query_row(
                "SELECT content FROM note_templates WHERE id = ?1",
                rusqlite::params![template_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(note_template_engine::apply_template(&content, &extra_vars))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Get all `concept_mentions` entries that point to notes linking to a given concept.
#[tauri::command]
pub async fn get_backlinks(
    state: State<'_, DbState>,
    workspace_id: String,
    concept_name: String,
) -> Result<Vec<linking_engine::BacklinkEntry>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        linking_engine::get_backlinks_for_concept(&conn, &workspace_id, &concept_name)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Return all concept names linked from a specific note.
#[tauri::command]
pub async fn get_note_outbound_links(
    state: State<'_, DbState>,
    note_id: String,
) -> Result<Vec<String>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        linking_engine::get_outbound_links(&conn, "note", &note_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Update a daily note's content, mood, and productivity.
#[tauri::command]
pub async fn update_daily_note(
    state: State<'_, DbState>,
    id: String,
    content: Option<String>,
    mood: Option<i64>,
    productivity: Option<i64>,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE daily_notes SET
                content = COALESCE(?1, content),
                mood = COALESCE(?2, mood),
                productivity = COALESCE(?3, productivity),
                updated_at = ?4
             WHERE id = ?5",
            rusqlite::params![content, mood, productivity, now, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Delete a custom (non-built-in) note template.
#[tauri::command]
pub async fn delete_template(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    id: String,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        // Prevent deletion of built-in templates
        let is_built_in: i32 = conn
            .query_row(
                "SELECT is_built_in FROM note_templates WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if is_built_in != 0 {
            return Err("Cannot delete built-in templates".to_string());
        }
        conn.execute(
            "DELETE FROM note_templates WHERE id = ?1",
            rusqlite::params![id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Update a custom template's name, content, or icon.
#[tauri::command]
pub async fn update_template(
    state: State<'_, DbState>,
    id: String,
    name: Option<String>,
    content: Option<String>,
    icon: Option<String>,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE note_templates SET
                name = COALESCE(?1, name),
                content = COALESCE(?2, content),
                icon = COALESCE(?3, icon),
                updated_at = ?4
             WHERE id = ?5 AND is_built_in = 0",
            rusqlite::params![name, content, icon, now, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
