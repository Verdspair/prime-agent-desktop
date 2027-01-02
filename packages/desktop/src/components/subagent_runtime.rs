//! Subagent runtime hygiene, alias-aware slot resolution, Graph status reconciliation and wake recovery.
//!
//! Why this module exists:
//! A subagent slot can be registered under its persistent `sessionId` (for passive / sleeping summaries that have
//! no `activeSessionId`) while its live daemon stream events arrive keyed by `activeSessionId` (or vice versa).
//! Exact-match lookups in `bridge_state::session_index_by_sid` then fail to find the slot, so `tool_execution_end`,
//! `message_end` and `agent_end` never reach `app.sessions[slot]` or `activity_status`. The slot keeps a running
//! CodeCell, a `Running ipython ... 200s` strip and a blue `Running` dot on the Graph forever.
//!
//! Public entry points (also intended for `bridge_state.rs` to call):
//! - `resolve_slot_index_by_aliases(app, &[sid1, sid2, ...])`: resolves any mix of `activeSessionId`,
//!   `sessionId`, `id` and `sessionPath`/`sessionFile` to the current `app.sessions` index.
//! - `resolve_slot_index_for_event(app, envelope_sid, data)`: resolves a `session.event` notification payload.
//! - `reconcile_graph_statuses(app)` / `reconcile_session_statuses(app)`: corrects stuck `AgentStatus::Running`
//!   slots on Graph nodes when the daemon summary or event silence proves the run ended.
//! - `tick_subagent_runtime(app)`: called from `ui_orchestrator::tick_ui_orchestrator` every UI tick.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::mock::{AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;

use super::activity_status;

const IDLE_SUMMARY_GRACE_SECS: u64 = 4;
const MISSING_SUMMARY_REFRESH_SECS: u64 = 15;
const WAKE_RETRY_SECS: &[u64] = &[2, 6, 11];

/// Normalize a Windows/Unix path for comparison (slashes unified, duplicate internal slashes collapsed, lowercase).
pub fn normalize_session_path_key(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let (prefix, rest) = if let Some(after) = replaced.strip_prefix("//") {
        ("//", after)
    } else {
        ("", replaced.as_str())
    };
    let mut collapsed = String::with_capacity(replaced.len());
    collapsed.push_str(prefix);
    let mut prev_slash = false;
    for ch in rest.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let lower = collapsed.to_lowercase();
    if lower == "/" {
        return lower;
    }
    lower.trim_end_matches('/').to_string()
}

fn looks_like_path(s: &str) -> bool {
    s.contains('\\') || s.contains('/') || s.ends_with(".jsonl")
}

/// Two session identifiers match either exactly or as the same filesystem path.
pub fn session_keys_equal(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if looks_like_path(a) || looks_like_path(b) {
        return normalize_session_path_key(a) == normalize_session_path_key(b);
    }
    false
}

fn push_nonempty(out: &mut Vec<String>, value: Option<&str>) {
    if let Some(s) = value.map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|existing| existing == s) {
            out.push(s.to_string());
        }
    }
}

fn item_alias_values(item: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["activeSessionId", "sessionId", "id", "sessionFile", "sessionPath", "rlmChildId"] {
        push_nonempty(&mut out, item.get(key).and_then(Value::as_str));
    }
    out
}

fn vec_any_matches(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| session_keys_equal(x, y)))
}

fn slot_known_ids(app: &PrimeAgentApp, idx: usize) -> Vec<String> {
    let mut out = Vec::new();
    for (k, &i) in &app.session_id_to_index {
        if i == idx {
            push_nonempty(&mut out, Some(k.as_str()));
        }
    }
    if let Some(sid) = app.session_id_for_agent(idx) {
        push_nonempty(&mut out, Some(sid.as_str()));
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Some(sid) = ctrl.session_id_for(idx) {
            push_nonempty(&mut out, Some(sid.as_str()));
        }
    }
    // Match session list cache items referencing this slot and add their other alias ids.
    let seed_copy = out.clone();
    expand_aliases_once(app, &seed_copy, &mut out);
    out
}

