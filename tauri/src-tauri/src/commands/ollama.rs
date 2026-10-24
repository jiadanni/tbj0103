use crate::ollama::client::{ModelInfo, OllamaClient, OllamaMessage};
use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use tauri::{AppHandle, Manager};
use tokio::sync::{oneshot, OnceCell};

// Deduplicates concurrent ensure_ollama_running calls (e.g. from HMR re-mounts).
// The first caller does the real work; all others await the same result.
static OLLAMA_STARTUP_ONCE: OnceCell<OllamaRuntimeStatus> = OnceCell::const_new();

pub struct StreamAbortEntry {
    pub aborted: bool,
    pub cancel_tx: Option<oneshot::Sender<()>>,
}

pub struct StreamAbortState(
    pub std::sync::Mutex<std::collections::HashMap<String, StreamAbortEntry>>,
);

/// Bumped whenever a user-initiated Ollama request starts.
/// Background tasks subscribe to this and abort via tokio::select! so they
/// yield the Ollama queue to the user immediately.
pub struct BackgroundInferenceCancel(pub tokio::sync::watch::Sender<u64>);
const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub session_id: String,
    pub model: String,
    pub messages: Vec<OllamaMessage>,
    pub stream: bool,
    pub ollama_url: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingRequest {
    pub text: String,
    pub model: Option<String>,
    pub ollama_url: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DualModelRequest {
    pub session_id: String,
    pub draft_model: String,
    pub refine_model: String,
    pub messages: Vec<OllamaMessage>,
    pub execution_mode: Option<String>,
    pub ollama_url: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolishPromptRequest {
    pub model: String,
    pub prompt: String,
    pub ollama_url: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OllamaRuntimeStatus {
    pub available: bool,
    pub launched: bool,
    pub message: String,
    pub models: Vec<ModelInfo>,
}

fn context(
    request_id: Option<String>,
    source: &'static str,
    session_id: Option<&str>,
    model: Option<&str>,
    stream: Option<bool>,
) -> crate::ollama::client::RequestContext {
    crate::ollama::client::RequestContext {
        request_id,
        source: Some(source),
        session_id: session_id.map(ToOwned::to_owned),
        model: model.map(ToOwned::to_owned),
        stream,
        timeout_override: None,
    }
}

/// Send a chat message (streaming or non-streaming).
/// For streaming: emits "ollama-stream-{session_id}" events to frontend.
#[tauri::command]
pub async fn send_message(app: AppHandle, req: SendMessageRequest) -> Result<String, String> {
    // Signal background tasks to yield the Ollama queue.
    app.state::<BackgroundInferenceCancel>()
        .0
        .send_modify(|v| *v += 1);
    let client = OllamaClient::new(req.ollama_url)?;
    let ctx = context(
        req.request_id.clone(),
        "send_message",
        Some(&req.session_id),
        Some(&req.model),
        Some(req.stream),
    );
    if req.stream {
        client
            .stream_message_observed(&app, &req.session_id, &req.model, req.messages, &ctx)
            .await
    } else {
        client
            .send_message_observed(&req.model, req.messages, &ctx)
            .await
    }
}

#[tauri::command]
pub async fn list_models(
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<Vec<ModelInfo>, String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(request_id, "list_models", None, None, Some(false));
    client.list_models_observed(&ctx).await
}

/// Same as list_models but bypasses the process-level cache.
/// Called from the frontend's `listModelsFresh` (e.g., Preferences refresh button).
#[tauri::command]
pub async fn list_models_fresh(
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<Vec<ModelInfo>, String> {
    let client = OllamaClient::new(ollama_url)?;
    client.invalidate_model_cache();
    let ctx = context(request_id, "list_models_fresh", None, None, Some(false));
    client.list_models_observed(&ctx).await
}

#[tauri::command]
pub async fn ensure_ollama_running(
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<OllamaRuntimeStatus, String> {
    let normalized_url = ollama_url
        .clone()
        .unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string())
        .trim_end_matches('/')
        .to_string();

    // Deduplicate concurrent calls (e.g. from HMR re-mounts). The first caller
    // performs the real startup check; all others await its result.
    let status = OLLAMA_STARTUP_ONCE
        .get_or_try_init(|| async {
            let client = OllamaClient::new(Some(normalized_url.clone()))?;
            let ctx = context(
                request_id.clone(),
                "ensure_ollama_running",
                None,
                None,
                Some(false),
            );
            if let Ok(models) = client.list_models_observed(&ctx).await {
                return Ok(runtime_status(models, false));
            }

            if normalized_url != DEFAULT_OLLAMA_URL {
                return Err(format!(
                    "Ollama is not reachable at {normalized_url}. Automatic startup is only supported for {DEFAULT_OLLAMA_URL}."
                ));
            }

            launch_ollama_process()?;

            for _ in 0..10 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let retry_client = OllamaClient::new(Some(normalized_url.clone()))?;
                if let Ok(models) = retry_client.list_models_observed(&ctx).await {
                    return Ok(runtime_status(models, true));
                }
            }

            Err("Tried to launch Ollama, but it did not become reachable. Run `ollama serve` manually and try again.".to_string())
        })
        .await
        .map_err(|e| e.clone())?;

    Ok(status.clone())
}

#[tauri::command]
pub async fn generate_title(
    model: String,
    first_message: String,
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<String, String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(
        request_id,
        "generate_title",
        None,
        Some(&model),
        Some(false),
    );
    client
        .generate_title_observed(&model, &first_message, &ctx)
        .await
}

#[tauri::command]
pub async fn generate_title_from_conversation(
    model: String,
    conversation: Vec<OllamaMessage>,
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<String, String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(
        request_id,
        "generate_title_from_conversation",
        None,
        Some(&model),
        Some(false),
    );
    client
        .generate_title_from_conversation_observed(&model, conversation, &ctx)
        .await
}

#[tauri::command]
pub async fn polish_prompt(req: PolishPromptRequest) -> Result<String, String> {
    let client = OllamaClient::new(req.ollama_url)?;
    let ctx = context(
        req.request_id,
        "polish_prompt",
        None,
        Some(&req.model),
        Some(false),
    );
    let prompt = format!(
        "Rewrite the user's prompt for clarity and completeness.\n\
Preserve the original intent, tone, facts, constraints, named entities, code, paths, commands, and requested output format.\n\
Do not answer the prompt.\n\
Do not add new requirements unless they are already strongly implied.\n\
If the input is already clear, return a lightly cleaned version.\n\
Return only the rewritten prompt.\n\n\
User prompt:\n{}",
        req.prompt.trim()
    );
    let messages = vec![OllamaMessage {
        role: "user".to_string(),
        content: prompt,
    }];

    client
        .send_message_observed(&req.model, messages, &ctx)
        .await
        .map(|response| response.trim().to_string())
}

#[tauri::command]
pub async fn generate_embedding(req: EmbeddingRequest) -> Result<Vec<f32>, String> {
    let client = OllamaClient::new(req.ollama_url)?;
    let model = req.model.as_deref().unwrap_or("nomic-embed-text");
    let ctx = context(
        req.request_id,
        "generate_embedding",
        None,
        Some(model),
        Some(false),
    );
    client
        .generate_embedding_observed(model, &req.text, &ctx)
        .await
}

/// Dual-model chat: streams the draft (small) model first via "ollama-stream-{session_id}",
/// then streams the refine (large) model via "ollama-refine-{session_id}" events.
/// The frontend shows the draft answer instantly and upgrades it when the refinement arrives.
#[tauri::command]
pub async fn send_dual_model_message(
    app: AppHandle,
    req: DualModelRequest,
) -> Result<String, String> {
    // Signal background tasks to yield the Ollama queue.
    app.state::<BackgroundInferenceCancel>()
        .0
        .send_modify(|v| *v += 1);
    let client = OllamaClient::new(req.ollama_url)?;
    let execution_mode = req.execution_mode.as_deref().unwrap_or("serial");
    let draft_ctx = context(
        req.request_id.clone(),
        "send_dual_model_message:draft",
        Some(&req.session_id),
        Some(&req.draft_model),
        Some(true),
    );
    let refine_ctx = context(
        req.request_id.clone(),
        "send_dual_model_message:refine",
        Some(&req.session_id),
        Some(&req.refine_model),
        Some(true),
    );

    match execution_mode {
        "serial" => {
            client
                .stream_message_observed(
                    &app,
                    &req.session_id,
                    &req.draft_model,
                    req.messages.clone(),
                    &draft_ctx,
                )
                .await?;
            client
                .stream_refine_message_observed(
                    &app,
                    &req.session_id,
                    &req.refine_model,
                    req.messages,
                    &refine_ctx,
                )
                .await
        }
        "parallel" => {
            OllamaClient::clear_abort_flag(&app, &req.session_id)?;
            let result = tokio::try_join!(
                client.stream_message_unmanaged_observed(
                    &app,
                    &req.session_id,
                    &req.draft_model,
                    req.messages.clone(),
                    &draft_ctx
                ),
                client.stream_refine_message_unmanaged_observed(
                    &app,
                    &req.session_id,
                    &req.refine_model,
                    req.messages,
                    &refine_ctx
                )
            );
            OllamaClient::clear_abort_flag(&app, &req.session_id)?;
            let (_, refine_response) = result?;
            Ok(refine_response)
        }
        other => Err(format!("Unsupported dual-model execution mode: {other}")),
    }
}

#[tauri::command]
pub async fn generate_follow_ups(
    model: String,
    messages: Vec<OllamaMessage>,
    ollama_url: Option<String>,
    request_id: Option<String>,
    memory_context: Option<String>,
) -> Result<Vec<String>, String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(
        request_id,
        "generate_follow_ups",
        None,
        Some(&model),
        Some(false),
    );

    let prompt_messages = build_follow_up_messages(messages, memory_context.as_deref());

    let raw = client
        .send_message_observed(&model, prompt_messages, &ctx)
        .await?;
    let json_str = extract_json_array(&raw);
    if let Ok(v) = serde_json::from_str::<Vec<String>>(&json_str) {
        return Ok(v);
    }
    // Fallback: extract non-empty lines, stripping leading list markers (1. 2. - *)
    let lines: Vec<String> = raw
        .lines()
        .filter_map(|l| {
            let s = l
                .trim()
                .trim_start_matches(|c: char| {
                    c.is_ascii_digit() || c == '.' || c == '-' || c == '*' || c == ')'
                })
                .trim()
                .trim_matches('"')
                .to_string();
            if s.len() > 5 {
                Some(s)
            } else {
                None
            }
        })
        .take(3)
        .collect();
    if lines.is_empty() {
        Err(format!("Failed to parse follow-ups — raw: {raw}"))
    } else {
        Ok(lines)
    }
}

const FOLLOW_UP_INSTRUCTION: &str = "Suggest exactly 3 short follow-up questions the user might ask next in THIS conversation.\n\
    Every question must be directly about the subject of the conversation above. \
    Do not introduce any other subject.\n\
    Return ONLY a JSON array of strings, no markdown: [\"question 1\", \"question 2\", \"question 3\"]";

/// Wraps the conversation with the follow-up request.
///
/// Workspace memories describe the user across *all* chats in the workspace,
/// so they routinely mention unrelated subjects. Appended next to the
/// instruction (as they used to be), small models turned them into follow-ups
/// about other chats every time. They go in a leading system message instead,
/// so the conversation itself is what immediately precedes the instruction.
/// Measured on gemma4:e2b and gemma3:1b: off-topic follow-ups went from 3/3
/// runs to 0/12.
fn build_follow_up_messages(
    messages: Vec<OllamaMessage>,
    memory_context: Option<&str>,
) -> Vec<OllamaMessage> {
    let mut prompt_messages = Vec::with_capacity(messages.len() + 2);
    if let Some(memories) = memory_context.map(str::trim).filter(|s| !s.is_empty()) {
        prompt_messages.push(OllamaMessage {
            role: "system".to_string(),
            content: format!(
                "Background about the user, drawn from other unrelated chats. Use it only to \
                 match their level and phrasing; never suggest questions about these subjects:\n{memories}"
            ),
        });
    }
    prompt_messages.extend(messages);
    prompt_messages.push(OllamaMessage {
        role: "user".to_string(),
        content: FOLLOW_UP_INSTRUCTION.to_string(),
    });
    prompt_messages
}

/// Extracts key topics from a list of text snippets (chat titles, note titles, etc.)
/// using Ollama. Returns a JSON array of { topic, weight } objects.
/// Falls back to an empty array if the model is unavailable.
#[tauri::command]
pub async fn extract_topics(
    texts: Vec<String>,
    model: String,
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<Vec<TopicEntry>, String> {
    if texts.is_empty() {
        return Ok(vec![]);
    }

    let combined: String = texts
        .iter()
        .take(60)
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");

    let prompt = format!(
        "Analyze these text snippets and identify the 10-15 most important knowledge topics being studied:\n\n\
        {combined}\n\n\
        Return ONLY a JSON array like: \
        [{{\"topic\":\"Machine Learning\",\"weight\":9}},{{\"topic\":\"Rust Programming\",\"weight\":6}}]\n\
        Use meaningful multi-word topics, not single generic words. \
        Weight 1-10 based on how prominent the topic is. No explanation, just the JSON array."
    );

    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(
        request_id,
        "extract_topics",
        None,
        Some(&model),
        Some(false),
    );
    let messages = vec![OllamaMessage {
        role: "user".to_string(),
        content: prompt,
    }];

    let raw = client.send_message_observed(&model, messages, &ctx).await?;

    // Parse the JSON array from the response (model may wrap it in markdown)
    let json_str = extract_json_array(&raw);
    serde_json::from_str::<Vec<TopicEntry>>(&json_str)
        .map_err(|e| format!("Failed to parse topics: {e} — raw: {raw}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicEntry {
    pub topic: String,
    pub weight: u32,
}

/// Extracts the first balanced JSON array `[...]` from a raw model response.
///
/// Strategy:
/// 1. If the response contains a markdown code fence (``` ... ```), extract the
///    content inside it — models frequently wrap their JSON output in fences.
/// 2. Within the selected text, find the first `[` and walk bytes, tracking
///    string/escape state and bracket depth, to locate the matching `]`.
///    This avoids the brittle find('[') / rfind(']') pattern, which returns an
///    invalid slice when there are multiple arrays or surrounding brackets.
fn extract_json_array(s: &str) -> String {
    let text = extract_from_code_fence(s).unwrap_or(s);
    extract_balanced_array(text).unwrap_or_else(|| "[]".to_string())
}

/// Returns the text inside the first ``` ... ``` fence, skipping any language tag.
fn extract_from_code_fence(s: &str) -> Option<&str> {
    let start = s.find("```")?;
    let after_marker = &s[start + 3..];
    // Skip optional language identifier (e.g. "json") up to the first newline.
    let nl = after_marker.find('\n')?;
    let content_start = start + 3 + nl + 1;
    let rest = &s[content_start..];
    let fence_end = rest.find("```")?;
    Some(&rest[..fence_end])
}

/// Finds the first `[` in `s` and returns the balanced `[...]` substring,
/// respecting quoted strings and escape sequences.
fn extract_balanced_array(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let start = bytes.iter().position(|&b| b == b'[')?;
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape_next = false;
    for (i, &b) in bytes[start..].iter().enumerate() {
        if escape_next {
            escape_next = false;
            continue;
        }
        if in_string {
            match b {
                b'\\' => escape_next = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(s[start..=start + i].to_string());
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Cancel an in-progress stream for the given session.
#[tauri::command]
pub async fn stop_stream(
    session_id: String,
    state: tauri::State<'_, StreamAbortState>,
) -> Result<(), String> {
    let mut abort_map = state.0.lock().map_err(|e| e.to_string())?;
    let entry = abort_map.entry(session_id).or_insert(StreamAbortEntry {
        aborted: false,
        cancel_tx: None,
    });
    entry.aborted = true;
    if let Some(cancel_tx) = entry.cancel_tx.take() {
        let _ = cancel_tx.send(());
    }
    Ok(())
}

/// Unload a single model from Ollama's runner cache, freeing its RAM/VRAM.
/// Issues an empty generate with `keep_alive: 0`. Returns Ok even when the
/// model wasn't actually loaded — Ollama's response is identical.
#[tauri::command]
pub async fn unload_model(
    model: String,
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<(), String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(request_id, "unload_model", None, Some(&model), Some(false));
    client.unload_model_observed(&model, &ctx).await
}

/// Return the list of models Ollama currently has resident (live `/api/ps`).
#[tauri::command]
pub async fn list_loaded_models(
    ollama_url: Option<String>,
    request_id: Option<String>,
) -> Result<Vec<crate::ollama::client::LoadedModelInfo>, String> {
    let client = OllamaClient::new(ollama_url)?;
    let ctx = context(request_id, "list_loaded_models", None, None, Some(false));
    client.list_loaded_models_observed(&ctx).await
}

fn runtime_status(models: Vec<ModelInfo>, launched: bool) -> OllamaRuntimeStatus {
    let model_count = models.len();
    let message = if launched {
        format!("Ollama started successfully. {model_count} model(s) found.")
    } else {
        format!("Ollama is running. {model_count} model(s) found.")
    };

    OllamaRuntimeStatus {
        available: true,
        launched,
        message,
        models,
    }
}

fn launch_ollama_process() -> Result<(), String> {
    // OLLAMA_NUM_PARALLEL=1 and OLLAMA_MAX_LOADED_MODELS=1 cap concurrent
    // inference and VRAM usage so the process yields under system memory pressure.
    #[cfg(not(target_os = "windows"))]
    let result = Command::new("nice")
        .arg("-n")
        .arg("10")
        .arg("ollama")
        .arg("serve")
        .env("OLLAMA_NUM_PARALLEL", "1")
        .env("OLLAMA_MAX_LOADED_MODELS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    #[cfg(target_os = "windows")]
    let result = Command::new("ollama")
        .arg("serve")
        .env("OLLAMA_NUM_PARALLEL", "1")
        .env("OLLAMA_MAX_LOADED_MODELS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    result
        .map(|_| ())
        .map_err(|e| format!("Failed to launch `ollama serve`: {e}"))
}

#[cfg(test)]
mod tests {
    use super::{build_follow_up_messages, OllamaMessage, FOLLOW_UP_INSTRUCTION};

    fn chat() -> Vec<OllamaMessage> {
        vec![
            OllamaMessage {
                role: "user".to_string(),
                content: "Why two Dakotas?".to_string(),
            },
            OllamaMessage {
                role: "assistant".to_string(),
                content: "Senate seats.".to_string(),
            },
        ]
    }

    #[test]
    fn follow_ups_without_memory_add_only_the_instruction() {
        for memory in [None, Some("   ")] {
            let msgs = build_follow_up_messages(chat(), memory);
            assert_eq!(msgs.len(), 3);
            assert_eq!(msgs[0].content, "Why two Dakotas?");
            assert_eq!(msgs[2].content, FOLLOW_UP_INSTRUCTION);
        }
    }

    #[test]
    fn follow_ups_keep_workspace_memory_away_from_the_instruction() {
        let msgs = build_follow_up_messages(chat(), Some("User is researching olive oil"));
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, "system");
        assert!(msgs[0].content.contains("olive oil"));
        assert_eq!(msgs[3].role, "user");
        assert_eq!(msgs[3].content, FOLLOW_UP_INSTRUCTION);
        assert!(!msgs[3].content.contains("olive oil"));
    }
}
