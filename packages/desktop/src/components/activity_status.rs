//! Real-time agent activity state observation (Thinking / Writing / Executing tool / Compacting / Retrying / Idle).
//! Source of truth is authoritative daemon session state and live session events (`agent_start`, `message_start`,
//! `thinking_delta`, `text_delta`, `tool_execution_start`, `tool_execution_update`, `tool_execution_end`,
//! `auto_retry_start`, `auto_retry_end`, `compaction_start`, `compaction_end`, `message_end`, `agent_end`)
//! plus the local optimistic send timestamp. Never blocks UI; derives elapsed time from monotonic `Instant`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use gpui_kit::{div, prelude::*, px, FontWeight, SharedString};
use crate::theme::ThemePalette;

/// Optimistic local send Waking timeout before assuming wake failed before daemon confirmation.
pub const WAKING_TIMEOUT_SECS: u64 = 20;

#[derive(Clone, Debug, PartialEq)]
pub enum ActivityPhase {
    Waking,
    Thinking,
    Writing,
    ExecutingTool { name: String, summary: String },
    Compacting,
    Retrying {
        attempt: u32,
        max_attempts: u32,
        reason: String,
        backup_model: Option<String>,
        error_message: Option<String>,
        delay_ms: u64,
    },
}

impl ActivityPhase {
    pub fn label(&self) -> String {
        self.label_for_elapsed(Duration::ZERO)
    }