fn expand_aliases_once(app: &PrimeAgentApp, seeds: &[String], known: &mut Vec<String>) {
    // Bridge-level persistent id <-> activeSessionId alias map (scan both directions).
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(aliases) = ctrl.session_alias_ids.lock() {
            for (left, right) in aliases.iter() {
                if known.iter().any(|k| session_keys_equal(k, left)) {
                    push_nonempty(known, Some(right.as_str()));
                }
                if known.iter().any(|k| session_keys_equal(k, right)) {
                    push_nonempty(known, Some(left.as_str()));
                }
            }
        }
        // Cached sessions.list items: expand any item that shares at least one id/path with `known`.
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (cache_key, item) in cache.iter() {
                let mut item_ids = item_alias_values(item);
                push_nonempty(&mut item_ids, Some(cache_key.as_str()));
                if vec_any_matches(&item_ids, known) {
                    for id in item_ids {
                        push_nonempty(known, Some(id.as_str()));
                    }
                }
            }
        }
    }
    // Expand via session_id_to_index slots that share a key with `known`.
    let mut matched_indices: Vec<usize> = Vec::new();
    for (map_key, &idx) in &app.session_id_to_index {
        if idx < app.sessions.len()
            && (seeds.iter().any(|s| session_keys_equal(s, map_key))
                || known.iter().any(|k| session_keys_equal(k, map_key)))
        {
            if !matched_indices.contains(&idx) {
                matched_indices.push(idx);
            }
        }
    }
    for idx in matched_indices {
        for (k, &i) in &app.session_id_to_index {
            if i == idx {
                push_nonempty(known, Some(k.as_str()));
            }
        }
        if let Some(sid) = app.session_id_for_agent(idx) {
            push_nonempty(known, Some(sid.as_str()));
        }
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Some(sid) = ctrl.session_id_for(idx) {
                push_nonempty(known, Some(sid.as_str()));
            }
        }
    }
}

/// Expand a seed session id (activeSessionId, sessionId, sessionPath, etc.) to all equivalent identifiers.
pub fn session_aliases_for_key(app: &PrimeAgentApp, key: &str) -> Vec<String> {
    session_aliases_for_keys(app, &[key])
}

/// Expand a list of candidate session ids/paths to their closure of known aliases.
pub fn session_aliases_for_keys(app: &PrimeAgentApp, keys: &[&str]) -> Vec<String> {
    let mut known = Vec::new();
    for k in keys {
        push_nonempty(&mut known, Some(k));
    }
    for _ in 0..5 {
        let before = known.len();
        let snapshot = known.clone();
        expand_aliases_once(app, &snapshot, &mut known);
        if known.len() == before {
            break;
        }
    }
    known
}

fn index_directly_mapped(app: &PrimeAgentApp, known: &[String]) -> Option<usize> {
    for (map_key, &idx) in &app.session_id_to_index {
        if idx >= app.sessions.len() {
            continue;
        }
        if known.iter().any(|k| session_keys_equal(k, map_key)) {
            return Some(idx);
        }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.session_ids.lock() {
            for (&idx, val) in map.iter() {
                if idx < app.sessions.len() && known.iter().any(|k| session_keys_equal(k, val)) {
                    return Some(idx);
                }
            }
        }
    }
    None
}

