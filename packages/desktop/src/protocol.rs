//! Prime Agent Desktop GUI <-> Node gui-host bridge protocol.
//!
//! Standalone serde data model. Depends only on `serde` and `serde_json`.
//! Field names serialize as camelCase to match `packages/gui-host/protocol-shared.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ============================================================================
// 1. JSON-RPC envelopes
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub id: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcError {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn success(id: impl Into<String>, result: Value) -> Self {
        Self {
            id: id.into(),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: impl Into<String>, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ok: false,
            result: None,
            error: Some(RpcError {
                code: code.into(),
                message: message.into(),
                data: None,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcEvent {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub data: Value,
}

// ============================================================================
// 2. Session, message blocks, attachments, and protocol updates
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    pub session_path: String,
    pub name: String,
    pub cwd: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub thinking_level: String,
    /// Context usage percentage in 0..=100. `None` after compaction until the
    /// next LLM usage report; the UI must render `--%`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub is_streaming: bool,
    #[serde(default)]
    pub is_compacting: bool,
    pub role: String,
    #[serde(default)]
    pub children: Vec<SessionInfo>,
}

impl SessionInfo {
    pub fn context_label(&self) -> String {
        match self.context_percent {
            Some(pct) if pct.is_finite() => format!("{}%", pct.round() as i32),
            _ => "--%".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePreview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum MessageBlock {
    #[serde(rename = "user_text", rename_all = "camelCase")]
    UserText {
        text: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    #[serde(rename = "assistant_text", rename_all = "camelCase")]
    AssistantText { text: String },
    #[serde(rename = "thinking", rename_all = "camelCase")]
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    #[serde(rename = "agent_message", rename_all = "camelCase")]
    AgentMessage {
        direction: String,
        peer_name: String,
        peer_role: String,
        peer_session_id: String,
        body: String,
        delivery: String,
        time: String,
    },
    #[serde(rename = "spawn", rename_all = "camelCase")]
    Spawn {
        child_session_id: String,
        child_name: String,
        task: String,
    },
    #[serde(rename = "code_cell", rename_all = "camelCase")]
    CodeCell {
        code: String,
        language: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
        #[serde(default)]
        persistent_vars: Vec<String>,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    #[serde(rename = "image_card", rename_all = "camelCase")]
    ImageCard {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_base64: Option<String>,
        caption: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    #[serde(rename = "diff_card", rename_all = "camelCase")]
    DiffCard {
        file: String,
        adds: u32,
        dels: u32,
        lines: Vec<String>,
    },
    #[serde(rename = "refinement", rename_all = "camelCase")]
    Refinement {
        summary: String,
        scope: String,
        edits: Vec<(String, String, String)>,
        time: String,
    },
    #[serde(rename = "error_card", rename_all = "camelCase")]
    ErrorCard {
        kind: String,
        title: String,
        message: String,
        #[serde(default)]
        detail: String,
        #[serde(default)]
        time: String,
    },
    #[serde(rename = "tool_call", rename_all = "camelCase")]
    ToolCall {
        name: String,
        summary: String,
        #[serde(default)]
        is_error: bool,
    },
    #[serde(rename = "extension_ui_request", rename_all = "camelCase")]
    ExtensionUiRequest {
        request_id: String,
        kind: String,
        title: String,
        #[serde(default)]
        options: Vec<String>,
        payload: Value,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum ProtocolUpdate {
    #[serde(rename = "append_text", rename_all = "camelCase")]
    AppendText { text: String },
    #[serde(rename = "append_thinking", rename_all = "camelCase")]
    AppendThinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    #[serde(rename = "append_block", rename_all = "camelCase")]
    AppendBlock { block: MessageBlock },
    #[serde(rename = "append_image", rename_all = "camelCase")]
    AppendImage { image: ImageAttachment },
    #[serde(rename = "upsert_tool", rename_all = "camelCase")]
    UpsertTool {
        tool_call_id: String,
        name: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        is_error: bool,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code_block: Option<MessageBlock>,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    #[serde(rename = "update_stats", rename_all = "camelCase")]
    UpdateStats {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_percent: Option<f32>,
        /// When true, set contextPercent to unknown (`None`, UI shows `--%`).
        #[serde(default)]
        reset_context_percent: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_streaming: Option<bool>,
    },
    #[serde(rename = "spawn_child", rename_all = "camelCase")]
    SpawnChild {
        child_session_id: String,
        child_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    #[serde(rename = "session_info", rename_all = "camelCase")]
    SessionInfo { info: SessionInfo },
    #[serde(rename = "agent_message", rename_all = "camelCase")]
    AgentMessage { block: MessageBlock },
    #[serde(rename = "extension_ui_request", rename_all = "camelCase")]
    ExtensionUiRequest { block: MessageBlock },
    #[serde(rename = "status_notice", rename_all = "camelCase")]
    StatusNotice { level: String, message: String },
    #[serde(rename = "clear_streaming", rename_all = "camelCase")]
    ClearStreaming,
    /// Marks the start of a new assistant message so subsequent thinking/text deltas
    /// never append onto a previous message's trailing block.
    #[serde(rename = "assistant_message_start", rename_all = "camelCase")]
    AssistantMessageStart,
    /// Marks the end of an assistant message boundary for streaming block tracking.
    #[serde(rename = "assistant_message_end", rename_all = "camelCase")]
    AssistantMessageEnd,
    /// Streaming text delta tagged with its contentIndex so interleaved indices never mix.
    #[serde(rename = "append_text_indexed", rename_all = "camelCase")]
    AppendTextWithIndex { text: String, content_index: usize },
    /// Streaming thinking delta tagged with its contentIndex so interleaved indices never mix.
    #[serde(rename = "append_thinking_indexed", rename_all = "camelCase")]
    AppendThinkingWithIndex {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        content_index: usize,
    },
    /// Authoritative finalized text/thinking content from assistant `message_end`,
    /// emitted when deltas already streamed so any partial/garbled streamed blocks
    /// can be reconciled in place without appending duplicates.
    #[serde(rename = "reconcile_assistant_message", rename_all = "camelCase")]
    ReconcileAssistantMessage {
        #[serde(default)]
        texts: Vec<String>,
        #[serde(default)]
        thinkings: Vec<String>,
    },
}
// ============================================================================
// 3. Inspect kernel interface types
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VarSummary {
    pub name: String,
    pub type_name: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    pub is_pinned: bool,
    pub dirty: String,
    pub is_image: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_png_base64: Option<String>,
    pub is_dataframe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_preview: Option<TablePreview>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ============================================================================
// Slash commands and slash mapping
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum SlashAction {
    /// Forward a command to gui-host / daemon. `method` uses a `daemon.<type>`
    /// prefix (raw daemon passthrough via `daemon.raw`) or `gui.<name>` for
    /// gui-host-local UI operations. Params never assume an activeSessionId;
    /// the host injects the active session id when omitted.
    #[serde(rename = "rpc_method", rename_all = "camelCase")]
    RpcMethod { method: String, params: Value },
    /// Send as a normal prompt (or verbatim session/prompt-template slash text)
    /// through `AgentConnection.prompt` / daemon `prompt`.
    #[serde(rename = "send_prompt", rename_all = "camelCase")]
    SendPrompt { text: String },
}
/// Canonical builtin slash commands from
/// `packages/coding-agent/src/core/slash-commands.ts` (`CANONICAL_BUILTIN_SLASH_COMMANDS`).
pub const CANONICAL_BUILTIN_SLASH_COMMANDS: &[&str] = &[
    "settings",
    "model",
    "effort",
    "fast",
    "tier",
    "scoped-models",
    "export",
    "import",
    "share",
    "copy",
    "btw",
    "name",
    "session",
    "system-prompt",
    "logs",
    "traces",
    "context",
    "changelog",
    "update",
    "nightly",
    "hotkeys",
    "fork",
    "clone",
    "tree",
    "login",
    "logout",
    "mcp",
    "plugins",
    "new",
    "compact",
    "refine",
    "goal",
    "autonomous",
    "rlm-max-depth",
    "heartbeat",
    "heartbeats",
    "resume",
    "reload",
    "fullscreen",
    "speed",
    "quit",
];

/// Aliases from `BUILTIN_SLASH_COMMAND_ALIASES`.
pub const BUILTIN_SLASH_ALIASES: &[(&str, &str)] = &[
    ("clear", "new"),
    ("usage", "context"),
    ("thinking", "effort"),
    ("rename", "name"),
    ("side", "btw"),
];

pub fn resolve_builtin_slash_name(name: &str) -> Option<&'static str> {
    let stripped = name.strip_prefix('/').unwrap_or(name);
    if let Some((_, target)) = BUILTIN_SLASH_ALIASES.iter().find(|(a, _)| *a == stripped) {
        return Some(target);
    }
    CANONICAL_BUILTIN_SLASH_COMMANDS
        .iter()
        .copied()
        .find(|c| *c == stripped)
}

fn canonical_slash_text(canonical_name: &str, args: &str) -> String {
    let args = args.trim();
    if args.is_empty() {
        format!("/{canonical_name}")
    } else {
        format!("/{canonical_name} {args}")
    }
}

fn raw_daemon(daemon_type: &str, extra: Value) -> SlashAction {
    let mut params = match extra {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("value".to_string(), other);
            map
        }
    };
    params.insert("type".to_string(), Value::String(daemon_type.to_string()));
    SlashAction::RpcMethod {
        method: format!("daemon.{daemon_type}"),
        params: Value::Object(params),
    }
}

fn gui_action(name: &str, args: &str, action: &str) -> SlashAction {
    SlashAction::RpcMethod {
        method: format!("gui.{name}"),
        params: json!({
            "command": name,
            "action": action,
            "args": args.trim(),
        }),
    }
}

fn parse_model_selector(arg: &str) -> Option<(String, String)> {
    let trimmed = arg.trim();
    let (provider, model_id) = trimmed.split_once('/')?;
    if provider.is_empty() || model_id.is_empty() {
        return None;
    }
    Some((provider.to_string(), model_id.to_string()))
}

fn is_thinking_level(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

/// Map a slash command (`/model` or `model`) plus its arguments to either a
/// bridge RPC call or a `SendPrompt` action.
///
/// Design rules grounded in upstream source:
/// - Session commands (`compact`, `refine`, `goal`, `autonomous`) and unknown
///   extension/prompt/skill commands go through `SendPrompt` as verbatim slash
///   text so `AgentSession.prompt` handles them (`slash-commands.ts`).
/// - Built-in client commands never reach `SendPrompt`, because
///   `AgentSession._normalizeSubmission` would forward unknown `/foo` strings
///   to the LLM as plain user text.
pub fn map_slash_command(cmd: &str, args: &str) -> SlashAction {
    let trimmed_cmd = cmd.trim();
    let inline_args;

    // Accept a full slash line in `cmd` if caller passed `/model foo`.
    let raw_name: String = if let Some(pos) = trimmed_cmd.find(char::is_whitespace) {
        if args.trim().is_empty() {
            inline_args = trimmed_cmd[pos..].trim().to_string();
        } else {
            inline_args = String::new();
        }
        trimmed_cmd[..pos].trim_start_matches('/').to_string()
    } else {
        inline_args = String::new();
        trimmed_cmd.trim_start_matches('/').to_string()
    };
    let args_trimmed = if args.trim().is_empty() && !inline_args.is_empty() {
        inline_args.trim()
    } else {
        args.trim()
    };

    if let Some(canonical) = resolve_builtin_slash_name(&raw_name) {
        return match canonical {
            // --- Session commands: executed inside AgentSession.prompt ---
            "compact" => SlashAction::RpcMethod {
                method: "daemon.compact".to_string(),
                params: if args_trimmed.is_empty() {
                    json!({ "type": "compact" })
                } else {
                    json!({ "type": "compact", "customInstructions": args_trimmed })
                },
            },
            "refine" => {
                // Refine supports --global and rollback <id>; keep prompt passthrough
                // unless simple enough, so official parseRefineCommandOptions runs.
                SlashAction::SendPrompt {
                    text: canonical_slash_text("refine", args_trimmed),
                }
            }
            "goal" | "autonomous" => SlashAction::SendPrompt {
                text: canonical_slash_text(canonical, args_trimmed),
            },

            // --- Model and thinking level ---
            "model" => {
                if args_trimmed.is_empty() {
                    gui_action("model", args_trimmed, "open_selector")
                } else if let Some((provider, model_id)) = parse_model_selector(args_trimmed) {
                    raw_daemon("set_model", json!({ "provider": provider, "modelId": model_id }))
                } else {
                    gui_action("model", args_trimmed, "search_or_select")
                }
            }
            "effort" => {
                if args_trimmed.is_empty() {
                    gui_action("effort", args_trimmed, "open_selector")
                } else if is_thinking_level(args_trimmed) {
                    raw_daemon(
                        "set_thinking_level",
                        json!({ "level": args_trimmed.to_ascii_lowercase() }),
                    )
                } else {
                    gui_action("effort", args_trimmed, "invalid_level")
                }
            }
            "fast" => gui_action("fast", args_trimmed, "toggle_service_tier"),
            "tier" => {
                if args_trimmed.is_empty() {
                    gui_action("tier", args_trimmed, "show_current")
                } else if matches!(args_trimmed, "default" | "flex" | "priority" | "auto") {
                    raw_daemon("set_service_tier", json!({ "serviceTier": args_trimmed }))
                } else {
                    gui_action("tier", args_trimmed, "invalid_tier")
                }
            }

            // --- Session lifecycle ---
            "new" => raw_daemon("new_session", Value::Object(Map::new())),
            "resume" => {
                if args_trimmed.is_empty() {
                    gui_action("resume", args_trimmed, "open_agents_view")
                } else {
                    raw_daemon("switch_session", json!({ "sessionPath": args_trimmed }))
                }
            }
            "fork" => {
                if args_trimmed.is_empty() {
                    gui_action("fork", args_trimmed, "pick_entry")
                } else {
                    raw_daemon("fork", json!({ "entryId": args_trimmed }))
                }
            }
            "clone" => SlashAction::RpcMethod {
                method: "gui.clone".to_string(),
                params: json!({
                    "command": "clone",
                    "args": args_trimmed,
                    "hint": "get_session_tree leafId then daemon.fork position=at",
                }),
            },
            "tree" => {
                if args_trimmed.is_empty() {
                    gui_action("tree", args_trimmed, "open_tree_selector")
                } else {
                    raw_daemon("navigate_tree", json!({ "targetId": args_trimmed }))
                }
            }
            "name" => {
                if args_trimmed.is_empty() {
                    gui_action("name", args_trimmed, "open_rename_input")
                } else {
                    raw_daemon("set_session_name", json!({ "name": args_trimmed }))
                }
            }
            "export" => {
                if args_trimmed.to_ascii_lowercase().ends_with(".jsonl") {
                    raw_daemon("export_jsonl", json!({ "outputPath": args_trimmed }))
                } else if args_trimmed.is_empty() {
                    raw_daemon("export_html", Value::Object(Map::new()))
                } else {
                    raw_daemon("export_html", json!({ "outputPath": args_trimmed }))
                }
            }
            "import" => {
                if args_trimmed.is_empty() {
                    gui_action("import", args_trimmed, "pick_jsonl_file")
                } else {
                    raw_daemon("import_jsonl", json!({ "inputPath": args_trimmed }))
                }
            }
            "reload" => raw_daemon("reload", Value::Object(Map::new())),

            // --- Side question ---
            "btw" => {
                if args_trimmed.is_empty() {
                    gui_action("btw", args_trimmed, "focus_side_input")
                } else {
                    raw_daemon(
                        "start_side_question",
                        json!({ "question": args_trimmed, "sideQuestionId": format!("side-{}", unique_suffix()) }),
                    )
                }
            }

            // --- RLM, heartbeat, schedule ---
            "rlm-max-depth" => {
                let tokens: Vec<&str> = args_trimmed.split_whitespace().collect();
                if tokens.is_empty() {
                    raw_daemon("get_rlm_max_depth_status", Value::Object(Map::new()))
                } else if let Ok(depth) = tokens[0].parse::<u32>() {
                    let global = tokens.get(1).is_some_and(|t| *t == "--global");
                    raw_daemon(
                        "set_rlm_max_depth",
                        json!({ "maxDepth": depth, "global": global }),
                    )
                } else {
                    gui_action("rlm-max-depth", args_trimmed, "invalid_depth")
                }
            }
            "heartbeat" => map_heartbeat_command(args_trimmed),
            "heartbeats" => raw_daemon("heartbeats_list", json!({ "includeInactive": true })),

            // --- Purely local TUI/GUI surfaces ---
            "copy" => gui_action("copy", args_trimmed, "copy_last_assistant_text"),
            "quit" => gui_action("quit", args_trimmed, "quit"),
            "fullscreen" => gui_action("fullscreen", args_trimmed, "toggle_fullscreen"),
            "speed" => gui_action("speed", args_trimmed, "toggle_speed_readout"),
            _ => gui_action(canonical, args_trimmed, "local_ui"),
        };
    }

    // Dynamic extension / prompt-template / skill commands are resolved and
    // expanded by AgentSession.prompt. Send the verbatim slash line.
    let name = raw_name.trim_start_matches('/');
    if name.is_empty() {
        return SlashAction::SendPrompt {
            text: args_trimmed.to_string(),
        };
    }
    SlashAction::SendPrompt {
        text: canonical_slash_text(name, args_trimmed),
    }
}

fn map_heartbeat_command(args: &str) -> SlashAction {
    if args.is_empty() || args == "status" {
        return raw_daemon("heartbeat_get", Value::Object(Map::new()));
    }
    match args {
        "pause" => return raw_daemon("heartbeat_update", json!({ "action": "pause" })),
        "resume" => return raw_daemon("heartbeat_update", json!({ "action": "resume" })),
        "clear" | "stop" => return raw_daemon("heartbeat_update", json!({ "action": "clear" })),
        _ => {}
    }

    let mut tokens: Vec<&str> = args.split_whitespace().collect();
    let mut delivery_mode: Option<&str> = None;
    let mut interval: Option<String> = None;

    // Extract --steer / --follow-up / --delivery=... and --every / every <dur>.
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "--steer" => {
                delivery_mode = Some("steer");
                tokens.remove(i);
            }
            "--follow-up" => {
                delivery_mode = Some("follow_up");
                tokens.remove(i);
            }
            "--every" if i + 1 < tokens.len() => {
                interval = Some(tokens[i + 1].to_string());
                tokens.remove(i);
                tokens.remove(i);
            }
            "every" if i + 1 < tokens.len() && i <= 1 => {
                interval = Some(tokens[i + 1].to_string());
                tokens.remove(i);
                tokens.remove(i);
            }
            _ => i += 1,
        }
    }

    if tokens.is_empty() {
        return gui_action("heartbeat", args, "missing_instruction");
    }
    let schedule = match interval {
        Some(dur) if dur.starts_with("every ") => dur,
        Some(dur) => format!("every {dur}"),
        None => "every 5m".to_string(),
    };
    let mut extra = json!({
        "schedule": schedule,
        "prompt": tokens.join(" "),
    });
    if let Some(dm) = delivery_mode {
        extra["deliveryMode"] = Value::String(dm.to_string());
    }
    raw_daemon("heartbeat_set", extra)
}

fn unique_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

// ============================================================================
// Event conversion: official AgentConnectionSessionEvent / daemon outbound ->
// ProtocolUpdate list. Pure and stateless; safe to call from any bridge or app.
// ============================================================================

fn as_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn as_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

fn first_nonempty_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
}

fn format_time_from_ms(ms: Option<u64>) -> String {
    let Some(ms) = ms else { return String::new() };
    // Format HH:MM in UTC without external chrono dependency.
    let total_mins = (ms / 60_000) % (24 * 60);
    format!("{:02}:{:02}", total_mins / 60, total_mins % 60)
}

fn extract_iso_hhmm(s: &str) -> Option<String> {
    let tpos = s.find('T')?;
    let rest = &s[tpos + 1..];
    let hhmm: String = rest.chars().take(5).collect();
    if hhmm.chars().count() == 5 { Some(hhmm) } else { None }
}

fn content_text_and_images(content: &Value) -> (String, Vec<ImageAttachment>) {
    match content {
        Value::String(s) => (s.clone(), Vec::new()),
        Value::Array(items) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    Some("image") => {
                        if let Some(img) = image_from_value(item) {
                            images.push(img);
                        }
                    }
                    _ => {
                        // Some bridges pre-encode attachments as { mimeType, data }.
                        if let Some(img) = image_from_value(item) {
                            images.push(img);
                        } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                }
            }
            let mut deduped = Vec::new();
            for img in images {
                push_unique_image(&mut deduped, img);
            }
            (texts.join("\n"), deduped)
        }
        _ => (String::new(), Vec::new()),
    }
}

fn image_from_value(v: &Value) -> Option<ImageAttachment> {
    if !v.is_object() {
        return None;
    }
    // Kernel display envelope: { "application/vnd.prime-agent.attachment+json": { mime_type, data, path } }
    if let Some(env) = v
        .get("application/vnd.prime-agent.attachment+json")
        .filter(|e| e.is_object())
    {
        if let Some(img) = image_from_value(env) {
            return Some(img);
        }
    }
    // Standard ImageContent: { type: "image", data: "<base64>", mimeType: "image/png" }
    // KernelAttachment: { mimeType, data, path? }
    // Explicit GUI shape: { mimeType, dataBase64, path? }
    let mut mime = v
        .get("mimeType")
        .or_else(|| v.get("mime_type"))
        .or_else(|| v.get("mediaType"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let is_img_type = matches!(
        v.get("type").and_then(Value::as_str),
        Some("image") | Some("image_url")
    ) || mime.as_deref().is_some_and(|m| m.starts_with("image/"));

    let explicit_b64 = v
        .get("dataBase64")
        .or_else(|| v.get("data_base64"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // Only treat generic `data` as base64 image bytes when the object is image-typed,
    // so arbitrary `{ data: "..." }` tool payloads are not mistaken for images.
    let mut data_b64 = explicit_b64.or_else(|| {
        if is_img_type {
            v.get("data")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        } else {
            None
        }
    });

    let data_url = data_b64
        .as_deref()
        .filter(|s| s.starts_with("data:") && s.contains(";base64,"))
        .map(str::to_string)
        .or_else(|| {
            let iu = v.get("image_url");
            let url = iu
                .and_then(|x| x.get("url").or(Some(x)))
                .and_then(Value::as_str)
                .or_else(|| v.get("url").and_then(Value::as_str));
            url
                .filter(|u| u.starts_with("data:") && u.contains(";base64,"))
                .map(str::to_string)
        });
    if let Some(du) = data_url {
        if let Some((head, tail)) = du.split_once(";base64,") {
            if mime.is_none() {
                mime = head
                    .strip_prefix("data:")
                    .map(str::to_string)
                    .filter(|m| m.starts_with("image/"));
            }
            data_b64 = Some(tail.to_string());
        }
    }

    let path = v
        .get("path")
        .or_else(|| v.get("filePath"))
        .or_else(|| v.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if data_b64.as_deref().is_some_and(str::is_empty) {
        data_b64 = None;
    }
    if data_b64.is_none() && path.is_none() {
        return None;
    }
    let path_is_image = path.as_deref().is_some_and(|p| {
        let lower = p.to_ascii_lowercase();
        [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
            .iter()
            .any(|ext| lower.ends_with(ext))
    });
    if !is_img_type && data_b64.is_none() && !path_is_image {
        return None;
    }

    Some(ImageAttachment {
        mime_type: mime.unwrap_or_else(|| "image/png".to_string()),
        data_base64: data_b64,
        path,
    })
}

pub(crate) fn normalized_image_path(p: &str) -> String {
    let trimmed = p.trim().trim_start_matches("file://");
    let mut norm = trimmed.replace('\\', "/");
    while norm.contains("//") && !norm.starts_with("//") {
        norm = norm.replace("//", "/");
    }
    while norm.len() > 1 && norm.ends_with('/') {
        norm.pop();
    }
    // Windows drive-letter paths are case-insensitive.
    if norm.as_bytes().get(1).copied() == Some(b':') {
        norm = norm.to_lowercase();
    }
    norm
}

/// Content-identity comparison for ImageAttachment across KernelAttachment,
/// ImageContent and GUI `{ dataBase64, path }` representations.
/// Byte-identical base64 (same mime) OR identical normalized non-empty path.
pub(crate) fn image_attachments_same_content(a: &ImageAttachment, b: &ImageAttachment) -> bool {
    if let (Some(dx), Some(dy)) = (
        a.data_base64.as_deref().filter(|d| !d.is_empty()),
        b.data_base64.as_deref().filter(|d| !d.is_empty()),
    ) {
        // When both carry bytes, byte identity is authoritative (same source path
        // may have been overwritten between two images in the same cell).
        return dx == dy;
    }
    match (
        a.path.as_deref().map(str::trim).filter(|p| !p.is_empty()),
        b.path.as_deref().map(str::trim).filter(|p| !p.is_empty()),
    ) {
        (Some(px), Some(py)) => {
            let nx = normalized_image_path(px);
            !nx.is_empty() && nx == normalized_image_path(py)
        }
        _ => false,
    }
}

pub(crate) fn push_unique_image(list: &mut Vec<ImageAttachment>, img: ImageAttachment) {
    if !list.iter().any(|e| image_attachments_same_content(e, &img)) {
        list.push(img);
    }
}

/// Recursively collect images from an arbitrary JSON value (`attachments`,
/// `images`, `content` arrays, `{ type: "image" }` blocks, KernelAttachment
/// `{ mimeType, data, path }`, `application/vnd.prime-agent.attachment+json`
/// envelopes, etc.). Deduplicates by content identity while preserving order.
/// Never turns images into `[image]` strings.
fn collect_images_deep(v: &Value, out: &mut Vec<ImageAttachment>, depth: usize) {
    if depth > 6 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                collect_images_deep(item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(img) = image_from_value(v) {
                push_unique_image(out, img);
                // Once an object is recognized as a complete image/attachment
                // envelope, do not recurse into its children and re-collect the
                // same base64 or nested attachment a second time.
                return;
            }
            for (k, val) in map {
                if matches!(
                    k.as_str(),
                    "attachments"
                        | "images"
                        | "content"
                        | "partialResult"
                        | "result"
                        | "details"
                        | "blocks"
                        | "application/vnd.prime-agent.attachment+json"
                ) {
                    collect_images_deep(val, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn collect_images(v: &Value) -> Vec<ImageAttachment> {
    let mut out = Vec::new();
    collect_images_deep(v, &mut out, 0);
    out
}

fn diff_lines_from_display(diffs: &Value) -> Vec<(String, u32, u32, Vec<String>)> {
    let mut result = Vec::new();
    if let Some(arr) = diffs.as_array() {
        for d in arr {
            let path = d
                .get("path")
                .or_else(|| d.get("file"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let old_str = d.get("oldStr").and_then(Value::as_str).unwrap_or("");
            let new_str = d.get("newStr").and_then(Value::as_str).unwrap_or("");
            if let Some(lines_arr) = d.get("lines").and_then(Value::as_array) {
                let lines: Vec<String> = lines_arr
                    .iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect();
                let adds = d.get("adds").and_then(Value::as_u64).unwrap_or_else(|| {
                    lines.iter().filter(|l| l.starts_with('+')).count() as u64
                }) as u32;
                let dels = d.get("dels").and_then(Value::as_u64).unwrap_or_else(|| {
                    lines.iter().filter(|l| l.starts_with('-')).count() as u64
                }) as u32;
                result.push((path, adds, dels, lines));
            } else if !old_str.is_empty() || !new_str.is_empty() {
                let mut lines = Vec::new();
                let dels = old_str.lines().count() as u32;
                let adds = new_str.lines().count() as u32;
                for l in old_str.lines() {
                    lines.push(format!("-{l}"));
                }
                for l in new_str.lines() {
                    lines.push(format!("+{l}"));
                }
                result.push((path, adds, dels, lines));
            }
        }
    }
    result
}

fn summarize_value(v: &Value, max_chars: usize) -> String {
    let s = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > max_chars {
        let truncated: String = one_line.chars().take(max_chars).collect();
        format!("{truncated}...")
    } else {
        one_line
    }
}

fn is_ipython_tool(name: &str) -> bool {
    matches!(name, "ipython" | "python" | "repl")
}

/// Collapse stdout/result duplication when the tool protocol reports the same text
/// in both `stdout` (print output) and `result` / `content` (last text block).
/// `result` is cleared only when `stdout` already renders its full content.
pub(crate) fn dedup_code_cell_result(result: Option<String>, stdout: &str) -> Option<String> {
    let out_trim = stdout.trim();
    if out_trim.is_empty() {
        return result.filter(|s| !s.trim().is_empty());
    }
    let out_lines: Vec<&str> = out_trim.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    result.filter(|res| {
        let res_trim = res.trim();
        if res_trim.is_empty() {
            return false;
        }
        if res_trim == out_trim {
            return false;
        }
        // Drop `result` if it is a verbatim suffix or line/whitespace-subset of stdout.
        if out_trim.ends_with(res_trim) {
            return false;
        }
        let res_lines: Vec<&str> = res_trim.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if !res_lines.is_empty() && res_lines.iter().all(|rl| out_lines.contains(rl)) {
            return false;
        }
        // Also tolerate reflowed single-paragraph wrapping differences.
        let res_joined = res_lines.join(" ");
        let out_joined = out_lines.join(" ");
        if !res_joined.is_empty() && (out_joined == res_joined || out_joined.ends_with(&res_joined)) {
            return false;
        }
        true
    })
}

fn build_code_cell(
    code: &str,
    status: &str,
    duration_ms: Option<u64>,
    result: Option<String>,
    stdout: Option<String>,
    stderr: Option<String>,
    persistent_vars: Vec<String>,
    images: Vec<ImageAttachment>,
) -> MessageBlock {
    let stdout_clean = stdout.filter(|s| !s.is_empty());
    let result_clean = dedup_code_cell_result(result, stdout_clean.as_deref().unwrap_or(""));
    MessageBlock::CodeCell {
        code: code.to_string(),
        language: "python".to_string(),
        status: status.to_string(),
        duration_ms,
        result: result_clean,
        stdout: stdout_clean,
        stderr: stderr.filter(|s| !s.is_empty()),
        persistent_vars,
        images,
    }
}

fn extract_persistent_vars(details: &Value) -> Vec<String> {
    let mut vars = Vec::new();
    if let Some(arr) = details
        .get("persistentVars")
        .or_else(|| details.get("persistent_vars"))
        .or_else(|| details.get("vars"))
        .and_then(Value::as_array)
    {
        for v in arr {
            match v {
                Value::String(s) => vars.push(s.clone()),
                Value::Object(_) => {
                    if let Some(name) = v.get("name").and_then(Value::as_str) {
                        vars.push(name.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    vars
}

fn emit_tool_end_payload(
    tool_name: &str,
    args: Option<&Value>,
    result: &Value,
    is_error: bool,
    tool_call_id: &str,
) -> Vec<ProtocolUpdate> {
    let details = result.get("details").unwrap_or(&Value::Null);
    let content = result.get("content").unwrap_or(&Value::Null);
    let (content_text, content_images) = content_text_and_images(content);
    let mut all_images = content_images;
    for img in all_images.drain(..).collect::<Vec<_>>() {
        push_unique_image(&mut all_images, img);
    }
    // Merge details attachments, content image blocks and result-level images by
    // content identity so the same image is never emitted 2-4 times.
    for img in collect_images(details) {
        push_unique_image(&mut all_images, img);
    }
    // Some tool results put images directly on `result`.
    for img in collect_images(result) {
        push_unique_image(&mut all_images, img);
    }

    let code_owned = extract_tool_code_str(tool_name, args).unwrap_or_default();
    let code = code_owned.as_str();
    let duration_ms = details
        .get("durationMs")
        .and_then(Value::as_u64)
        .or_else(|| as_u64(result, "durationMs"));

    if is_ipython_tool(tool_name) {
        // Only use content_text as stdout fallback when `details` carries no stdout field at all;
        // never promote combined `content_text` into `result` (it repeats stdout + stderr + repr).
        let stdout = details
            .get("stdout")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                if details.get("result").and_then(Value::as_str).is_some() {
                    None
                } else if content_text.is_empty() {
                    None
                } else {
                    Some(content_text.clone())
                }
            });
        let stderr = details.get("stderr").and_then(Value::as_str).map(str::to_string);
        let cell_result = details
            .get("result")
            .and_then(Value::as_str)
            .or_else(|| details.get("resultRepr").and_then(Value::as_str))
            .map(str::to_string);
        let status = details
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| if is_error { "error" } else { "ok" }.to_string());
        let persistent_vars = extract_persistent_vars(details);

        let mut updates = Vec::new();
        let cell = build_code_cell(
            code,
            &status,
            duration_ms,
            cell_result,
            stdout,
            stderr,
            persistent_vars,
            all_images.clone(),
        );
        updates.push(ProtocolUpdate::UpsertTool {
            tool_call_id: tool_call_id.to_string(),
            name: tool_name.to_string(),
            summary: format!("Python cell ({status})"),
            args: args.cloned(),
            output: if content_text.is_empty() { None } else { Some(content_text.clone()) },
            is_error,
            status: status.clone(),
            code_block: Some(cell),
            images: all_images.clone(),
        });
        // Surface standalone image cards so image-only tool cells always render.
        let mut appended: Vec<ImageAttachment> = Vec::new();
        for img in all_images {
            if appended.iter().any(|prev| image_attachments_same_content(prev, &img)) {
                continue;
            }
            appended.push(img.clone());
            updates.push(ProtocolUpdate::AppendImage { image: img });
        }

        // Render inline diff cards from KernelDiffDisplay.
        if let Some(diffs) = details.get("diffs") {
            for (file, adds, dels, lines) in diff_lines_from_display(diffs) {
                updates.push(ProtocolUpdate::AppendBlock {
                    block: MessageBlock::DiffCard { file, adds, dels, lines },
                });
            }
        }
        return updates;
    }

    let mut updates = Vec::new();
    let summary = if !content_text.is_empty() {
        summarize_value(&Value::String(content_text.clone()), 120)
    } else {
        summarize_value(details, 120)
    };
    updates.push(ProtocolUpdate::UpsertTool {
        tool_call_id: tool_call_id.to_string(),
        name: tool_name.to_string(),
        summary,
        args: args.cloned(),
        output: if content_text.is_empty() { None } else { Some(content_text) },
        is_error,
        status: if is_error { "error".to_string() } else { "ok".to_string() },
        code_block: None,
        images: all_images.clone(),
    });
    let mut appended: Vec<ImageAttachment> = Vec::new();
    for img in all_images {
        if appended.iter().any(|prev| image_attachments_same_content(prev, &img)) {
            continue;
        }
        appended.push(img.clone());
        updates.push(ProtocolUpdate::AppendImage { image: img });
    }
    updates
}

fn agent_message_block_from_parts(
    direction: &str,
    peer_name: &str,
    peer_role: &str,
    peer_session_id: &str,
    body: &str,
    delivery: &str,
    timestamp_ms: Option<u64>,
) -> MessageBlock {
    MessageBlock::AgentMessage {
        direction: direction.to_string(),
        peer_name: peer_name.to_string(),
        peer_role: peer_role.to_string(),
        peer_session_id: peer_session_id.to_string(),
        body: body.to_string(),
        delivery: delivery.to_string(),
        time: format_time_from_ms(timestamp_ms),
    }
}

fn sent_agent_message_to_block(m: &Value) -> MessageBlock {
    let target = m.get("target").unwrap_or(&Value::Null);
    let peer_name = target
        .get("sessionName")
        .or_else(|| target.get("session_name"))
        .and_then(Value::as_str)
        .or_else(|| target.get("activeSessionId").and_then(Value::as_str))
        .unwrap_or("unknown");
    let peer_sid = target
        .get("activeSessionId")
        .or_else(|| target.get("sessionId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let peer_role = m
        .get("receiverRole")
        .and_then(Value::as_str)
        .unwrap_or("child");
    let body = m
        .get("message")
        .or_else(|| m.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let delivery = m
        .get("deliveryStatus")
        .or_else(|| m.get("delivery"))
        .and_then(Value::as_str)
        .unwrap_or("sent");
    agent_message_block_from_parts("out", peer_name, peer_role, peer_sid, body, delivery, None)
}

fn custom_type_is_refinement(msg: &Value) -> bool {
    let ct = as_str(msg, "customType").unwrap_or("");
    if ct == "refinement_outcome" {
        return true;
    }
    if ct.is_empty() {
        let (content_str, _) = content_text_and_images(msg.get("content").unwrap_or(&Value::Null));
        let details = msg.get("details").unwrap_or(&Value::Null);
        return content_str.trim_start().starts_with("Refinement complete:")
            && (details.get("refinementId").is_some() || details.get("edits").is_some());
    }
    false
}

fn refinement_message_to_block(msg: &Value) -> Option<MessageBlock> {
    let custom_type = as_str(msg, "customType").unwrap_or("");
    let (content_str, _) = content_text_and_images(msg.get("content").unwrap_or(&Value::Null));
    let stripped = content_str.trim().strip_prefix("Refinement complete:").map(str::trim);
    let details = msg.get("details").unwrap_or(&Value::Null);
    let has_details = details.get("refinementId").is_some() || details.get("edits").is_some();
    if !(custom_type == "refinement_outcome" || (custom_type.is_empty() && stripped.is_some() && has_details)) {
        return None;
    }
    let summary = as_str(details, "summary")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| stripped.filter(|s| !s.is_empty()))
        .unwrap_or("Harness refinement applied")
        .to_string();
    let scope = as_str(details, "scope")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local")
        .to_string();
    let mut edits = Vec::new();
    if let Some(arr) = details.get("edits").and_then(Value::as_array) {
        for e in arr {
            let action = as_str(e, "action").unwrap_or("update").to_string();
            let kind = as_str(e, "kind").unwrap_or("memory").to_string();
            let title = as_str(e, "title")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| as_str(e, "id"))
                .unwrap_or(summary.as_str());
            let title: String = title.chars().take(120).collect();
            edits.push((action, kind, title));
        }
    }
    let ts = msg.get("timestamp");
    let time = ts
        .and_then(Value::as_u64)
        .map(|ms| format_time_from_ms(Some(ms)))
        .or_else(|| ts.and_then(Value::as_str).and_then(extract_iso_hhmm))
        .unwrap_or_default();
    Some(MessageBlock::Refinement { summary, scope, edits, time })
}

fn convert_message_start_or_end(msg: &Value, is_end: bool) -> Vec<ProtocolUpdate> {
    let mut out = Vec::new();
    let role = as_str(msg, "role").unwrap_or("");
    let ts = as_u64(msg, "timestamp");

    match role {
        "user" => {
            let _ = is_end;
            let (text, images) = content_text_and_images(msg.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() || !images.is_empty() {
                out.push(ProtocolUpdate::AppendBlock {
                    block: MessageBlock::UserText {
                        text,
                        images: images.clone(),
                    },
                });
                for image in images {
                    out.push(ProtocolUpdate::AppendImage { image });
                }
            }
        }
        "assistant" => {
            // Streaming text/thinking arrives via `message_update` deltas and
            // is finalized on `message_end` fallback when no deltas streamed.
            // Tool calls are handled by `tool_execution_*` events.
        }
        "custom" => {
            if custom_type_is_refinement(msg) {
                if let Some(block) = refinement_message_to_block(msg) {
                    out.push(ProtocolUpdate::AppendBlock { block });
                }
                return out;
            }
            if msg.get("display").and_then(Value::as_bool) == Some(false) {
                return out;
            }
            let custom_type = as_str(msg, "customType").unwrap_or("");
            let (content_str, content_imgs) = content_text_and_images(msg.get("content").unwrap_or(&Value::Null));
            let details = msg.get("details").unwrap_or(&Value::Null);
            if custom_type == "agent_message" || (custom_type.is_empty() && details.get("from").is_some()) {
                let from = details.get("from").unwrap_or(&Value::Null);
                let from_rel = as_str(details, "fromRelationship").unwrap_or("parent");
                let peer_name = from
                    .get("sessionName")
                    .and_then(Value::as_str)
                    .or_else(|| from.get("activeSessionId").and_then(Value::as_str))
                    .or_else(|| from.get("sessionId").and_then(Value::as_str))
                    .unwrap_or("agent");
                let peer_sid = from
                    .get("activeSessionId")
                    .or_else(|| from.get("sessionId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let body = as_str(details, "message").unwrap_or(&content_str);
                let block = agent_message_block_from_parts(
                    "in",
                    peer_name,
                    from_rel,
                    peer_sid,
                    body,
                    "delivered",
                    ts,
                );
                out.push(ProtocolUpdate::AgentMessage { block: block.clone() });
            } else if !content_str.is_empty() {
                out.push(ProtocolUpdate::AppendBlock {
                    block: MessageBlock::UserText { text: content_str, images: content_imgs.clone() },
                });
            }
            for img in content_imgs {
                out.push(ProtocolUpdate::AppendImage { image: img });
            }
        }
        "bashExecution" => {
            let cmd = as_str(msg, "command").unwrap_or("");
            let output = as_str(msg, "output").unwrap_or("");
            out.push(ProtocolUpdate::UpsertTool {
                tool_call_id: format!("bash-{}", ts.unwrap_or(0)),
                name: "bash".to_string(),
                summary: format!("$ {cmd}"),
                args: Some(json!({ "command": cmd })),
                output: Some(output.to_string()),
                is_error: msg.get("exitCode").and_then(Value::as_i64).unwrap_or(0) != 0,
                status: if msg.get("cancelled").and_then(Value::as_bool) == Some(true) {
                    "aborted".to_string()
                } else {
                    "ok".to_string()
                },
                code_block: None,
                images: Vec::new(),
            });
        }
        "compactionSummary" | "branchSummary" => {
            if let Some(summary) = as_str(msg, "summary") {
                out.push(ProtocolUpdate::AppendText { text: format!("\n\n[Summary]\n{summary}\n") });
            }
        }
        _ => {}
    }
    out
}

fn context_percent_from_usage(usage: &Value) -> Option<Option<f32>> {
    let cu = usage.get("contextUsage").unwrap_or(usage);
    if cu.is_null() {
        return Some(None);
    }
    if let Some(pct) = cu.get("percent") {
        if pct.is_null() {
            return Some(None);
        }
        if let Some(n) = pct.as_f64() {
            return Some(Some(n as f32));
        }
    }
    let tokens = cu.get("tokens").and_then(Value::as_f64);
    let window = cu.get("contextWindow").and_then(Value::as_f64);
    match (tokens, window) {
        (Some(t), Some(w)) if w > 0.0 => Some(Some(((t / w) * 100.0) as f32)),
        _ if cu.get("tokens").is_some_and(Value::is_null) => Some(None),
        _ => None,
    }
}

thread_local! {
    /// Tracks tool args by toolCallId because official `tool_execution_end`
    /// carries only `{ toolCallId, toolName, result, isError }` (no `args`).
    static TOOL_ARGS_CACHE: std::cell::RefCell<std::collections::HashMap<String, serde_json::Value>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static TOOL_CODE_PERSISTENT: std::cell::RefCell<std::collections::HashMap<String, serde_json::Value>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Extract non-empty code/command from tool args (object or JSON-encoded object string).
pub(crate) fn extract_tool_code_str(tool_name: &str, args: Option<&Value>) -> Option<String> {
    let a = args?;
    if let Some(obj_a) = a.as_object() {
        let keys: &[&str] = if tool_name == "bash" { &["command", "code"] } else { &["code", "command", "script", "source"] };
        for k in keys {
            if let Some(s) = obj_a.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                return Some(s.to_string());
            }
        }
        return None;
    }
    if let Some(s) = a.as_str() {
        let t = s.trim();
        if t.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                return extract_tool_code_str(tool_name, Some(&parsed));
            }
        }
    }
    None
}

fn tool_args_have_code(tool_name: &str, args: Option<&Value>) -> bool {
    extract_tool_code_str(tool_name, args).is_some()
}

/// Non-consuming lookup of cached code for `toolCallId` across arg and persistent caches.
pub fn cached_tool_code_for_tool_id(tool_call_id: &str) -> Option<String> {
    if tool_call_id.is_empty() { return None; }
    let from_args = TOOL_ARGS_CACHE.with(|cache| {
        let m = cache.borrow();
        m.get(tool_call_id).and_then(|v| extract_tool_code_str("", Some(v)))
    });
    if from_args.is_some() { return from_args; }
    TOOL_CODE_PERSISTENT.with(|cache| {
        cache.borrow().get(tool_call_id)
            .and_then(|v| v.get("code")).and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()).map(str::to_string)
    })
}

fn remember_tool_args_in_cache(tool_name: &str, id: &str, a: &Value) {
    if id.is_empty() || a.is_null() { return; }
    let has_code = tool_args_have_code(tool_name, Some(a));
    TOOL_ARGS_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() > 1024 { map.clear(); }
        // Never overwrite previously known non-empty args with an empty/partial args object.
        if has_code || !map.get(id).map(|prev| tool_args_have_code(tool_name, Some(prev))).unwrap_or(false) {
            map.insert(id.to_string(), a.clone());
        }
    });
    if let Some(code) = extract_tool_code_str(tool_name, Some(a)) {
        TOOL_CODE_PERSISTENT.with(|cache| {
            let mut m = cache.borrow_mut();
            if m.len() > 1024 { m.clear(); }
            m.insert(id.to_string(), serde_json::json!({ "code": code }));
        });
    }
}

thread_local! {
    /// Tracks whether text deltas already streamed for each assistant message,
    /// keyed by session identity so concurrent sessions never clear each other's flag.
    static ASSISTANT_DELTA_SEEN: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Tracks whether thinking deltas already streamed for each assistant message,
    /// keyed by session identity.
    static ASSISTANT_THINKING_DELTA_SEEN: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Tracks the fingerprint of the last finalized assistant `message_end` per session
    /// so duplicate `message_end` deliveries without intervening starts/deltas are idempotent.
    static LAST_FINALIZED_ASSISTANT_END: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Key of the last session seen on this thread (used when convert_session_event is
    /// called with an inner event without session id right after its envelope).
    static LAST_DELTA_SESSION_KEY: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
}

fn event_session_key(ev: &Value) -> String {
    const SESSION_KEYS: &[&str] = &["activeSessionId", "sessionId"];
    if let Some(s) = first_nonempty_str(ev, SESSION_KEYS)
        .or_else(|| ev.get("event").and_then(|inner| first_nonempty_str(inner, SESSION_KEYS)))
    {
        return s.to_string();
    }
    LAST_DELTA_SESSION_KEY.with(|k| {
        let cur = k.borrow();
        if cur.is_empty() { "__default__".to_string() } else { cur.clone() }
    })
}

fn remember_session_key(key: &str) {
    LAST_DELTA_SESSION_KEY.with(|k| *k.borrow_mut() = key.to_string());
}

fn delta_flag_set(key: &str, value: bool) {
    ASSISTANT_DELTA_SEEN.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() > 1024 && !map.contains_key(key) {
            map.clear();
        }
        map.insert(key.to_string(), value);
    });
}

fn delta_flag_get(key: &str) -> bool {
    ASSISTANT_DELTA_SEEN.with(|c| c.borrow().get(key).copied().unwrap_or(false))
}

fn thinking_delta_flag_set(key: &str, value: bool) {
    ASSISTANT_THINKING_DELTA_SEEN.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() > 1024 && !map.contains_key(key) {
            map.clear();
        }
        map.insert(key.to_string(), value);
    });
}

fn thinking_delta_flag_get(key: &str) -> bool {
    ASSISTANT_THINKING_DELTA_SEEN.with(|c| c.borrow().get(key).copied().unwrap_or(false))
}

fn last_finalized_assistant_end_clear(key: &str) {
    LAST_FINALIZED_ASSISTANT_END.with(|c| {
        c.borrow_mut().remove(key);
    });
}

fn last_finalized_assistant_end_set(key: &str, fingerprint: String) {
    LAST_FINALIZED_ASSISTANT_END.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() > 1024 && !map.contains_key(key) {
            map.clear();
        }
        map.insert(key.to_string(), fingerprint);
    });
}

fn last_finalized_assistant_end_matches(key: &str, fingerprint: &str) -> bool {
    LAST_FINALIZED_ASSISTANT_END.with(|c| {
        c.borrow()
            .get(key)
            .map(|prev| prev.as_str() == fingerprint)
            .unwrap_or(false)
    })
}

const MAX_EVENT_WRAP_DEPTH: usize = 8;

fn convert_inner(ev: &Value, session_key: &str) -> Vec<ProtocolUpdate> {
    convert_inner_depth(ev, session_key, 0)
}

fn convert_inner_depth(ev: &Value, session_key: &str, depth: usize) -> Vec<ProtocolUpdate> {
    if depth > MAX_EVENT_WRAP_DEPTH {
        return Vec::new();
    }
    let ev_type = as_str(ev, "type").unwrap_or("");
    match ev_type {
        "session_event" | "observed_session_event" => {
            let inner = ev.get("event").unwrap_or(&Value::Null);
            convert_inner_depth(inner, session_key, depth + 1)
        }
        "agent_start" => {
            delta_flag_set(session_key, false);
            thinking_delta_flag_set(session_key, false);
            last_finalized_assistant_end_clear(session_key);
            vec![ProtocolUpdate::UpdateStats {
                context_percent: None,
                reset_context_percent: false,
                is_streaming: Some(true),
            }]
        }
        "agent_end" | "agent_settled" | "run_settled" => vec![
            ProtocolUpdate::UpdateStats {
                context_percent: None,
                reset_context_percent: false,
                is_streaming: Some(false),
            },
            ProtocolUpdate::ClearStreaming,
        ],
        "turn_start" => vec![ProtocolUpdate::UpdateStats {
            context_percent: None,
            reset_context_percent: false,
            is_streaming: Some(true),
        }],
        "turn_end" => {
            let msg = ev.get("message").unwrap_or(&Value::Null);
            let mut out = Vec::new();
            if let Some(usage) = msg.get("usage") {
                // Best-effort token percentage only when contextWindow present.
                if let Some(cp) = context_percent_from_usage(usage) {
                    out.push(ProtocolUpdate::UpdateStats {
                        context_percent: cp,
                        reset_context_percent: cp.is_none(),
                        is_streaming: None,
                    });
                }
            }
            out
        }
        "message_start" => {
            let msg = ev.get("message").unwrap_or(&Value::Null);
            if as_str(msg, "role") == Some("assistant") {
                delta_flag_set(session_key, false);
                thinking_delta_flag_set(session_key, false);
                last_finalized_assistant_end_clear(session_key);
                let mut out = vec![ProtocolUpdate::AssistantMessageStart];
                out.extend(convert_message_start_or_end(msg, false));
                out
            } else {
                convert_message_start_or_end(msg, false)
            }
        }
        "message_update" => {
            let ame = ev.get("assistantMessageEvent").unwrap_or(&Value::Null);
            let subtype = as_str(ame, "type").unwrap_or("");
            match subtype {
                "text_delta" => {
                    let delta = as_str(ame, "delta").unwrap_or("");
                    if delta.is_empty() {
                        Vec::new()
                    } else {
                        delta_flag_set(session_key, true);
                        last_finalized_assistant_end_clear(session_key);
                        let ci = ame.get("contentIndex").and_then(Value::as_u64).unwrap_or(0);
                        vec![ProtocolUpdate::AppendTextWithIndex { text: delta.to_string(), content_index: ci as usize }]
                    }
                }
                "thinking_delta" => {
                    let delta = as_str(ame, "delta").unwrap_or("");
                    if delta.is_empty() {
                        Vec::new()
                    } else {
                        thinking_delta_flag_set(session_key, true);
                        last_finalized_assistant_end_clear(session_key);
                        let ci = ame.get("contentIndex").and_then(Value::as_u64).unwrap_or(0);
                        vec![ProtocolUpdate::AppendThinkingWithIndex {
                            text: delta.to_string(),
                            duration_ms: None,
                            content_index: ci as usize,
                        }]
                    }
                }
                "toolcall_end" => {
                    if let Some(tc) = ame.get("toolCall") {
                        let tc_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                        let tc_name = tc.get("name").and_then(Value::as_str).unwrap_or("tool");
                        if !tc_id.is_empty() {
                            if let Some(pa) = tc.get("arguments").or_else(|| tc.get("args")) { remember_tool_args_in_cache(tc_name, tc_id, pa); }
                        }
                    }
                    Vec::new()
                }
                "done" | "error" => Vec::new(),
                _ => Vec::new(),
            }
        }
        "message_end" => {
            let msg = ev.get("message").unwrap_or(&Value::Null);
            match as_str(msg, "role") {
                Some("bashExecution") | Some("compactionSummary") | Some("branchSummary") => {
                    convert_message_start_or_end(msg, true)
                }
                Some("assistant") => {
                    let saw_delta = delta_flag_get(session_key);
                    let saw_thinking_delta = thinking_delta_flag_get(session_key);
                    let mut texts: Vec<String> = Vec::new();
                    let mut thinkings: Vec<String> = Vec::new();
                    let mut tool_call_ids: Vec<&str> = Vec::new();
                    let mut has_tool_calls = false;
                    if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                        for part in arr {
                            match part.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            texts.push(t.to_string());
                                        }
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(t) = part
                                        .get("thinking")
                                        .and_then(Value::as_str)
                                        .or_else(|| part.get("text").and_then(Value::as_str))
                                    {
                                        if !t.is_empty() {
                                            thinkings.push(t.to_string());
                                        }
                                    }
                                }
                                Some("toolCall" | "tool_call") => {
                                    has_tool_calls = true;
                                    if let Some(tc_id) = part.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        tool_call_ids.push(tc_id);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    let ts_part = msg
                        .get("timestamp")
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        })
                        .unwrap_or_default();
                    let msg_time = msg
                        .get("timestamp")
                        .and_then(|v| {
                            v.as_u64()
                                .map(|ms| format_time_from_ms(Some(ms)))
                                .or_else(|| v.as_str().and_then(extract_iso_hhmm))
                        })
                        .unwrap_or_default();
                    let stop_part = as_str(msg, "stopReason")
                        .or_else(|| as_str(msg, "stop_reason"))
                        .unwrap_or("");
                    let err_part = as_str(msg, "errorMessage")
                        .or_else(|| as_str(msg, "error_message"))
                        .unwrap_or("");
                    let fingerprint = format!(
                        "ts={}\x1fstop={}\x1ferr={}\x1ftext={}\x1fthink={}\x1ftc={}",
                        ts_part,
                        stop_part,
                        err_part,
                        texts.join("\x1e"),
                        thinkings.join("\x1e"),
                        tool_call_ids.join(","),
                    );

                    if !saw_delta
                        && !saw_thinking_delta
                        && last_finalized_assistant_end_matches(session_key, &fingerprint)
                    {
                        // Duplicate assistant `message_end`: skip re-emitting AppendText / AssistantMessageEnd.
                        return Vec::new();
                    }

                    // Cache toolCall arguments from the finalized assistant message (arrives BEFORE
                    // tool_execution_start, and may be the only place args appear if start was missed).
                    if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                        for part in arr {
                            if matches!(part.get("type").and_then(Value::as_str), Some("toolCall" | "tool_call")) {
                                let tc_id = part.get("id").and_then(Value::as_str).unwrap_or("");
                                let tc_name = part
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .or_else(|| part.get("toolName").and_then(Value::as_str))
                                    .unwrap_or("tool");
                                let p_args = part.get("arguments").or_else(|| part.get("args"));
                                if !tc_id.is_empty() {
                                    if let Some(pa) = p_args {
                                        remember_tool_args_in_cache(tc_name, tc_id, pa);
                                    }
                                }
                            }
                        }
                    }

                    let mut out = Vec::new();
                    if saw_delta {
                        if !texts.is_empty() || !thinkings.is_empty() {
                            out.push(ProtocolUpdate::ReconcileAssistantMessage { texts, thinkings });
                        }
                    } else {
                        // Fallback: if no text_delta arrived for this message, emit
                        // its final text content so non-streaming / replay-only
                        // message_end streams still display assistant text.
                        for t in texts {
                            out.push(ProtocolUpdate::AppendText { text: t });
                        }
                        if saw_thinking_delta && !thinkings.is_empty() {
                            out.push(ProtocolUpdate::ReconcileAssistantMessage {
                                texts: Vec::new(),
                                thinkings,
                            });
                        }
                    }

                    last_finalized_assistant_end_set(session_key, fingerprint);
                    delta_flag_set(session_key, false);
                    thinking_delta_flag_set(session_key, false);

                    if let Some(err_block) = crate::components::error_card::message_block_from_assistant_message(
                        stop_part,
                        err_part,
                        has_tool_calls,
                        msg_time,
                    ) {
                        out.push(ProtocolUpdate::AppendBlock { block: err_block });
                    }
                    out.push(ProtocolUpdate::AssistantMessageEnd);
                    out
                }
                Some("toolResult") => {
                    // Fallback close when `tool_execution_end` was dropped on the wire.
                    // `tool_execution_end` removes the id from TOOL_ARGS_CACHE; if the args are still cached
                    // when the toolResult message ends, close the running tool/cell with its original args.
                    let tc_id = as_str(msg, "toolCallId").unwrap_or("");
                    if tc_id.is_empty() { return Vec::new(); }
                    let cached_args = TOOL_ARGS_CACHE.with(|cache| cache.borrow_mut().remove(tc_id));
                                            let Some(cached) = cached_args else { return Vec::new(); };
                    let name = as_str(msg, "toolName").unwrap_or("tool");
                    let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                    let empty_details = Value::Null;
                    let details = msg.get("details").unwrap_or(&empty_details);
                    let synthetic_result = serde_json::json!({
                        "content": msg.get("content").cloned().unwrap_or(Value::Null),
                        "details": details,
                    });
                    emit_tool_end_payload(name, Some(&cached), &synthetic_result, is_error, tc_id)
                }
                _ => Vec::new(),
            }
        }
        "tool_execution_start" => {
            let id = as_str(ev, "toolCallId").unwrap_or("");
            let name = as_str(ev, "toolName").unwrap_or("tool");
            let args = ev.get("args");
            if let Some(a) = args {
                remember_tool_args_in_cache(name, id, a);
            }
            let mut out = Vec::new();
            if is_ipython_tool(name) {
                let cached_start_code = cached_tool_code_for_tool_id(id).unwrap_or_default();
                let code_str = extract_tool_code_str(name, args).unwrap_or(cached_start_code);
                let code = code_str.as_str();
                let cell = build_code_cell(
                    code,
                    "running",
                    None,
                    None,
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                );
                out.push(ProtocolUpdate::UpsertTool {
                    tool_call_id: id.to_string(),
                    name: name.to_string(),
                    summary: "Python cell (running)".to_string(),
                    args: args.cloned(),
                    output: None,
                    is_error: false,
                    status: "running".to_string(),
                    code_block: Some(cell),
                    images: Vec::new(),
                });
            } else {
                out.push(ProtocolUpdate::UpsertTool {
                    tool_call_id: id.to_string(),
                    name: name.to_string(),
                    summary: summarize_value(args.unwrap_or(&Value::Null), 120),
                    args: args.cloned(),
                    output: None,
                    is_error: false,
                    status: "running".to_string(),
                    code_block: None,
                    images: Vec::new(),
                });
            }
            // Custom/spawn-style direct event hints.
            if name == "rlm.spawn" || name == "spawn" {
                let task = args
                    .and_then(|a| a.get("task").or_else(|| a.get("prompt")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let child_name = args
                    .and_then(|a| a.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("child");
                out.push(ProtocolUpdate::SpawnChild {
                    child_session_id: id.to_string(),
                    child_name: child_name.to_string(),
                    task: Some(task.to_string()),
                    status: Some("running".to_string()),
                });
                out.push(ProtocolUpdate::AppendBlock {
                    block: MessageBlock::Spawn {
                        child_session_id: id.to_string(),
                        child_name: child_name.to_string(),
                        task: task.to_string(),
                    },
                });
            }
            out
        }
        "tool_execution_update" => {
            let id = as_str(ev, "toolCallId").unwrap_or("");
            let name = as_str(ev, "toolName").unwrap_or("tool");
            let partial = ev.get("partialResult").unwrap_or(&Value::Null);
            let images = collect_images(partial);
            let (text, _) = content_text_and_images(partial.get("content").unwrap_or(&Value::Null));
            if is_ipython_tool(name) {
                if let Some(a) = ev.get("args") { remember_tool_args_in_cache(name, id, a); }
                let upd_code = cached_tool_code_for_tool_id(id).unwrap_or_default();
                let stdout = partial
                    .get("details")
                    .and_then(|d| d.get("stdout"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_default();
                let cell = build_code_cell(
                    &upd_code,
                    "running",
                    None,
                    None,
                    if stdout.is_empty() { None } else { Some(stdout) },
                    None,
                    Vec::new(),
                    images.clone(),
                );
                vec![ProtocolUpdate::UpsertTool {
                    tool_call_id: id.to_string(),
                    name: name.to_string(),
                    summary: "Python cell (running)".to_string(),
                    args: ev.get("args").cloned(),
                    output: if text.is_empty() { None } else { Some(text) },
                    is_error: false,
                    status: "running".to_string(),
                    code_block: Some(cell),
                    images: images.clone(),
                }]
            } else {
                let mut u = vec![ProtocolUpdate::UpsertTool {
                    tool_call_id: id.to_string(),
                    name: name.to_string(),
                    summary: summarize_value(&Value::String(text.clone()), 120),
                    args: ev.get("args").cloned(),
                    output: if text.is_empty() { None } else { Some(text) },
                    is_error: false,
                    status: "running".to_string(),
                    code_block: None,
                    images: images.clone(),
                }];
                for img in images {
                    u.push(ProtocolUpdate::AppendImage { image: img });
                }
                u
            }
        }
        "tool_execution_end" => {
            let id = as_str(ev, "toolCallId").unwrap_or("");
            let name = as_str(ev, "toolName").unwrap_or("tool");
            let result = ev.get("result").unwrap_or(&Value::Null);
            let is_error = ev.get("isError").and_then(Value::as_bool).unwrap_or(false);
            if let Some(a) = ev.get("args") { remember_tool_args_in_cache(name, id, a); }
            let cached_args = TOOL_ARGS_CACHE.with(|cache| cache.borrow_mut().remove(id))
                .filter(|a| tool_args_have_code(name, Some(a)))
                .or_else(|| cached_tool_code_for_tool_id(id).map(|c| serde_json::json!({ "code": c })));
            emit_tool_end_payload(name, cached_args.as_ref(), result, is_error, id)
        }
        "ipython_sent_agent_message" => {
            if let Some(m) = ev.get("message") {
                let block = sent_agent_message_to_block(m);
                return vec![ProtocolUpdate::AgentMessage { block }];
            }
            Vec::new()
        }
        "rlm_child_update" => {
            if let Some(c) = ev.get("child") {
                let sid = c
                    .get("activeSessionId")
                    .or_else(|| c.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = c
                    .get("sessionName")
                    .or_else(|| c.get("label"))
                    .and_then(Value::as_str)
                    .unwrap_or("child")
                    .to_string();
                let mut updates = vec![ProtocolUpdate::SpawnChild {
                    child_session_id: sid.clone(),
                    child_name: name.clone(),
                    task: None,
                    status: c.get("status").and_then(Value::as_str).map(str::to_string),
                }];
                if let Some(err) = c.get("error").and_then(Value::as_str) {
                    if c.get("status").and_then(Value::as_str) == Some("error") {
                        updates.push(ProtocolUpdate::AppendBlock {
                            block: MessageBlock::Spawn {
                                child_session_id: sid,
                                child_name: name,
                                task: format!("error: {err}"),
                            },
                        });
                    }
                }
                updates
            } else {
                Vec::new()
            }
        }
        "compaction_start" => vec![ProtocolUpdate::StatusNotice {
            level: "info".to_string(),
            message: "Compacting context...".to_string(),
        }],
        "compaction_end" => {
            // Context percent is unknown immediately after compaction.
            let mut out = vec![ProtocolUpdate::UpdateStats {
                context_percent: None,
                reset_context_percent: true,
                is_streaming: None,
            }];
            let aborted = ev.get("aborted").and_then(Value::as_bool).unwrap_or(false);
            let reason = as_str(ev, "reason").unwrap_or("");
            let has_result = ev.get("result").map(|v| !v.is_null()).unwrap_or(false);
            let err_msg = as_str(ev, "errorMessage").unwrap_or("");
            let err_severity = as_str(ev, "errorSeverity").unwrap_or("error");
            let time = ev
                .get("timestamp")
                .and_then(|v| {
                    v.as_u64()
                        .map(|ms| format_time_from_ms(Some(ms)))
                        .or_else(|| v.as_str().and_then(extract_iso_hhmm))
                })
                .unwrap_or_default();
            if aborted {
                if reason == "manual" {
                    if let Some(block) = crate::components::error_card::message_block_from_notice(
                        "error",
                        Some("Compaction"),
                        "Compaction cancelled",
                        time,
                    ) {
                        out.push(ProtocolUpdate::AppendBlock { block });
                    }
                }
            } else if !has_result && !err_msg.is_empty() && reason == "manual" {
                let level = if err_severity == "warning" { "warning" } else { "error" };
                if let Some(block) = crate::components::error_card::message_block_from_notice(
                    level,
                    Some("Compaction"),
                    err_msg,
                    time,
                ) {
                    out.push(ProtocolUpdate::AppendBlock { block });
                }
            }
            out
        }
        "auto_retry_start" => {
            // Live retry countdown/status is handled by `activity_status::on_session_activity_event`.
            Vec::new()
        }
        "auto_retry_end" => {
            let success = ev.get("success").and_then(Value::as_bool).unwrap_or(false);
            if success {
                return Vec::new();
            }
            let attempt = ev.get("attempt").and_then(Value::as_u64).unwrap_or(0);
            let final_err = as_str(ev, "finalError")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Unknown error");
            let msg = format!("Retry failed after {} attempts: {}", attempt, final_err);
            let time = ev
                .get("timestamp")
                .and_then(|v| {
                    v.as_u64()
                        .map(|ms| format_time_from_ms(Some(ms)))
                        .or_else(|| v.as_str().and_then(extract_iso_hhmm))
                })
                .unwrap_or_default();
            let mut out = vec![ProtocolUpdate::UpdateStats {
                context_percent: None,
                reset_context_percent: false,
                is_streaming: Some(false),
            }];
            if let Some(block) = crate::components::error_card::message_block_from_notice(
                "error",
                Some("Retry failed"),
                &msg,
                time,
            ) {
                out.push(ProtocolUpdate::AppendBlock { block });
            }
            out
        }
        "refine_failed" => {
            let err = as_str(ev, "error")
                .or_else(|| as_str(ev, "errorMessage"))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Unknown error");
            let msg = format!("Refinement failed: {}", err);
            let time = ev
                .get("timestamp")
                .and_then(|v| {
                    v.as_u64()
                        .map(|ms| format_time_from_ms(Some(ms)))
                        .or_else(|| v.as_str().and_then(extract_iso_hhmm))
                })
                .unwrap_or_default();
            if let Some(block) = crate::components::error_card::message_block_from_notice(
                "error",
                Some("Refinement failed"),
                &msg,
                time,
            ) {
                vec![ProtocolUpdate::AppendBlock { block }]
            } else {
                Vec::new()
            }
        }
        "bash_end" => {
            let err = as_str(ev, "errorMessage").unwrap_or("");
            let transient = ev.get("transient").and_then(Value::as_bool).unwrap_or(false);
            if !err.trim().is_empty() && !transient {
                let msg = format!("Bash command failed: {}", err);
                let time = ev
                    .get("timestamp")
                    .and_then(|v| {
                        v.as_u64()
                            .map(|ms| format_time_from_ms(Some(ms)))
                            .or_else(|| v.as_str().and_then(extract_iso_hhmm))
                    })
                    .unwrap_or_default();
                if let Some(block) = crate::components::error_card::message_block_from_notice(
                    "error",
                    Some("Bash failed"),
                    &msg,
                    time,
                ) {
                    return vec![ProtocolUpdate::AppendBlock { block }];
                }
            }
            Vec::new()
        }
        "extension_ui_request" => {
            let req = ev.get("request").unwrap_or(ev);
            let request_id = as_str(req, "id").unwrap_or("").to_string();
            let kind = as_str(req, "method").unwrap_or("select").to_string();
            let payload = req.get("payload").cloned().unwrap_or_else(|| req.clone());
            let title = payload
                .get("title")
                .or_else(|| payload.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(&kind)
                .to_string();
            let mut options: Vec<String> = payload
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            v.as_str().map(str::to_string).or_else(|| {
                                v.get("label")
                                    .or_else(|| v.get("value"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if options.is_empty() && kind == "confirm" {
                options = vec!["Yes".to_string(), "No".to_string()];
            }
            let block = MessageBlock::ExtensionUiRequest {
                request_id,
                kind,
                title,
                options,
                payload,
            };
            vec![ProtocolUpdate::ExtensionUiRequest { block }]
        }
        "get_session_stats" | "session_stats" | "session_status" => {
            if let Some(data) = ev.get("data").or_else(|| ev.get("stats")) {
                if let Some(cp) = context_percent_from_usage(data) {
                    return vec![ProtocolUpdate::UpdateStats {
                        context_percent: cp,
                        reset_context_percent: cp.is_none(),
                        is_streaming: data.get("isStreaming").and_then(Value::as_bool),
                    }];
                }
            }
            Vec::new()
        }
        "roster_update" => {
            let mut out = Vec::new();
            if let Some(changed) = ev.get("changed").and_then(Value::as_array) {
                for entry in changed {
                    let summary = entry.get("summary").unwrap_or(entry);
                    let sid = summary
                        .get("activeSessionId")
                        .or_else(|| entry.get("agentId"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if sid.is_empty() {
                        continue;
                    }
                    let name = summary
                        .get("sessionName")
                        .or_else(|| summary.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("agent")
                        .to_string();
                    out.push(ProtocolUpdate::SpawnChild {
                        child_session_id: sid,
                        child_name: name,
                        task: None,
                        status: entry.get("status").and_then(Value::as_str).map(str::to_string),
                    });
                }
            }
            out
        }
        // Direct block passthrough (e.g. custom bridge or append_custom_message payloads).
        "block" => {
            if let Ok(block) = serde_json::from_value::<MessageBlock>(ev.get("block").cloned().unwrap_or(Value::Null)) {
                return vec![ProtocolUpdate::AppendBlock { block }];
            }
            Vec::new()
        }
        "spawn" => {
            let sid = as_str(ev, "childSessionId")
                .or_else(|| as_str(ev, "child_session_id"))
                .unwrap_or("")
                .to_string();
            let name = as_str(ev, "childName")
                .or_else(|| as_str(ev, "child_name"))
                .unwrap_or("child")
                .to_string();
            let task = as_str(ev, "task").unwrap_or("").to_string();
            vec![
                ProtocolUpdate::AppendBlock {
                    block: MessageBlock::Spawn {
                        child_session_id: sid.clone(),
                        child_name: name.clone(),
                        task: task.clone(),
                    },
                },
                ProtocolUpdate::SpawnChild {
                    child_session_id: sid,
                    child_name: name,
                    task: Some(task),
                    status: Some("running".to_string()),
                },
            ]
        }
        _ => Vec::new(),
    }
}

fn value_generation_str(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        Some(s.trim().to_string())
    } else if let Some(n) = v.as_u64() {
        Some(n.to_string())
    } else {
        None
    }
}

/// Extract a monotonic daemon sequence number from an event envelope or inner event.
fn event_sequence_number(ev: &Value) -> Option<u64> {
    let mut cur = Some(ev);
    for _ in 0..4 {
        let Some(node) = cur else { break; };
        for path in [
            node.get("sequence"),
            node.get("meta").and_then(|m| m.get("sequence")),
            node.get("cursor").and_then(|c| c.get("sequence")),
            node.get("meta").and_then(|m| m.get("cursor")).and_then(|c| c.get("sequence")),
        ] {
            if let Some(n) = path.and_then(Value::as_u64).filter(|n| *n > 0) {
                return Some(n);
            }
        }
        cur = node.get("event");
    }
    None
}

/// Extract `(generation, sequence)` from cursor metadata across outer and inner event envelopes,
/// falling back to `event_sequence_number(ev)` with empty generation when no cursor is present.
fn event_sequence_key(ev: &Value) -> Option<(String, u64)> {
    let mut cur = Some(ev);
    for _ in 0..4 {
        let Some(node) = cur else { break; };
        for cursor in [
            node.get("cursor"),
            node.get("meta").and_then(|m| m.get("cursor")),
        ] {
            if let Some(c) = cursor {
                if let Some(seq) = c.get("sequence").and_then(Value::as_u64).filter(|n| *n > 0) {
                    let generation = c
                        .get("generation")
                        .and_then(value_generation_str)
                        .unwrap_or_default();
                    return Some((generation, seq));
                }
            }
        }
        cur = node.get("event");
    }
    let seq = event_sequence_number(ev)?;
    let mut generation = String::new();
    let mut cur = Some(ev);
    for _ in 0..4 {
        let Some(node) = cur else { break; };
        if let Some(g) = node
            .get("generation")
            .or_else(|| node.get("meta").and_then(|m| m.get("generation")))
            .and_then(value_generation_str)
            .filter(|s| !s.is_empty())
        {
            generation = g;
            break;
        }
        cur = node.get("event");
    }
    Some((generation, seq))
}

thread_local! {
    static SEEN_EVENT_SEQUENCES: std::cell::RefCell<
        std::collections::HashMap<String, (std::collections::HashSet<u64>, std::collections::VecDeque<u64>)>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Returns true if this event's `(generation, sequence)` was already processed for `session_key`
/// (duplicate replay from parallel subscriptions, reconnect replay, or delayed frames).
/// Worker restarts resetting `sequence` under a new `generation` never collide with old sequences.
/// Non-sequenced events (including ordinary live deltas without sequence metadata) return false.
pub fn is_duplicate_event_sequence(session_key: &str, ev: &Value) -> bool {
    let Some((generation, seq)) = event_sequence_key(ev) else {
        return false;
    };
    let bucket_key = format!("{}\0{}", session_key, generation);
    SEEN_EVENT_SEQUENCES.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() > 2048 && !map.contains_key(&bucket_key) {
            map.clear();
        }
        let entry = map
            .entry(bucket_key)
            .or_insert_with(|| (std::collections::HashSet::new(), std::collections::VecDeque::new()));
        if !entry.0.insert(seq) {
            return true;
        }
        entry.1.push_back(seq);
        if entry.1.len() > 4096 {
            if let Some(old) = entry.1.pop_front() {
                entry.0.remove(&old);
            }
        }
        false
    })
}

/// Clear all per-session protocol deduplication and assistant message finalization state.
pub fn clear_session_protocol_state(session_key: &str) {
    if session_key.is_empty() {
        return;
    }
    ASSISTANT_DELTA_SEEN.with(|c| {
        c.borrow_mut().remove(session_key);
    });
    ASSISTANT_THINKING_DELTA_SEEN.with(|c| {
        c.borrow_mut().remove(session_key);
    });
    LAST_FINALIZED_ASSISTANT_END.with(|c| {
        c.borrow_mut().remove(session_key);
    });
    let prefix = format!("{}\0", session_key);
    SEEN_EVENT_SEQUENCES.with(|c| {
        c.borrow_mut()
            .retain(|k, _| k != session_key && !k.starts_with(&prefix));
    });
}

/// Convert an official session event into zero or more GUI protocol updates.
///
/// Accepts:
/// - `AgentConnectionSessionEvent` objects directly (`{ type: "message_update", ... }`)
/// - daemon `session_event` wrappers (`{ type: "session_event", event: { ... } }`)
/// - `AgentConnectionEvent` wrappers (`{ type: "session_event", event: ... }` and
///   `{ type: "extension_ui_request", request: ... }`)
///
/// Images inside user content, tool results (`content` image blocks), and IPython
/// `details.attachments` / `KernelAttachment` are always preserved as
/// `ImageAttachment` and never collapsed into `[image]` text.
pub fn convert_session_event(ev: &serde_json::Value) -> Vec<ProtocolUpdate> {
    convert_session_event_for(ev, None)
}

/// Convert an official session event with an explicit session key for per-session state.
pub fn convert_session_event_for(ev: &serde_json::Value, session_key: Option<&str>) -> Vec<ProtocolUpdate> {
    let key = match session_key.filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => event_session_key(ev),
    };
    remember_session_key(&key);
    if is_duplicate_event_sequence(&key, ev) {
        return Vec::new();
    }
    convert_inner(ev, &key)
}

/// Convert an official session event after the caller already checked sequence deduplication
/// against the full outer envelope (avoids recording the same `(generation, sequence)` twice).
pub(crate) fn convert_session_event_for_unchecked(
    ev: &serde_json::Value,
    session_key: Option<&str>,
) -> Vec<ProtocolUpdate> {
    let key = match session_key.filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => event_session_key(ev),
    };
    remember_session_key(&key);
    convert_inner(ev, &key)
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn find_code_block(updates: &[ProtocolUpdate]) -> Option<&MessageBlock> {
        updates.iter().find_map(|u| match u {
            ProtocolUpdate::AppendBlock { block: b @ MessageBlock::CodeCell { .. } } => Some(b),
            ProtocolUpdate::UpsertTool { code_block: Some(b), .. } => Some(b),
            _ => None,
        })
    }

    #[test]
    fn code_cell_dedup_print_result_matches_stdout() {
        // print('hello') where upstream puts the same text in details.result and content
        let ev = json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-dedup-1",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [{ "type": "text", "text": "hello\n" }],
                "details": { "status": "ok", "stdout": "hello\n", "result": "hello" }
            }
        });
        // Populate args cache via start so code is preserved.
        let start = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-dedup-1",
            "toolName": "ipython",
            "args": { "code": "print('hello')" }
        });
        let _ = convert_session_event_for(&start, Some("test-dedup-1"));
        let updates = convert_session_event_for(&ev, Some("test-dedup-1"));
        match find_code_block(&updates).expect("code cell") {
            MessageBlock::CodeCell { result, stdout, .. } => {
                assert_eq!(stdout.as_deref(), Some("hello\n"));
                assert!(result.is_none(), "duplicate result must be cleared, got {result:?}");
            }
            other => panic!("unexpected block: {other:?}"),
        }

        // Missing details.result: content_text must not be stuffed into result.
        let ev2 = json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-dedup-2",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [{ "type": "text", "text": "Report written: out.md bytes: 20399" }],
                "details": { "status": "ok", "stdout": "Report written: out.md bytes: 20399\n" }
            }
        });
        let start2 = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-dedup-2",
            "toolName": "ipython",
            "args": { "code": "print('Report written: out.md bytes: 20399')" }
        });
        let _ = convert_session_event_for(&start2, Some("test-dedup-2"));
        let u2 = convert_session_event_for(&ev2, Some("test-dedup-2"));
        match find_code_block(&u2).expect("code cell 2") {
            MessageBlock::CodeCell { result, stdout, .. } => {
                assert_eq!(stdout.as_deref(), Some("Report written: out.md bytes: 20399\n"));
                assert!(result.is_none());
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn code_cell_dedup_preserves_pure_expression_and_mixed_outputs() {
        // Pure expression: stdout empty, result = "42" -> keep result.
        let pure = build_code_cell("2+2", "ok", None, Some("4".into()), None, None, Vec::new(), Vec::new());
        match pure {
            MessageBlock::CodeCell { result, stdout, .. } => {
                assert_eq!(result.as_deref(), Some("4"));
                assert!(stdout.is_none());
            }
            _ => unreachable!(),
        }

        // Mixed: print('a'); 42 -> stdout = "a\n", result = "42" -> keep both.
        let mixed = build_code_cell("print('a'); 42", "ok", None, Some("42".into()), Some("a\n".into()), None, Vec::new(), Vec::new());
        match mixed {
            MessageBlock::CodeCell { result, stdout, .. } => {
                assert_eq!(result.as_deref(), Some("42"));
                assert_eq!(stdout.as_deref(), Some("a\n"));
            }
            _ => unreachable!(),
        }

        // Suffix duplicate: stdout has multiple lines and result repeats the last line with extra whitespace.
        let suffix = build_code_cell("print('x'); print('done')", "ok", None, Some("  done\n\n".into()), Some("x\ndone\n".into()), None, Vec::new(), Vec::new());
        match suffix {
            MessageBlock::CodeCell { result, stdout, .. } => {
                assert!(result.is_none());
                assert_eq!(stdout.as_deref(), Some("x\ndone\n"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn session_info_context_unknown_renders_dash_percent() {
        let mut s = SessionInfo {
            session_id: "s1".into(),
            active_session_id: Some("a1".into()),
            session_path: "/tmp/s1.jsonl".into(),
            name: "main".into(),
            cwd: "/repo".into(),
            model: "anthropic/claude".into(),
            provider: Some("anthropic".into()),
            thinking_level: "high".into(),
            context_percent: None,
            parent_session_id: None,
            is_streaming: false,
            is_compacting: false,
            role: "root".into(),
            children: vec![],
        };
        assert_eq!(s.context_label(), "--%");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["contextPercent"], Value::Null); // skipped or null both parse back to None
        let back: SessionInfo = serde_json::from_value(v).unwrap();
        assert_eq!(back.context_percent, None);

        s.context_percent = Some(42.4);
        assert_eq!(s.context_label(), "42%");
        let v2 = serde_json::to_value(&s).unwrap();
        assert!((v2["contextPercent"].as_f64().unwrap() - 42.4).abs() < 1e-4);
        assert_eq!(v2["sessionId"], json!("s1"));
        assert_eq!(v2["thinkingLevel"], json!("high"));
    }

    #[test]
    fn message_block_camel_case_and_tagged_types() {
        let b = MessageBlock::UserText {
            text: "hi".into(),
            images: vec![ImageAttachment {
                mime_type: "image/png".into(),
                data_base64: Some("AAAA".into()),
                path: None,
            }],
        };
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!(v["type"], "user_text");
        assert_eq!(v["images"][0]["mimeType"], "image/png");
        assert_eq!(v["images"][0]["dataBase64"], "AAAA");

        let cell = MessageBlock::CodeCell {
            code: "1+1".into(),
            language: "python".into(),
            status: "ok".into(),
            duration_ms: Some(12),
            result: Some("2".into()),
            stdout: None,
            stderr: None,
            persistent_vars: vec!["x".into()],
            images: vec![],
        };
        let cv = serde_json::to_value(&cell).unwrap();
        assert_eq!(cv["type"], "code_cell");
        assert_eq!(cv["durationMs"], 12);
        assert_eq!(cv["persistentVars"], json!(["x"]));
    }

    #[test]
    fn convert_user_message_with_image_preserves_attachment() {
        let ev = json!({
            "type": "message_start",
            "message": {
                "role": "user",
                "content": [
                    { "type": "text", "text": "look at this" },
                    { "type": "image", "data": "aW1n", "mimeType": "image/png" }
                ],
                "timestamp": 1700000000000_u64
            }
        });
        let updates = convert_session_event(&ev);
        let block = updates
            .iter()
            .find_map(|u| match u {
                ProtocolUpdate::AppendBlock {
                    block: b @ MessageBlock::UserText { .. },
                } => Some(b),
                _ => None,
            })
            .expect("expected user_text block");
        match block {
            MessageBlock::UserText { text, images } => {
                assert_eq!(text, "look at this");
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].data_base64.as_deref(), Some("aW1n"));
                assert_eq!(images[0].mime_type, "image/png");
            }
            _ => unreachable!(),
        }
        assert!(updates.iter().any(|u| matches!(u, ProtocolUpdate::AppendImage { .. })));
    }

    #[test]
    fn convert_ipython_end_with_attachments_and_images_not_dropped() {
        // Official tool_execution_end has no `args`; verify toolCallId arg cache
        // recovers `code` and that KernelAttachment + ImageContent both survive.
        let start = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-42",
            "toolName": "ipython",
            "args": { "code": "display(Image('a.png'))" }
        });
        let s_updates = convert_session_event(&start);
        let cell = find_code_block(&s_updates).expect("running code cell");
        match cell {
            MessageBlock::CodeCell { code, status, .. } => {
                assert_eq!(code, "display(Image('a.png'))");
                assert_eq!(status, "running");
            }
            _ => unreachable!(),
        }

        let end = json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-42",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [
                    { "type": "text", "text": "image rendered" },
                    { "type": "image", "data": "SU1HRTE=", "mimeType": "image/png" }
                ],
                "details": {
                    "status": "ok",
                    "durationMs": 320,
                    "stdout": "rendered",
                    "result": "<Figure size 640x480>",
                    "attachments": [
                        { "mimeType": "image/png", "data": "SU1HRTE=", "path": "/tmp/out.png" },
                        { "mimeType": "image/jpeg", "data": "SU1HRzI=", "path": null }
                    ]
                }
            }
        });
        let updates = convert_session_event(&end);
        let cell = find_code_block(&updates).expect("completed code cell");
        match cell {
            MessageBlock::CodeCell {
                code,
                status,
                duration_ms,
                stdout,
                result,
                images,
                ..
            } => {
                assert_eq!(code, "display(Image('a.png'))");
                assert_eq!(status, "ok");
                assert_eq!(*duration_ms, Some(320));
                assert_eq!(stdout.as_deref(), Some("rendered"));
                assert_eq!(result.as_deref(), Some("<Figure size 640x480>"));
                // At least 2 images (base64 image1 dedup by path difference, image2, etc.)
                assert!(images.len() >= 2, "expected images in code_cell, got {images:?}");
                assert!(images.iter().any(|i| i.data_base64.as_deref() == Some("SU1HRzI=")));
            }
            _ => unreachable!(),
        }
        let image_cards = updates
            .iter()
            .filter(|u| matches!(u, ProtocolUpdate::AppendImage { .. }))
            .count();
        assert!(image_cards >= 2, "expected standalone image updates, got {image_cards}");

        // Ensure serialized form never collapses image into "[image]" string.
        let ser = serde_json::to_string(&updates).unwrap();
        assert!(!ser.contains("[image]"));
    }

    #[test]
    fn convert_custom_message_with_image_and_agent_message() {
        let ev = json!({
            "type": "message_start",
            "message": {
                "role": "custom",
                "customType": "extension_screenshot",
                "content": [
                    { "type": "text", "text": "captured" },
                    { "type": "image", "data": "AAAA", "mimeType": "image/webp" }
                ],
                "display": true,
                "timestamp": 1700000000000_u64
            }
        });
        let updates = convert_session_event(&ev);
        assert!(updates.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::UserText { text, images } }
                if text == "captured" && images.len() == 1 && images[0].mime_type == "image/webp"
        )));

        let agent_msg = json!({
            "type": "message_start",
            "message": {
                "role": "custom",
                "customType": "agent_message",
                "content": "ping from child",
                "display": true,
                "details": {
                    "id": "agentmsg_1",
                    "message": "ping from child",
                    "from": { "activeSessionId": "child-sess", "sessionName": "kernel-inspector" },
                    "fromRelationship": "child"
                },
                "timestamp": 1700000000000_u64
            }
        });
        let u2 = convert_session_event(&agent_msg);
        assert!(u2.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AgentMessage { block: MessageBlock::AgentMessage { peer_name, peer_role, direction, body, .. } }
                if peer_name == "kernel-inspector" && peer_role == "child" && direction == "in" && body == "ping from child"
        )));
    }

    #[test]
    fn convert_tool_execution_generic_and_streaming_deltas() {
        let t = json!({
            "type": "tool_execution_start",
            "toolCallId": "t1",
            "toolName": "bash",
            "args": { "command": "ls -la" }
        });
        let u = convert_session_event(&t);
        assert!(u.iter().any(|u| matches!(
            u,
            ProtocolUpdate::UpsertTool { tool_call_id, name, status, .. }
                if tool_call_id == "t1" && name == "bash" && status == "running"
        )));

        let te = json!({
            "type": "tool_execution_end",
            "toolCallId": "t1",
            "toolName": "bash",
            "isError": true,
            "result": { "content": [{ "type": "text", "text": "permission denied" }] }
        });
        let u2 = convert_session_event(&te);
        assert!(u2.iter().any(|u| matches!(
            u,
            ProtocolUpdate::UpsertTool { is_error, status, output, .. }
                if *is_error && status == "error" && output.as_deref() == Some("permission denied")
        )));

        // daemon session_event wrapper around message_update
        let wrapped = json!({
            "type": "session_event",
            "activeSessionId": "s1",
            "event": {
                "type": "message_update",
                "message": { "role": "assistant", "content": [] },
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "Hello" }
            }
        });
        let u3 = convert_session_event(&wrapped);
        assert_eq!(
            u3,
            vec![ProtocolUpdate::AppendTextWithIndex { text: "Hello".into(), content_index: 0 }]
        );

        // compaction_end resets contextPercent to unknown (--%)
        let comp = json!({ "type": "compaction_end", "aborted": false, "willRetry": false });
        let u4 = convert_session_event(&comp);
        assert!(u4.iter().any(|u| matches!(
            u,
            ProtocolUpdate::UpdateStats { context_percent: None, reset_context_percent: true, .. }
        )));
    }

#[test]
    fn assistant_delta_flag_is_keyed_per_session() {
        let key_a = "sess-flag-A";
        let key_b = "sess-flag-B";
        // A streams text_delta
        let u_a = convert_session_event_for(
            &json!({ "type": "message_update", "assistantMessageEvent": { "type": "text_delta", "delta": "A text" } }),
            Some(key_a),
        );
        assert!(u_a.iter().any(|u| matches!(u, ProtocolUpdate::AppendTextWithIndex { text, .. } if text == "A text")));
        // B message_end without any delta must still emit its fallback text
        let end_b = convert_session_event_for(
            &json!({ "type": "message_end", "message": { "role": "assistant", "content": [{ "type": "text", "text": "B final" }] } }),
            Some(key_b),
        );
        assert!(end_b.iter().any(|u| matches!(u, ProtocolUpdate::AppendText { text } if text == "B final")));
        // A message_end with delta must NOT emit fallback
        let end_a = convert_session_event_for(
            &json!({ "type": "message_end", "message": { "role": "assistant", "content": [{ "type": "text", "text": "A text final" }] } }),
            Some(key_a),
        );
        assert!(!end_a.iter().any(|u| matches!(u, ProtocolUpdate::AppendText { .. })));
    }

    #[test]
    fn tool_result_message_end_closes_tool_when_execution_end_missing() {
        let key = "sess-fallback-tool-result";
        let start = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-fb-1",
            "toolName": "ipython",
            "args": { "code": "await agent_message.send('hi', receiver_role='parent')" }
        });
        let _ = convert_session_event_for(&start, Some(key));
        // Simulate missed tool_execution_end: message_end for toolResult must still close the running cell with original code.
        let end = json!({
            "type": "message_end",
            "message": {
                "role": "toolResult",
                "toolCallId": "tc-fb-1",
                "toolName": "ipython",
                "isError": false,
                "content": [{ "type": "text", "text": "ok" }],
                "details": { "status": "ok", "durationMs": 1234, "stdout": "sent" }
            }
        });
        let u = convert_session_event_for(&end, Some(key));
        let cell = find_code_block(&u).expect("expected fallback code cell completion from toolResult");
        match cell {
            MessageBlock::CodeCell { code, status, duration_ms, .. } => {
                assert_eq!(code, "await agent_message.send('hi', receiver_role='parent')");
                assert_eq!(status, "ok");
                assert_eq!(*duration_ms, Some(1234));
            }
            _ => panic!("unexpected cell"),
        }
        // Second time (after normal tool_execution_end already consumed cache) must not emit duplicate.
        let u2 = convert_session_event_for(&end, Some(key));
        assert!(u2.is_empty(), "cache consumed once; no duplicate close");
    }

    #[test]
    fn agent_settled_clears_streaming_status() {
        let u = convert_session_event(&json!({ "type": "agent_settled" }));
        assert!(u.iter().any(|x| matches!(x, ProtocolUpdate::ClearStreaming)));
        assert!(u.iter().any(|x| matches!(x, ProtocolUpdate::UpdateStats { is_streaming: Some(false), .. })));
    }

    #[test]
    fn slash_command_all_canonical_and_aliases_classified() {
        assert_eq!(CANONICAL_BUILTIN_SLASH_COMMANDS.len(), 41);
        // 41 canonical + "clear" alias commonly cited as 42nd entry in TUI list.
        assert_eq!(resolve_builtin_slash_name("/clear"), Some("new"));
        assert_eq!(resolve_builtin_slash_name("usage"), Some("context"));
        assert_eq!(resolve_builtin_slash_name("thinking"), Some("effort"));
        assert_eq!(resolve_builtin_slash_name("rename"), Some("name"));
        assert_eq!(resolve_builtin_slash_name("side"), Some("btw"));

        for name in CANONICAL_BUILTIN_SLASH_COMMANDS {
            let action = map_slash_command(&format!("/{name}"), "");
            let v = serde_json::to_value(&action).unwrap();
            assert!(v["type"] == "rpc_method" || v["type"] == "send_prompt", "bad action for {name}: {v}");
            match v["type"].as_str().unwrap() {
                "send_prompt" => {
                    let txt = v["text"].as_str().unwrap_or("");
                    assert!(matches!(*name, "compact" | "refine" | "goal" | "autonomous"), "unexpected SendPrompt for {name}");
                    assert!(txt.starts_with('/'), "slash prompt must keep leading slash: {txt}");
                }
                "rpc_method" => {
                    assert_ne!(v["method"].as_str(), Some(""));
                }
                _ => unreachable!(),
            }
        }

        // /model and /effort must never be plain prompts
        assert!(matches!(map_slash_command("/model", "anthropic/claude-sonnet-4-5"), SlashAction::RpcMethod { .. }));
        assert!(matches!(map_slash_command("model", ""), SlashAction::RpcMethod { .. }));
        assert!(matches!(map_slash_command("/effort", "high"), SlashAction::RpcMethod { .. }));
        assert!(matches!(map_slash_command("/settings", ""), SlashAction::RpcMethod { .. }));
        assert!(matches!(map_slash_command("/quit", ""), SlashAction::RpcMethod { .. }));

        match map_slash_command("/model", "openai/gpt-5.2") {
            SlashAction::RpcMethod { method, params } => {
                assert_eq!(method, "daemon.set_model");
                assert_eq!(params["provider"], "openai");
                assert_eq!(params["modelId"], "gpt-5.2");
                assert_eq!(params["type"], "set_model");
            }
            _ => panic!("expected RpcMethod for /model with args"),
        }
        match map_slash_command("/effort", "high") {
            SlashAction::RpcMethod { method, params } => {
                assert_eq!(method, "daemon.set_thinking_level");
                assert_eq!(params["level"], "high");
            }
            _ => panic!("expected RpcMethod for /effort high"),
        }

        // Session commands pass through as verbatim slash prompt.
        assert_eq!(
            map_slash_command("goal", "ship GUI"),
            SlashAction::SendPrompt { text: "/goal ship GUI".to_string() }
        );
        assert_eq!(
            map_slash_command("autonomous", "finish the report"),
            SlashAction::SendPrompt { text: "/autonomous finish the report".to_string() }
        );

        // Unknown command treated as extension/prompt/skill slash command.
        assert_eq!(
            map_slash_command("/my-custom-skill", "arg1"),
            SlashAction::SendPrompt { text: "/my-custom-skill arg1".to_string() }
        );
        // Leading full string in cmd works too.
        assert!(matches!(
            map_slash_command("/model gpt-x", ""),
            SlashAction::RpcMethod { .. } | SlashAction::SendPrompt { .. }
        ));
    }

    #[test]
    fn rpc_envelopes_roundtrip() {
        let req = RpcRequest {
            id: "1".into(),
            method: "prompt".into(),
            params: json!({ "message": "hello" }),
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["id"], "1");
        assert_eq!(v["method"], "prompt");

        let resp = RpcResponse::failure("1", "E_NOT_FOUND", "missing");
        let rv = serde_json::to_value(&resp).unwrap();
        assert_eq!(rv["ok"], false);
        assert_eq!(rv["error"]["code"], "E_NOT_FOUND");

        let ev = RpcEvent {
            event: "session.update".into(),
            session_id: Some("s1".into()),
            data: json!([{ "type": "update_stats", "isStreaming": true }]),
        };
        let ev_ser = serde_json::to_value(&ev).unwrap();
        assert_eq!(ev_ser["sessionId"], "s1");
        assert_eq!(ev_ser["data"][0]["type"], "update_stats");
    }


    #[test]
    fn collect_images_dedupes_details_content_and_mime_envelope() {
        let b64 = "SU1HRUpQRy1BT1ZF";
        let same_path = r"C:\Users\nkanf\AppData\Local\Temp\whd_pw.png";
        let payload = json!({
            "application/vnd.prime-agent.attachment+json": {
                "mime_type": "image/jpeg",
                "data": b64,
                "path": same_path,
                "attachments": [{ "mimeType": "image/jpeg", "data": b64 }]
            },
            "details": {
                "attachments": [
                    { "mimeType": "image/jpeg", "data": b64, "path": same_path }
                ]
            },
            "result": {
                "content": [
                    { "type": "text", "text": "'Loaded 1 image(s) into context: whd_pw.png'" },
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                ],
                "attachments": [
                    { "dataBase64": b64, "mimeType": "image/jpeg" }
                ]
            }
        });
        let imgs = collect_images(&payload);
        assert_eq!(imgs.len(), 1, "same image must be collected once, got {imgs:?}");

        // Cross-representation content match inside a single list: path from
        // KernelAttachment, data-only ImageContent, and data-url ImageContent.
        let mixed = json!([
            { "mimeType": "image/jpeg", "data": b64, "path": "C:/temp/out.png" },
            { "type": "image", "data": b64, "mimeType": "image/jpeg" },
            { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,SU1HRUpQRy1BT1ZF" } }
        ]);
        let mixed_imgs = collect_images(&mixed);
        assert_eq!(mixed_imgs.len(), 1, "mixed envelopes of same image should merge: {mixed_imgs:?}");
        assert_eq!(mixed_imgs[0].data_base64.as_deref(), Some(b64));
        assert_eq!(mixed_imgs[0].mime_type, "image/jpeg");
    }

    #[test]
    fn emit_tool_end_payload_keeps_two_distinct_images_once_each() {
        let b1 = "SU1HRTEtQUFB";
        let b2 = "SU1HRzItQkJC";
        let start = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-img-dedup-2",
            "toolName": "ipython",
            "args": { "code": "await attach_image('a.png', 'b.png')" }
        });
        let _ = convert_session_event(&start);
        let end = json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-img-dedup-2",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [
                    { "type": "text", "text": "Loaded 2 image(s)" },
                    { "type": "image", "data": b1, "mimeType": "image/png" },
                    { "type": "image", "data": b2, "mimeType": "image/png" }
                ],
                "details": {
                    "status": "ok",
                    "stdout": "",
                    "attachments": [
                        { "mimeType": "image/png", "data": b1, "path": "/tmp/a.png" },
                        { "mimeType": "image/png", "data": b2, "path": "/tmp/b.png" }
                    ]
                }
            }
        });
        let updates = convert_session_event(&end);
        let appends = updates
            .iter()
            .filter(|u| matches!(u, ProtocolUpdate::AppendImage { .. }))
            .count();
        assert_eq!(appends, 2, "two distinct images should produce two AppendImage updates, got {appends}");
        let cell = find_code_block(&updates).expect("completed code cell");
        match cell {
            MessageBlock::CodeCell { images, .. } => {
                assert_eq!(images.len(), 2, "cell must carry exactly 2 distinct images, got {images:?}");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn emit_tool_end_payload_attach_image_copies_collapse_to_one() {
        let b64 = "SU1HMzUzMzQ2ZjlR";
        let start = json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-attach-dedup-1",
            "toolName": "ipython",
            "args": { "code": r"await attach_image(r'C:\Users\nkanf\AppData\Local\Temp\whd_pw.png')" }
        });
        let _ = convert_session_event(&start);
        // Exact real kernel shape: content has ImageContent (no path), details.attachments
        // has KernelAttachment (with source path) for the same JPEG bytes.
        let end = json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-attach-dedup-1",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [
                    { "type": "text", "text": "'Loaded 1 image(s) into context: ...'" },
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                ],
                "details": {
                    "status": "ok",
                    "durationMs": 100,
                    "stdout": "",
                    "result": "'Loaded 1 image(s) into context: ...'",
                    "attachments": [
                        { "mimeType": "image/jpeg", "data": b64, "path": r"C:\Users\nkanf\AppData\Local\Temp\whd_pw.png" }
                    ]
                }
            }
        });
        let updates = convert_session_event(&end);
        let appends = updates
            .iter()
            .filter(|u| matches!(u, ProtocolUpdate::AppendImage { .. }))
            .count();
        assert_eq!(appends, 1, "attach_image output must produce exactly 1 AppendImage, got {updates:?}");
        let cell = find_code_block(&updates).expect("completed code cell");
        match cell {
            MessageBlock::CodeCell { images, .. } => assert_eq!(images.len(), 1),
            _ => unreachable!(),
        }
    }

    #[test]
    fn refinement_timestamp_utf8_does_not_panic() {
        let ev = json!({
            "type": "message_start",
            "message": {
                "role": "custom",
                "customType": "refinement_outcome",
                "timestamp": "2026T中文时间测试",
                "details": { "summary": "ok", "scope": "local", "edits": [] }
            }
        });
        let updates = convert_session_event(&ev);
        assert!(!updates.is_empty());
        assert_eq!(extract_iso_hhmm("2026-12-29T23:05:00Z").as_deref(), Some("23:05"));
        assert_eq!(extract_iso_hhmm("2026T中文时间测试").as_deref(), Some("中文时间测"));
        assert_eq!(extract_iso_hhmm("2026T短"), None);
    }

    #[test]
    fn deeply_nested_session_event_does_not_overflow_stack() {
        let mut ev = json!({ "type": "agent_end" });
        for _ in 0..64 {
            ev = json!({ "type": "session_event", "event": ev });
        }
        let updates = convert_session_event(&ev);
        assert!(updates.is_empty(), "nesting deeper than MAX_EVENT_WRAP_DEPTH must stop safely");
    }

    #[test]
    fn generation_scoped_sequence_dedup_allows_new_generation_and_detects_outer_meta_cursor() {
        let sid = "sess-gen-dedup-1";
        clear_session_protocol_state(sid);

        let ev_g1_seq1 = json!({
            "type": "session_event",
            "meta": { "cursor": { "generation": "gen-1", "sequence": 1 } },
            "event": {
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "hello" }
            }
        });
        assert!(!is_duplicate_event_sequence(sid, &ev_g1_seq1), "first (gen-1, 1) must pass");
        assert!(is_duplicate_event_sequence(sid, &ev_g1_seq1), "duplicate (gen-1, 1) must drop");

        // Worker restart resets sequence to 1 under a new generation: must NOT collide!
        let ev_g2_seq1 = json!({
            "type": "session_event",
            "meta": { "cursor": { "generation": "gen-2", "sequence": 1 } },
            "event": {
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "world" }
            }
        });
        assert!(!is_duplicate_event_sequence(sid, &ev_g2_seq1), "same sequence under new generation must pass");
        assert!(is_duplicate_event_sequence(sid, &ev_g2_seq1), "second (gen-2, 1) must drop");

        // Outer envelope meta.cursor.sequence must be detected through convert_session_event_for too.
        let ev_g2_seq2 = json!({
            "type": "session_event",
            "meta": { "cursor": { "generation": "gen-2", "sequence": 2 } },
            "event": {
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "!" }
            }
        });
        let first = convert_session_event_for(&ev_g2_seq2, Some(sid));
        assert_eq!(first.len(), 1);
        let replay = convert_session_event_for(&ev_g2_seq2, Some(sid));
        assert!(replay.is_empty(), "replayed outer meta.cursor.sequence must be dropped");

        // Clearing protocol state resets all generation buckets for this session.
        clear_session_protocol_state(sid);
        assert!(!is_duplicate_event_sequence(sid, &ev_g1_seq1), "cleared session must accept sequence again");
        clear_session_protocol_state(sid);
    }

    #[test]
    fn duplicate_assistant_message_end_is_idempotent_and_deltas_emit_reconcile() {
        let sid = "sess-msg-end-idempotent";
        clear_session_protocol_state(sid);

        // 1) Non-streaming message_end emits AppendText once; immediate duplicate returns empty vec.
        let end_no_delta = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "timestamp": 1700000001u64,
                "stopReason": "stop",
                "content": [{ "type": "text", "text": "Replay answer" }]
            }
        });
        let u1 = convert_session_event_for(&end_no_delta, Some(sid));
        assert!(u1.iter().any(|u| matches!(u, ProtocolUpdate::AppendText { text } if text == "Replay answer")));
        assert!(u1.iter().any(|u| matches!(u, ProtocolUpdate::AssistantMessageEnd)));

        let u1_dup = convert_session_event_for(&end_no_delta, Some(sid));
        assert!(u1_dup.is_empty(), "duplicate message_end without deltas must return empty vec, got {:?}", u1_dup);

        // 2) After deltas, message_end emits ReconcileAssistantMessage right before AssistantMessageEnd.
        let _ = convert_session_event_for(
            &json!({ "type": "message_start", "message": { "role": "assistant", "content": [] } }),
            Some(sid),
        );
        let _ = convert_session_event_for(
            &json!({ "type": "message_update", "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "garb" } }),
            Some(sid),
        );
        let _ = convert_session_event_for(
            &json!({ "type": "message_update", "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "Hel Hel" } }),
            Some(sid),
        );
        let end_after_delta = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "timestamp": 1700000002u64,
                "stopReason": "stop",
                "content": [
                    { "type": "thinking", "thinking": "Clean thought" },
                    { "type": "text", "text": "Hello clean" }
                ]
            }
        });
        let u2 = convert_session_event_for(&end_after_delta, Some(sid));
        assert!(!u2.iter().any(|u| matches!(u, ProtocolUpdate::AppendText { .. })), "must not emit AppendText after deltas: {:?}", u2);
        assert_eq!(
            u2,
            vec![
                ProtocolUpdate::ReconcileAssistantMessage {
                    texts: vec!["Hello clean".to_string()],
                    thinkings: vec!["Clean thought".to_string()],
                },
                ProtocolUpdate::AssistantMessageEnd,
            ],
            "message_end after deltas must emit ReconcileAssistantMessage right before AssistantMessageEnd"
        );

        // 3) Duplicate of the post-delta message_end must also return empty vec (no fallback AppendText!).
        let u2_dup = convert_session_event_for(&end_after_delta, Some(sid));
        assert!(u2_dup.is_empty(), "duplicate message_end after deltas must return empty vec, got {:?}", u2_dup);

        clear_session_protocol_state(sid);
    }
}


