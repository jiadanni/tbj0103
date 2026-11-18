use crate::db::DbState;
use serde::{Deserialize, Serialize};
use tauri::State;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: String,
    pub result_type: String,
    pub title: String,
    pub excerpt: String,
    pub score: f64,
    pub source_id: Option<String>,
    pub folder_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub workspace_id: String,
    pub folder_id: Option<String>,
    pub limit: Option<i64>,
}

/// Keyword search across notes, chat messages, concepts, and documents.
/// Full semantic search requires embeddings from the Ollama service — handled async from the frontend.
#[tauri::command]
pub async fn keyword_search(
    state: State<'_, DbState>,
    req: SearchRequest,
) -> Result<Vec<SearchResult>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let limit = req.limit.unwrap_or(20);
        let pattern = format!("%{}%", req.query.to_lowercase());
        let mut results: Vec<SearchResult> = Vec::new();

        // Search concept nodes
        let mut stmt = conn
            .prepare(
                "SELECT id, name, concept_description FROM concept_nodes
             WHERE workspace_id = ?1 AND (lower(name) LIKE ?2 OR lower(concept_description) LIKE ?2)
             ORDER BY name LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let concepts = stmt
            .query_map(rusqlite::params![req.workspace_id, pattern, limit], |row| {
                let name: String = row.get(1)?;
                let desc: String = row.get(2)?;
                Ok(SearchResult {
                    id: row.get(0)?,
                    result_type: "concept".to_string(),
                    title: name.clone(),
                    excerpt: desc.chars().take(120).collect(),
                    score: 1.0,
                    source_id: None,
                    folder_id: None,
                })
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        results.extend(concepts);

        // Search chat messages (optionally scoped to folder)
        let msg_query = if req.folder_id.is_some() {
            "SELECT m.id, cs.title, m.content, cs.folder_id FROM messages m
             JOIN chat_sessions cs ON m.session_id = cs.id
             WHERE cs.folder_id = ?3 AND lower(m.content) LIKE ?2
             ORDER BY m.created_at DESC LIMIT ?4"
        } else {
            "SELECT m.id, cs.title, m.content, cs.folder_id FROM messages m
             JOIN chat_sessions cs ON m.session_id = cs.id
             WHERE cs.workspace_id = ?1 AND lower(m.content) LIKE ?2
             ORDER BY m.created_at DESC LIMIT ?4"
        };
        let folder_filter = req.folder_id.as_deref().unwrap_or("");
        let mut stmt2 = conn.prepare(msg_query).map_err(|e| e.to_string())?;
        let messages = stmt2
            .query_map(
                rusqlite::params![req.workspace_id, pattern, folder_filter, limit],
                |row| {
                    let content: String = row.get(2)?;
                    let excerpt: String = content.chars().take(120).collect();
                    Ok(SearchResult {
                        id: row.get(0)?,
                        result_type: "message".to_string(),
                        title: row.get(1)?,
                        excerpt,
                        score: 0.9,
                        source_id: None,
                        folder_id: row.get(3)?,
                    })
                },
            )
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        results.extend(messages);

        // Search folder notes (workspace-scoped)
        let mut stmt3 = conn
            .prepare(
                "SELECT n.id, n.title, n.content, n.workspace_id FROM project_notes n
             WHERE n.workspace_id = ?1 AND (lower(n.title) LIKE ?2 OR lower(n.content) LIKE ?2)
             ORDER BY n.updated_at DESC LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let notes = stmt3
            .query_map(rusqlite::params![req.workspace_id, pattern, limit], |row| {
                let content: String = row.get(2)?;
                Ok(SearchResult {
                    id: row.get(0)?,
                    result_type: "note".to_string(),
                    title: row.get(1)?,
                    excerpt: content.chars().take(120).collect(),
                    score: 0.85,
                    source_id: None,
                    folder_id: None,
                })
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        results.extend(notes);

        // Sort by score desc and truncate
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(limit as usize);
        Ok(results)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Semantic search — receives pre-computed embedding from frontend (via Ollama),
/// computes cosine similarity against stored chunk embeddings.
#[tauri::command]
pub async fn semantic_search(
    state: State<'_, DbState>,
    req: SearchRequest,
    query_embedding: Vec<f32>,
    workspace_id: String,
) -> Result<Vec<SearchResult>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let limit = req.limit.unwrap_or(10) as usize;

        // Fetch raw rows from DB, then release the lock before computing cosine similarity.
        let raw_rows: Vec<(String, Vec<u8>)>;
        {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT sc.id, sc.embedding
                 FROM source_chunks sc
                 JOIN sources s ON sc.source_id = s.id
                 WHERE s.workspace_id = ?1 AND sc.embedding IS NOT NULL",
                )
                .map_err(|e| e.to_string())?;

            let rows = stmt
                .query_map(rusqlite::params![workspace_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .map_err(|e| e.to_string())?
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            raw_rows = rows;
        }

        // Compute cosine similarities outside the DB connection
        let mut scored: Vec<(String, f64)> = raw_rows
            .into_iter()
            .filter_map(|(id, blob)| {
                let emb = crate::services::vector_index::bytes_to_f32_vec(&blob);
                let score = cosine_similarity(&query_embedding, &emb);
                if score > 0.3 {
                    Some((id, score))
                } else {
                    None
                }
            })
            .collect();

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(limit);

        if scored.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch details for top results
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut results = Vec::new();
        for (chunk_id, score) in scored {
            let res = conn.query_row(
                "SELECT sc.id, s.title, sc.content, s.id, sc.folder_id
                 FROM source_chunks sc
                 JOIN sources s ON sc.source_id = s.id
                 WHERE sc.id = ?1",
                rusqlite::params![chunk_id],
                |row| {
                    let content: String = row.get(2)?;
                    Ok(SearchResult {
                        id: row.get(0)?,
                        result_type: "document_chunk".to_string(),
                        title: row.get::<_, Option<String>>(1)?.unwrap_or_else(|| "Source".to_string()),
                        excerpt: content.chars().take(200).collect(),
                        score,
                        source_id: Some(row.get(3)?),
                        folder_id: row.get(4)?,
                    })
                },
            );
            if let Ok(sr) = res {
                results.push(sr);
            }
        }

        Ok(results)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    (dot / (norm_a * norm_b)) as f64
}