    pub fn label_for_elapsed(&self, phase_elapsed: Duration) -> String {
        match self {
            ActivityPhase::Waking => "Waking session...".to_string(),
            ActivityPhase::Thinking => "Thinking...".to_string(),
            ActivityPhase::Writing => "Writing response...".to_string(),
            ActivityPhase::ExecutingTool { name, summary } => {
                if summary.is_empty() {
                    format!("Running {}...", name)
                } else {
                    format!("Running {}... ({})", name, summary)
                }
            }
            ActivityPhase::Compacting => "Compacting context...".to_string(),
            ActivityPhase::Retrying {
                attempt,
                max_attempts,
                reason,
                backup_model,
                error_message,
                delay_ms,
            } => {
                let rem_ms = delay_ms.saturating_sub(phase_elapsed.as_millis() as u64);
                let secs = (rem_ms + 999) / 1000;
                match reason.as_str() {
                    "backup" => {
                        let backup = backup_model.as_deref().filter(|s| !s.is_empty()).unwrap_or("unknown");
                        if let Some(err) = error_message.as_deref().filter(|s| !s.trim().is_empty()) {
                            let short_err = crate::components::error_card::summarize_error_details(err);
                            format!(
                                "Primary model unavailable ({}) — retrying on backup model {}...",
                                short_err, backup
                            )
                        } else {
                            format!("Primary model unavailable — retrying on backup model {}...", backup)
                        }
                    }
                    "usage" => {
                        if secs > 0 {
                            format!(
                                "Waiting for provider usage to recover ({}/{}), next check in {}s...",
                                attempt, max_attempts, secs
                            )
                        } else {
                            format!("Waiting for provider usage to recover ({}/{})...", attempt, max_attempts)
                        }
                    }
                    "unavailable" => {
                        if secs > 0 {
                            format!(
                                "Waiting for provider to recover ({}/{}), next check in {}s...",
                                attempt, max_attempts, secs
                            )
                        } else {
                            format!("Waiting for provider to recover ({}/{})...", attempt, max_attempts)
                        }
                    }
                    _ => {
                        let base = if *max_attempts > 0 {
                            if secs > 0 {
                                format!("Retrying ({}/{}) in {}s...", attempt, max_attempts, secs)
                            } else {
                                format!("Retrying ({}/{})...", attempt, max_attempts)
                            }
                        } else if *attempt > 0 {
                            if secs > 0 {
                                format!("Retrying (attempt {}) in {}s...", attempt, secs)
                            } else {
                                format!("Retrying (attempt {})...", attempt)
                            }
                        } else {
                            "Retrying...".to_string()
                        };
                        let first_line = error_message
                            .as_deref()
                            .and_then(|e| e.lines().next())
                            .map(str::trim)
                            .unwrap_or("");
                        if first_line.is_empty() {
                            base
                        } else {
                            let brief: String = first_line.chars().take(48).collect();
                            if first_line.chars().count() > 48 {
                                format!("{} ({}...)", base, brief)
                            } else {
                                format!("{} ({})", base, brief)
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentActivityInfo {
    pub phase: ActivityPhase,
    pub started_at: Instant,
    pub phase_started_at: Instant,
    /// Last event (including tool_execution_update heartbeat) received for this phase/agent.
    pub last_event_at: Instant,
    pub tool_count: u32,
    /// True after `turn_end` or when the last active tool finished, awaiting the next turn or run end.
    pub awaiting_next_turn: bool,
}

impl AgentActivityInfo {
    fn new(phase: ActivityPhase, now: Instant) -> Self {
        Self {
            phase,
            started_at: now,
            phase_started_at: now,
            last_event_at: now,
            tool_count: 0,
            awaiting_next_turn: false,
        }
    }

    /// Pure time-based staleness check used on read and sweep.
    /// Only unconfirmed local optimistic `Waking` expires on wall-clock silence; confirmed
    /// daemon phases (Thinking / Writing / ExecutingTool / Compacting / Retrying) stay alive
    /// until the daemon authoritatively reports completion/idle or the connection drops.
    pub fn is_stale_at(&self, now: Instant) -> bool {
        match &self.phase {
            ActivityPhase::Waking => now.duration_since(self.last_event_at) >= Duration::from_secs(WAKING_TIMEOUT_SECS),
            ActivityPhase::Thinking
            | ActivityPhase::Writing
            | ActivityPhase::ExecutingTool { .. }
            | ActivityPhase::Compacting
            | ActivityPhase::Retrying { .. } => false,
        }
    }
}

thread_local! {
    static ACTIVITY_MAP: RefCell<HashMap<usize, AgentActivityInfo>> = RefCell::new(HashMap::new());
    static SEND_TIMES: RefCell<HashMap<usize, Instant>> = RefCell::new(HashMap::new());
    /// Live tool calls by toolCallId -> (toolName, summary), so parallel tools do not clear each other early.
    static ACTIVE_TOOLS: RefCell<HashMap<usize, HashMap<String, (String, String)>>> = RefCell::new(HashMap::new());
}

fn clear_agent_tools(agent_idx: usize) {
    ACTIVE_TOOLS.with(|m| {
        m.borrow_mut().remove(&agent_idx);
    });
}

fn active_tool_count(agent_idx: usize) -> usize {
    ACTIVE_TOOLS.with(|m| m.borrow().get(&agent_idx).map(|t| t.len()).unwrap_or(0))
}

fn remove_agent_entry(agent_idx: usize) {
    ACTIVITY_MAP.with(|m| m.borrow_mut().remove(&agent_idx));
    SEND_TIMES.with(|s| s.borrow_mut().remove(&agent_idx));
    clear_agent_tools(agent_idx);
}

pub fn note_local_send(agent_idx: usize) {
    let now = Instant::now();
    SEND_TIMES.with(|m| m.borrow_mut().insert(agent_idx, now));
    ACTIVE_TOOLS.with(|m| {
        m.borrow_mut().insert(agent_idx, HashMap::new());
    });
    ACTIVITY_MAP.with(|m| {
        m.borrow_mut().insert(agent_idx, AgentActivityInfo::new(ActivityPhase::Waking, now));
    });
}

pub fn clear_activity(agent_idx: usize) {
    remove_agent_entry(agent_idx);
}

/// Clear all live activity phases and local send grace timers (e.g. on daemon disconnect or switch).
pub fn clear_all_activities() {
    ACTIVITY_MAP.with(|m| m.borrow_mut().clear());
    SEND_TIMES.with(|s| s.borrow_mut().clear());
    ACTIVE_TOOLS.with(|m| m.borrow_mut().clear());
}

pub fn clear_activity_by_sid(sessions_len: usize, agent_idx: usize) {
    let _ = sessions_len;
    clear_activity(agent_idx);
}

pub fn activity_for_agent(agent_idx: usize) -> Option<AgentActivityInfo> {
    let now = Instant::now();
    ACTIVITY_MAP.with(|m| {
        let mut map = m.borrow_mut();
        let stale = map.get(&agent_idx).map(|info| info.is_stale_at(now)).unwrap_or(false);
        if stale {
            map.remove(&agent_idx);
            SEND_TIMES.with(|s| s.borrow_mut().remove(&agent_idx));
            clear_agent_tools(agent_idx);
            return None;
        }
        map.get(&agent_idx).cloned()
    })
}

pub fn is_send_grace_active(agent_idx: usize, grace_ms: u128) -> bool {
    SEND_TIMES.with(|m| {
        m.borrow().get(&agent_idx)
            .map(|t| t.elapsed().as_millis() < grace_ms)
            .unwrap_or(false)
    })
}

/// Latest live monotonic timestamp observed for `agent_idx` across both live events and local sends.
pub fn latest_live_activity_instant(agent_idx: usize) -> Option<Instant> {
    let act_t = ACTIVITY_MAP.with(|m| m.borrow().get(&agent_idx).map(|info| info.last_event_at));
    let send_t = SEND_TIMES.with(|s| s.borrow().get(&agent_idx).copied());
    match (act_t, send_t) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Remap per-slot activity entries when `sessions.list` reorders or removes slots in `app.sessions`.
pub fn remap_agent_indices(old_to_new: &[(usize, usize)]) {
    let all_empty = ACTIVITY_MAP.with(|m| m.borrow().is_empty())
        && SEND_TIMES.with(|s| s.borrow().is_empty())
        && ACTIVE_TOOLS.with(|t| t.borrow().is_empty());
    if all_empty {
        return;
    }
    let mapping: HashMap<usize, usize> = old_to_new.iter().copied().collect();
    ACTIVITY_MAP.with(|m| {
        let prev = std::mem::take(&mut *m.borrow_mut());
        let mut next = HashMap::with_capacity(prev.len());
        for (old_i, info) in prev {
            if let Some(&new_i) = mapping.get(&old_i) {
                next.insert(new_i, info);
            }
        }
        *m.borrow_mut() = next;
    });
    SEND_TIMES.with(|s| {
        let prev = std::mem::take(&mut *s.borrow_mut());
        let mut next = HashMap::with_capacity(prev.len());
        for (old_i, ts) in prev {
            if let Some(&new_i) = mapping.get(&old_i) {
                next.insert(new_i, ts);
            }
        }
        *s.borrow_mut() = next;
    });
    ACTIVE_TOOLS.with(|t| {
        let prev = std::mem::take(&mut *t.borrow_mut());
        let mut next = HashMap::with_capacity(prev.len());
        for (old_i, tools) in prev {
            if let Some(&new_i) = mapping.get(&old_i) {
                next.insert(new_i, tools);
            }
        }
        *t.borrow_mut() = next;
    });
}

/// Sweep stale activity strips on the UI tick.
/// `is_running_fn(agent_idx)` returns whether the slot is still reported Running by the daemon/model.
/// Strips whose session is no longer running are removed after a short grace window (send grace or 5s silence);
/// while running, only an unconfirmed local `Waking` strip expires via `WAKING_TIMEOUT_SECS`.
/// Returns the number of removed activity entries.
pub fn sweep_stale_activities(is_running_fn: impl Fn(usize) -> bool) -> usize {
    let now = Instant::now();
    let mut removed = Vec::new();
    ACTIVITY_MAP.with(|m| {
        let mut map = m.borrow_mut();
        map.retain(|&idx, info| {
            let stale_time = info.is_stale_at(now);
            let silent_secs = now.duration_since(info.last_event_at).as_secs();
            let still_running = is_running_fn(idx);
            let running_gone_stale = !still_running
                && !is_send_grace_active(idx, 4_000)
                && silent_secs >= 5;
            let wake_not_running = !still_running
                && matches!(info.phase, ActivityPhase::Waking)
                && !is_send_grace_active(idx, 4_000);
            if stale_time || running_gone_stale || wake_not_running {
                removed.push(idx);
                false
            } else {
                true
            }
        });
    });
    for idx in &removed {
        SEND_TIMES.with(|s| s.borrow_mut().remove(idx));
        clear_agent_tools(*idx);
    }
    removed.len()
}

/// Handle a session event for activity state, assuming the slot is active/running when self-healing.
#[allow(dead_code)]
pub fn on_session_activity_event(agent_idx: usize, ev_type: &str, ev: &serde_json::Value) {
    on_session_activity_event_with_running(agent_idx, ev_type, ev, true);
}

/// Handle a session event for activity state. `ev_type` is the inner event type and `ev` the inner
/// event payload. When `is_running` is true (or for explicit live stream/tool/retry events),
/// missing `ACTIVITY_MAP` entries are self-healed via upsert so a running session never goes blank mid-run.
pub fn on_session_activity_event_with_running(
    agent_idx: usize,
    ev_type: &str,
    ev: &serde_json::Value,
    is_running: bool,
) {
    let now = Instant::now();
    // Self-heal any expired Waking entry before applying the new event.
    let _ = activity_for_agent(agent_idx);
    match ev_type {
        "agent_start" => {
            clear_agent_tools(agent_idx);
            ACTIVITY_MAP.with(|m| {
                m.borrow_mut().insert(agent_idx, AgentActivityInfo::new(ActivityPhase::Thinking, now));
            });
        }
        "agent_end" | "agent_settled" | "run_settled" => {
            if ev.get("willRetry").and_then(|v| v.as_bool()) == Some(true) {
                ACTIVITY_MAP.with(|m| {
                    let mut map = m.borrow_mut();
                    let entry = map
                        .entry(agent_idx)
                        .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now));
                    entry.last_event_at = now;
                    entry.awaiting_next_turn = false;
                });
            } else {
                remove_agent_entry(agent_idx);
            }
        }
        "compaction_start" => {
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map
                    .entry(agent_idx)
                    .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Compacting, now));
                entry.phase = ActivityPhase::Compacting;
                entry.phase_started_at = now;
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
            });
        }
        "compaction_end" => {
            // Compaction finished: drop Compacting immediately. A following turn emits turn_start/agent_start.
            remove_agent_entry(agent_idx);
        }
        "auto_retry_start" => {
            clear_agent_tools(agent_idx);
            let attempt = ev.get("attempt").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            let max_attempts = ev
                .get("maxAttempts")
                .or_else(|| ev.get("max_attempts"))
                .and_then(|v| v.as_u64())
                .unwrap_or(attempt as u64) as u32;
            let delay_ms = ev.get("delayMs").or_else(|| ev.get("delay_ms")).and_then(|v| v.as_u64()).unwrap_or(0);
            let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let backup_model = ev.get("backupModel").or_else(|| ev.get("backup_model")).and_then(|v| v.as_str()).map(str::to_string);
            let error_message = ev
                .get("errorMessage")
                .or_else(|| ev.get("error"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let phase = ActivityPhase::Retrying {
                attempt,
                max_attempts,
                reason,
                backup_model,
                error_message,
                delay_ms,
            };
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map.entry(agent_idx).or_insert_with(|| AgentActivityInfo {
                    phase: phase.clone(),
                    started_at: now,
                    phase_started_at: now,
                    last_event_at: now,
                    tool_count: 0,
                    awaiting_next_turn: false,
                });
                entry.phase = phase;
                entry.phase_started_at = now;
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
            });
        }
        "auto_retry_end" => {
            let success = ev.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
            if !success {
                remove_agent_entry(agent_idx);
            } else {
                ACTIVITY_MAP.with(|m| {
                    if let Some(entry) = m.borrow_mut().get_mut(&agent_idx) {
                        if matches!(entry.phase, ActivityPhase::Retrying { .. }) {
                            entry.phase = ActivityPhase::Thinking;
                            entry.phase_started_at = now;
                            entry.last_event_at = now;
                            entry.awaiting_next_turn = true;
                        }
                    }
                });
            }
        }
        "turn_start" => {
            ACTIVE_TOOLS.with(|m| {
                m.borrow_mut().entry(agent_idx).or_insert_with(HashMap::new).clear();
            });
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map
                    .entry(agent_idx)
                    .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now));
                if !matches!(entry.phase, ActivityPhase::Compacting) {
                    entry.phase = ActivityPhase::Thinking;
                    entry.phase_started_at = now;
                }
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
            });
        }
        "message_start" => {
            let role = ev.get("message").and_then(|m| m.get("role")).and_then(|r| r.as_str()).unwrap_or("");
            if role == "assistant" || role == "user" || role == "custom" {
                ACTIVITY_MAP.with(|m| {
                    let mut map = m.borrow_mut();
                    let entry = map
                        .entry(agent_idx)
                        .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now));
                    if role == "assistant" || matches!(entry.phase, ActivityPhase::Waking) {
                        if !matches!(entry.phase, ActivityPhase::Compacting) {
                            entry.phase = ActivityPhase::Thinking;
                            entry.phase_started_at = now;
                        }
                    }
                    entry.last_event_at = now;
                    entry.awaiting_next_turn = false;
                });
            }
        }
        "message_update" => {
            let ame = ev.get("assistantMessageEvent").unwrap_or(&serde_json::Value::Null);
            let sub = ame.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let is_live_delta = matches!(
                sub,
                "thinking_delta" | "text_delta" | "toolcall_delta" | "toolcall_start"
            );
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = if is_live_delta || is_running {
                    let initial = match sub {
                        "text_delta" => ActivityPhase::Writing,
                        "toolcall_delta" | "toolcall_start" => {
                            ActivityPhase::ExecutingTool { name: "tool".into(), summary: String::new() }
                        }
                        _ => ActivityPhase::Thinking,
                    };
                    map.entry(agent_idx)
                        .or_insert_with(|| AgentActivityInfo::new(initial, now))
                } else {
                    match map.get_mut(&agent_idx) {
                        Some(e) => e,
                        None => return,
                    }
                };
                entry.last_event_at = now;
                let next_phase = match sub {
                    "thinking_delta" => Some(ActivityPhase::Thinking),
                    "text_delta" => Some(ActivityPhase::Writing),
                    "toolcall_delta" | "toolcall_start" => {
                        if matches!(entry.phase, ActivityPhase::ExecutingTool { .. }) {
                            None // keep existing tool name/summary instead of clobbering with "tool"
                        } else {
                            Some(ActivityPhase::ExecutingTool { name: "tool".into(), summary: String::new() })
                        }
                    }
                    _ => None,
                };
                if let Some(np) = next_phase {
                    if entry.phase != np {
                        entry.phase = np;
                        entry.phase_started_at = now;
                    }
                }
                if matches!(sub, "thinking_delta" | "text_delta") {
                    entry.awaiting_next_turn = false;
                }
            });
        }
        "tool_execution_start" => {
            let name = ev.get("toolName").and_then(|v| v.as_str()).unwrap_or("tool").to_string();
            let args = ev.get("args").cloned().unwrap_or(serde_json::Value::Null);
            let summary = summarize_tool_args(&name, &args);
            let tc_id = ev.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            ACTIVE_TOOLS.with(|m| {
                let mut all = m.borrow_mut();
                let tools = all.entry(agent_idx).or_insert_with(HashMap::new);
                tools.insert(if tc_id.is_empty() { format!("anon-{}", tools.len()) } else { tc_id.clone() }, (name.clone(), summary.clone()));
            });
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map
                    .entry(agent_idx)
                    .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now));
                entry.tool_count = entry.tool_count.saturating_add(1);
                entry.phase = ActivityPhase::ExecutingTool { name, summary };
                entry.phase_started_at = now;
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
            });
        }
        "tool_execution_update" => {
            // Heartbeat from a live tool: self-heal if missing and refresh timestamp.
            let name = ev
                .get("toolName")
                .or_else(|| ev.get("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("tool")
                .to_string();
            let args = ev.get("args").cloned().unwrap_or(serde_json::Value::Null);
            let summary = summarize_tool_args(&name, &args);
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map.entry(agent_idx).or_insert_with(|| {
                    AgentActivityInfo::new(
                        ActivityPhase::ExecutingTool { name: name.clone(), summary: summary.clone() },
                        now,
                    )
                });
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
                if matches!(entry.phase, ActivityPhase::Waking) {
                    entry.phase = ActivityPhase::ExecutingTool { name, summary };
                    entry.phase_started_at = now;
                }
            });
        }
        "tool_execution_end" => {
            let tc_id = ev.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("");
            if !tc_id.is_empty() {
                ACTIVE_TOOLS.with(|m| {
                    if let Some(tools) = m.borrow_mut().get_mut(&agent_idx) {
                        tools.remove(tc_id);
                    }
                });
            }
            finish_one_tool_phase(agent_idx, now, is_running);
        }
        "bash_start" => {
            let tc_id = ev.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("__bash__").to_string();
            ACTIVE_TOOLS.with(|m| {
                m.borrow_mut().entry(agent_idx).or_insert_with(HashMap::new)
                    .insert(tc_id, ("bash".to_string(), String::new()));
            });
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = map.entry(agent_idx).or_insert_with(|| {
                    AgentActivityInfo::new(
                        ActivityPhase::ExecutingTool { name: "bash".into(), summary: String::new() },
                        now,
                    )
                });
                entry.phase = ActivityPhase::ExecutingTool { name: "bash".into(), summary: String::new() };
                entry.phase_started_at = now;
                entry.last_event_at = now;
                entry.awaiting_next_turn = false;
            });
        }
        "bash_end" => {
            ACTIVE_TOOLS.with(|m| {
                if let Some(tools) = m.borrow_mut().get_mut(&agent_idx) {
                    tools.remove("__bash__");
                }
            });
            finish_one_tool_phase(agent_idx, now, is_running);
        }
        "message_end" => {
            let msg = ev.get("message").unwrap_or(&serde_json::Value::Null);
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if role == "toolResult" {
                // Tool result message proves the tool finished even if `tool_execution_end` was dropped.
                let tc_id = msg.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("");
                if !tc_id.is_empty() {
                    ACTIVE_TOOLS.with(|m| {
                        if let Some(tools) = m.borrow_mut().get_mut(&agent_idx) {
                            tools.remove(tc_id);
                        }
                    });
                }
                finish_one_tool_phase(agent_idx, now, is_running);
            } else if role == "assistant" {
                ACTIVITY_MAP.with(|m| {
                    if let Some(entry) = m.borrow_mut().get_mut(&agent_idx) {
                        entry.last_event_at = now;
                        // Assistant message finished streaming: leave stale ExecutingTool phase from toolcall_delta
                        // only if real tool_execution_start calls are actually active.
                        if matches!(entry.phase, ActivityPhase::ExecutingTool { .. }) && active_tool_count(agent_idx) == 0 {
                            entry.phase = ActivityPhase::Thinking;
                            entry.phase_started_at = now;
                            entry.awaiting_next_turn = true;
                        }
                    }
                });
            } else {
                ACTIVITY_MAP.with(|m| {
                    if let Some(entry) = m.borrow_mut().get_mut(&agent_idx) {
                        entry.last_event_at = now;
                    }
                });
            }
        }
        "turn_end" => {
            // Keep the strip alive between turns (and self-heal if missing while running),
            // leaving ExecutingTool only when no tracked tools remain active.
            let has_tools = active_tool_count(agent_idx) > 0;
            ACTIVITY_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let entry = if is_running {
                    map.entry(agent_idx)
                        .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now))
                } else {
                    match map.get_mut(&agent_idx) {
                        Some(e) => e,
                        None => return,
                    }
                };
                if !has_tools {
                    if !matches!(entry.phase, ActivityPhase::Compacting | ActivityPhase::Retrying { .. }) {
                        entry.phase = ActivityPhase::Thinking;
                        entry.phase_started_at = now;
                    }
                    entry.awaiting_next_turn = true;
                }
                entry.last_event_at = now;
            });
        }
        "agent_message" | "ipython_sent_agent_message" => {
            // Message delivery proves the cell/session is still alive; refresh heartbeat without killing a live cell.
            ACTIVITY_MAP.with(|m| {
                if let Some(entry) = m.borrow_mut().get_mut(&agent_idx) {
                    entry.last_event_at = now;
                    if matches!(entry.phase, ActivityPhase::Waking) {
                        entry.phase = ActivityPhase::Thinking;
                        entry.phase_started_at = now;
                    }
                }
            });
        }
        _ => {}
    }
}