/// Resolve a slot index in `app.sessions` from any combination of `activeSessionId`, `sessionId`,
/// `sessionFile`/`sessionPath`, bridge slot mappings or cached summary ids.
pub fn resolve_slot_index_by_aliases(app: &PrimeAgentApp, candidates: &[&str]) -> Option<usize> {
    let direct: Vec<String> = candidates
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if direct.is_empty() {
        return None;
    }
    if let Some(idx) = index_directly_mapped(app, &direct) {
        return Some(idx);
    }
    let known = session_aliases_for_keys(app, candidates);
    if known.is_empty() {
        return None;
    }
    if let Some(idx) = index_directly_mapped(app, &known) {
        return Some(idx);
    }
    for idx in 0..app.sessions.len() {
        let slot_ids = slot_known_ids(app, idx);
        if vec_any_matches(&slot_ids, &known) {
            return Some(idx);
        }
    }
    None
}

/// Collect all session-identifying fields carried on a `session.event` bridge notification.
pub fn event_session_candidates(envelope_sid: Option<&str>, data: &Value) -> Vec<String> {
    let mut out = Vec::new();
    push_nonempty(&mut out, envelope_sid);
    for key in ["activeSessionId", "sessionId", "sessionFile", "sessionPath"] {
        push_nonempty(&mut out, data.get(key).and_then(Value::as_str));
    }
    push_nonempty(&mut out, data.get("meta").and_then(|m| m.get("activeSessionId")).and_then(Value::as_str));
    if let Some(inner) = data.get("event").filter(|e| e.is_object()) {
        for key in ["activeSessionId", "sessionId", "sessionFile", "sessionPath"] {
            push_nonempty(&mut out, inner.get(key).and_then(Value::as_str));
        }
        push_nonempty(&mut out, inner.get("meta").and_then(|m| m.get("activeSessionId")).and_then(Value::as_str));
    }
    out
}

/// Resolve the target slot for a `session.event` notification without ever guessing `focus_agent_idx`.
pub fn resolve_slot_index_for_event(app: &PrimeAgentApp, envelope_sid: Option<&str>, data: &Value) -> Option<usize> {
    let candidates = event_session_candidates(envelope_sid, data);
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    resolve_slot_index_by_aliases(app, &refs)
}

/// Find the cached `sessions.list` summary item belonging to slot `idx`.
fn cached_summary_for_slot(app: &PrimeAgentApp, slot_ids: &[String]) -> Option<Value> {
    let ctrl = app.bridge.as_ref()?;
    let cache = ctrl.session_list_cache.lock().ok()?;
    for (cache_key, item) in cache.iter() {
        let mut item_ids = item_alias_values(item);
        push_nonempty(&mut item_ids, Some(cache_key.as_str()));
        if vec_any_matches(&item_ids, slot_ids) {
            return Some(item.clone());
        }
    }
    None
}

/// Returns `Some(true)` if cached daemon summary says active (`isStreaming`, `isRunningTools`,
/// `isCompacting`, `isBashRunning`, `isSessionActive`, `isRetrying`, `retryAttempt > 0`, or
/// `activity` in `["working", "busy"]`), `Some(false)` if it explicitly reports inactive,
/// or `None` when no cached summary exists for this slot.
pub fn daemon_summary_streaming_state(app: &PrimeAgentApp, idx: usize) -> Option<bool> {
    let slot_ids = slot_known_ids(app, idx);
    let item = cached_summary_for_slot(app, &slot_ids)?;
    crate::mock::summary_is_active(&item)
}

fn latest_live_event_for_slot(app: &PrimeAgentApp, idx: usize, slot_ids: &[String]) -> Option<Instant> {
    let mut latest = activity_status::latest_live_activity_instant(idx);
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.last_live_event_by_sid.lock() {
            for (k, &ts) in map.iter() {
                if slot_ids.iter().any(|sid| session_keys_equal(k, sid)) {
                    latest = Some(match latest {
                        Some(prev) => prev.max(ts),
                        None => ts,
                    });
                }
            }
        }
    }
    latest
}

