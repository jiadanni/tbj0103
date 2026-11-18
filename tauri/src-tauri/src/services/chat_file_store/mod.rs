//! File-based chat storage — writes/reads chat sessions as JSON files,
//! optionally encrypted with AES-256-GCM (PBKDF2-derived key).
//!
//! On-disk format (plaintext) mirrors LM Studio:
//! ```json
//! { "id": "…", "title": "…", "model": "…", "system_prompt": "…",
//!   "created_at": "…", "updated_at": "…",
//!   "messages": [{ "id": "…", "role": "user", "content": "…",
//!                  "model": null, "tokens_used": null, "timestamp": "…" }] }
//! ```
//! Encrypted files (`.json.enc`) contain:
//! ```json
//! { "encrypted": true, "version": 1,
//!   "salt": "base64", "nonce": "base64", "ciphertext": "base64" }
//! ```

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use zeroize::Zeroizing;

/// In-memory crypto key for chat file encryption.
/// Holds a zeroizing 32-byte master key (derived once) and an optional
/// zeroizing legacy passphrase for reading v1 PBKDF2 envelopes.
#[derive(Clone)]
pub struct ChatCryptoKey {
    master_key: Zeroizing<[u8; 32]>,
    legacy_passphrase: Option<Zeroizing<String>>,
}

impl ChatCryptoKey {
    pub fn from_passphrase(passphrase: &str) -> Self {
        Self {
            master_key: derive_master_key(passphrase),
            legacy_passphrase: Some(Zeroizing::new(passphrase.to_string())),
        }
    }

    pub fn from_master_key(master_key: [u8; 32]) -> Self {
        Self {
            master_key: Zeroizing::new(master_key),
            legacy_passphrase: None,
        }
    }

    pub fn master_key(&self) -> &[u8; 32] {
        &self.master_key
    }

    pub fn legacy_passphrase(&self) -> Option<&str> {
        self.legacy_passphrase.as_deref().map(|s| s.as_str())
    }
}

pub mod account_memory;
pub mod chatgpt;
pub mod claude;
pub mod claude_v2;
pub mod claude_v2_backup;
pub mod claude_v2_cluster;
pub mod claude_v2_match;
pub mod deepseek;
pub mod gemini;
pub mod import_links;
pub mod lm_studio;
pub mod multi_folder;

// ── Public file-data structs ──────────────────────────────────────────────────

/// LM Studio-compatible on-disk representation of a chat session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatFileData {
    pub id: String,
    pub title: String,
    pub model: String,
    pub system_prompt: String,
    pub created_at: String,
    pub updated_at: String,
    pub messages: Vec<ChatFileMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatFileMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_used: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    pub timestamp: String,
}

// ── Internal encrypted envelope ───────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct EncryptedFile {
    encrypted: bool,
    version: u8,
    salt: String,
    nonce: String,
    ciphertext: String,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn session_file_writer_lock(session_id: &str) -> Result<Arc<Mutex<()>>, String> {
    static WRITERS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    validate_session_id(session_id)?;
    let mut writers = WRITERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "Chat file writer registry is poisoned")?;
    // Only active/waiting writers retain entries; unrelated sessions never share a lock.
    writers.retain(|_, writer| writer.strong_count() > 0);
    if let Some(writer) = writers.get(session_id).and_then(Weak::upgrade) {
        return Ok(writer);
    }
    let writer = Arc::new(Mutex::new(()));
    writers.insert(session_id.to_string(), Arc::downgrade(&writer));
    Ok(writer)
}

/// Session IDs are portable file-name components, not necessarily UUIDs.
pub fn validate_session_id(session_id: &str) -> Result<(), String> {
    let stem = session_id.split('.').next().unwrap_or_default();
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4"
            | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2"
            | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    if session_id.is_empty()
        || session_id.len() > 240
        || matches!(session_id, "." | "..")
        || session_id.ends_with(['.', ' '])
        || session_id.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        || reserved
    {
        return Err("Unsafe chat session ID: expected a portable file-name component".into());
    }
    Ok(())
}

