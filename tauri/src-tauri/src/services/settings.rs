use rusqlite::Connection;
use std::collections::HashMap;

// Settings service — re-exports from commands/settings.rs Settings struct.
pub use crate::commands::settings::Settings;

pub fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        rusqlite::params![key],
        |r| r.get(0),
    )
    .ok()
}

fn parse_setting_string(raw: String) -> String {
    serde_json::from_str::<String>(&raw).unwrap_or(raw)
}

pub fn get_string_setting(conn: &Connection, key: &str) -> Option<String> {
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            rusqlite::params![key],
            |row| row.get(0),
        )
        .ok()?;
    let value = parse_setting_string(raw).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        rusqlite::params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Read every (key, value) pair from the `settings` table in a single query.
/// Used by `get_settings` to avoid issuing ~70 sequential SELECTs during a
/// single command — which compounds with concurrent get_settings calls into
/// multi-second stalls on the SQLite reader.
pub fn load_all_settings(
    conn: &Connection,
) -> Result<HashMap<String, String>, String> {
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut map = HashMap::new();
    for row in rows {
        let (k, v) = row.map_err(|e| e.to_string())?;
        map.insert(k, v);
    }
    Ok(map)
}
