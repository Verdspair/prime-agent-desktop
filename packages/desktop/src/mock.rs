#[derive(Clone, Debug, PartialEq)]
pub enum AgentRole { Root, Child, Sibling }

#[derive(Clone, Debug, PartialEq)]
pub enum AgentStatus { Running, Idle, Inactive }

#[derive(Clone, Debug)]
pub struct VarNode {
    pub name: String,
    pub type_name: String,
    pub preview: String,
    pub children: Vec<VarNode>,
    pub size_hint: String,
    pub dirty_kind: Option<String>, // Some("added") or Some("modified") from real kernel diff, None otherwise
}

#[derive(Clone, Debug)]
pub enum Block {
    UserText { text: String, time: String },
    Thinking { text: String },
    AssistantText { text: String },
    AgentMessage {
        direction: String, // "in" or "out"
        peer_name: String,
        peer_role: String, // "child", "sibling", "parent"
        peer_agent_idx: usize,
        label: String,
        body: String,
        delivery: String,
        time: String,
    },
    Spawn {
        child_name: String,
        child_agent_idx: usize,
        task: String,
        model: String,
    },
    CodeCell {
        code: String,
        status: String, // "ok", "running", "error"
        duration: String,
        stdout: String,
        result: String,
        stderr: String,
        internal_tools: Vec<(String, String)>, // (label, summary)
        persistent_vars: Vec<String>, // real per-cell created/modified variable names (empty when unknown)
    },
    ImageCard {
        path: String,
        caption: String,
        dimensions: String,
    },
    DiffCard {
        file: String,
        adds: usize,
        dels: usize,
        lines: Vec<(char, String)>,
    },
    Refinement {
        summary: String,
        scope: String,
        edits: Vec<(String, String, String)>, // (action, kind, title)
        time: String,
    },
    ErrorCard {
        kind: String, // "error", "aborted", or "warning"
        title: String,
        message: String,
        detail: String,
        time: String,
    },
}

/// Pure UI session data container (populated ONLY from real daemon RPCs or explicit test fixtures).
#[derive(Clone, Debug)]
pub struct AgentSessionData {
    pub name: String,
    pub role: AgentRole,
    pub parent_idx: Option<usize>,
    pub model: String,
    pub thinking_level: Option<String>,
    pub available_thinking_levels: Option<Vec<String>>,
    pub status: AgentStatus,
    pub ctx_percent: Option<u32>,
    pub ctx_window: Option<u64>,
    pub ctx_label: String,
    pub summary: String,
    pub cwd: String,
    pub blocks: Vec<Block>,
    pub vars: Vec<VarNode>,
}

/// Compatibility alias for UI modules that still import `AgentSessionMock`.
#[allow(dead_code)]
pub type AgentSessionMock = AgentSessionData;

/// Returns an empty session list; the GUI never fabricates mock sessions.
pub fn empty_sessions() -> Vec<AgentSessionData> {
    Vec::new()
}

impl AgentSessionData {
    /// Pending placeholder shell used while connecting (empty blocks, unknown context, no vars).
    pub fn new_pending(name: &str, cwd: &str) -> Self {
        Self {
            name: name.to_string(),
            role: AgentRole::Root,
            parent_idx: None,
            model: "...".into(),
            thinking_level: None,
            available_thinking_levels: None,
            status: AgentStatus::Inactive,
            ctx_percent: None,
            ctx_window: None,
            ctx_label: "--%".into(),
            summary: String::new(),
            cwd: cwd.to_string(),
            blocks: Vec::new(),
            vars: Vec::new(),
        }
    }

    /// Build a session record from a real `sessions.list` item (before history is fetched).
    pub fn from_session_summary(item: &serde_json::Value, fallback_model: &str) -> Self {
        let name = item.get("sessionName").and_then(|v| v.as_str())
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Unnamed session")
            .to_string();
        let cwd = item.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let model = extract_model_label(item.get("model")).unwrap_or_else(|| fallback_model.to_string());
        let thinking_level = crate::thinking_levels::parse_thinking_level_value(item.get("thinkingLevel"));
        let available_thinking_levels = crate::thinking_levels::extract_available_levels_from_payload(item);
        let streaming = summary_is_active(item).unwrap_or(false);
        let parent_id = item.get("parentActiveSessionId").and_then(|v| v.as_str())
            .or_else(|| item.get("parentSessionId").and_then(|v| v.as_str()));
        let runtime_kind = item.get("runtimeKind").and_then(|v| v.as_str()).unwrap_or("");
        let role = if parent_id.is_some() || runtime_kind == "subagent" {
            AgentRole::Child
        } else {
            AgentRole::Root
        };
        let summary = item.get("summary").and_then(|v| v.as_str())
            .or_else(|| item.get("firstMessage").and_then(|v| v.as_str()))
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        let (_has_ctx, parsed_pct, parsed_win) = parse_context_usage_from_value(item);
        let mut s = Self {
            name,
            role,
            parent_idx: None,
            model: if model.is_empty() { "...".into() } else { model },
            thinking_level,
            available_thinking_levels,
            status: if streaming { AgentStatus::Running } else { AgentStatus::Idle },
            ctx_percent: None,
            ctx_window: parsed_win,
            ctx_label: "--%".into(),
            summary,
            cwd,
            blocks: Vec::new(),
            vars: Vec::new(),
        };
        s.set_context_percent(parsed_pct);
        s
    }