/// Check lexical containment and every component at/below the configured root.
/// Missing components are allowed so callers can preflight before creating directories.
fn validate_store_path(chats_dir: &Path, path: &Path) -> Result<(), String> {
    let relative = path
        .strip_prefix(chats_dir)
        .map_err(|_| "Chat file path is outside the chat storage directory".to_string())?;
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err("Unsafe chat storage path component".into());
    }
    let root = std::path::absolute(chats_dir).map_err(|e| e.to_string())?;
    let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        if matches!(component, Component::ParentDir) {
            return Err("Unsafe parent component in chat storage path".into());
        }
        current.push(component);
        // Ancestors of the trusted root may be system aliases (e.g. macOS /var).
        // The configured root itself and all untrusted descendants must not be links.
        if !current.starts_with(&root) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("Symlink in chat storage path: {}", current.display()));
            }
            Ok(metadata) if !metadata.is_dir() && !metadata.is_file() => {
                return Err(format!("Unsupported chat storage entry: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

fn validate_store_file(chats_dir: &Path, path: &Path) -> Result<(), String> {
    validate_store_path(chats_dir, path)?;
    if path == chats_dir || path.is_dir() {
        return Err("Expected a chat file, not a directory".into());
    }
    Ok(())
}

/// Preflight every path before any variant is written or removed.
pub fn validate_session_file_variants(
    chats_dir: &Path,
    variants: &SessionFileVariants,
    session_id: &str,
) -> Result<(), String> {
    validate_session_id(session_id)?;
    for path in [
        variants.plain.clone(),
        variants.encrypted.clone(),
        session_file_path(chats_dir, session_id, false),
        session_file_path(chats_dir, session_id, true),
    ] {
        validate_store_file(chats_dir, &path)?;
    }
    Ok(())
}

fn remove_store_file(chats_dir: &Path, path: &Path) -> Result<(), String> {
    validate_store_file(chats_dir, path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn atomic_write_store_file(chats_dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    validate_store_file(chats_dir, path)?;
    let parent = path.parent().ok_or("Chat file has no parent directory")?;
    let temporary = parent.join(format!(".aetherium-{}.tmp", uuid::Uuid::new_v4()));
    validate_store_file(chats_dir, &temporary)?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    validate_store_file(chats_dir, &temporary)?;
    // Exclusive creation never follows or truncates a pre-existing temporary file.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        validate_store_file(chats_dir, path)?;
        validate_store_file(chats_dir, &temporary)?;
        std::fs::rename(&temporary, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = remove_store_file(chats_dir, &temporary);
    }
    result
}

/// Returns the flat (legacy) file path for a session. Encrypted files use `.json.enc`.
/// Used as a fallback when the DB-aware path cannot be resolved.
pub fn session_file_path(chats_dir: &Path, session_id: &str, encrypted: bool) -> PathBuf {
    if encrypted {
        chats_dir.join(format!("{}.json.enc", session_id))
    } else {
        chats_dir.join(format!("{}.json", session_id))
    }
}

/// Replace filesystem-unsafe characters in a workspace or project name.
fn sanitize_dir_name(name: &str) -> String {
    let sanitized: String = name.trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            c => c,
        })
        .collect();
    if matches!(sanitized.as_str(), "" | "." | "..") {
        "_".into()
    } else {
        sanitized
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFileVariants {
    pub plain: PathBuf,
    pub encrypted: PathBuf,
}

/// Returns the file path for a session organized into workspace/project subdirectories.
/// Path: `chats_dir/{workspace_name}/{folder_name}/{session_id}.json[.enc]`
/// Falls back to the flat `chats_dir/{session_id}.json[.enc]` path if the session
/// is not found in the database.
pub fn session_file_path_for_session(
    conn: &Connection,
    chats_dir: &Path,
    session_id: &str,
    encrypted: bool,
) -> PathBuf {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT w.name, COALESCE(NULLIF(p.name, ''), '')
             FROM chat_sessions cs
             JOIN workspaces w ON w.id = cs.workspace_id
             LEFT JOIN folders p ON p.id = cs.folder_id AND cs.folder_id != ''
             WHERE cs.id = ?1",
            rusqlite::params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let subdir = match row {
        Some((ws, proj)) if !proj.is_empty() => chats_dir
            .join(sanitize_dir_name(&ws))
            .join(sanitize_dir_name(&proj)),
        Some((ws, _)) => chats_dir.join(sanitize_dir_name(&ws)),
        None => chats_dir.to_path_buf(),
    };

    let ext = if encrypted { "json.enc" } else { "json" };
    subdir.join(format!("{}.{}", session_id, ext))
}

fn session_file_variants_for_session(
    conn: &Connection,
    chats_dir: &Path,
    session_id: &str,
) -> SessionFileVariants {
    SessionFileVariants {
        plain: session_file_path_for_session(conn, chats_dir, session_id, false),
        encrypted: session_file_path_for_session(conn, chats_dir, session_id, true),
    }
}

pub fn capture_session_file_variants(
    conn: &Connection,
    chats_dir: &Path,
    session_ids: &[String],
) -> HashMap<String, SessionFileVariants> {
    session_ids
        .iter()
        .map(|session_id| {
            (
                session_id.clone(),
                session_file_variants_for_session(conn, chats_dir, session_id),
            )
        })
        .collect()
}

fn prune_empty_parent_dirs(chats_dir: &Path, file_path: &Path) -> Result<(), String> {
    validate_store_file(chats_dir, file_path)?;
    let mut current = file_path.parent();

    while let Some(dir) = current {
        if dir == chats_dir {
            break;
        }

        validate_store_path(chats_dir, dir)?;
        match std::fs::remove_dir(dir) {
            Ok(()) => current = dir.parent(),
            Err(_) => break,
        }
    }
    Ok(())
}

fn remove_stale_file_if_needed(chats_dir: &Path, old_path: &Path, new_path: &Path) -> Result<(), String> {
    validate_store_file(chats_dir, old_path)?;
    validate_store_file(chats_dir, new_path)?;
    if old_path == new_path {
        return Ok(());
    }

    remove_store_file(chats_dir, old_path)?;
    prune_empty_parent_dirs(chats_dir, old_path)
}

pub fn sync_session_files_for_hierarchy_change(
    conn: &Connection,
    chats_dir: &Path,
    session_ids: &[String],
    previous_paths: &HashMap<String, SessionFileVariants>,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<(), String> {
    // Validate the complete batch before writing even its first session,
    // caching the resolved variants so we don't re-query per session below.
    let mut current_by_session: HashMap<&str, SessionFileVariants> =
        HashMap::with_capacity(session_ids.len());
    for session_id in session_ids {
        let current = session_file_variants_for_session(conn, chats_dir, session_id);
        validate_session_file_variants(chats_dir, &current, session_id)?;
        if let Some(previous) = previous_paths.get(session_id) {
            validate_session_file_variants(chats_dir, previous, session_id)?;
        }
        current_by_session.insert(session_id.as_str(), current);
    }
    for session_id in session_ids {
        let writer = session_file_writer_lock(session_id)?;
        let _guard = writer.lock().map_err(|_| "Chat file writer is poisoned")?;
        write_session_file_locked(conn, chats_dir, session_id, crypto_key)?;

        if let (Some(previous), Some(current_paths)) = (
            previous_paths.get(session_id),
            current_by_session.get(session_id.as_str()),
        ) {
            remove_stale_file_if_needed(chats_dir, &previous.plain, &current_paths.plain)?;
            remove_stale_file_if_needed(chats_dir, &previous.encrypted, &current_paths.encrypted)?;
        }
    }

    Ok(())
}

/// Derive a 256-bit master key from a passphrase once using PBKDF2-SHA256 with a fixed domain salt.
pub fn derive_master_key(passphrase: &str) -> Zeroizing<[u8; 32]> {
    use pbkdf2::pbkdf2_hmac;
    use sha2::Sha256;
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(
        passphrase.as_bytes(),
        b"aetherium-chat-file-master-key-v2",
        100_000,
        &mut *key,
    );
    key
}

/// Derive a per-file 256-bit key from the master key + random salt using HKDF-SHA256.
pub fn derive_file_key_v2(master_key: &[u8; 32], salt: &[u8]) -> Zeroizing<[u8; 32]> {
    use hkdf::Hkdf;
    use sha2::Sha256;
    let hk = Hkdf::<Sha256>::new(Some(salt), master_key);
    let mut key = Zeroizing::new([0u8; 32]);
    hk.expand(b"aetherium-chat-file-v2", &mut *key)
        .expect("32 bytes is valid length for HKDF-SHA256");
    key
}

/// Legacy v1 PBKDF2 per-file key derivation.
fn derive_legacy_key(passphrase: &str, salt: &[u8]) -> [u8; 32] {
    use pbkdf2::pbkdf2_hmac;
    use sha2::Sha256;
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, 100_000, &mut key);
    key
}

/// Load a session and all its messages from the database into `ChatFileData`.
fn load_from_db(conn: &Connection, session_id: &str) -> Result<ChatFileData, String> {
    let row: (String, String, String, String, String) = conn
        .query_row(
            "SELECT title, model_name, system_prompt, created_at, updated_at
             FROM chat_sessions WHERE id = ?1",
            rusqlite::params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare(
            "SELECT id, role, content, model_name, tokens_used, duration_ms, created_at
             FROM messages WHERE session_id = ?1 ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;

    let messages = stmt
        .query_map(rusqlite::params![session_id], |r| {
            Ok(ChatFileMessage {
                id: r.get(0)?,
                role: r.get(1)?,
                content: r.get(2)?,
                model: r.get(3)?,
                tokens_used: r.get(4)?,
                duration_ms: r.get(5)?,
                timestamp: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    Ok(ChatFileData {
        id: session_id.to_string(),
        title: row.0,
        model: row.1,
        system_prompt: row.2,
        created_at: row.3,
        updated_at: row.4,
        messages,
    })
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Write a chat session to its JSON file, organized into workspace/project subdirectories.
/// Pass `passphrase = Some(p)` to encrypt, `None` for plaintext.
/// Also removes any legacy flat-directory files for the same session (migration).
/// Best-effort: callers should tolerate errors gracefully.
pub fn write_session_file(
    conn: &Connection,
    chats_dir: &Path,
    session_id: &str,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<(), String> {
    let writer = session_file_writer_lock(session_id)?;
    let _guard = writer.lock().map_err(|_| "Chat file writer is poisoned")?;
    write_session_file_locked(conn, chats_dir, session_id, crypto_key)
}

fn write_session_file_locked(
    conn: &Connection,
    chats_dir: &Path,
    session_id: &str,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<(), String> {
    validate_session_id(session_id)?;
    let variants = session_file_variants_for_session(conn, chats_dir, session_id);
    validate_session_file_variants(chats_dir, &variants, session_id)?;
    let target_path = if crypto_key.is_some() {
        variants.encrypted.clone()
    } else {
        variants.plain.clone()
    };

    let legacy_plain = session_file_path(chats_dir, session_id, false);
    let legacy_enc = session_file_path(chats_dir, session_id, true);

    let data = load_from_db(conn, session_id)?;
    let json_bytes = serde_json::to_vec_pretty(&data).map_err(|e| e.to_string())?;

    if let Some(key) = crypto_key {
        use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
        use aes_gcm::Aes256Gcm;

        let mut salt = [0u8; 16];
        use aes_gcm::aead::rand_core::RngCore;
        OsRng.fill_bytes(&mut salt);

        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let file_key = derive_file_key_v2(key.master_key(), &salt);
        let cipher = Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&*file_key));

        let ciphertext = cipher
            .encrypt(&nonce, json_bytes.as_ref())
            .map_err(|e| format!("Encryption failed: {e}"))?;

        let envelope = EncryptedFile {
            encrypted: true,
            version: 2,
            salt: B64.encode(salt),
            nonce: B64.encode(nonce.as_slice()),
            ciphertext: B64.encode(&ciphertext),
        };

        let out = serde_json::to_vec_pretty(&envelope).map_err(|e| e.to_string())?;
        atomic_write_store_file(chats_dir, &target_path, &out)?;
    } else {
        atomic_write_store_file(chats_dir, &target_path, &json_bytes)?;
    }

    // Only remove older copies after the replacement has been persisted.
    for path in [&legacy_plain, &legacy_enc, &variants.plain, &variants.encrypted] {
        if path != &target_path {
            remove_store_file(chats_dir, path)?;
        }
    }

    Ok(())
}

/// Delete both file variants (plain + encrypted) for a session, from both the
/// workspace/project subdirectory and the legacy flat location.
///
/// Takes pre-captured `variants` (see [`capture_session_file_variants`]) rather
/// than resolving paths here: the subdirectory path is derived from the
/// session's DB row, so callers that delete the row must capture the paths
/// *before* the `DELETE` or the lookup falls back to the flat location and
/// misses the real file.
pub fn delete_session_file_variants(
    chats_dir: &Path,
    variants: &SessionFileVariants,
    session_id: &str,
) -> Result<(), String> {
    let writer = session_file_writer_lock(session_id)?;
    let _guard = writer.lock().map_err(|_| "Chat file writer is poisoned")?;
    validate_session_file_variants(chats_dir, variants, session_id)?;
    // Delete from the current (subdirectory) location
    remove_store_file(chats_dir, &variants.plain)?;
    remove_store_file(chats_dir, &variants.encrypted)?;
    // Also clean up any legacy flat-dir files
    remove_store_file(chats_dir, &session_file_path(chats_dir, session_id, false))?;
    remove_store_file(chats_dir, &session_file_path(chats_dir, session_id, true))?;
    prune_empty_parent_dirs(chats_dir, &variants.plain)
}

/// Read and optionally decrypt a chat JSON file.
pub fn read_session_file(
    path: &Path,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<ChatFileData, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;

    if value.get("encrypted").and_then(|v| v.as_bool()) == Some(true) {
        let key = crypto_key
            .ok_or_else(|| "Encryption key required to open encrypted chat".to_string())?;
        let ef: EncryptedFile = serde_json::from_value(value).map_err(|e| e.to_string())?;

        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};

        let salt = B64.decode(&ef.salt).map_err(|e| e.to_string())?;
        let nonce_bytes = B64.decode(&ef.nonce).map_err(|e| e.to_string())?;
        let ciphertext = B64.decode(&ef.ciphertext).map_err(|e| e.to_string())?;

        let cipher = if ef.version >= 2 {
            let file_key = derive_file_key_v2(key.master_key(), &salt);
            Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&*file_key))
        } else {
            let pass = key.legacy_passphrase().ok_or_else(|| {
                "Legacy encrypted chat (v1) requires original passphrase for migration".to_string()
            })?;
            let file_key = derive_legacy_key(pass, &salt);
            Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&file_key))
        };

        let nonce = Nonce::from_slice(&nonce_bytes);
        let plain = cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|_| "Decryption failed — wrong passphrase or corrupted file".to_string())?;

        serde_json::from_slice(&plain).map_err(|e| e.to_string())
    } else {
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }
}

/// Import a chat file into the database. Returns the session id.
pub fn import_session_from_file(
    conn: &Connection,
    path: &Path,
    workspace_id: &str,
    folder_id: &str,
    crypto_key: Option<&ChatCryptoKey>,
) -> Result<String, String> {
    let data = read_session_file(path, crypto_key)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO chat_sessions
             (id, workspace_id, folder_id, title, model_name, system_prompt, is_pinned, is_incognito, exclude_from_analytics, is_deleted, deleted_at, is_imported, parent_session_id, branch_message_id, is_unread, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, NULL, 1, NULL, NULL, 0, ?7, ?8)",
        rusqlite::params![
            session_id, workspace_id, folder_id, data.title, data.model, data.system_prompt,
            data.created_at, data.updated_at
        ],
    )
    .map_err(|e| e.to_string())?;

    for msg in &data.messages {
        let role = msg.role.trim().to_lowercase();
        if !matches!(role.as_str(), "user" | "assistant" | "system") {
            return Err(format!("Unsupported message role: {}", msg.role));
        }

        conn.execute(
            "INSERT INTO messages
                 (id, session_id, role, content, model_name, tokens_used, duration_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                session_id,
                role,
                msg.content,
                msg.model,
                msg.tokens_used,
                msg.duration_ms,
                msg.timestamp
            ],
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(session_id)
}

// ── LM Studio .conversation.json parser ──────────────────────────────────────

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmConversation {
    name: Option<String>,
    created_at: Option<u64>, // epoch ms
    system_prompt: Option<String>,
    messages: Vec<LmMessageSlot>,
    /// Per-chat prediction config may hold systemPrompt override
    #[serde(default)]
    per_chat_prediction_config: Option<LmPredictionConfig>,
    /// Model used in the conversation
    last_used_model: Option<LmModelRef>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmMessageSlot {
    versions: Vec<LmMessageVersion>,
    currently_selected: Option<usize>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmMessageVersion {
    role: Option<String>,
    #[serde(default)]
    content: Vec<LmContentBlock>,
    /// For multiStep messages, content lives inside steps
    #[serde(default)]
    steps: Vec<LmStep>,
    #[serde(default)]
    sender_info: Option<LmSenderInfo>,
    #[serde(rename = "type")]
    msg_type: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmStep {
    #[serde(rename = "type")]
    step_type: Option<String>,
    #[serde(default)]
    content: Vec<LmContentBlock>,
    gen_info: Option<LmGenInfo>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct LmContentBlock {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
    #[serde(rename = "tokensCount")]
    tokens_count: Option<i64>,
    style: Option<LmBlockStyle>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmBlockStyle {
    style_type: Option<String>,
    title: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmGenInfo {
    identifier: Option<String>,
    stats: Option<LmStats>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmStats {
    total_time_sec: Option<f64>,
    predicted_tokens_count: Option<i64>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmSenderInfo {
    sender_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LmPredictionConfig {
    fields: Vec<LmConfigField>,
}

#[derive(Debug, Deserialize)]
struct LmConfigField {
    key: String,
    value: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct LmModelRef {
    identifier: Option<String>,
}

/// Extract the effective system prompt from the LM Studio conversation.
fn lm_effective_system_prompt(conv: &LmConversation) -> String {
    // Check per-chat prediction config first (higher priority)
    if let Some(ref cfg) = conv.per_chat_prediction_config {
        for f in &cfg.fields {
            if f.key == "llm.prediction.systemPrompt" {
                if let Some(s) = f.value.as_str() {
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
        }
    }
    conv.system_prompt.clone().unwrap_or_default()
}

/// Convert epoch milliseconds to an ISO-8601 datetime string.
fn epoch_ms_to_iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let nsecs = ((ms % 1000) * 1_000_000) as u32;
    chrono::DateTime::from_timestamp(secs, nsecs)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
}

/// Extract flat messages from LM Studio's versioned/multi-step format.
fn extract_messages_from_lm_conversation(conv: &LmConversation) -> Vec<ChatFileMessage> {
    let base_ts = conv.created_at.unwrap_or(0);
    let mut result = Vec::new();

    for (i, slot) in conv.messages.iter().enumerate() {
        if slot.versions.is_empty() {
            continue;
        }
        let idx = slot
            .currently_selected
            .unwrap_or(0)
            .min(slot.versions.len() - 1);
        let version = &slot.versions[idx];

        let role = match version.role.as_deref() {
            Some(r) => r.to_lowercase(),
            None => continue,
        };
        if !matches!(role.as_str(), "user" | "assistant" | "system") {
            continue;
        }

        // Extract text content depending on singleStep vs multiStep
        let is_multi = version.msg_type.as_deref() == Some("multiStep");

        let mut text_parts: Vec<String> = Vec::new();
        let mut thought_title: Option<String> = None;
        let mut model_name: Option<String> = None;
        let mut tokens: Option<i64> = None;
        let mut duration_ms: Option<i64> = None;

        if is_multi {
            // multiStep: iterate steps, skip debugInfoBlock
            for step in &version.steps {
                if step.step_type.as_deref() != Some("contentBlock") {
                    continue;
                }
                for block in &step.content {
                    if block.block_type.as_deref() == Some("text") {
                        if let Some(ref t) = block.text {
                            if !t.is_empty() {
                                text_parts.push(t.clone());
                            }
                        }
                        if thought_title.is_none()
                            && block
                                .style
                                .as_ref()
                                .and_then(|style| style.style_type.as_deref())
                                == Some("thinking")
                        {
                            thought_title =
                                block.style.as_ref().and_then(|style| style.title.clone());
                        }
                    }
                }
                // Extract model/stats from genInfo on the step
                if let Some(ref gi) = step.gen_info {
                    if model_name.is_none() {
                        model_name = gi.identifier.clone();
                    }
                    if let Some(ref stats) = gi.stats {
                        if tokens.is_none() {
                            tokens = stats.predicted_tokens_count;
                        }
                        if duration_ms.is_none() {
                            duration_ms = stats.total_time_sec.map(|s| (s * 1000.0) as i64);
                        }
                    }
                }
            }
        } else {
            // singleStep: content blocks are directly on the version
            for block in &version.content {
                if block.block_type.as_deref() == Some("text") {
                    if let Some(ref t) = block.text {
                        if !t.is_empty() {
                            text_parts.push(t.clone());
                        }
                    }
                }
            }
        }

        // Fall back to sender_info for model name
        if model_name.is_none() {
            model_name = version
                .sender_info
                .as_ref()
                .and_then(|s| s.sender_name.clone());
        }

        let mut content = text_parts.join("\n\n");
        if content.is_empty() {
            continue;
        }
        if let Some(title) = thought_title.filter(|value| !value.trim().is_empty()) {
            if let Some((thought, answer)) = content.split_once("\n\n\n") {
                let safe_title = title.replace('"', "&quot;");
                content = format!(
                    "<think title=\"{safe_title}\">\n{}\n</think>\n\n{}",
                    thought.trim(),
                    answer.trim(),
                );
            }
        }

        // Approximate timestamp: base + offset per message
        let msg_ts = if base_ts > 0 {
            epoch_ms_to_iso(base_ts + (i as u64 * 1000))
        } else {
            chrono::Utc::now().to_rfc3339()
        };

        result.push(ChatFileMessage {
            id: uuid::Uuid::new_v4().to_string(),
            role,
            content,
            model: model_name,
            tokens_used: tokens,
            duration_ms,
            timestamp: msg_ts,
        });
    }

    result
}

/// Parse an LM Studio `.conversation.json` file into our `ChatFileData`.
pub fn parse_lmstudio_conversation(bytes: &[u8]) -> Result<ChatFileData, String> {
    let conv: LmConversation =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid LM Studio JSON: {e}"))?;

    let title = conv
        .name
        .clone()
        .unwrap_or_else(|| "Imported Chat".to_string());
    let created = conv
        .created_at
        .map(epoch_ms_to_iso)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let model = conv
        .last_used_model
        .as_ref()
        .and_then(|m| m.identifier.clone())
        .unwrap_or_default();
    let system_prompt = lm_effective_system_prompt(&conv);

    let messages = extract_messages_from_lm_conversation(&conv);
    if messages.is_empty() {
        return Err(
            "Conversation contains no importable user, assistant, or system messages.".to_string(),
        );
    }

    Ok(ChatFileData {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        model,
        system_prompt,
        created_at: created.clone(),
        updated_at: created,
        messages,
    })
}

/// A conversation file with its relative subfolder path.
pub struct DiscoveredConversation {
    pub path: PathBuf,
    /// The immediate parent folder name (used as project name), or empty for root-level files.
    pub subfolder: String,
}

/// Walk a directory recursively and discover all `.conversation.json` files,
/// grouped by their immediate parent folder relative to the root.
pub fn discover_lmstudio_conversations(
    folder: &Path,
) -> Result<Vec<DiscoveredConversation>, String> {
    let mut results = Vec::new();

    fn walk(
        dir: &Path,
        root: &Path,
        results: &mut Vec<DiscoveredConversation>,
    ) -> Result<(), String> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| format!("Cannot read {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, results)?;
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.ends_with(".conversation.json") || n == "conversation.json")
                .unwrap_or(false)
            {
                // Determine the subfolder: immediate parent relative to root
                let subfolder = path
                    .parent()
                    .filter(|p| *p != root)
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                results.push(DiscoveredConversation { path, subfolder });
            }
        }
        Ok(())
    }

    walk(folder, folder, &mut results)?;
    Ok(results)
}

/// Finds an existing folder by name (case-insensitive, trimmed) within a workspace,
/// or creates a new one if not found.
pub fn find_or_create_folder(
    conn: &Connection,
    workspace_id: &str,
    name: &str,
    now: &str,
) -> Result<String, String> {
    let normalized = name.trim();
    if let Ok(id) = conn.query_row(
        "SELECT id FROM folders WHERE workspace_id = ?1 AND lower(trim(name)) = lower(trim(?2)) LIMIT 1",
        rusqlite::params![workspace_id, normalized],
        |row| row.get::<_, String>(0),
    ) {
        return Ok(id);
    }

    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO folders (id, workspace_id, name, folder_description, custom_instructions, color, icon, created_at, updated_at)
         VALUES (?1, ?2, ?3, '', '', '#007AFF', 'folder', ?4, ?4)",
        rusqlite::params![id, workspace_id, name, now],
    ).map_err(|e| e.to_string())?;
    Ok(id)
}

/// Import a single parsed `ChatFileData` into the database.
/// Returns the session ID on success.
pub fn import_chat_data(
    conn: &Connection,
    data: &ChatFileData,
    workspace_id: &str,
    folder_id: &str,
) -> Result<String, String> {
    import_chat_data_linked(conn, data, workspace_id, folder_id, None, None).map(|(id, _)| id)
}

/// Like [`import_chat_data`], but records branch lineage (`parent_session_id`,
/// `branch_message_id`) and also returns the new message ids aligned with
/// `data.messages` (an empty string marks a message skipped for its role).
pub fn import_chat_data_linked(
    conn: &Connection,
    data: &ChatFileData,
    workspace_id: &str,
    folder_id: &str,
    parent_session_id: Option<&str>,
    branch_message_id: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    if data.messages.is_empty() {
        return Err("Conversation contains no supported messages.".to_string());
    }

    let session_id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO chat_sessions
             (id, workspace_id, folder_id, title, model_name, system_prompt,
              is_pinned, is_incognito, exclude_from_analytics, is_deleted,
              deleted_at, is_imported, parent_session_id, branch_message_id, is_unread, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, NULL, 1, ?9, ?10, 0, ?7, ?8)",
        rusqlite::params![
            session_id,
            workspace_id,
            folder_id,
            data.title,
            data.model,
            data.system_prompt,
            data.created_at,
            data.updated_at,
            parent_session_id,
            branch_message_id
        ],
    )
    .map_err(|e| e.to_string())?;

    let mut message_ids = Vec::with_capacity(data.messages.len());
    for msg in &data.messages {
        let role = msg.role.trim().to_lowercase();
        if !matches!(role.as_str(), "user" | "assistant" | "system") {
            message_ids.push(String::new());
            continue;
        }
        let message_id = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO messages
                 (id, session_id, role, content, model_name, tokens_used, duration_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                message_id,
                session_id,
                role,
                msg.content,
                msg.model,
                msg.tokens_used,
                msg.duration_ms,
                msg.timestamp
            ],
        )
        .map_err(|e| e.to_string())?;
        message_ids.push(message_id);
    }

    Ok((session_id, message_ids))
}

/// Outcome of comparing an incoming `ChatFileData` against an existing chat session.
///
/// Used by re-import flows that want to merge new tail messages into a chat
/// that's already been imported, instead of either skipping or duplicating it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Existing session has the same (role, content) sequence as the source.
    Identical,
    /// Existing session is a strict prefix of the source; `new` rows were appended.
    Appended { new: usize },
    /// Existing session diverges from the source within the overlap (user-edited).
    Edited,
}

/// Compare an incoming parsed chat against an existing session.
///
/// Matching is by `(role, content)` in `created_at` order. Whitespace is preserved
/// (no normalization) — exporters round-trip content verbatim.
///
/// * `Identical`: existing row count == source filtered count and all overlap matches.
/// * `Appended { new }`: existing rows are a strict prefix; appends source's tail
///   preserving its original timestamps, ids generated locally. Bumps
///   `chat_sessions.updated_at` to the source's `updated_at`.
/// * `Edited`: returns without modifying anything.
pub fn reconcile_chat_data(
    conn: &Connection,
    data: &ChatFileData,
    existing_session_id: &str,
) -> Result<ReconcileOutcome, String> {
    // Source-side filtered message list (matches the filter used by import_chat_data).
    let source: Vec<&ChatFileMessage> = data
        .messages
        .iter()
        .filter(|m| {
            let role = m.role.trim().to_lowercase();
            matches!(role.as_str(), "user" | "assistant" | "system")
        })
        .collect();

    // Existing rows for this session, ordered.
    let mut stmt = conn
        .prepare(
            "SELECT role, content FROM messages \
             WHERE session_id = ?1 \
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = stmt
        .query_map(rusqlite::params![existing_session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    let overlap = rows.len().min(source.len());
    for (i, existing) in rows.iter().take(overlap).enumerate() {
        let src = source[i];
        let src_role = src.role.trim().to_lowercase();
        if existing.0 != src_role || existing.1 != src.content {
            return Ok(ReconcileOutcome::Edited);
        }
    }

    if rows.len() > source.len() {
        // User has continued the chat past the source — nothing to add, treat
        // as identical for "no work to do" purposes.
        return Ok(ReconcileOutcome::Identical);
    }
    if rows.len() == source.len() {
        return Ok(ReconcileOutcome::Identical);
    }

    // Append the new tail.
    let new_count = source.len() - rows.len();
    for src in source.iter().skip(rows.len()) {
        let role = src.role.trim().to_lowercase();
        conn.execute(
            "INSERT INTO messages \
                 (id, session_id, role, content, model_name, tokens_used, duration_ms, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                existing_session_id,
                role,
                src.content,
                src.model,
                src.tokens_used,
                src.duration_ms,
                src.timestamp
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    conn.execute(
        "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2",
        rusqlite::params![data.updated_at, existing_session_id],
    )
    .map_err(|e| e.to_string())?;

    Ok(ReconcileOutcome::Appended { new: new_count })
}

/// Re-encrypt (or decrypt) every chat file under `chats_dir` (walks recursively).
/// Called when the user enables/disables encryption or changes the passphrase.
/// Returns the number of files re-written.
pub fn reencrypt_all_files(
    chats_dir: &Path,
    old_crypto_key: Option<&ChatCryptoKey>,
    new_crypto_key: Option<&ChatCryptoKey>,
) -> Result<usize, String> {
    validate_store_path(chats_dir, chats_dir)?;
    if !chats_dir.exists() {
        return Ok(0);
    }
    let mut files = Vec::new();
    collect_reencrypt_files(chats_dir, chats_dir, &mut files)?;
    let mut sessions = Vec::new();
    for path in files {
        validate_store_file(chats_dir, &path)?;
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let stem = name
            .strip_suffix(".json.enc")
            .or_else(|| name.strip_suffix(".json"))
            .ok_or("Invalid chat file extension")?;
        validate_session_id(stem)?;
        let parent = path.parent().ok_or("Chat file has no parent directory")?;
        let plain = parent.join(format!("{stem}.json"));
        let encrypted = parent.join(format!("{stem}.json.enc"));
        validate_store_file(chats_dir, &plain)?;
        validate_store_file(chats_dir, &encrypted)?;
        // Retain the legacy behavior of skipping unreadable chat files.
        if let Ok(data) = read_session_file(&path, old_crypto_key) {
            validate_session_id(&data.id)?;
            sessions.push((path.clone(), plain, encrypted, stem.to_string()));
        }
    }
    let mut count = 0usize;
    for (path, plain, encrypted, session_id) in sessions {
        let writer = session_file_writer_lock(&session_id)?;
        let _guard = writer.lock().map_err(|_| "Chat file writer is poisoned")?;
        validate_store_file(chats_dir, &path)?;
        // A writer may have replaced this file since the batch preflight.
        let Ok(data) = read_session_file(&path, old_crypto_key) else {
            continue;
        };
        validate_session_id(&data.id)?;
        let json_bytes = serde_json::to_vec_pretty(&data).map_err(|e| e.to_string())?;

        if let Some(key) = new_crypto_key {
            use aes_gcm::aead::rand_core::RngCore;
            use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
            use aes_gcm::Aes256Gcm;

            let mut salt = [0u8; 16];
            OsRng.fill_bytes(&mut salt);
            let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
            let file_key = derive_file_key_v2(key.master_key(), &salt);
            let cipher = Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&*file_key));
            let ciphertext = cipher
                .encrypt(&nonce, json_bytes.as_ref())
                .map_err(|e| format!("Encryption failed: {e}"))?;
            let envelope = EncryptedFile {
                encrypted: true,
                version: 2,
                salt: B64.encode(salt),
                nonce: B64.encode(nonce.as_slice()),
                ciphertext: B64.encode(&ciphertext),
            };
            let out = serde_json::to_vec_pretty(&envelope).map_err(|e| e.to_string())?;
            validate_store_file(chats_dir, &plain)?;
            atomic_write_store_file(chats_dir, &encrypted, &out)?;
            remove_store_file(chats_dir, &plain)?;
        } else {
            validate_store_file(chats_dir, &encrypted)?;
            atomic_write_store_file(chats_dir, &plain, &json_bytes)?;
            remove_store_file(chats_dir, &encrypted)?;
        }
        count += 1;
    }
    Ok(count)
}

fn collect_reencrypt_files(
    chats_dir: &Path,
    dir: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    validate_store_path(chats_dir, dir)?;
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        validate_store_path(chats_dir, &path)?;
        if path.is_dir() {
            collect_reencrypt_files(chats_dir, &path, files)?;
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".json") || name.ends_with(".json.enc"))
        {
            files.push(path);
        }
    }
    Ok(())
}

// ── Google Takeout (Gemini) parser ──────────────────────────────────────────

pub fn parse_gemini_takeout(html: &str) -> std::result::Result<Vec<ChatFileData>, String> {
    let mut turns = Vec::new();
    let re_date = regex::Regex::new(r"(\d{1,2} [A-Z][a-z]{2} \d{4}), (\d{2}:\d{2}:\d{2})").unwrap();
    let re_tags = regex::Regex::new(r"<[^>]+>").unwrap();
    let re_img = regex::Regex::new(r#"<img\s+[^>]*src="([^"]+)""#).unwrap();

    // Split by the outer cell div — handle both with and without trailing space
    let parts: Vec<&str> = if html.contains("<div class=\"outer-cell \"") {
        html.split("<div class=\"outer-cell \"").collect()
    } else if html.contains("<div class=\"outer-cell\"") {
        html.split("<div class=\"outer-cell\"").collect()
    } else {
        // Fallback: try splitting on content-cell which is another common Takeout wrapper
        html.split("<div class=\"content-cell").collect()
    };

    for part in &parts {
        // Accept both "Prompted" and "Prompted Gemini" markers
        if !part.contains("Prompted") && !part.contains("prompted") {
            continue;
        }

        // Find "Prompted" (case-insensitive start)
        let prompt_start = if let Some(i) = part.find("Prompted") {
            i + 8
        } else if let Some(i) = part.find("prompted") {
            i + 8
        } else {
            continue;
        };
        let after_prompt = &part[prompt_start..];

        let trimmed = after_prompt
            .trim_start()
            .trim_start_matches('\u{a0}')
            .trim_start_matches("&#160;")
            .trim_start_matches("&nbsp;")
            .trim_start();

        let prompt_end = trimmed.find("<br>").unwrap_or(trimmed.len());
        let prompt_text = &trimmed[..prompt_end];

        if let Some(caps) = re_date.captures(trimmed) {
            let date_str = caps.get(1).unwrap().as_str();
            let time_str = caps.get(2).unwrap().as_str();
            let date_match = caps.get(0).unwrap();

            // Try to parse timestamp for grouping
            let ts_str = format!("{} {}", date_str, time_str);
            let timestamp = chrono::NaiveDateTime::parse_from_str(&ts_str, "%d %b %Y %H:%M:%S")
                .map(|dt| dt.and_utc())
                .unwrap_or_else(|_| chrono::Utc::now());

            let after_date = &trimmed[date_match.end()..];
            let mut assistant_html = after_date;

            // Extract image if present
            let mut image_ref = None;
            if let Some(img_caps) = re_img.captures(part) {
                image_ref = Some(img_caps.get(1).unwrap().as_str().to_string());
            }

            // Skip the timezone/other meta info up to the response body
            if let Some(idx) = assistant_html.find("<p>") {
                assistant_html = &assistant_html[idx..];
            } else if let Some(idx) = assistant_html.find("<br>") {
                assistant_html = &assistant_html[idx + 4..];
            }
            if let Some(idx) = assistant_html.find("</div></div></div>") {
                assistant_html = &assistant_html[..idx];
            } else if let Some(idx) = assistant_html.find("</div><div class=") {
                assistant_html = &assistant_html[..idx];
            } else if let Some(idx) = assistant_html.find("</div>") {
                assistant_html = &assistant_html[..idx];
            }

            let safe_html = assistant_html
                .replace("<br>", "\n")
                .replace("</p>", "\n\n")
                .replace("&nbsp;", " ")
                .replace("&quot;", "\"")
                .replace("&amp;", "&")
                .replace("&#39;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">");

            let safe_text = re_tags
                .replace_all(&safe_html, "")
                .to_string()
                .trim()
                .to_string();

            let mut safe_prompt = prompt_text
                .replace("&nbsp;", " ")
                .replace("&quot;", "\"")
                .replace("&amp;", "&")
                .replace("&#39;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .trim()
                .to_string();

            // Append image reference to prompt if found
            if let Some(ref img) = image_ref {
                safe_prompt.push_str(&format!("\n\n![Attachment]({})", img));
            }

            turns.push((timestamp, safe_prompt, safe_text));
        }
    }

    if turns.is_empty() {
        return Ok(Vec::new());
    }

    // Sort turns chronologically (Takeout is usually newest first)
    turns.sort_by_key(|t| t.0);

    let mut sessions = Vec::new();
    let mut current_messages = Vec::new();
    let mut last_ts: Option<chrono::DateTime<chrono::Utc>> = None;
    let gap_threshold = chrono::Duration::minutes(30);

    for (ts, prompt, response) in turns {
        // Start new session if gap is too large
        if let Some(last) = last_ts {
            if ts.signed_duration_since(last) > gap_threshold && !current_messages.is_empty() {
                sessions.push(create_session_from_messages(current_messages));
                current_messages = Vec::new();
            }
        }

        let id_prefix = uuid::Uuid::new_v4().to_string();
        let ts_iso = ts.to_rfc3339();

        current_messages.push(ChatFileMessage {
            id: format!("{}-user", id_prefix),
            role: "user".to_string(),
            content: prompt,
            model: None,
            tokens_used: None,
            timestamp: ts_iso.clone(),
            duration_ms: None,
        });

        current_messages.push(ChatFileMessage {
            id: format!("{}-assistant", id_prefix),
            role: "assistant".to_string(),
            content: response,
            model: Some("gemini".to_string()),
            tokens_used: None,
            timestamp: ts_iso,
            duration_ms: None,
        });

        last_ts = Some(ts);
    }

    if !current_messages.is_empty() {
        sessions.push(create_session_from_messages(current_messages));
    }

    Ok(sessions)
}

fn create_session_from_messages(messages: Vec<ChatFileMessage>) -> ChatFileData {
    let first_ts = messages
        .first()
        .map(|m| m.timestamp.clone())
        .unwrap_or_default();
    let first_prompt = messages
        .first()
        .map(|m| m.content.clone())
        .unwrap_or_default();

    // Create a title from the first prompt (limit to ~120 chars, char-safe)
    let flat_prompt = first_prompt.replace('\n', " ");
    let raw_title = if flat_prompt.chars().count() > 120 {
        let truncated: String = flat_prompt.chars().take(117).collect();
        format!("{truncated}...")
    } else {
        flat_prompt
    };

    let trimmed = raw_title.trim();
    let title = if trimmed.is_empty() {
        "Untitled".to_string()
    } else {
        trimmed.to_string()
    };

    ChatFileData {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        model: "gemini".to_string(),
        system_prompt: "".to_string(),
        created_at: first_ts.clone(),
        updated_at: first_ts,
        messages,
    }
}

// ── ChatGPT JSON parser ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GptPreviewMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GptConversationPreview {
    pub uuid: String,
    pub name: String,
    pub message_count: usize,
    pub created_at: String,
    pub updated_at: String,
    pub first_user_message: String,
    pub messages: Vec<GptPreviewMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GptPreviewResponse {
    pub conversations: Vec<GptConversationPreview>,
    pub total: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptConversation {
    pub id: String,
    pub title: Option<String>,
    pub create_time: Option<f64>,
    pub update_time: Option<f64>,
    pub current_node: Option<String>,
    pub mapping: Option<HashMap<String, GptNode>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptNode {
    pub id: String,
    pub parent: Option<String>,
    pub message: Option<GptMessage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptMessage {
    pub id: String,
    pub author: Option<GptAuthor>,
    pub content: Option<GptContent>,
    pub create_time: Option<f64>,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptAuthor {
    pub role: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptContent {
    pub content_type: Option<String>,
    pub parts: Option<Vec<serde_json::Value>>,
}

/// Discover all `conversations.json` or `conversations-*.json` files in the ChatGPT export folder.
pub fn discover_chatgpt_files(folder: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let entries = std::fs::read_dir(folder).map_err(|e| format!("Cannot read directory: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
                if filename == "conversations.json"
                    || (filename.starts_with("conversations-") && filename.ends_with(".json"))
                {
                    paths.push(path);
                }
            }
        }
    }
    // Sort paths alphabetically for deterministic parsing order
    paths.sort();
    Ok(paths)
}

/// Parse a single ChatGPT conversation from the export format.
pub fn parse_gpt_conversation(conv: &GptConversation) -> Result<ChatFileData, String> {
    let mapping = conv
        .mapping
        .as_ref()
        .ok_or_else(|| "Mapping is missing".to_string())?;

    let current_node = if let Some(ref cn) = conv.current_node {
        if mapping.contains_key(cn) {
            Some(cn.clone())
        } else {
            None
        }
    } else {
        None
    };

    let current_node = current_node.or_else(|| {
        // Fallback: find all node IDs that are NOT referenced as parents
        let mut parent_ids = std::collections::HashSet::new();
        for node in mapping.values() {
            if let Some(ref p) = node.parent {
                parent_ids.insert(p.clone());
            }
        }
        // Find any node ID that is in mapping but not in parent_ids, preferring those with messages
        let mut leaf = None;
        for (id, node) in mapping {
            if !parent_ids.contains(id) {
                if node.message.is_some() {
                    leaf = Some(id.clone());
                    break;
                }
                if leaf.is_none() {
                    leaf = Some(id.clone());
                }
            }
        }
        leaf.or_else(|| mapping.keys().next().cloned())
    });

    let current_node = current_node.ok_or_else(|| "No nodes found in mapping".to_string())?;

    // Traverse up from current_node to root
    let mut path_nodes = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut curr_id = Some(current_node);

    while let Some(id) = curr_id {
        if !visited.insert(id.clone()) {
            break; // Loop protection
        }
        if let Some(node) = mapping.get(&id) {
            path_nodes.push(node.clone());
            curr_id = node.parent.clone();
        } else {
            curr_id = None;
        }
    }

    path_nodes.reverse();

    let mut messages = Vec::new();
    let mut system_prompt = String::new();

    for node in path_nodes {
        if let Some(msg) = node.message {
            let role = msg
                .author
                .as_ref()
                .and_then(|a| a.role.as_deref())
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if !matches!(role.as_str(), "user" | "assistant" | "system") {
                continue; // Skip unsupported node types quietly
            }

            // Extract content parts tolerantly
            let content = if let Some(c) = msg.content {
                let mut text_parts = Vec::new();
                if let Some(parts) = c.parts {
                    for part in parts {
                        if let Some(s) = part.as_str() {
                            if !s.is_empty() {
                                text_parts.push(s.to_string());
                            }
                        }
                    }
                }
                text_parts.join("")
            } else {
                String::new()
            };

            if role == "system" && !content.is_empty() {
                system_prompt = content.clone();
            }

            let model_name = msg.metadata.as_ref().and_then(|meta| {
                meta.get("model_slug")
                    .and_then(|m| m.as_str().map(|s| s.to_string()))
            });

            let timestamp = if let Some(t) = msg.create_time {
                let secs = t as i64;
                let nsecs = ((t.fract() * 1_000_000_000.0) as u32).min(999_999_999);
                chrono::DateTime::from_timestamp(secs, nsecs)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
            } else if let Some(t) = conv.create_time {
                let secs = t as i64;
                let nsecs = ((t.fract() * 1_000_000_000.0) as u32).min(999_999_999);
                chrono::DateTime::from_timestamp(secs, nsecs)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
            } else {
                chrono::Utc::now().to_rfc3339()
            };

            messages.push(ChatFileMessage {
                id: msg.id.clone(),
                role,
                content,
                model: model_name,
                tokens_used: None,
                duration_ms: None,
                timestamp,
            });
        }
    }

    if messages.is_empty() {
        return Err("No importable user, assistant, or system messages found".to_string());
    }

    let created_at = messages
        .first()
        .map(|m| m.timestamp.clone())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let updated_at = messages
        .last()
        .map(|m| m.timestamp.clone())
        .unwrap_or_else(|| created_at.clone());

    let raw_title = conv.title.clone().unwrap_or_default();
    let title = if raw_title.trim().is_empty() {
        let first_prompt = messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let flat_prompt = first_prompt.replace('\n', " ");
        if flat_prompt.chars().count() > 120 {
            let truncated: String = flat_prompt.chars().take(117).collect();
            format!("{truncated}...")
        } else if !flat_prompt.is_empty() {
            flat_prompt
        } else {
            "Untitled Chat".to_string()
        }
    } else {
        raw_title
    };

    let last_model = messages
        .iter()
        .rev()
        .find_map(|m| m.model.clone())
        .unwrap_or_else(|| "chatgpt".to_string());

    Ok(ChatFileData {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        model: last_model,
        system_prompt,
        created_at,
        updated_at,
        messages,
    })
}

// ── Claude Desktop JSON parser ───────────────────────────────────────────────

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeConversation {
    uuid: String,
    name: String,
    #[serde(default)]
    summary: Option<String>,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    chat_messages: Vec<ClaudeChatMessage>,
    #[serde(default)]
    project: Option<ClaudeConversationFolder>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeConversationFolder {
    uuid: String,
    #[serde(default)]
    name: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeChatMessage {
    uuid: String,
    text: String,
    sender: String, // "human" or "assistant"
    #[serde(default)]
    content: Vec<ClaudeContentBlock>,
    created_at: String,
    #[serde(default)]
    attachments: Vec<ClaudeAttachment>,
    #[serde(default)]
    files: Vec<serde_json::Value>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<serde_json::Value>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeAttachment {
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    extracted_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudeFolder {
    uuid: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    prompt_template: Option<String>,
    #[serde(default)]
    docs: Vec<ClaudeProjectDoc>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ClaudeProjectDoc {
    uuid: String,
    filename: String,
    content: String,
}

/// Extract message content from a Claude Desktop chat message.
/// Prefers structured `content` blocks; falls back to `text` field.
fn extract_claude_message_content(msg: &ClaudeChatMessage) -> String {
    if msg.content.is_empty() {
        // Add attachment content if available
        let mut text = msg.text.clone();
        for att in &msg.attachments {
            if let (Some(name), Some(content)) = (&att.file_name, &att.extracted_content) {
                if !content.is_empty() {
                    text.push_str(&format!("\n\n---\n📎 {name}\n{content}"));
                }
            }
        }
        return text;
    }

    let mut parts: Vec<String> = Vec::new();

    for block in &msg.content {
        match block.block_type.as_str() {
            "text" => {
                if let Some(ref t) = block.text {
                    if !t.is_empty() {
                        parts.push(t.clone());
                    }
                }
            }
            "thinking" => {
                if let Some(ref t) = block.thinking {
                    if !t.is_empty() {
                        parts.push(format!("<think>\n{}\n</think>", t.trim()));
                    }
                }
            }
            "tool_use" => {
                if let Some(ref name) = block.name {
                    let input_str = block
                        .input
                        .as_ref()
                        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
                        .unwrap_or_default();
                    if !input_str.is_empty() {
                        parts.push(format!("🔧 Tool: {name}\n```json\n{input_str}\n```"));
                    }
                }
            }
            // tool_result, token_budget — skip or ignore
            _ => {}
        }
    }

    // Append attachment content
    for att in &msg.attachments {
        if let (Some(name), Some(content)) = (&att.file_name, &att.extracted_content) {
            if !content.is_empty() {
                parts.push(format!("---\n📎 {name}\n{content}"));
            }
        }
    }

    if parts.is_empty() {
        // Fall back to text field
        msg.text.clone()
    } else {
        parts.join("\n\n")
    }
}

/// Content extractor for v2 message shape — identical logic, different struct.
pub(super) fn extract_claude_message_content_v2(msg: &claude_v2::V2Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in &msg.content {
        match block.block_type.as_str() {
            "text" => {
                if let Some(ref t) = block.text {
                    if !t.is_empty() {
                        parts.push(t.clone());
                    }
                }
            }
            "thinking" => {
                if let Some(ref t) = block.thinking {
                    if !t.is_empty() {
                        parts.push(format!("<think>\n{}\n</think>", t.trim()));
                    }
                }
            }
            "tool_use" => {
                if let Some(ref name) = block.name {
                    let input_str = block
                        .input
                        .as_ref()
                        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
                        .unwrap_or_default();
                    if !input_str.is_empty() {
                        parts.push(format!("🔧 Tool: {name}\n```json\n{input_str}\n```"));
                    }
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() && !msg.text.is_empty() {
        parts.push(msg.text.clone());
    }
    for att in &msg.attachments {
        if let (Some(name), Some(content)) = (&att.file_name, &att.extracted_content) {
            if !content.is_empty() {
                parts.push(format!("---\n📎 {name}\n{content}"));
            }
        }
    }
    parts.join("\n\n")
}

/// Derive a chat title, falling back to the first user message (truncated to
/// ~120 chars, char-safe) and then `"Untitled Chat"` when the export supplied
/// no usable name. Claude Desktop leaves ~7% of conversation names empty and
/// names others literally "Untitled" — both count as missing here.
pub(super) fn claude_title_or_fallback(name: &str, messages: &[ChatFileMessage]) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("untitled") {
        return trimmed.to_string();
    }
    let first_prompt = messages
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.clone())
        .unwrap_or_default();
    let flat_prompt = first_prompt.replace('\n', " ");
    let flat_prompt = flat_prompt.trim();
    if flat_prompt.is_empty() {
        "Untitled Chat".to_string()
    } else if flat_prompt.chars().count() > 120 {
        let truncated: String = flat_prompt.chars().take(117).collect();
        format!("{truncated}...")
    } else {
        flat_prompt.to_string()
    }
}

/// Convert a single parsed Claude conversation into `(ChatFileData, project_uuid)`.
/// Returns `None` if the conversation has no importable messages.
fn claude_conversation_to_chat_data(
    conv: &ClaudeConversation,
) -> Option<(ChatFileData, Option<String>)> {
    if conv.chat_messages.is_empty() {
        return None;
    }
    let messages: Vec<ChatFileMessage> = conv
        .chat_messages
        .iter()
        .filter_map(|msg| {
            let role = match msg.sender.as_str() {
                "human" => "user",
                "assistant" => "assistant",
                _ => return None,
            };
            let content = extract_claude_message_content(msg);
            if content.is_empty() {
                return None;
            }
            Some(ChatFileMessage {
                id: msg.uuid.clone(),
                role: role.to_string(),
                content,
                model: if role == "assistant" {
                    Some("claude".to_string())
                } else {
                    None
                },
                tokens_used: None,
                duration_ms: None,
                timestamp: msg.created_at.clone(),
            })
        })
        .collect();
    if messages.is_empty() {
        return None;
    }
    let data = ChatFileData {
        id: conv.uuid.clone(),
        title: claude_title_or_fallback(&conv.name, &messages),
        model: "claude".to_string(),
        system_prompt: String::new(),
        created_at: conv.created_at.clone(),
        updated_at: conv.updated_at.clone(),
        messages,
    };
    let project_uuid = conv.project.as_ref().map(|p| p.uuid.clone());
    Some((data, project_uuid))
}

/// Parse a Claude Desktop `conversations.json` into a Vec of `(ChatFileData, project_uuid)`.
pub fn parse_claude_conversations(
    bytes: &[u8],
) -> Result<Vec<(ChatFileData, Option<String>)>, String> {
    let conversations: Vec<ClaudeConversation> =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Claude Desktop JSON: {e}"))?;
    Ok(conversations
        .iter()
        .filter_map(claude_conversation_to_chat_data)
        .collect())
}

/// Parse a Claude Desktop `folders.json` into a map of project UUID -> (name, description, system_prompt).
pub fn parse_claude_projects(
    bytes: &[u8],
) -> Result<Vec<(String, String, String, String)>, String> {
    let folders: Vec<ClaudeFolder> =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Claude folders JSON: {e}"))?;

    Ok(folders
        .into_iter()
        .map(|p| {
            (
                p.uuid,
                p.name,
                p.description.unwrap_or_default(),
                p.prompt_template.unwrap_or_default(),
            )
        })
        .collect())
}

/// Return lightweight project previews from `folders.json`.
pub fn preview_claude_projects(bytes: &[u8]) -> Result<Vec<ClaudeProjectPreview>, String> {
    let folders: Vec<ClaudeFolder> =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Claude folders JSON: {e}"))?;

    Ok(folders
        .into_iter()
        .map(|p| {
            let prompt = p.prompt_template.unwrap_or_default();
            ClaudeProjectPreview {
                uuid: p.uuid,
                name: p.name,
                description: p.description.unwrap_or_default(),
                has_prompt: !prompt.is_empty(),
                doc_count: p.docs.len(),
                conversation_count: 0, // filled in by preview_claude_files for legacy format
                has_memory: false,     // filled in by preview_claude_files for legacy format
                prompt_template: prompt,
            }
        })
        .collect())
}

/// Deserialize `memories.json` and build previews, resolving project UUIDs to
/// names using the provided `folders.json` bytes (if available).
pub fn preview_claude_memories(
    mem_bytes: &[u8],
    project_bytes: Option<&[u8]>,
) -> Result<ClaudeMemoryPreview, String> {
    #[derive(Deserialize)]
    struct ClaudeMemoryAccount {
        #[serde(default)]
        conversations_memory: String,
        #[serde(default)]
        folder_memories: std::collections::HashMap<String, String>,
    }

    let accounts: Vec<ClaudeMemoryAccount> =
        serde_json::from_slice(mem_bytes).map_err(|e| format!("Invalid memories JSON: {e}"))?;

    let account = accounts.into_iter().next().unwrap_or(ClaudeMemoryAccount {
        conversations_memory: String::new(),
        folder_memories: std::collections::HashMap::new(),
    });

    // Build UUID → name map from folders.json
    let name_map: std::collections::HashMap<String, String> = project_bytes
        .and_then(|b| serde_json::from_slice::<Vec<ClaudeFolder>>(b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p.uuid, p.name))
        .collect();

    let folder_memories: Vec<ClaudeProjectMemoryPreview> = account
        .folder_memories
        .into_iter()
        .filter(|(_, mem)| !mem.trim().is_empty())
        .map(|(uuid, memory)| {
            let folder_name = name_map
                .get(&uuid)
                .cloned()
                .unwrap_or_else(|| format!("Unknown project ({uuid})"));
            ClaudeProjectMemoryPreview {
                project_uuid: uuid,
                folder_name,
                memory,
            }
        })
        .collect();

    Ok(ClaudeMemoryPreview {
        conversations_memory: account.conversations_memory,
        folder_memories,
    })
}

/// Lightweight preview of a Claude Desktop conversation for the UI picker.
#[derive(Debug, Clone, Serialize)]
pub struct ClaudeConversationPreview {
    pub uuid: String,
    pub name: String,
    pub message_count: usize,
    pub created_at: String,
    pub updated_at: String,
    pub project_uuid: Option<String>,
    /// First user message text, truncated to ~280 chars. Used for matching
    /// orphan conversations to projects when the title is generic ("Chat").
    #[serde(default)]
    pub first_user_message: String,
    /// Claude-generated conversation overview from the export (~84% of chats
    /// carry one). The highest-signal matching text: already distilled, and
    /// present even when the title is generic and the opener is vague.
    /// Truncated to ~600 chars.
    #[serde(default)]
    pub summary: String,
    /// All messages for in-app preview (role + content).
    #[serde(default)]
    pub messages: Vec<ClaudeMessagePreview>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaudeMessagePreview {
    pub role: String,
    pub content: String,
}

/// Lightweight preview of a Claude Desktop project for the UI picker.
#[derive(Debug, Clone, Serialize)]
pub struct ClaudeProjectPreview {
    pub uuid: String,
    pub name: String,
    pub description: String,
    pub has_prompt: bool,
    pub doc_count: usize,
    pub conversation_count: usize,
    pub has_memory: bool,
    /// Full prompt template text — used by the chat→project matcher to score
    /// orphan chats by keyword overlap. Not displayed to the user.
    #[serde(default)]
    pub prompt_template: String,
}

/// Preview of Claude Desktop memories.
#[derive(Debug, Clone, Serialize)]
pub struct ClaudeMemoryPreview {
    pub conversations_memory: String,
    pub folder_memories: Vec<ClaudeProjectMemoryPreview>,
}

/// A single project memory entry for preview.
#[derive(Debug, Clone, Serialize)]
pub struct ClaudeProjectMemoryPreview {
    pub project_uuid: String,
    pub folder_name: String,
    pub memory: String,
}

/// True when a conversation has at least one importable message: a human or
/// assistant message with non-empty extracted content. Claude exports contain
/// husks (deleted / content-stripped chats) whose messages all have empty
/// `text` and `content` — the import path drops them, so the preview must too.
fn claude_conversation_has_content(c: &ClaudeConversation) -> bool {
    c.chat_messages.iter().any(|m| {
        matches!(m.sender.as_str(), "human" | "assistant")
            && !extract_claude_message_content(m).is_empty()
    })
}

/// Parse `conversations.json` and return lightweight previews (no message
/// content) plus the number of conversations skipped for having no importable
/// content anywhere (empty or contentless in the export itself).
pub fn preview_claude_conversations(
    bytes: &[u8],
) -> Result<(Vec<ClaudeConversationPreview>, usize), String> {
    let conversations: Vec<ClaudeConversation> =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Claude Desktop JSON: {e}"))?;

    let total = conversations.len();
    let previews: Vec<ClaudeConversationPreview> = conversations
        .into_iter()
        .filter(claude_conversation_has_content)
        .map(|c| {
            let msg_count = c.chat_messages.len();
            let first_user_message = c
                .chat_messages
                .iter()
                .find(|m| m.sender == "human")
                .map(|m| {
                    let raw = extract_claude_message_content(m);
                    truncate_chars(&raw, 280)
                })
                .unwrap_or_default();
            let messages = c
                .chat_messages
                .iter()
                .map(|m| {
                    let role = if m.sender == "human" {
                        "user"
                    } else {
                        "assistant"
                    }
                    .to_string();
                    let content = extract_claude_message_content(m);
                    ClaudeMessagePreview { role, content }
                })
                .collect();
            ClaudeConversationPreview {
                uuid: c.uuid,
                name: c.name,
                message_count: msg_count,
                created_at: c.created_at,
                updated_at: c.updated_at,
                project_uuid: c.project.map(|p| p.uuid),
                first_user_message,
                summary: truncate_chars(c.summary.as_deref().unwrap_or(""), 600),
                messages,
            }
        })
        .collect();
    let skipped_empty = total - previews.len();
    Ok((previews, skipped_empty))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

/// Parse a Claude Desktop `conversations.json`, filtering to only the given UUIDs.
/// If `selected_ids` is empty, parses all. Returns `(ChatFileData, project_uuid)` pairs.
pub fn parse_claude_conversations_filtered(
    bytes: &[u8],
    selected_ids: &[String],
) -> Result<Vec<(ChatFileData, Option<String>)>, String> {
    if selected_ids.is_empty() {
        return parse_claude_conversations(bytes);
    }
    let conversations: Vec<ClaudeConversation> =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Claude Desktop JSON: {e}"))?;
    let id_set: std::collections::HashSet<&str> = selected_ids.iter().map(|s| s.as_str()).collect();
    Ok(conversations
        .iter()
        .filter(|c| id_set.contains(c.uuid.as_str()))
        .filter_map(claude_conversation_to_chat_data)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_test_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(".chat-path-test-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap()
    }

    fn path_test_db(session_id: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE workspaces (id TEXT, name TEXT);
             CREATE TABLE folders (id TEXT, name TEXT);
             CREATE TABLE chat_sessions (
                 id TEXT, workspace_id TEXT, folder_id TEXT, title TEXT,
                 model_name TEXT, system_prompt TEXT, created_at TEXT, updated_at TEXT);
             CREATE TABLE messages (
                 id TEXT, session_id TEXT, role TEXT, content TEXT, model_name TEXT,
                 tokens_used INTEGER, duration_ms INTEGER, created_at TEXT);
             INSERT INTO workspaces (id, name) VALUES ('workspace', 'Workspace');",
        ).unwrap();
        conn.execute(
            "INSERT INTO chat_sessions
             (id, workspace_id, folder_id, title, model_name, system_prompt, created_at, updated_at)
             VALUES (?1, 'workspace', '', 'Test', 'model', '', 'now', 'now')",
            [session_id],
        ).unwrap();
        conn
    }

    #[test]
    fn path_guard_writer_locks_are_per_session_and_span_snapshot_loading() {
        let dir = path_test_dir();
        let root = dir.path().to_path_buf();
        let writer = session_file_writer_lock("serialized-session").unwrap();
        let same_writer = session_file_writer_lock("serialized-session").unwrap();
        let other_writer = session_file_writer_lock("independent-session").unwrap();
        assert!(Arc::ptr_eq(&writer, &same_writer));
        assert!(!Arc::ptr_eq(&writer, &other_writer));
        let guard = writer.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let conn = path_test_db("serialized-session");
            started_tx.send(()).unwrap();
            let result = write_session_file(&conn, &root, "serialized-session", None);
            finished_tx.send(result).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(finished_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err());
        assert!(!dir.path().join("Workspace").exists());
        drop(guard);
        finished_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        handle.join().unwrap();
        assert!(dir.path().join("Workspace/serialized-session.json").is_file());
    }

    #[test]
    fn path_guard_previous_variants_roundtrip_for_durable_outbox() {
        let variants = SessionFileVariants {
            plain: PathBuf::from("chats/Workspace/session.json"),
            encrypted: PathBuf::from("chats/Workspace/session.json.enc"),
        };
        let json = serde_json::to_string(&variants).unwrap();
        let restored: SessionFileVariants = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.plain, variants.plain);
        assert_eq!(restored.encrypted, variants.encrypted);
    }

    #[test]
    fn path_guard_accepts_non_uuid_ids_and_rejects_path_syntax() {
        for id in ["demo-chat-1", "legacy_session.2", "chat name", "会話-1"] {
            assert!(validate_session_id(id).is_ok(), "{id}");
        }
        for id in [
            "", ".", "..", "../victim", "/absolute", "..\\victim", "C:\\victim",
            "chat:stream", "chat\0name", "chat\nname", "name.", "name ", "CON", "nul.txt",
        ] {
            assert!(validate_session_id(id).is_err(), "{id:?}");
        }
        assert_eq!(sanitize_dir_name(".."), "_");
        assert_eq!(sanitize_dir_name(" . "), "_");
        assert!(validate_session_id(&"a".repeat(241)).is_err());
    }

    #[test]
    fn path_guard_write_rejects_unsafe_id_before_creating_storage() {
        let dir = path_test_dir();
        let root = dir.path().join("chats");
        let conn = path_test_db("../outside");
        assert!(write_session_file(&conn, &root, "../outside", None).is_err());
        assert!(!root.exists());
        assert!(!dir.path().join("outside.json").exists());
    }

    #[test]
    fn path_guard_writes_legacy_id_and_migrates_only_after_success() {
        let dir = path_test_dir();
        let root = dir.path();
        let conn = path_test_db("demo-chat-1");
        let legacy = session_file_path(root, "demo-chat-1", false);
        std::fs::write(&legacy, "legacy copy").unwrap();
        write_session_file(&conn, root, "demo-chat-1", None).unwrap();
        let path = root.join("Workspace/demo-chat-1.json");
        assert_eq!(read_session_file(&path, None).unwrap().id, "demo-chat-1");
        assert!(!legacy.exists());
        let test_key = ChatCryptoKey::from_passphrase("test-passphrase");
        write_session_file(&conn, root, "demo-chat-1", Some(&test_key)).unwrap();
        assert!(!path.exists());
        assert_eq!(
            read_session_file(&root.join("Workspace/demo-chat-1.json.enc"), Some(&test_key))
                .unwrap().id,
            "demo-chat-1"
        );
    }

    #[test]
    fn path_guard_delete_and_hierarchy_preflight_every_variant() {
        let dir = path_test_dir();
        let root = dir.path().join("chats");
        std::fs::create_dir(&root).unwrap();
        let plain = root.join("safe.json");
        let outside = dir.path().join("outside.json.enc");
        std::fs::write(&plain, "keep").unwrap();
        std::fs::write(&outside, "outside").unwrap();
        let variants = SessionFileVariants { plain: plain.clone(), encrypted: outside.clone() };
        assert!(delete_session_file_variants(&root, &variants, "safe").is_err());
        let previous = HashMap::from([("safe".into(), variants)]);
        assert!(sync_session_files_for_hierarchy_change(
            &path_test_db("safe"), &root, &["safe".into()], &previous, None,
        ).is_err());
        assert_eq!(std::fs::read_to_string(plain).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "outside");
        assert!(!root.join("Workspace").exists());
    }

    #[test]
    fn path_guard_cleanup_cannot_prune_outside_or_storage_root() {
        let dir = path_test_dir();
        let root = dir.path().join("chats");
        let nested = root.join("Workspace/Folder");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(prune_empty_parent_dirs(&root, &dir.path().join("missing.json")).is_err());
        prune_empty_parent_dirs(&root, &nested.join("missing.json")).unwrap();
        assert!(root.is_dir());
        assert!(!root.join("Workspace").exists());
        assert!(validate_store_file(&root, &root.join("../escape.json")).is_err());
    }

    #[test]
    fn path_guard_reencryption_roundtrip_uses_atomic_replacement() {
        let dir = path_test_dir();
        let root = dir.path();
        write_session_file(&path_test_db("legacy-chat"), root, "legacy-chat", None).unwrap();
        let test_key = ChatCryptoKey::from_passphrase("test-passphrase");
        assert_eq!(reencrypt_all_files(root, None, Some(&test_key)).unwrap(), 1);
        assert!(!root.join("Workspace/legacy-chat.json").exists());
        assert_eq!(reencrypt_all_files(root, Some(&test_key), None).unwrap(), 1);
        assert!(!root.join("Workspace/legacy-chat.json.enc").exists());
        assert_eq!(
            read_session_file(&root.join("Workspace/legacy-chat.json"), None).unwrap().id,
            "legacy-chat"
        );
        let names: Vec<_> = std::fs::read_dir(root.join("Workspace"))
            .unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["legacy-chat.json"]);
    }

    #[test]
    fn test_v2_envelope_encryption_roundtrip() {
        let dir = path_test_dir();
        let root = dir.path();
        let conn = path_test_db("test-session-v2");
        let key = ChatCryptoKey::from_passphrase("super-secret-passphrase");
        write_session_file(&conn, root, "test-session-v2", Some(&key)).unwrap();

        let enc_file = root.join("Workspace/test-session-v2.json.enc");
        assert!(enc_file.exists());

        // Verify that the file on disk is an EncryptedFile with version: 2
        let raw_bytes = std::fs::read(&enc_file).unwrap();
        let envelope: EncryptedFile = serde_json::from_slice(&raw_bytes).unwrap();
        assert_eq!(envelope.version, 2);
        assert!(envelope.encrypted);

        // Verify decrypt with key
        let decrypted = read_session_file(&enc_file, Some(&key)).unwrap();
        assert_eq!(decrypted.id, "test-session-v2");

        // Verify decrypt with wrong key fails
        let wrong_key = ChatCryptoKey::from_passphrase("wrong-passphrase");
        assert!(read_session_file(&enc_file, Some(&wrong_key)).is_err());
    }

    #[test]
    fn test_v1_envelope_backward_compatibility_and_upgrade_to_v2() {
        use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
        use aes_gcm::Aes256Gcm;
        use aes_gcm::aead::rand_core::RngCore;

        let dir = path_test_dir();
        let root = dir.path();
        let conn = path_test_db("test-session-v1");

        // Write a mock v1 encrypted envelope manually
        let data = load_from_db(&conn, "test-session-v1").unwrap();
        let json_bytes = serde_json::to_vec_pretty(&data).unwrap();
        let passphrase = "legacy-passphrase";

        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let key_bytes = derive_legacy_key(passphrase, &salt);
        let cipher = Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&key_bytes));
        let ciphertext = cipher.encrypt(&nonce, json_bytes.as_ref()).unwrap();

        let envelope_v1 = EncryptedFile {
            encrypted: true,
            version: 1,
            salt: B64.encode(salt),
            nonce: B64.encode(nonce.as_slice()),
            ciphertext: B64.encode(&ciphertext),
        };
        let ws_dir = root.join("Workspace");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let enc_file = ws_dir.join("test-session-v1.json.enc");
        std::fs::write(&enc_file, serde_json::to_vec_pretty(&envelope_v1).unwrap()).unwrap();

        // 1. Reading with a ChatCryptoKey derived from the legacy passphrase succeeds
        let crypto_key = ChatCryptoKey::from_passphrase(passphrase);
        let decrypted = read_session_file(&enc_file, Some(&crypto_key)).unwrap();
        assert_eq!(decrypted.id, "test-session-v1");

        // 2. Reading with a ChatCryptoKey without legacy passphrase fails with helpful error
        let master_key_only = ChatCryptoKey::from_master_key(*crypto_key.master_key());
        let err = read_session_file(&enc_file, Some(&master_key_only)).unwrap_err();
        assert!(err.contains("requires original passphrase"));

        // 3. Re-encrypting upgrades the file to version 2
        let count = reencrypt_all_files(root, Some(&crypto_key), Some(&crypto_key)).unwrap();
        assert_eq!(count, 1);

        let upgraded_bytes = std::fs::read(&enc_file).unwrap();
        let upgraded_envelope: EncryptedFile = serde_json::from_slice(&upgraded_bytes).unwrap();
        assert_eq!(upgraded_envelope.version, 2);

        // 4. Now master_key_only CAN decrypt because it is version 2!
        let decrypted_v2 = read_session_file(&enc_file, Some(&master_key_only)).unwrap();
        assert_eq!(decrypted_v2.id, "test-session-v1");
    }

    #[cfg(unix)]
    #[test]
    fn path_guard_rejects_symlink_roots_ancestors_and_dangling_targets() {
        use std::os::unix::fs::symlink;
        let dir = path_test_dir();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let root = dir.path().join("chats");
        symlink(&real, &root).unwrap();
        assert!(atomic_write_store_file(&root, &root.join("safe.json"), b"unsafe").is_err());
        assert!(reencrypt_all_files(&root, None, None).is_err());
        std::fs::remove_file(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        symlink(&real, root.join("Workspace")).unwrap();
        assert!(write_session_file(&path_test_db("safe"), &root, "safe", None).is_err());
        assert!(reencrypt_all_files(&root, None, None).is_err());
        std::fs::remove_file(root.join("Workspace")).unwrap();
        let missing = dir.path().join("not-created");
        symlink(&missing, root.join("safe.json")).unwrap();
        assert!(atomic_write_store_file(&root, &root.join("safe.json"), b"unsafe").is_err());
        assert!(!missing.exists());
        assert!(std::fs::read_dir(real).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn path_guard_allows_trusted_root_parent_aliases() {
        use std::os::unix::fs::symlink;
        let dir = path_test_dir();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        let root = alias.join("chats");
        atomic_write_store_file(&root, &root.join("safe.json"), b"new").unwrap();
        assert_eq!(std::fs::read(real.join("chats/safe.json")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn path_guard_write_and_delete_reject_symlink_twins_before_any_changes() {
        use std::os::unix::fs::symlink;
        let dir = path_test_dir();
        let root = dir.path().join("chats");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "outside").unwrap();
        let plain = root.join("safe.json");
        std::fs::write(&plain, "keep").unwrap();
        let encrypted = root.join("safe.json.enc");
        symlink(&outside, &encrypted).unwrap();
        let variants = SessionFileVariants { plain: plain.clone(), encrypted };
        assert!(delete_session_file_variants(&root, &variants, "safe").is_err());
        assert!(write_session_file(&path_test_db("safe"), &root, "safe", None).is_err());
        assert!(reencrypt_all_files(&root, None, None).is_err());
        assert_eq!(std::fs::read_to_string(plain).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "outside");
        assert!(!root.join("Workspace").exists());
    }

    #[cfg(unix)]
    #[test]
    fn path_guard_atomic_write_does_not_follow_predictable_temporary_links() {
        use std::os::unix::fs::symlink;
        let dir = path_test_dir();
        let root = dir.path().join("chats");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "keep").unwrap();
        symlink(&outside, root.join("safe.json.tmp")).unwrap();
        atomic_write_store_file(&root, &root.join("safe.json"), b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(root.join("safe.json")).unwrap(), "new");
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn v2_extractor_reads_content_blocks_when_text_is_empty() {
        // Real Claude Desktop v2 exports put message body in `content[]` blocks
        // and leave `text` empty. Regression for the 0-rows import bug.
        let msg = claude_v2::V2Message {
            uuid: "u1".into(),
            text: String::new(),
            sender: "human".into(),
            content: vec![claude_v2::V2ContentBlock {
                block_type: "text".into(),
                text: Some("hello world".into()),
                thinking: None,
                name: None,
                input: None,
            }],
            created_at: "2026-05-20T00:00:00Z".into(),
            attachments: Vec::new(),
            files: Vec::new(),
        };
        let out = extract_claude_message_content_v2(&msg);
        assert_eq!(out, "hello world");
    }

    #[test]
    fn v2_extractor_falls_back_to_text_when_no_blocks() {
        let msg = claude_v2::V2Message {
            uuid: "u2".into(),
            text: "legacy body".into(),
            sender: "human".into(),
            content: Vec::new(),
            created_at: "2026-05-20T00:00:00Z".into(),
            attachments: Vec::new(),
            files: Vec::new(),
        };
        let out = extract_claude_message_content_v2(&msg);
        assert_eq!(out, "legacy body");
    }

    #[test]
    fn claude_empty_name_falls_back_to_first_user_message() {
        // Claude Desktop leaves ~7% of conversation names empty; those must not
        // import as blank titles (rendered "Untitled" in the UI).
        let conv: ClaudeConversation = serde_json::from_str(
            r#"{
                "uuid": "c1",
                "name": "",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m1", "text": "How do I center a div?", "sender": "human", "created_at": "2026-05-20T00:00:00Z" },
                    { "uuid": "m2", "text": "Use flexbox.", "sender": "assistant", "created_at": "2026-05-20T00:00:30Z" }
                ]
            }"#,
        )
        .unwrap();
        let (data, _) = claude_conversation_to_chat_data(&conv).unwrap();
        assert_eq!(data.title, "How do I center a div?");
    }

    #[test]
    fn claude_whitespace_name_falls_back_to_untitled_when_no_user_message() {
        let conv: ClaudeConversation = serde_json::from_str(
            r#"{
                "uuid": "c2",
                "name": "   ",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m1", "text": "Sure, here you go.", "sender": "assistant", "created_at": "2026-05-20T00:00:00Z" }
                ]
            }"#,
        )
        .unwrap();
        let (data, _) = claude_conversation_to_chat_data(&conv).unwrap();
        assert_eq!(data.title, "Untitled Chat");
    }

    #[test]
    fn claude_literal_untitled_name_falls_back_to_first_user_message() {
        // Claude exports name some conversations literally "Untitled"; treat
        // that the same as an empty name so the imported title is meaningful.
        let conv: ClaudeConversation = serde_json::from_str(
            r#"{
                "uuid": "c4",
                "name": "Untitled",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m1", "text": "Translate to English", "sender": "human", "created_at": "2026-05-20T00:00:00Z" }
                ]
            }"#,
        )
        .unwrap();
        let (data, _) = claude_conversation_to_chat_data(&conv).unwrap();
        assert_eq!(data.title, "Translate to English");
    }

    #[test]
    fn claude_preview_skips_contentless_husks_and_counts_them() {
        // Claude exports contain husks of deleted/stripped chats: messages
        // exist but every text/content/attachment field is empty. The import
        // path drops them, so the preview must too — otherwise they show as
        // unidentifiable "Untitled" rows that can never actually import.
        let bytes = r#"[
            {
                "uuid": "husk",
                "name": "",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m1", "text": "", "content": [], "sender": "human", "created_at": "2026-05-20T00:00:00Z" },
                    { "uuid": "m2", "text": "", "content": [], "sender": "assistant", "created_at": "2026-05-20T00:00:30Z" }
                ]
            },
            {
                "uuid": "real",
                "name": "CSS Layout Help",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m3", "text": "How do I center a div?", "sender": "human", "created_at": "2026-05-20T00:00:00Z" }
                ]
            }
        ]"#;
        let (previews, skipped_empty) = preview_claude_conversations(bytes.as_bytes()).unwrap();
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].uuid, "real");
        assert_eq!(skipped_empty, 1);
    }

    #[test]
    fn claude_present_name_is_preserved() {
        let conv: ClaudeConversation = serde_json::from_str(
            r#"{
                "uuid": "c3",
                "name": "CSS Layout Help",
                "created_at": "2026-05-20T00:00:00Z",
                "updated_at": "2026-05-20T00:01:00Z",
                "chat_messages": [
                    { "uuid": "m1", "text": "hi", "sender": "human", "created_at": "2026-05-20T00:00:00Z" }
                ]
            }"#,
        )
        .unwrap();
        let (data, _) = claude_conversation_to_chat_data(&conv).unwrap();
        assert_eq!(data.title, "CSS Layout Help");
    }

    #[test]
    fn claude_title_fallback_truncates_long_first_message() {
        let long = "a ".repeat(200);
        let msgs = vec![ChatFileMessage {
            id: "m1".into(),
            role: "user".into(),
            content: long,
            model: None,
            tokens_used: None,
            duration_ms: None,
            timestamp: "2026-05-20T00:00:00Z".into(),
        }];
        let title = claude_title_or_fallback("", &msgs);
        assert!(title.ends_with("..."));
        assert_eq!(title.chars().count(), 120);
    }

    #[test]
    fn test_gpt_parse_normal() {
        let json_str = r#"{
            "id": "conv-1",
            "title": "Test Title",
            "create_time": 1700000000.0,
            "update_time": 1700000010.0,
            "current_node": "node-2",
            "mapping": {
                "node-1": {
                    "id": "node-1",
                    "parent": null,
                    "message": {
                        "id": "msg-1",
                        "author": { "role": "user" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Hello world"]
                        },
                        "create_time": 1700000000.0,
                        "metadata": null
                    }
                },
                "node-2": {
                    "id": "node-2",
                    "parent": "node-1",
                    "message": {
                        "id": "msg-2",
                        "author": { "role": "assistant" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Hi there!"]
                        },
                        "create_time": 1700000005.0,
                        "metadata": { "model_slug": "gpt-4" }
                    }
                }
            }
        }"#;
        let conv: GptConversation = serde_json::from_str(json_str).unwrap();
        let res = parse_gpt_conversation(&conv).unwrap();
        assert_eq!(res.title, "Test Title");
        assert_eq!(res.messages.len(), 2);
        assert_eq!(res.messages[0].role, "user");
        assert_eq!(res.messages[0].content, "Hello world");
        assert_eq!(res.messages[1].role, "assistant");
        assert_eq!(res.messages[1].content, "Hi there!");
        assert_eq!(res.messages[1].model.as_deref(), Some("gpt-4"));
    }

    #[test]
    fn test_gpt_parse_missing_current_node_fallback() {
        let json_str = r#"{
            "id": "conv-2",
            "title": "",
            "create_time": null,
            "update_time": null,
            "current_node": null,
            "mapping": {
                "node-1": {
                    "id": "node-1",
                    "parent": null,
                    "message": {
                        "id": "msg-1",
                        "author": { "role": "user" },
                        "content": {
                            "content_type": "text",
                            "parts": ["First message"]
                        },
                        "create_time": null,
                        "metadata": null
                    }
                },
                "node-2": {
                    "id": "node-2",
                    "parent": "node-1",
                    "message": {
                        "id": "msg-2",
                        "author": { "role": "assistant" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Second message"]
                        },
                        "create_time": null,
                        "metadata": null
                    }
                }
            }
        }"#;
        let conv: GptConversation = serde_json::from_str(json_str).unwrap();
        let res = parse_gpt_conversation(&conv).unwrap();
        assert_eq!(res.title, "First message");
        assert_eq!(res.messages.len(), 2);
    }

    #[test]
    fn test_gpt_parse_null_message_handling() {
        let json_str = r#"{
            "id": "conv-3",
            "title": "Null Message Node",
            "create_time": 1700000000.0,
            "update_time": 1700000010.0,
            "current_node": "node-3",
            "mapping": {
                "node-1": {
                    "id": "node-1",
                    "parent": null,
                    "message": null
                },
                "node-2": {
                    "id": "node-2",
                    "parent": "node-1",
                    "message": {
                        "id": "msg-2",
                        "author": { "role": "user" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Valid user message"]
                        },
                        "create_time": 1700000000.0,
                        "metadata": null
                    }
                },
                "node-3": {
                    "id": "node-3",
                    "parent": "node-2",
                    "message": null
                }
            }
        }"#;
        let conv: GptConversation = serde_json::from_str(json_str).unwrap();
        let res = parse_gpt_conversation(&conv).unwrap();
        assert_eq!(res.messages.len(), 1);
        assert_eq!(res.messages[0].content, "Valid user message");
    }

    #[test]
    fn test_gpt_parse_non_text_parts() {
        let json_str = r#"{
            "id": "conv-4",
            "title": "Non-Text Parts",
            "create_time": 1700000000.0,
            "update_time": 1700000010.0,
            "current_node": "node-1",
            "mapping": {
                "node-1": {
                    "id": "node-1",
                    "parent": null,
                    "message": {
                        "id": "msg-1",
                        "author": { "role": "user" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Text part", { "type": "image" }, "Another text"]
                        },
                        "create_time": 1700000000.0,
                        "metadata": null
                    }
                }
            }
        }"#;
        let conv: GptConversation = serde_json::from_str(json_str).unwrap();
        let res = parse_gpt_conversation(&conv).unwrap();
        assert_eq!(res.messages.len(), 1);
        assert_eq!(res.messages[0].content, "Text partAnother text");
    }

    #[test]
    fn test_gpt_parse_no_importable_messages() {
        let json_str = r#"{
            "id": "conv-5",
            "title": "No Importable",
            "create_time": 1700000000.0,
            "update_time": 1700000010.0,
            "current_node": "node-1",
            "mapping": {
                "node-1": {
                    "id": "node-1",
                    "parent": null,
                    "message": {
                        "id": "msg-1",
                        "author": { "role": "tool" },
                        "content": {
                            "content_type": "text",
                            "parts": ["Tool message should be ignored"]
                        },
                        "create_time": 1700000000.0,
                        "metadata": null
                    }
                }
            }
        }"#;
        let conv: GptConversation = serde_json::from_str(json_str).unwrap();
        let res = parse_gpt_conversation(&conv);
        assert!(res.is_err());
    }

    /// Fixture test against a real Claude v2 export.
    ///
    /// The sample data is not checked into the repo, so this test is a no-op
    /// unless `AETHERIUM_CLAUDE_V2_SAMPLE` points at a v2 export directory:
    ///
    /// ```text
    /// AETHERIUM_CLAUDE_V2_SAMPLE=/path/to/Samples/claude/2026-06-04 cargo test
    /// ```
    ///
    /// Assertions are floors rather than exact counts, so any sufficiently
    /// complete export works. Both memories layouts are accepted: v2
    /// `memories.json` and v3 `memories/<uuid>.json`.
    #[test]
    fn test_parsing_actual_v2_sample_export() {
        use std::path::PathBuf;
        let Some(export_path) = std::env::var_os("AETHERIUM_CLAUDE_V2_SAMPLE").map(PathBuf::from)
        else {
            eprintln!(
                "skipping test_parsing_actual_v2_sample_export: \
                 set AETHERIUM_CLAUDE_V2_SAMPLE to a Claude v2 export directory"
            );
            return;
        };
        let export_path = export_path.as_path();
        assert!(
            export_path.is_dir(),
            "AETHERIUM_CLAUDE_V2_SAMPLE is not a directory: {}",
            export_path.display()
        );

        // 1. preview_v2_design_chats
        let (convs_by_project, _) = claude_v2::preview_v2_design_chats(export_path).unwrap();
        // The only design chat in this sample has 0 messages, so it is skipped.
        assert!(
            convs_by_project.is_empty(),
            "design chats should be empty in this sample"
        );

        // 2. load_v2_project_name_map
        let name_map = claude_v2::load_v2_project_name_map(export_path);
        assert!(!name_map.is_empty(), "project name map should not be empty");

        // 3. parse_v2_memories
        let (memory_uuids, memories) =
            claude_v2::parse_v2_memories(export_path, &name_map).unwrap();
        assert!(
            !memories.folder_memories.is_empty(),
            "folder memories should not be empty"
        );

        // 4. preview_v2_projects
        let projects =
            claude_v2::preview_v2_projects(export_path, &memory_uuids, &convs_by_project).unwrap();
        assert!(!projects.is_empty(), "projects should not be empty");
        // Count is deliberately a floor, not an equality: the assertion tracks
        // the export *format*, and pinning it to one snapshot made the test fail
        // on every newer export for a reason that was never a format break.
        assert!(
            projects.len() >= 18,
            "expected at least 18 projects, got {}",
            projects.len()
        );

        // 5. parse_v2_design_chats_filtered
        let design_chats_filtered =
            claude_v2::parse_v2_design_chats_filtered(export_path, &[]).unwrap();
        assert!(
            design_chats_filtered.is_empty(),
            "filtered design chats should be empty in this sample"
        );

        // 6. conversations.json (orphan conversations)
        let conv_path = export_path.join("conversations.json");
        if conv_path.is_file() {
            let bytes = std::fs::read(conv_path).unwrap();
            let (orphans, _) = preview_claude_conversations(&bytes).unwrap();
            assert!(
                !orphans.is_empty(),
                "orphan conversations should not be empty"
            );

            let parsed_orphans = parse_claude_conversations_filtered(&bytes, &[]).unwrap();
            assert!(
                !parsed_orphans.is_empty(),
                "parsed orphan conversations should not be empty"
            );

            // 7. Keyword matcher — the export's per-chat `summary` field must
            // improve deterministic matching, never hurt it. Run the matcher
            // with summaries stripped vs. present and compare.
            let memories_map: std::collections::HashMap<String, String> = memories
                .folder_memories
                .iter()
                .map(|m| (m.project_uuid.clone(), m.memory.clone()))
                .collect();
            let mut without_summary = orphans.clone();
            for c in &mut without_summary {
                c.summary = String::new();
            }
            let count_matched = |suggestions: &[claude_v2_match::MatchSuggestion]| {
                suggestions.iter().filter(|s| s.project_uuid.is_some()).count()
            };
            let before = count_matched(&claude_v2_match::suggest_project_for_conversations(
                &without_summary,
                &projects,
                &memories_map,
            ));
            let after = count_matched(&claude_v2_match::suggest_project_for_conversations(
                &orphans,
                &projects,
                &memories_map,
            ));
            eprintln!(
                "keyword matcher on {} orphans: {} matched without summaries, {} with",
                orphans.len(),
                before,
                after
            );
            assert!(
                after >= before,
                "summaries must not reduce keyword matches ({before} -> {after})"
            );
        }
    }

    #[test]
    fn test_parse_gemini_takeout_unprefixed_title() {
        let html_sample = r#"
        <div class="outer-cell">
          Prompted How do I configure Vite?<br>24 Jul 2026, 12:00:00
          <p>You configure Vite in vite.config.ts</p>
        </div>
        "#;
        let sessions = parse_gemini_takeout(html_sample).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "How do I configure Vite?");
        assert_eq!(sessions[0].model, "gemini");
    }
}