/// Returns `true` iff a cached daemon summary explicitly confirms this slot is inactive
/// (`summary_is_active == Some(false)`) AND was fetched strictly after the latest live event /
/// local send for this slot (plus `IDLE_SUMMARY_GRACE_SECS` grace when live activity was recorded).
pub(crate) fn daemon_summary_authoritatively_inactive(
    app: &PrimeAgentApp,
    idx: usize,
    slot_ids: &[String],
) -> bool {
    let Some(item) = cached_summary_for_slot(app, slot_ids) else {
        return false;
    };
    if crate::mock::summary_is_active(&item) != Some(false) {
        return false;
    }
    if activity_status::is_send_grace_active(idx, IDLE_SUMMARY_GRACE_SECS as u128 * 1000) {
        return false;
    }
    let latest_live = latest_live_event_for_slot(app, idx, slot_ids);
    if let Some(live_t) = latest_live {
        let fetched_at = app
            .bridge
            .as_ref()
            .and_then(|c| c.last_sessions_list_fetched_at.lock().ok().and_then(|g| *g));
        match fetched_at {
            Some(fetch_t) => fetch_t >= live_t + Duration::from_secs(IDLE_SUMMARY_GRACE_SECS),
            None => false,
        }
    } else {
        true
    }
}

#[derive(Clone, Debug)]
struct SlotRuntimeTracker {
    identity_ids: Vec<String>,
    fingerprint: u64,
    last_progress_at: Instant,
}

thread_local! {
    static SLOT_TRACKERS: RefCell<HashMap<usize, SlotRuntimeTracker>> = RefCell::new(HashMap::new());
    static WAKE_RETRY_STATE: RefCell<HashMap<String, (usize, Instant)>> = RefCell::new(HashMap::new());
    static OPTIMISTIC_RETRY_AT: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

fn slot_progress_fingerprint(s: &AgentSessionData) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    matches!(s.status, AgentStatus::Running).hash(&mut hasher);
    s.blocks.len().hash(&mut hasher);
    for b in s.blocks.iter().rev().take(4) {
        match b {
            Block::CodeCell { code, status, stdout, stderr, result, .. } => {
                1u8.hash(&mut hasher);
                code.len().hash(&mut hasher);
                status.hash(&mut hasher);
                stdout.len().hash(&mut hasher);
                stderr.len().hash(&mut hasher);
                result.len().hash(&mut hasher);
            }
            Block::Thinking { text } => {
                2u8.hash(&mut hasher);
                text.len().hash(&mut hasher);
            }
            Block::AssistantText { text } => {
                3u8.hash(&mut hasher);
                text.len().hash(&mut hasher);
            }
            _ => {}
        }
    }
    hasher.finish()
}

