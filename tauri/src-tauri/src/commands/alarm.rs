use crate::commands::security::{require_auth_for_destructive_ops, AuthState};
use crate::db::DbState;
use crate::models::alarm::{CalendarAlarm, CreateAlarmRequest};
use crate::services::workspace_hierarchy::workspace_filter_sql;
use tauri::State;

#[tauri::command]
pub async fn create_alarm(
    state: State<'_, DbState>,
    req: CreateAlarmRequest,
) -> Result<CalendarAlarm, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let alarm = CalendarAlarm {
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: req.workspace_id,
            title: req.title,
            fire_date: req.fire_date,
            duration_seconds: req.duration_seconds.unwrap_or(0.0),
            input_prompt: req.input_prompt.unwrap_or_default(),
            is_dismissed: false,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        conn.execute(
            "INSERT INTO calendar_alarms (id, workspace_id, title, fire_date, duration_seconds, input_prompt, is_dismissed, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            rusqlite::params![alarm.id, alarm.workspace_id, alarm.title, alarm.fire_date, alarm.duration_seconds, alarm.input_prompt, alarm.created_at],
        ).map_err(|e| e.to_string())?;
        Ok(alarm)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_alarms(
    state: State<'_, DbState>,
    workspace_id: Option<String>,
    include_descendants: Option<bool>,
) -> Result<Vec<CalendarAlarm>, String> {
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let incl = include_descendants.unwrap_or(false);
        let (query, ws_id) = if let Some(ref ws) = workspace_id {
            let (cte, ws_cond) = workspace_filter_sql(incl);
            (
                format!(
                    "{cte}SELECT id, workspace_id, title, fire_date, duration_seconds, input_prompt, is_dismissed, created_at
                     FROM calendar_alarms WHERE workspace_id {ws_cond} AND is_dismissed = 0 ORDER BY fire_date ASC"
                ),
                ws.clone(),
            )
        } else {
            (
                "SELECT id, workspace_id, title, fire_date, duration_seconds, input_prompt, is_dismissed, created_at
                 FROM calendar_alarms WHERE is_dismissed = 0 ORDER BY fire_date ASC".to_string(),
                String::new(),
            )
        };
        let mut stmt = conn.prepare(&query).map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(rusqlite::params![ws_id], |row| {
                Ok(CalendarAlarm {
                    id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    title: row.get(2)?,
                    fire_date: row.get(3)?,
                    duration_seconds: row.get(4)?,
                    input_prompt: row.get(5)?,
                    is_dismissed: row.get::<_, i32>(6)? != 0,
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

#[tauri::command]
pub async fn delete_alarm(
    auth: State<'_, AuthState>,
    state: State<'_, DbState>,
    id: String,
) -> Result<(), String> {
    require_auth_for_destructive_ops(&auth, &state)?;
    let pool = state.0.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE calendar_alarms SET is_dismissed = 1 WHERE id = ?1",
            rusqlite::params![id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