fn finish_one_tool_phase(agent_idx: usize, now: Instant, is_running: bool) {
    let remaining = ACTIVE_TOOLS.with(|m| {
        m.borrow().get(&agent_idx).and_then(|tools| tools.values().next().cloned())
    });
    ACTIVITY_MAP.with(|m| {
        let mut map = m.borrow_mut();
        let entry = if is_running {
            map.entry(agent_idx)
                .or_insert_with(|| AgentActivityInfo::new(ActivityPhase::Thinking, now))
        } else {
            match map.get_mut(&agent_idx) {
                Some(e) => e,
                None => return,
            }
        };
        entry.last_event_at = now;
        match remaining {
            Some((name, summary)) => {
                entry.phase = ActivityPhase::ExecutingTool { name, summary };
            }
            None => {
                entry.phase = ActivityPhase::Thinking;
                entry.phase_started_at = now;
                entry.awaiting_next_turn = true;
            }
        }
    });
}

fn summarize_tool_args(name: &str, args: &serde_json::Value) -> String {
    let raw = match name {
        "bash" | "shell" => args.get("command").and_then(|v| v.as_str()),
        _ => args.get("code").and_then(|v| v.as_str()),
    }
    .or_else(|| args.get("pattern").and_then(|v| v.as_str()))
    .or_else(|| args.get("path").and_then(|v| v.as_str()))
    .or_else(|| args.get("query").and_then(|v| v.as_str()))
    .unwrap_or("");
    let first_line = raw.lines().next().unwrap_or("").trim();
    let s: String = first_line.chars().take(48).collect();
    if first_line.chars().count() > 48 { format!("{}...", s) } else { s }
}