/// Correct stuck `AgentStatus::Running` on `app.sessions` strictly from authoritative daemon state.
///
/// Never flips `Running -> Idle` based on local wall-clock silence when a summary is missing or
/// stale; a silent multi-minute tool call or extended thinking pause is normal execution.
/// Transitions to `Idle` ONLY when a `sessions.list` summary fetched AFTER the slot's latest
/// live event / local send explicitly reports `summary_is_active == Some(false)`.
pub fn reconcile_graph_statuses(app: &mut PrimeAgentApp) -> bool {
    let now = Instant::now();
    let n = app.sessions.len();
    let slot_ids_all: Vec<Vec<String>> = (0..n).map(|i| slot_known_ids(app, i)).collect();
    let mut prev_trackers: HashMap<usize, SlotRuntimeTracker> = SLOT_TRACKERS.with(|m| std::mem::take(&mut *m.borrow_mut()));
    let mut new_trackers: HashMap<usize, SlotRuntimeTracker> = HashMap::new();

    // Match previous trackers to current slot indices by alias identity so slot reorder does not reset clocks.
    let old_entries: Vec<(usize, SlotRuntimeTracker)> = prev_trackers.drain().collect();
    let mut matched_old_for_idx: HashMap<usize, SlotRuntimeTracker> = HashMap::new();
    for (old_idx, tr) in old_entries {
        let found = if old_idx < n && !matched_old_for_idx.contains_key(&old_idx)
            && vec_any_matches(&tr.identity_ids, &slot_ids_all[old_idx])
        {
            Some(old_idx)
        } else {
            (0..n).find(|&i| {
                !matched_old_for_idx.contains_key(&i)
                    && vec_any_matches(&tr.identity_ids, &slot_ids_all[i])
            })
        };
        if let Some(target) = found {
            matched_old_for_idx.insert(target, tr);
        }
    }

    let mut changed = false;
    let mut needs_summary_refresh = false;
    for i in 0..n {
        let fp = slot_progress_fingerprint(&app.sessions[i]);
        let prev = matched_old_for_idx.get(&i);
        let last_progress_at = match prev {
            Some(p) if p.fingerprint == fp => p.last_progress_at,
            _ => now,
        };
        new_trackers.insert(i, SlotRuntimeTracker {
            identity_ids: slot_ids_all[i].clone(),
            fingerprint: fp,
            last_progress_at,
        });

        if app.sessions[i].status != AgentStatus::Running {
            continue;
        }
        let silent_secs = now.duration_since(last_progress_at).as_secs();
        let summary_state = cached_summary_for_slot(app, &slot_ids_all[i])
            .and_then(|item| crate::mock::summary_is_active(&item));

        match summary_state {
            Some(false)
                if silent_secs >= IDLE_SUMMARY_GRACE_SECS
                    && daemon_summary_authoritatively_inactive(app, i, &slot_ids_all[i]) =>
            {
                app.sessions[i].status = AgentStatus::Idle;
                activity_status::clear_activity(i);
                changed = true;
            }
            None if silent_secs >= MISSING_SUMMARY_REFRESH_SECS => {
                // Never guess Idle from silence; request a lightweight throttled refresh instead.
                needs_summary_refresh = true;
            }
            _ => {}
        }
    }
    SLOT_TRACKERS.with(|m| *m.borrow_mut() = new_trackers);
    if needs_summary_refresh {
        crate::bridge_state::request_sessions_refresh(app, false);
    }
    changed
}

/// Alias name for callers that think of it as session status correction.
pub fn reconcile_session_statuses(app: &mut PrimeAgentApp) -> bool {
    reconcile_graph_statuses(app)
}

/// Mark any leftover `status == "running"` CodeCell blocks as finished when the session is Idle.
/// Bridge-level reconciliation for `CodeCell`s stuck because `tool_execution_end` never landed on this slot.
pub fn sweep_running_cells_for_slot(session: &mut AgentSessionData) -> usize {
    let mut count = 0;
    for b in session.blocks.iter_mut() {
        if let Block::CodeCell { status, duration, .. } = b {
            if status == "running" {
                *status = "ok".into();
                if duration.is_empty() || duration == "..." {
                    *duration = "--".into();
                }
                count += 1;
            }
        }
    }
    count
}

pub fn reconcile_stale_running_cells(app: &mut PrimeAgentApp) -> usize {
    let mut total = 0;
    for i in 0..app.sessions.len() {
        if matches!(app.sessions[i].status, AgentStatus::Running) {
            continue;
        }
        if activity_status::activity_for_agent(i).is_some() {
            continue;
        }
        let slot_ids = slot_known_ids(app, i);
        if cached_summary_for_slot(app, &slot_ids).is_some() {
            if !daemon_summary_authoritatively_inactive(app, i, &slot_ids) {
                continue;
            }
        } else if latest_live_event_for_slot(app, i, &slot_ids).is_some() {
            continue;
        }
        total += sweep_running_cells_for_slot(&mut app.sessions[i]);
    }
    total
}