    pub fn set_context_percent(&mut self, pct: Option<f64>) {
        match pct.filter(|p| p.is_finite()) {
            Some(p) => {
                let rounded = p.round().clamp(0.0, 100.0) as u32;
                self.ctx_percent = Some(rounded);
                self.ctx_label = format!("{}%", rounded);
            }
            None => {
                self.ctx_percent = None;
                self.ctx_label = "--%".into();
            }
        }
    }
}

/// Single authoritative run-state predicate for daemon `sessions.list` summaries,
/// `session.stats` payloads, and `session.resynced` / connection state snapshots.
///
/// - Returns `Some(true)` if ANY active execution field indicates live work:
///   `isStreaming`, `isRunningTools`, `isCompacting`, `isBashRunning`,
///   `isSessionActive`, `isRetrying`, `retryAttempt > 0`, or `activity` in
///   `["working", "busy"]` (case-insensitive).
/// - Returns `Some(false)` only when at least one explicit run-state field is
///   present and none indicates active work.
/// - Returns `None` when the payload carries no run-state fields at all.
pub(crate) fn summary_is_active(val: &serde_json::Value) -> Option<bool> {
    let mut saw_field = false;
    for key in [
        "isStreaming",
        "isRunningTools",
        "isCompacting",
        "isBashRunning",
        "isSessionActive",
        "isRetrying",
    ] {
        if let Some(b) = val.get(key).and_then(serde_json::Value::as_bool) {
            saw_field = true;
            if b {
                return Some(true);
            }
        }
    }
    if let Some(attempt) = val.get("retryAttempt").and_then(serde_json::Value::as_u64) {
        saw_field = true;
        if attempt > 0 {
            return Some(true);
        }
    }
    if let Some(act) = val.get("activity").and_then(serde_json::Value::as_str) {
        let norm = act.trim();
        if !norm.is_empty() {
            saw_field = true;
            if norm.eq_ignore_ascii_case("working") || norm.eq_ignore_ascii_case("busy") {
                return Some(true);
            }
        }
    }
    if saw_field { Some(false) } else { None }
}

/// Extract context occupancy `(has_context_field, percent, context_window)` from a
/// `sessions.list` summary, `session.stats` response, or daemon connection state payload.
///
/// `has_context_field == true` with `percent == None` distinguishes an authoritative
/// post-compaction `null` from a payload that omitted context fields altogether.
pub fn parse_context_usage_from_value(v: &serde_json::Value) -> (bool, Option<f64>, Option<u64>) {
    use serde_json::Value;

    let window = [
        "/contextWindow",
        "/contextUsage/contextWindow",
        "/stats/contextUsage/contextWindow",
        "/context/contextWindow",
        "/model/contextWindow",
    ]
    .into_iter()
    .find_map(|ptr| {
        v.pointer(ptr)
            .and_then(Value::as_f64)
            .filter(|w| w.is_finite() && *w > 0.0)
            .map(|w| w.round() as u64)
    });

    let has_field = v.get("contextPercent").is_some()
        || v.get("contextUsage").is_some()
        || v.pointer("/stats/contextUsage").is_some()
        || v.get("context").is_some();

    if let Some(n) = v.get("contextPercent").and_then(Value::as_f64).filter(|n| n.is_finite()) {
        return (true, Some(n), window);
    }
    if v.get("contextPercent").map(|x| x.is_null()).unwrap_or(false) {
        return (true, None, window);
    }
    for path in [
        "/contextUsage/percent",
        "/stats/contextUsage/percent",
        "/context/percent",
        "/usage/percent",
        "/contextUsage/contextPercent",
    ] {
        if let Some(n) = v.pointer(path).and_then(Value::as_f64).filter(|n| n.is_finite()) {
            return (true, Some(n), window);
        }
    }
    for base in ["/contextUsage", "/stats/contextUsage", "/context"] {
        if let Some(u) = v.pointer(base) {
            if u.is_null() {
                return (true, None, window);
            }
            let tokens = u
                .get("tokens")
                .and_then(Value::as_f64)
                .or_else(|| u.get("used").and_then(Value::as_f64))
                .or_else(|| u.get("totalTokens").and_then(Value::as_f64))
                .filter(|t| t.is_finite());
            let win = u
                .get("contextWindow")
                .and_then(Value::as_f64)
                .or_else(|| u.get("maxTokens").and_then(Value::as_f64))
                .filter(|w| w.is_finite() && *w > 0.0)
                .or_else(|| window.map(|w| w as f64));
            if let (Some(t), Some(w)) = (tokens, win) {
                if w > 0.0 {
                    return (true, Some(t * 100.0 / w), Some(w.round() as u64));
                }
            }
        }
    }
    (has_field, None, window)
}