/// Compact status strip shown right above composer while agent is active.
pub fn render_activity_status_strip(agent_idx: usize, p: &ThemePalette) -> Option<gpui_kit::AnyElement> {
    let info = activity_for_agent(agent_idx)?;
    let accent = if matches!(info.phase, ActivityPhase::Retrying { .. }) {
        p.c(&p.warning)
    } else {
        p.c(&p.accent)
    };
    let text = p.c(&p.text_secondary);
    let muted = p.c(&p.text_muted);
    let err_col = p.c(&p.error);
    let pill_bg = p.c(&p.bg_elevated);
    let pill_border = p.c(&p.border_subtle);
    let pill_hover = p.c(&p.bg_hover);
    let elapsed = info.started_at.elapsed().as_secs_f32();

    let phase_text = info.phase.label_for_elapsed(info.phase_started_at.elapsed());
    let stop_btn = div()
        .id(SharedString::from(format!("activity-stop-btn-{}", agent_idx)))
        .debug_selector(move || format!("activity-stop-btn-{}", agent_idx))
        .flex_shrink_0()
        .px(px(7.))
        .py(px(1.5))
        .rounded_full()
        .bg(pill_bg)
        .border_1()
        .border_color(pill_border)
        .hover(move |s| s.bg(pill_hover).border_color(err_col))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Stop current run (Esc)").build(w, cx))
        .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
            let handle = crate::MAIN_APP.with(|m| m.borrow().clone());
            if let Some(h) = handle {
                let _ = h.update(cx, |this, acx| {
                    this.abort_agent(agent_idx, acx);
                    acx.notify();
                });
            }
            cx.stop_propagation();
        })
        .child(crate::icons::icon("square", 8.5, err_col))
        .child(div().text_size(px(10.)).text_color(text).whitespace_nowrap().child("Esc to stop"));

    Some(
        div()
            .id(SharedString::from(format!("activity-strip-{}", agent_idx)))
            .debug_selector(move || format!("activity-strip-{}", agent_idx))
            .w_full().min_w_0().px_4().py(px(4.))
            .flex().flex_row().items_center().gap_2()
            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(accent).flex_shrink_0())
            .child(
                gpui_kit::base::TestTextExt::test_text(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(accent)
                        .child(phase_text.clone()),
                    phase_text,
                )
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .font_family("Maple Mono NF CN")
                    .text_color(muted)
                    .whitespace_nowrap()
                    .child(format!("{:.1}s", elapsed))
            )
            .child(stop_btn)
            .into_any_element()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_phase_lifecycle_tracks_real_events_and_clears_on_agent_end() {
        let idx = 987654usize;
        clear_activity(idx);
        assert!(activity_for_agent(idx).is_none());
        note_local_send(idx);
        assert_eq!(activity_for_agent(idx).unwrap().phase, ActivityPhase::Waking);
        on_session_activity_event(idx, "agent_start", &serde_json::json!({}));
        assert_eq!(activity_for_agent(idx).unwrap().phase, ActivityPhase::Thinking);
        on_session_activity_event(idx, "message_update", &serde_json::json!({"assistantMessageEvent": {"type": "text_delta", "delta": "Hi"}}));
        assert_eq!(activity_for_agent(idx).unwrap().phase, ActivityPhase::Writing);
        on_session_activity_event(idx, "tool_execution_start", &serde_json::json!({"toolCallId": "t1", "toolName": "python", "args": {"code": "print(1)"}}));
        match &activity_for_agent(idx).unwrap().phase {
            ActivityPhase::ExecutingTool { name, summary } => {
                assert_eq!(name, "python");
                assert!(summary.contains("print(1)"));
            }
            other => panic!("expected ExecutingTool, got {:?}", other),
        }
        // turn_end between tool calls must NOT immediately clear activity; it switches ExecutingTool -> Thinking
        on_session_activity_event(idx, "turn_end", &serde_json::json!({}));
        assert!(activity_for_agent(idx).is_some());
        on_session_activity_event(idx, "agent_end", &serde_json::json!({}));
        assert!(activity_for_agent(idx).is_none());
    }

    #[test]
    fn tool_result_message_end_closes_missed_tool_execution_end() {
        let idx = 987655usize;
        clear_activity(idx);
        on_session_activity_event(idx, "agent_start", &serde_json::json!({}));
        on_session_activity_event(idx, "tool_execution_start", &serde_json::json!({"toolCallId": "tc-miss", "toolName": "ipython", "args": {"code": "1+1"}}));
        assert!(matches!(activity_for_agent(idx).unwrap().phase, ActivityPhase::ExecutingTool { .. }));
        // tool_execution_end lost on the wire: toolResult message_end still closes the phase.
        on_session_activity_event(idx, "message_end", &serde_json::json!({"message": {"role": "toolResult", "toolCallId": "tc-miss", "toolName": "ipython"}}));
        assert!(activity_for_agent(idx).is_some());
        on_session_activity_event(idx, "agent_end", &serde_json::json!({}));
        assert!(activity_for_agent(idx).is_none());
    }

    #[test]
    fn sweep_removes_entries_for_non_running_sessions() {
        let idx = 987656usize;
        clear_activity(idx);
        on_session_activity_event(idx, "agent_start", &serde_json::json!({}));
        assert!(activity_for_agent(idx).is_some());
        // Simulate an entry that has been silent long enough (> 5s) and is no longer reported running.
        ACTIVITY_MAP.with(|m| {
            if let Some(info) = m.borrow_mut().get_mut(&idx) {
                info.last_event_at = Instant::now() - Duration::from_secs(6);
            }
        });
        let removed = sweep_stale_activities(|_| false);
        assert_eq!(removed, 1);
        assert!(activity_for_agent(idx).is_none());
    }

    #[test]
    fn long_silent_tool_and_thinking_never_expire_while_running() {
        let idx = 987657usize;
        clear_activity(idx);
        on_session_activity_event(idx, "agent_start", &serde_json::json!({}));
        on_session_activity_event(
            idx,
            "tool_execution_start",
            &serde_json::json!({"toolCallId": "tc-long", "toolName": "ipython", "args": {"code": "time.sleep(180)"}}),
        );
        // Backdate last_event_at by 180 seconds — silent long-running tool MUST remain active.
        ACTIVITY_MAP.with(|m| {
            if let Some(info) = m.borrow_mut().get_mut(&idx) {
                info.last_event_at = Instant::now() - Duration::from_secs(180);
            }
        });
        assert!(activity_for_agent(idx).is_some(), "silent tool >180s must not self-expire");
        assert_eq!(sweep_stale_activities(|i| i == idx), 0, "running tool strip must survive sweep");

        // Post-tool wait >60s (xhigh thinking TTFT) MUST also remain active while running.
        on_session_activity_event(idx, "tool_execution_end", &serde_json::json!({"toolCallId": "tc-long"}));
        ACTIVITY_MAP.with(|m| {
            if let Some(info) = m.borrow_mut().get_mut(&idx) {
                info.last_event_at = Instant::now() - Duration::from_secs(75);
            }
        });
        assert!(activity_for_agent(idx).is_some(), "post-tool thinking wait >60s must not self-expire");
        assert_eq!(sweep_stale_activities(|i| i == idx), 0);

        // Unconfirmed local Waking DOES expire after WAKING_TIMEOUT_SECS.
        note_local_send(idx);
        ACTIVITY_MAP.with(|m| {
            if let Some(info) = m.borrow_mut().get_mut(&idx) {
                info.last_event_at = Instant::now() - Duration::from_secs(WAKING_TIMEOUT_SECS + 1);
            }
        });
        assert!(activity_for_agent(idx).is_none(), "unconfirmed Waking must expire after WAKING_TIMEOUT_SECS");
    }

    #[test]
    fn self_heals_missing_entries_and_handles_auto_retry_lifecycle() {
        let idx = 987658usize;
        clear_activity(idx);

        // Missing entry self-heals on live delta / tool update / tool end / turn_end.
        on_session_activity_event_with_running(
            idx,
            "tool_execution_update",
            &serde_json::json!({"toolName": "ipython"}),
            true,
        );
        assert!(matches!(
            activity_for_agent(idx).map(|a| a.phase),
            Some(ActivityPhase::ExecutingTool { ref name, .. }) if name == "ipython"
        ));

        clear_activity(idx);
        on_session_activity_event_with_running(
            idx,
            "message_update",
            &serde_json::json!({"assistantMessageEvent": {"type": "text_delta", "delta": "hi"}}),
            true,
        );
        assert_eq!(activity_for_agent(idx).map(|a| a.phase), Some(ActivityPhase::Writing));

        clear_activity(idx);
        on_session_activity_event_with_running(idx, "turn_end", &serde_json::json!({}), true);
        assert_eq!(activity_for_agent(idx).map(|a| a.phase), Some(ActivityPhase::Thinking));

        // auto_retry_start -> Retrying phase; auto_retry_end(success=false) -> cleared.
        on_session_activity_event(
            idx,
            "auto_retry_start",
            &serde_json::json!({"attempt": 2, "maxAttempts": 5, "errorMessage": "429 rate limit"}),
        );
        let retry_info = activity_for_agent(idx).expect("Retrying phase active");
        assert!(matches!(
            retry_info.phase,
            ActivityPhase::Retrying { attempt: 2, max_attempts: 5, .. }
        ));
        assert!(retry_info.phase.label().contains("Retrying (2/5)"));
        assert!(retry_info.phase.label().contains("429 rate limit"));

        on_session_activity_event(idx, "auto_retry_end", &serde_json::json!({"success": true}));
        assert_eq!(activity_for_agent(idx).map(|a| a.phase), Some(ActivityPhase::Thinking));

        on_session_activity_event(
            idx,
            "auto_retry_start",
            &serde_json::json!({"attempt": 3, "maxAttempts": 3, "errorMessage": "503"}),
        );
        on_session_activity_event(idx, "auto_retry_end", &serde_json::json!({"success": false}));
        assert!(activity_for_agent(idx).is_none(), "failed auto_retry_end clears activity");
    }
}