fn send_nonblocking_open_for(app: &PrimeAgentApp, sid: Option<&str>, session_path: Option<&str>) {
    let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
    let mut params = serde_json::json!({ "setPrimary": false });
    if let Some(sp) = session_path.filter(|s| !s.trim().is_empty()) {
        params["sessionPath"] = serde_json::Value::String(sp.trim().to_string());
    }
    if let Some(s) = sid.filter(|s| !s.trim().is_empty()) {
        params["activeSessionId"] = serde_json::Value::String(s.trim().to_string());
        params["sessionId"] = serde_json::Value::String(s.trim().to_string());
    }
    // Fire-and-forget (`op_tag: None`): bridge_state ignores untracked non-variable responses,
    // so it will not hijack `app.active_session_id` or `pending_focus_sid`.
    ctrl.send_rpc("session.open", params);
}

fn request_history_and_stats_for(app: &PrimeAgentApp, sid: &str) {
    if sid.trim().is_empty() {
        return;
    }
    let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
    ctrl.send_rpc_tracked(
        "session.history",
        serde_json::json!({ "sessionId": sid }),
        Some(format!("history:{}", sid)),
    );
    crate::bridge_state::request_stats_for_sid(app, sid);
}

/// Recover stuck `session_loading` and optimistic saved-session wake states:
/// - Re-maps `session_loading.agent_idx` to the current slot index for its `target_sid`/`session_path` (slot indices
///   change when `sessions.list` refreshes; without this the loading view attaches to the wrong slot or never clears).
/// - Clears `session_loading` once the target's blocks are present.
/// - Retries history fetch and non-destructive `session.open` (`setPrimary: false`) a few times during wake.
pub fn reconcile_session_wake(app: &mut PrimeAgentApp) -> bool {
    let mut changed = false;

    if let Some(ld) = app.session_loading.as_ref() {
        let target_sid = ld.target_sid.clone();
        let session_path = ld.session_path.clone();
        let label = ld.target_label.clone();
        let mut refs: Vec<&str> = Vec::new();
        if let Some(s) = target_sid.as_deref() { refs.push(s); }
        if let Some(p) = session_path.as_deref() { refs.push(p); }
        let resolved_idx = resolve_slot_index_by_aliases(app, &refs);

        if let Some(idx) = resolved_idx {
            let mut should_clear = false;
            if let Some(l) = app.session_loading.as_mut() {
                if l.agent_idx != idx {
                    l.agent_idx = idx;
                    changed = true;
                }
            }
            let has_blocks = app.sessions.get(idx).map(|s| !s.blocks.is_empty()).unwrap_or(false);
            let history_loaded_for = app.history_loaded_sids.iter().any(|h| {
                target_sid.as_deref().map(|t| session_keys_equal(h, t)).unwrap_or(false)
                    || session_path.as_deref().map(|p| session_keys_equal(h, p)).unwrap_or(false)
            });
            let current_target_sid = app.session_id_for_agent(idx);
            if app.session_loading.as_ref().map(|l| l.error.is_some()).unwrap_or(false) {
                // Keep error banner until blocks arrive; once blocks exist and error is set, clear stale error state
                // so user is not trapped on a timed-out error screen after data actually arrived.
                if has_blocks {
                    should_clear = true;
                }
            } else if has_blocks && history_loaded_for {
                should_clear = true;
            }
            if should_clear {
                app.session_loading = None;
                changed = true;
            } else if app.session_loading.as_ref().map(|l| l.error.is_none()).unwrap_or(false) {
                // Schedule gentle non-destructive retries at 2s / 6s / 11s.
                let key = format!("wake:{}", target_sid.as_deref().or(session_path.as_deref()).unwrap_or(&label));
                let (attempt, last_at) = WAKE_RETRY_STATE.with(|m| {
                    m.borrow().get(&key).copied().unwrap_or((0, ld_started_instant(app)))
                });
                let elapsed = ld_started_elapsed(app);
                let next_threshold = WAKE_RETRY_SECS.get(attempt).copied();
                if let Some(threshold) = next_threshold {
                    if elapsed >= threshold && last_at.elapsed().as_millis() >= 1500 {
                        let sid_to_use = current_target_sid.as_deref().or(target_sid.as_deref());
                        if let Some(sid) = sid_to_use {
                            request_history_and_stats_for(app, sid);
                        }
                        send_nonblocking_open_for(app, sid_to_use, session_path.as_deref());
                        WAKE_RETRY_STATE.with(|m| {
                            m.borrow_mut().insert(key, (attempt + 1, Instant::now()));
                        });
                        changed = true;
                    }
                }
            }
        }
    } else {
        // Clear completed wake retry bookkeeping for finished loads.
        WAKE_RETRY_STATE.with(|m| {
            if m.borrow().len() > 32 {
                m.borrow_mut().retain(|_, (_, at)| at.elapsed() < Duration::from_secs(120));
            }
        });
    }

    // Optimistic saved-session open notice: clear if the target session already has rendered blocks, or retry fetch.
    if let Some(notice) = crate::components::sidebar::optimistic_saved_open_notice() {
        if notice.error.is_none() {
            if let Some(idx) = resolve_slot_index_by_aliases(app, &[notice.path.as_str()]) {
                let loaded = app.sessions.get(idx).map(|s| !s.blocks.is_empty()).unwrap_or(false);
                let sid = app.session_id_for_agent(idx);
                if loaded {
                    crate::components::sidebar::clear_optimistic_saved_open_notice();
                    changed = true;
                } else {
                    let due = OPTIMISTIC_RETRY_AT.with(|c| {
                        c.borrow().map(|t: Instant| t.elapsed() >= Duration::from_secs(5)).unwrap_or(true)
                    });
                    if due && notice.started_at.elapsed() >= Duration::from_secs(3) {
                        if let Some(sid_ref) = sid.as_deref() {
                            request_history_and_stats_for(app, sid_ref);
                        }
                        send_nonblocking_open_for(app, sid.as_deref(), Some(notice.path.as_str()));
                        OPTIMISTIC_RETRY_AT.with(|c| *c.borrow_mut() = Some(Instant::now()));
                        changed = true;
                    }
                }
            }
        }
    }

    changed
}