/// Extract a human-readable model label (`id` or `name`, optionally `provider/id`) from a model value.
pub fn extract_model_label(model: Option<&serde_json::Value>) -> Option<String> {
    extract_canonical_model(model)
}

/// Canonical model identifier used consistently across `sessions.list`,
/// `get_connection_state`, `session.stats`, slash responses, and `select_model`:
/// always `"<provider>/<id>"` when a provider is known, else the bare id.
pub fn extract_canonical_model(model: Option<&serde_json::Value>) -> Option<String> {
    let v = model?;
    let provider = v
        .get("provider")
        .or_else(|| v.get("providerId"))
        .and_then(|p| p.as_str())
        .map(str::trim)
        .unwrap_or("");
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        return Some(if !provider.is_empty() && !s.contains('/') {
            format!("{}/{}", provider, s)
        } else {
            s.to_string()
        });
    }
    let id = v.get("id").and_then(|x| x.as_str())
        .or_else(|| v.get("modelId").and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim();
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
    let label = if !id.is_empty() { id } else { name };
    if label.is_empty() {
        None
    } else if !provider.is_empty() && !label.contains('/') {
        Some(format!("{}/{}", provider, label))
    } else {
        Some(label.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_canonical_model_formats_provider_and_fallbacks() {
        assert_eq!(
            extract_canonical_model(Some(&json!({"provider": "anthropic", "id": "claude-4"}))),
            Some("anthropic/claude-4".to_string())
        );
        assert_eq!(
            extract_canonical_model(Some(&json!({"providerId": "openai", "modelId": "gpt-5"}))),
            Some("openai/gpt-5".to_string())
        );
        assert_eq!(
            extract_canonical_model(Some(&json!({"provider": "openai", "id": "openai/gpt-5"}))),
            Some("openai/gpt-5".to_string())
        );
        assert_eq!(
            extract_canonical_model(Some(&json!({"name": "local-fallback"}))),
            Some("local-fallback".to_string())
        );
        assert_eq!(extract_canonical_model(Some(&json!("  direct/model  "))), Some("direct/model".to_string()));
        assert_eq!(extract_canonical_model(Some(&json!("   "))), None);
        assert_eq!(extract_canonical_model(None), None);
    }

    #[test]
    fn set_context_percent_clamps_and_handles_non_finite() {
        let mut s = AgentSessionData::new_pending("s", "/tmp");
        s.set_context_percent(Some(42.6));
        assert_eq!(s.ctx_percent, Some(43));
        assert_eq!(s.ctx_label, "43%");
        s.set_context_percent(Some(150.0));
        assert_eq!(s.ctx_percent, Some(100));
        assert_eq!(s.ctx_label, "100%");
        s.set_context_percent(Some(-5.0));
        assert_eq!(s.ctx_percent, Some(0));
        assert_eq!(s.ctx_label, "0%");
        s.set_context_percent(Some(f64::NAN));
        assert_eq!(s.ctx_percent, None);
        assert_eq!(s.ctx_label, "--%");
        s.set_context_percent(Some(f64::INFINITY));
        assert_eq!(s.ctx_percent, None);
    }

    #[test]
    fn from_session_summary_maps_role_status_and_fallbacks() {
        let item = json!({
            "sessionName": "  ",
            "cwd": "C:/repo",
            "isRunningTools": true,
            "parentActiveSessionId": "parent-1",
            "model": {"provider": "google", "id": "gemini-3"},
            "firstMessage": "hello world"
        });
        let s = AgentSessionData::from_session_summary(&item, "fallback/m");
        assert_eq!(s.name, "Unnamed session");
        assert_eq!(s.role, AgentRole::Child);
        assert_eq!(s.status, AgentStatus::Running);
        assert_eq!(s.model, "google/gemini-3");
        assert_eq!(s.summary, "hello world");
    }

    #[test]
    fn summary_is_active_covers_all_daemon_active_fields() {
        assert_eq!(summary_is_active(&json!({})), None);
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "activity": "idle" })), Some(false));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "activity": "working" })), Some(true));
        assert_eq!(summary_is_active(&json!({ "activity": "busy" })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "isSessionActive": true })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "isCompacting": true })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "isBashRunning": true })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "isRetrying": true })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "retryAttempt": 2 })), Some(true));
        assert_eq!(summary_is_active(&json!({ "isStreaming": false, "retryAttempt": 0 })), Some(false));

        let working = AgentSessionData::from_session_summary(
            &json!({ "sessionName": "w", "isStreaming": false, "activity": "working" }),
            "m",
        );
        assert_eq!(working.status, AgentStatus::Running);
        let compacting = AgentSessionData::from_session_summary(
            &json!({ "sessionName": "c", "isStreaming": false, "isCompacting": true }),
            "m",
        );
        assert_eq!(compacting.status, AgentStatus::Running);
        let retrying = AgentSessionData::from_session_summary(
            &json!({ "sessionName": "r", "isStreaming": false, "retryAttempt": 1 }),
            "m",
        );
        assert_eq!(retrying.status, AgentStatus::Running);
    }
}
