use tauri::State;

use crate::db::DbState;
use crate::services::topic_block_service::{self, BlockedTopicRow};

#[derive(serde::Serialize)]
pub struct TopicListItem {
    pub concept_id: Option<String>,
    pub name: String,
    pub normalized_name: String,
    pub is_blocked: bool,
    pub card_count: i64,
    pub review_count: i64,
    pub source: String,
    pub created_at: Option<String>,
}

#[tauri::command]
pub async fn block_topic(
    state: State<'_, DbState>,
    workspace_id: String,
    name: String,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        topic_block_service::block_topic(&conn, &workspace_id, &name)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn unblock_topic(
    state: State<'_, DbState>,
    workspace_id: String,
    normalized_name: String,
) -> Result<(), String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        topic_block_service::unblock_topic(&conn, &workspace_id, &normalized_name)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_blocked_topics(
    state: State<'_, DbState>,
    workspace_id: String,
) -> Result<Vec<BlockedTopicRow>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        topic_block_service::list_blocked_topics(&conn, &workspace_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_all_topics(
    state: State<'_, DbState>,
    workspace_id: String,
) -> Result<Vec<TopicListItem>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;

        // Fetch all concept nodes for this workspace, LEFT JOINing blocked_topics
        // and getting card counts through flashcard_topics (by normalized name match).
        let mut stmt = conn
            .prepare(
                "SELECT
                    cn.id,
                    cn.name,
                    cn.normalized_name,
                    CASE WHEN bt.id IS NOT NULL THEN 1 ELSE 0 END as is_blocked,
                    COUNT(DISTINCT ft.flashcard_id) as card_count,
                    COALESCE(SUM(f.review_count), 0) as review_count,
                    COALESCE(cn.origin, 'graph') as source,
                    cn.created_at
                 FROM concept_nodes cn
                 LEFT JOIN blocked_topics bt
                     ON bt.workspace_id = cn.workspace_id
                    AND bt.normalized_name = cn.normalized_name
                 LEFT JOIN flashcard_topics ft
                     ON LOWER(TRIM(ft.topic)) = cn.normalized_name
                 LEFT JOIN flashcards f
                     ON f.id = ft.flashcard_id
                    AND f.is_archived = 0
                 WHERE cn.workspace_id = ?1
                 GROUP BY cn.id, cn.name, cn.normalized_name, bt.id, cn.origin, cn.created_at
                 ORDER BY cn.name COLLATE NOCASE ASC",
            )
            .map_err(|e| e.to_string())?;

        let items = stmt
            .query_map(rusqlite::params![workspace_id], |row| {
                Ok(TopicListItem {
                    concept_id: Some(row.get(0)?),
                    name: row.get(1)?,
                    normalized_name: row.get(2)?,
                    is_blocked: row.get::<_, i64>(3)? != 0,
                    card_count: row.get(4)?,
                    review_count: row.get(5)?,
                    source: row.get(6)?,
                    created_at: row.get(7)?,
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