fn ld_started_instant(_app: &PrimeAgentApp) -> Instant {
    Instant::now()
}

fn ld_started_elapsed(app: &PrimeAgentApp) -> u64 {
    app.session_loading.as_ref().map(|l| l.started_at.elapsed().as_secs()).unwrap_or(0)
}

/// Called on every UI tick from `ui_orchestrator::tick_ui_orchestrator`.
/// Returns `true` when app/session state changed and a repaint is warranted.
pub fn tick_subagent_runtime(app: &mut PrimeAgentApp) -> bool {
    let statuses = app.sessions.iter().map(|s| s.status.clone()).collect::<Vec<_>>();
    let _removed_strips = activity_status::sweep_stale_activities(|idx| {
        statuses.get(idx).map(|s| matches!(s, AgentStatus::Running)).unwrap_or(false)
    });
    let mut changed = false;
    if reconcile_graph_statuses(app) {
        changed = true;
    }
    if reconcile_stale_running_cells(app) > 0 {
        changed = true;
    }
    if reconcile_session_wake(app) {
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_keys_equal_handles_path_separators_and_exact_ids() {
        assert!(session_keys_equal("sess-123", "sess-123"));
        assert!(!session_keys_equal("sess-123", "sess-456"));
        assert!(session_keys_equal(
            r"C:\Users\nkanf\.prime\sessions\sub-1.jsonl",
            "c:/users/nkanf/.prime/sessions/sub-1.jsonl",
        ));
    }

    #[test]
    fn event_session_candidates_collects_envelope_and_inner_ids() {
        let data = json!({
            "activeSessionId": "act-child",
            "type": "session_event",
            "event": { "type": "agent_end", "sessionId": "sess-child" }
        });
        let c = event_session_candidates(Some("act-child"), &data);
        assert!(c.iter().any(|s| s == "act-child"));
        assert!(c.iter().any(|s| s == "sess-child"));
    }

    #[test]
    fn normalize_session_path_key_collapses_duplicate_slashes_and_preserves_unc() {
        assert_eq!(
            normalize_session_path_key(r"C:\Users\\nkanf///.prime\sessions\sub-1.jsonl/"),
            "c:/users/nkanf/.prime/sessions/sub-1.jsonl"
        );
        assert_eq!(
            normalize_session_path_key(r"\\SERVER\Share\\dir//file.jsonl"),
            "//server/share/dir/file.jsonl"
        );
        assert_eq!(normalize_session_path_key("/"), "/");
    }

    #[gpui_kit::test]
    fn silent_running_session_and_cell_survive_long_silence_until_authoritative_idle(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
        ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);
        let (entity, _vcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, _cx| {
            let sid = "act-silent-long";
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![AgentSessionData::new_pending("silent-long", "C:/work")];
            app.sessions[0].status = AgentStatus::Running;
            app.sessions[0].blocks.push(Block::CodeCell {
                code: "import time; time.sleep(120)".into(),
                status: "running".into(),
                duration: "...".into(),
                result: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                persistent_vars: vec![],
                internal_tools: vec![],
            });
            app.session_id_to_index.insert(sid.into(), 0);
            app.active_session_id = Some(sid.into());
            ctrl_c.session_ids.lock().unwrap().insert(0, sid.into());

            let live_t = Instant::now() - Duration::from_secs(120);
            ctrl_c.last_live_event_by_sid.lock().unwrap().insert(sid.into(), live_t);
            activity_status::clear_all_activities();

            // Prime tracker, then age `last_progress_at` well past legacy 45s NO_SUMMARY_SILENCE_SECS.
            let _ = reconcile_graph_statuses(app);
            SLOT_TRACKERS.with(|m| {
                if let Some(tr) = m.borrow_mut().get_mut(&0) {
                    tr.last_progress_at = Instant::now() - Duration::from_secs(120);
                }
            });

            // 1. Missing summary + 120s silence must NEVER flip Running -> Idle or finalize the running cell.
            assert!(!reconcile_graph_statuses(app));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);
            assert_eq!(reconcile_stale_running_cells(app), 0);
            assert!(matches!(&app.sessions[0].blocks[0], Block::CodeCell { status, .. } if status == "running"));

            // 2. Summary reporting `isStreaming: false` + `isRunningTools: true` (or `activity: "working"`) stays Running.
            ctrl_c.session_list_cache.lock().unwrap().insert(
                sid.into(),
                json!({ "activeSessionId": sid, "isStreaming": false, "isRunningTools": true }),
            );
            *ctrl_c.last_sessions_list_fetched_at.lock().unwrap() = Some(Instant::now());
            assert!(!reconcile_graph_statuses(app));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);

            // 3. Stale inactive summary fetched BEFORE `live_t` must NOT flip Running -> Idle.
            ctrl_c.session_list_cache.lock().unwrap().insert(
                sid.into(),
                json!({
                    "activeSessionId": sid,
                    "isStreaming": false,
                    "isRunningTools": false,
                    "isSessionActive": false
                }),
            );
            *ctrl_c.last_sessions_list_fetched_at.lock().unwrap() = Some(live_t - Duration::from_secs(2));
            assert!(!reconcile_graph_statuses(app));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);

            // 4. Authoritative inactive summary fetched AFTER `live_t + grace` settles Running -> Idle and sweeps stuck cell.
            *ctrl_c.last_sessions_list_fetched_at.lock().unwrap() = Some(Instant::now());
            assert!(reconcile_graph_statuses(app));
            assert_eq!(app.sessions[0].status, AgentStatus::Idle);
            assert_eq!(reconcile_stale_running_cells(app), 1);
            assert!(matches!(&app.sessions[0].blocks[0], Block::CodeCell { status, .. } if status == "ok"));
        });
    }
}
