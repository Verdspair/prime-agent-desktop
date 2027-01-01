//! Visual pending-prompt queue panel with Queue <-> Steer lane switching.
//!
//! Uses daemon native commands via gui-host raw passthrough:
//! - `daemon.get_queue` -> `{ steering: [...], followUp: [...] }`
//! - `daemon.mutate_queued_message` with `mutation: { type: "replace", text, lane }` to move
//!   a prompt between `followUp` (Queue) and `steering` (Steer), `delete` to remove, and
//!   `move` to reorder within its lane.
//! Live `session_action_update` events from the daemon update the local cache without polling.

use std::cell::RefCell;
use std::collections::HashMap;

use gpui_kit::{
    prelude::*,
    div, px, AnyElement, Context, FontWeight, MouseButton, SharedString,
};
use serde_json::{json, Value};

use crate::theme::ThemePalette;

#[derive(Clone, Debug, PartialEq)]
pub struct QueuedPromptItem {
    pub lane: &'static str, // "steering" or "followUp"
    pub index: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct SessionQueueState {
    pub items: Vec<QueuedPromptItem>,
    pub loaded_at_ms: u64,
    pub loading: bool,
    pub last_error: Option<String>,
    pub collapsed: bool,
}

const QUEUE_LIST_IN_FLIGHT_STALE_SECS: u64 = 15;
const QUEUE_RECONCILE_COOLDOWN_MS: u64 = 1500;

thread_local! {
    static QUEUE_STORE: RefCell<HashMap<String, SessionQueueState>> = RefCell::new(HashMap::new());
    static SLOT_SID: RefCell<HashMap<usize, String>> = RefCell::new(HashMap::new());
    static SID_TO_SLOT: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
    /// Local pending snapshot captured right after submit so queue items appear immediately
    /// even before the daemon's next snapshot round-trip (reconciled by daemon updates).
    static LOCAL_ECHO: RefCell<HashMap<String, Vec<(String, String)>>> = RefCell::new(HashMap::new());
    /// In-flight guard for `daemon.get_queue` requests keyed by session id (prevents duplicate pileup).
    static QUEUE_LIST_IN_FLIGHT: RefCell<HashMap<String, std::time::Instant>> = RefCell::new(HashMap::new());
    /// Cooldown timestamps for passive queue reconciliation fetches keyed by session id.
    static QUEUE_RECONCILE_LAST_AT: RefCell<HashMap<String, std::time::Instant>> = RefCell::new(HashMap::new());
}

fn try_acquire_queue_list_in_flight(sid: &str) -> bool {
    let now = std::time::Instant::now();
    QUEUE_LIST_IN_FLIGHT.with(|m| {
        let mut map = m.borrow_mut();
        if let Some(started) = map.get(sid) {
            if now.duration_since(*started) < std::time::Duration::from_secs(QUEUE_LIST_IN_FLIGHT_STALE_SECS) {
                return false;
            }
        }
        map.insert(sid.to_string(), now);
        true
    })
}

fn release_queue_list_in_flight(sid: &str) {
    QUEUE_LIST_IN_FLIGHT.with(|m| {
        m.borrow_mut().remove(sid);
    });
}

/// Clear all in-flight queue list guards and reconcile cooldowns (e.g. on bridge disconnect).
pub(crate) fn clear_in_flight_queue_requests() {
    QUEUE_LIST_IN_FLIGHT.with(|m| {
        m.borrow_mut().clear();
    });
    QUEUE_RECONCILE_LAST_AT.with(|m| {
        m.borrow_mut().clear();
    });
    QUEUE_STORE.with(|m| {
        for st in m.borrow_mut().values_mut() {
            st.loading = false;
        }
    });
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn note_slot_session_id(slot_idx: usize, sid: &str) {
    if sid.trim().is_empty() { return; }
    let prev_sid = SLOT_SID.with(|m| m.borrow_mut().insert(slot_idx, sid.to_string()));
    SID_TO_SLOT.with(|m| {
        let mut map = m.borrow_mut();
        if let Some(old) = prev_sid.filter(|old| old != sid) {
            if map.get(&old).copied() == Some(slot_idx) {
                map.remove(&old);
            }
        }
        map.insert(sid.to_string(), slot_idx);
    });
}

pub fn sid_for_slot(slot_idx: usize) -> Option<String> {
    SLOT_SID.with(|m| m.borrow().get(&slot_idx).cloned())
}

/// Rebuild `SLOT_SID` and `SID_TO_SLOT` from the authoritative slot -> canonical activeSessionId map
/// so session list reorders never leave a slot pointing at a different or stale session id.
pub(crate) fn sync_slot_session_ids(slot_to_sid: &std::collections::HashMap<usize, String>) {
    SLOT_SID.with(|m| {
        let mut map = m.borrow_mut();
        map.clear();
        for (&slot, sid) in slot_to_sid {
            if !sid.trim().is_empty() {
                map.insert(slot, sid.clone());
            }
        }
    });
    SID_TO_SLOT.with(|m| {
        let mut map = m.borrow_mut();
        map.clear();
        let mut entries: Vec<(usize, &str)> = slot_to_sid
            .iter()
            .filter_map(|(&slot, sid)| {
                if sid.trim().is_empty() { None } else { Some((slot, sid.as_str())) }
            })
            .collect();
        entries.sort_by_key(|(slot, _)| *slot);
        for (slot, sid) in entries {
            map.entry(sid.to_string()).or_insert(slot);
        }
    });
}

/// Return true if either authoritative `QUEUE_STORE` or optimistic `LOCAL_ECHO` currently holds
/// pending queued/steering items for `sid`.
pub(crate) fn has_pending_items_for_sid(sid: &str) -> bool {
    if sid.trim().is_empty() {
        return false;
    }
    let in_store = QUEUE_STORE.with(|m| {
        m.borrow()
            .get(sid)
            .map(|st| !st.items.is_empty())
            .unwrap_or(false)
    });
    if in_store {
        return true;
    }
    LOCAL_ECHO.with(|m| {
        m.borrow()
            .get(sid)
            .map(|list| !list.is_empty())
            .unwrap_or(false)
    })
}

/// Register a just-submitted prompt in local echo if delivery mode is queue or steer while busy.
/// Real daemon snapshots reconcile this list immediately on arrival.
pub(crate) fn note_local_submission(slot_idx: usize, sid_hint: Option<&str>, text: &str, mode: &str) {
    if text.trim().is_empty() { return; }
    if let Some(sid) = sid_hint.filter(|s| !s.trim().is_empty()) {
        note_slot_session_id(slot_idx, sid);
    }
    let key = sid_hint.filter(|s| !s.trim().is_empty()).map(|s| s.to_string()).or_else(|| sid_for_slot(slot_idx));
    if let Some(k) = key {
        let lane = if mode == "followUp" || mode == "follow_up" { "followUp" } else { "steering" };
        LOCAL_ECHO.with(|m| {
            let mut map = m.borrow_mut();
            let list = map.entry(k).or_default();
            // Avoid duplicating identical immediate submission
            if !list.iter().any(|(l, t)| l == lane && t == text) {
                list.push((lane.to_string(), text.to_string()));
            }
        });
    }
}

fn string_vec_from_value(v: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = v else { return Vec::new(); };
    arr.iter().filter_map(|item| {
        if let Some(s) = item.as_str() {
            Some(s.to_string())
        } else if let Some(obj) = item.as_object() {
            obj.get("text").or_else(|| obj.get("preview")).or_else(|| obj.get("message"))
                .and_then(|x| x.as_str()).map(str::to_string)
        } else { None }
    }).collect()
}

fn apply_snapshot_lists(key: &str, steering: Vec<String>, follow_up: Vec<String>) {
    let mut items = Vec::with_capacity(steering.len() + follow_up.len());
    for (idx, text) in steering.into_iter().enumerate() {
        items.push(QueuedPromptItem { lane: "steering", index: idx, text });
    }
    for (idx, text) in follow_up.into_iter().enumerate() {
        items.push(QueuedPromptItem { lane: "followUp", index: idx, text });
    }
    // Any authoritative snapshot from daemon supersedes optimistic local echo.
    LOCAL_ECHO.with(|m| { m.borrow_mut().remove(key); });
    QUEUE_STORE.with(|m| {
        let mut store = m.borrow_mut();
        let entry = store.entry(key.to_string()).or_default();
        entry.items = items;
        entry.loaded_at_ms = now_ms();
        entry.loading = false;
        entry.last_error = None;
    });
}

/// Handle `session_action_update` from `session.event` with optional pre-resolved canonical
/// `activeSessionId` and `slot_idx`. Returns true if handled (caller should cx.notify()).
pub(crate) fn on_session_action_event_resolved(
    canonical_sid: Option<&str>,
    slot_idx: Option<usize>,
    data: &Value,
    inner: &Value,
) -> bool {
    let t = inner.get("type").and_then(Value::as_str).unwrap_or("");
    if t != "session_action_update" {
        return false;
    }
    let Some(actions) = inner
        .get("actions")
        .or_else(|| data.get("actions"))
        .or_else(|| data.get("event").and_then(|e| e.get("actions")))
    else {
        return false;
    };
    let steering = string_vec_from_value(actions.get("steering"));
    let follow_up = string_vec_from_value(actions.get("followUps").or_else(|| actions.get("followUp")));

    let non_empty = |opt: Option<&str>| -> Option<String> {
        opt.filter(|s| !s.trim().is_empty()).map(str::to_string)
    };

    let resolved_sid = non_empty(canonical_sid)
        .or_else(|| non_empty(data.get("activeSessionId").and_then(Value::as_str)))
        .or_else(|| non_empty(data.get("sessionId").and_then(Value::as_str)))
        .or_else(|| non_empty(inner.get("activeSessionId").and_then(Value::as_str)))
        .or_else(|| {
            non_empty(
                data.get("event")
                    .and_then(|e| e.get("activeSessionId"))
                    .and_then(Value::as_str),
            )
        })
        .or_else(|| slot_idx.and_then(sid_for_slot).filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            // Fallback: if only one session key exists, apply there (rare)
            QUEUE_STORE.with(|m| {
                let store = m.borrow();
                if store.len() == 1 {
                    store.keys().next().cloned()
                } else {
                    None
                }
            })
        })
        .or_else(|| {
            let store_empty = QUEUE_STORE.with(|m| m.borrow().is_empty());
            if store_empty {
                LOCAL_ECHO.with(|m| {
                    let echo = m.borrow();
                    if echo.len() == 1 {
                        echo.keys().next().cloned()
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        });

    if let Some(s) = resolved_sid {
        // Clear any shadowed alias key (e.g. persistent UUID) that previously occupied this slot
        // or was carried alongside the canonical activeSessionId on this event envelope.
        let mut stale_aliases: Vec<String> = Vec::new();
        if let Some(slot) = slot_idx {
            if let Some(prev) = sid_for_slot(slot) {
                if prev != s {
                    stale_aliases.push(prev);
                }
            }
            note_slot_session_id(slot, &s);
        } else {
            // Keep SID_TO_SLOT linkage warm (copy slot out of RefCell borrow before re-borrowing)
            let known_slot: Option<usize> = SID_TO_SLOT.with(|m| m.borrow().get(&s).copied());
            if let Some(slot) = known_slot {
                note_slot_session_id(slot, &s);
            }
        }
        for alias_opt in [
            data.get("sessionId").and_then(Value::as_str),
            inner.get("sessionId").and_then(Value::as_str),
        ] {
            if let Some(alias) = alias_opt.filter(|a| !a.trim().is_empty() && *a != s.as_str()) {
                if !stale_aliases.iter().any(|x| x.as_str() == alias) {
                    stale_aliases.push(alias.to_string());
                }
            }
        }
        for alias in &stale_aliases {
            LOCAL_ECHO.with(|m| {
                m.borrow_mut().remove(alias);
            });
            QUEUE_STORE.with(|m| {
                m.borrow_mut().remove(alias);
            });
        }
        apply_snapshot_lists(&s, steering, follow_up);
    }
    true
}

/// Handle `session_action_update` from `session.event`. Returns true if handled (caller should cx.notify()).
#[allow(dead_code)]
pub(crate) fn on_session_action_event(data: &Value, inner: &Value) -> bool {
    on_session_action_event_resolved(None, None, data, inner)
}

/// Queue RPC response handler for tracked `op_tag` values `queue.list:<sid>` and `queue.mutate:<sid>`.
/// Returns `Some((key, should_refetch))` where `should_refetch == true` instructs the caller to pull
/// a fresh `daemon.get_queue` snapshot (true after `queue.mutate`, always false after `queue.list`).
pub(crate) fn on_queue_rpc_response(tag: &str, ok: bool, result: &Value, error: Option<String>) -> Option<(String, bool)> {
    if let Some(key) = tag.strip_prefix("queue.list:") {
        release_queue_list_in_flight(key);
        if ok {
            // daemon get_queue may wrap in data or return directly
            let obj = result.get("data").filter(|d| d.is_object()).unwrap_or(result);
            let steering = string_vec_from_value(obj.get("steering"));
            let follow_up = string_vec_from_value(obj.get("followUp").or_else(|| obj.get("followUps")));
            apply_snapshot_lists(key, steering, follow_up);
        } else {
            let msg = error.unwrap_or_else(|| "Failed to load queue".to_string());
            QUEUE_STORE.with(|m| {
                if let Some(st) = m.borrow_mut().get_mut(key) {
                    st.loading = false;
                    st.last_error = Some(msg);
                }
            });
        }
        // Never re-fetch immediately after a list response (prevents infinite RPC loop).
        return Some((key.to_string(), false));
    }
    if let Some(key) = tag.strip_prefix("queue.mutate:") {
        let status = result.get("status").or_else(|| result.get("data").and_then(|d| d.get("status"))).and_then(Value::as_str).unwrap_or("");
        if ok && status == "rejected" {
            QUEUE_STORE.with(|m| {
                if let Some(st) = m.borrow_mut().get_mut(key) {
                    st.last_error = Some("Item already consumed or changed; queue refreshed.".to_string());
                }
            });
        } else if !ok {
            let msg = error.unwrap_or_else(|| "Queue update failed".to_string());
            QUEUE_STORE.with(|m| {
                if let Some(st) = m.borrow_mut().get_mut(key) {
                    st.last_error = Some(msg);
                }
            });
        }
        // Always re-pull authoritative queue once after mutation.
        return Some((key.to_string(), true));
    }
    None
}

fn queue_items_for_sid(sid: &str) -> (Vec<QueuedPromptItem>, Option<String>) {
    if sid.trim().is_empty() {
        return (Vec::new(), None);
    }
    let st_opt = QUEUE_STORE.with(|m| m.borrow().get(sid).cloned());
    if let Some(st) = st_opt {
        if !st.items.is_empty() || st.loaded_at_ms > 0 || st.last_error.is_some() {
            let mut out = st.items.clone();
            // Merge optimistic local echo if daemon list doesn't yet contain it
            LOCAL_ECHO.with(|m| {
                if let Some(echo) = m.borrow().get(sid) {
                    for (lane_str, txt) in echo {
                        let lane: &'static str = if lane_str == "followUp" { "followUp" } else { "steering" };
                        if !out.iter().any(|it| it.lane == lane && it.text == *txt) {
                            out.push(QueuedPromptItem { lane, index: usize::MAX, text: txt.clone() });
                        }
                    }
                }
            });
            return (out, st.last_error);
        }
    }
    // Local echo fallback even if store not initialized yet
    let mut out = Vec::new();
    LOCAL_ECHO.with(|m| {
        if let Some(echo) = m.borrow().get(sid) {
            for (lane_str, txt) in echo {
                let lane: &'static str = if lane_str == "followUp" { "followUp" } else { "steering" };
                out.push(QueuedPromptItem { lane, index: usize::MAX, text: txt.clone() });
            }
        }
    });
    if !out.is_empty() {
        return (out, None);
    }
    (Vec::new(), None)
}

#[allow(dead_code)]
pub(crate) fn queue_items_for_slot(slot_idx: usize) -> (Vec<QueuedPromptItem>, Option<String>) {
    if let Some(sid) = sid_for_slot(slot_idx) {
        return queue_items_for_sid(&sid);
    }
    (Vec::new(), None)
}

/// Trigger a non-debounced daemon `get_queue` fetch for a specific session id,
/// guarded by a per-session in-flight lease so duplicate requests do not pile up.
pub(crate) fn request_queue_list(app: &crate::state::PrimeAgentApp, sid: &str) {
    if sid.trim().is_empty() {
        return;
    }
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    if !try_acquire_queue_list_in_flight(sid) {
        return;
    }
    QUEUE_STORE.with(|m| {
        if let Some(st) = m.borrow_mut().get_mut(sid) { st.loading = true; }
    });
    let sent = ctrl.send_rpc_tracked(
        "daemon.get_queue",
        json!({ "sessionId": sid, "activeSessionId": sid }),
        Some(format!("queue.list:{}", sid)),
    );
    if sent.is_none() {
        release_queue_list_in_flight(sid);
        QUEUE_STORE.with(|m| {
            if let Some(st) = m.borrow_mut().get_mut(sid) { st.loading = false; }
        });
    }
}

/// Trigger a cooldown-throttled (1500ms per sid) daemon `get_queue` reconcile fetch,
/// delegating to `request_queue_list` (which is also guarded by the per-sid in-flight lease).
pub(crate) fn request_queue_list_reconcile(app: &crate::state::PrimeAgentApp, sid: &str) {
    if sid.trim().is_empty() || app.bridge.is_none() {
        return;
    }
    let now = std::time::Instant::now();
    let allowed = QUEUE_RECONCILE_LAST_AT.with(|m| {
        let mut map = m.borrow_mut();
        if let Some(last) = map.get(sid) {
            if now.duration_since(*last) < std::time::Duration::from_millis(QUEUE_RECONCILE_COOLDOWN_MS) {
                return false;
            }
        }
        map.insert(sid.to_string(), now);
        true
    });
    if allowed {
        request_queue_list(app, sid);
    }
}

pub(crate) fn build_mutation_params(sid: &str, item: &QueuedPromptItem, mutation: Value) -> Value {
    json!({
        "sessionId": sid,
        "activeSessionId": sid,
        "lane": item.lane,
        "index": item.index,
        "expectedText": item.text,
        "mutation": mutation,
    })
}

#[allow(dead_code)]
pub(crate) fn build_lane_switch_mutation(item: &QueuedPromptItem, target_lane: &str) -> Value {
    let lane = if target_lane == "followUp" || target_lane == "queue" { "followUp" } else { "steering" };
    json!({
        "type": "replace",
        "text": item.text,
        "lane": lane,
    })
}

/// Send a lane mutation (switch Queue <-> Steer, delete, or reorder).
pub(crate) fn send_queue_mutation(
    app: &crate::state::PrimeAgentApp,
    sid: &str,
    item: &QueuedPromptItem,
    mutation: Value,
) -> bool {
    if item.index == usize::MAX {
        // Optimistic echo item hasn't materialized on daemon yet; apply delete or lane-flip locally and refresh.
        let is_delete = mutation.get("type").and_then(Value::as_str) == Some("delete");
        let new_lane = mutation.get("lane").and_then(Value::as_str).unwrap_or(item.lane);
        LOCAL_ECHO.with(|m| {
            let mut map = m.borrow_mut();
            if let Some(list) = map.get_mut(sid) {
                if is_delete {
                    list.retain(|(l, t)| !(t == &item.text && l == item.lane));
                } else {
                    for (l, t) in list.iter_mut() {
                        if t == &item.text && l == item.lane {
                            *l = new_lane.to_string();
                        }
                    }
                }
            }
        });
        request_queue_list(app, sid);
        return true;
    }
    let Some(ctrl) = app.bridge.as_ref() else { return false; };
    ctrl.send_rpc_tracked(
        "daemon.mutate_queued_message",
        build_mutation_params(sid, item, mutation),
        Some(format!("queue.mutate:{}", sid)),
    ).is_some()
}

/// Build a text preview without panic on UTF-8 boundaries (strip newlines into single-space separators for 1-line chip).
fn one_line_preview(text: &str, max_chars: usize) -> String {
    let mut flat = String::with_capacity(text.len().min(max_chars.saturating_mul(2)));
    let mut count = 0usize;
    let mut last_space = false;
    let mut truncated = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if last_space {
                continue;
            }
            if count >= max_chars {
                truncated = true;
                break;
            }
            flat.push(' ');
            count += 1;
            last_space = true;
        } else {
            if count >= max_chars {
                truncated = true;
                break;
            }
            flat.push(ch);
            count += 1;
            last_space = false;
        }
    }
    if truncated {
        flat.push_str("...");
    }
    flat
}

/// Render the pending Queue / Steer panel above the composer input card.
/// Returns `None` when the session has no pending queued/steering prompts (zero layout footprint).
#[allow(dead_code)]
pub(crate) fn render_queue_panel(
    slot_idx: usize,
    agent_fallback_sid: Option<String>,
    p: &ThemePalette,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> Option<AnyElement> {
    render_queue_panel_for_leaf("default", slot_idx, agent_fallback_sid, p, cx)
}

pub(crate) fn render_queue_panel_for_leaf(
    leaf_id: &str,
    slot_idx: usize,
    agent_fallback_sid: Option<String>,
    p: &ThemePalette,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> Option<AnyElement> {
    let hint_sid = agent_fallback_sid.filter(|s| !s.trim().is_empty());
    if let Some(ref s) = hint_sid {
        let existing = sid_for_slot(slot_idx);
        let should_update = match existing.as_deref() {
            None => true,
            Some(cur) if cur == s.as_str() => false,
            Some(cur) => s.starts_with("act-") || !cur.starts_with("act-"),
        };
        if should_update {
            note_slot_session_id(slot_idx, s);
        }
    }
    let slot_sid = sid_for_slot(slot_idx);
    let (sid, items, err) = if let Some(ref h) = hint_sid {
        let (h_items, h_err) = queue_items_for_sid(h);
        let h_known = !h_items.is_empty()
            || h_err.is_some()
            || QUEUE_STORE.with(|m| m.borrow().contains_key(h));
        if h_known || slot_sid.as_deref() == Some(h.as_str()) || slot_sid.is_none() {
            (Some(h.clone()), h_items, h_err)
        } else if let Some(ref s) = slot_sid {
            let (s_items, s_err) = queue_items_for_sid(s);
            (Some(s.clone()), s_items, s_err)
        } else {
            (Some(h.clone()), h_items, h_err)
        }
    } else if let Some(ref s) = slot_sid {
        let (s_items, s_err) = queue_items_for_sid(s);
        (Some(s.clone()), s_items, s_err)
    } else {
        (None, Vec::new(), None)
    };
    if items.is_empty() {
        // Nothing pending: also no stale error display when nothing is queued
        return None;
    }

    let steer_count = items.iter().filter(|i| i.lane == "steering").count();
    let queue_count = items.len() - steer_count;
    let is_collapsed = sid.as_ref().and_then(|s| QUEUE_STORE.with(|m| m.borrow().get(s).map(|st| st.collapsed))).unwrap_or(false);

    let accent = p.c(&p.accent);
    let accent_soft = p.c(&p.accent_soft);
    let panel_bg = p.c(&p.bg_base);
    let header_bg = p.c(&p.bg_card);
    let elevated_bg = p.c(&p.bg_elevated);
    let hover_bg = p.c(&p.bg_hover);
    let border_col = p.c(&p.border_subtle);
    let text_muted = p.c(&p.text_muted);
    let text_sec = p.c(&p.text_secondary);
    let text_pri = p.c(&p.text_primary);

    // Header row: Queue / Steer summary pills + collapse toggle + refresh
    let collapse_sid = sid.clone();
    let refresh_sid = sid.clone();

    let mut header = div()
        .id(SharedString::from(format!("queue-panel-header-{}", slot_idx)))
        .w_full()
        .h(px(30.))
        .px_2p5()
        .bg(header_bg)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            if let Some(ref s) = collapse_sid {
                QUEUE_STORE.with(|m| {
                    if let Some(st) = m.borrow_mut().get_mut(s) { st.collapsed = !st.collapsed; }
                });
                cx.notify();
            }
            cx.stop_propagation();
        }))
        .child(crate::icons::icon("layers", 12.0, text_sec))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_pri)
                .child("Pending prompts"),
        );

    if queue_count > 0 {
        header = header.child(
            div()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(elevated_bg)
                .border_1()
                .border_color(border_col)
                .text_size(px(10.5))
                .text_color(text_sec)
                .child(format!("Queue {}", queue_count)),
        );
    }
    if steer_count > 0 {
        header = header.child(
            div()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(accent_soft)
                .border_1()
                .border_color(accent.alpha(0.35))
                .text_size(px(10.5))
                .text_color(accent)
                .child(format!("Steer {}", steer_count)),
        );
    }

    header = header
        .child(div().flex_1())
        .child(
            div()
                .id(SharedString::from(format!("queue-panel-refresh-{}", slot_idx)))
                .debug_selector(|| "queue-panel-refresh".to_string())
                .w(px(22.))
                .h(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Refresh pending queue").build(w, cx))
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    if let Some(ref s) = refresh_sid {
                        request_queue_list(this, s);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(crate::icons::icon("refresh", 11.0, text_muted)),
        )
        .child(crate::icons::icon(
            if is_collapsed { "chevron-right" } else { "chevron-down" },
            12.0,
            text_muted,
        ));

    let mut panel = div()
        .w_full()
        .flex()
        .flex_col()
        .bg(panel_bg)
        .border_1()
        .border_color(border_col)
        .rounded(px(6.))
        .mb_1p5()
        .overflow_hidden()
        .child(header);

    if !is_collapsed {
        let scroll_handle = queue_panel_scroll_handle_for_leaf(leaf_id, slot_idx);
        let mut list_col = div()
            .id(SharedString::from(format!("queue-panel-list-{}-{}", leaf_id, slot_idx)))
            .w_full()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(border_col)
            .max_h(px(210.))
            .track_scroll(&scroll_handle)
            .overflow_y_scroll();

        for (row_pos, item) in items.iter().enumerate() {
            let is_steer = item.lane == "steering";
            let item_clone = item.clone();
            let sid_for_act = sid.clone();
            let full_tip = item.text.clone();
            let sid_for_pill = sid.clone();

            // Action button: switch lane (Queue -> To Steer / Steer -> To Queue)
            let switch_label = if is_steer { "To Queue" } else { "To Steer" };
            let switch_target_lane = if is_steer { "followUp" } else { "steering" };
            let switch_tip = if is_steer {
                "Convert to Queue: deliver after current turn finishes"
            } else {
                "Convert to Steer: interrupt/steer the current turn now"
            };
            let item_for_switch = item_clone.clone();
            let switch_btn = div()
                .id(SharedString::from(format!("queue-item-switch-{}-{}", slot_idx, row_pos)))
                .debug_selector(move || format!("queue-item-switch-{}", row_pos))
                .px_1p5()
                .h(px(22.))
                .flex_shrink_0()
                .rounded(px(4.))
                .border_1()
                .border_color(border_col)
                .bg(elevated_bg)
                .hover(move |s| s.bg(hover_bg))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .text_color(if is_steer { text_sec } else { accent })
                .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(switch_tip).build(w, cx))
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    if let Some(ref s) = sid_for_act {
                        send_queue_mutation(this, s, &item_for_switch, json!({
                            "type": "replace",
                            "text": item_for_switch.text,
                            "lane": switch_target_lane,
                        }));
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(switch_label);

            // Delete button
            let sid_for_del = sid.clone();
            let item_for_del = item.clone();
            let del_btn = div()
                .id(SharedString::from(format!("queue-item-del-{}-{}", slot_idx, row_pos)))
                .debug_selector(move || format!("queue-item-del-{}", row_pos))
                .w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .rounded(px(4.))
                .hover(move |s| s.bg(hover_bg))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Remove from pending queue").build(w, cx))
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    if let Some(ref s) = sid_for_del {
                        send_queue_mutation(this, s, &item_for_del, json!({ "type": "delete" }));
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(crate::icons::icon("x", 11.0, text_muted));

            let row = div()
                .w_full()
                .px_2p5()
                .py(px(4.))
                .flex()
                .items_center()
                .gap_2()
                .when(row_pos > 0, |d| d.border_t_1().border_color(border_col))
                .child(
                    // Lane pill (clickable directly to switch lane too!)
                    div()
                        .id(SharedString::from(format!("queue-item-lane-pill-{}-{}", slot_idx, row_pos)))
                        .px_1p5()
                        .h(px(20.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .bg(if is_steer { accent_soft } else { elevated_bg })
                        .border_1()
                        .border_color(if is_steer { accent.alpha(0.35) } else { border_col })
                        .hover(move |s| s.bg(hover_bg))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(10.5))
                        .text_color(if is_steer { accent } else { text_sec })
                        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new("Click lane badge to switch between Queue and Steer").build(w, cx))
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            if let Some(ref s) = sid_for_pill {
                                send_queue_mutation(this, s, &item_clone, json!({
                                    "type": "replace",
                                    "text": item_clone.text,
                                    "lane": switch_target_lane,
                                }));
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(crate::icons::icon(if is_steer { "zap" } else { "clock" }, 10.0, if is_steer { accent } else { text_sec }))
                        .child(if is_steer { "Steer" } else { "Queue" }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("queue-item-preview-{}-{}", slot_idx, row_pos)))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(text_pri)
                        .tooltip(move |w, cx| {
                            let t = if full_tip.chars().count() > 500 { one_line_preview(&full_tip, 480) } else { full_tip.clone() };
                            gpui_kit::component::tooltip::Tooltip::new(t).build(w, cx)
                        })
                        .child(one_line_preview(&item.text, 140)),
                )
                .child(switch_btn)
                .child(del_btn);

            list_col = list_col.child(row);
        }

        if let Some(e) = err {
            list_col = list_col.child(
                div()
                    .px_2p5()
                    .py_1()
                    .text_size(px(10.5))
                    .text_color(p.c(&p.error))
                    .child(e),
            );
        }
        let list_wrap = div()
            .relative()
            .w_full()
            .child(list_col)
            .child(
                gpui_kit::component::scroll::Scrollbar::vertical(&scroll_handle)
                    .mode(gpui_kit::component::scroll::ScrollbarMode::Hover),
            );
        panel = panel.child(list_wrap);
    }

    Some(panel.into_any_element())
}

thread_local! {
    static QUEUE_SCROLL_HANDLES: std::cell::RefCell<std::collections::HashMap<String, gpui_kit::ScrollHandle>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

#[allow(dead_code)]
pub(crate) fn queue_panel_scroll_handle(slot_idx: usize) -> gpui_kit::ScrollHandle {
    queue_panel_scroll_handle_for_leaf("default", slot_idx)
}

pub(crate) fn queue_panel_scroll_handle_for_leaf(leaf_id: &str, slot_idx: usize) -> gpui_kit::ScrollHandle {
    let key = format!("{}:{}", leaf_id, slot_idx);
    QUEUE_SCROLL_HANDLES.with(|m| {
        m.borrow_mut().entry(key).or_insert_with(gpui_kit::ScrollHandle::new).clone()
    })
}


thread_local! {
    static PENDING_SUBMIT_FETCH: std::cell::RefCell<Option<(usize, String, std::time::Instant)>> = const { std::cell::RefCell::new(None) };
}

/// After a prompt submit, schedule a queue.list refresh in ~900ms (daemon commits prompt asynchronously).
pub(crate) fn schedule_queue_refresh_after_submit(slot_idx: usize, sid: String) {
    PENDING_SUBMIT_FETCH.with(|c| {
        *c.borrow_mut() = Some((slot_idx, sid, std::time::Instant::now() + std::time::Duration::from_millis(900)));
    });
}

/// Called from render (throttled internally by timestamp + per-sid initial flag). Never borrows App.
pub(crate) fn pump_deferred_queue_refresh(app: &crate::state::PrimeAgentApp, visible_slot: usize) {
    // 1. Deferred post-submit fetch
    let due = PENDING_SUBMIT_FETCH.with(|c| {
        let mut m = c.borrow_mut();
        if let Some((_, _, at)) = m.as_ref() {
            if std::time::Instant::now() >= *at {
                return m.take();
            }
        }
        None
    });
    if let Some((_, sid, _)) = due {
        request_queue_list(app, &sid);
    }

    // 2. First time seeing a slot's session: fetch its pending queue once so panel shows existing backlog
    if app.bridge.is_some() {
        if let Some(sid) = sid_for_slot(visible_slot) {
            let needs_initial = QUEUE_STORE.with(|m| {
                !m.borrow().contains_key(&sid)
            });
            if needs_initial {
                QUEUE_STORE.with(|m| {
                    m.borrow_mut().insert(sid.clone(), SessionQueueState { loading: true, ..Default::default() });
                });
                request_queue_list(app, &sid);
            }
        }
    }
}


static LAST_QUEUE_PUMP_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn pump_deferred_queue_refresh_throttled(app: &crate::state::PrimeAgentApp) {
    let now = now_ms();
    let last = LAST_QUEUE_PUMP_AT.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 200 {
        return;
    }
    LAST_QUEUE_PUMP_AT.store(now, std::sync::atomic::Ordering::Relaxed);
    let focus_idx = app.focus_agent_idx.min(app.sessions.len().saturating_sub(1));
    pump_deferred_queue_refresh(app, focus_idx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_parsing_and_lane_separation() {
        let sid = "test-sid-queue-panel-1";
        apply_snapshot_lists(sid, vec!["steer A".into()], vec!["queue 1".into(), "queue 2".into()]);
        note_slot_session_id(777, sid);
        let (items, err) = queue_items_for_slot(777);
        assert!(err.is_none());
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].lane, "steering");
        assert_eq!(items[0].index, 0);
        assert_eq!(items[1].lane, "followUp");
        assert_eq!(items[1].index, 0);
        assert_eq!(items[2].index, 1);
    }

    #[test]
    fn session_action_update_event_updates_queue_without_rpc() {
        let sid = "test-sid-queue-panel-2";
        note_slot_session_id(778, sid);
        let data = json!({
            "activeSessionId": sid,
            "type": "session_event",
            "event": {
                "type": "session_action_update",
                "actions": {
                    "queuedCount": 2,
                    "steering": ["do it now"],
                    "followUps": ["later 1", "later 2"]
                }
            }
        });
        // Note: bridge_state passes raw_inner (unwrapped inner event) as `inner`
        let inner = json!({
            "type": "session_action_update",
            "actions": {
                "queuedCount": 2,
                "steering": ["do it now"],
                "followUps": ["later 1", "later 2"]
            }
        });
        assert!(on_session_action_event(&data, &inner));
        let (items, _) = queue_items_for_slot(778);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].text, "do it now");
        assert_eq!(items[2].text, "later 2");

        // Unrelated event is ignored
        assert!(!on_session_action_event(&data, &json!({ "type": "text_delta" })));
    }

    #[test]
    fn rejected_mutation_triggers_refetch_signal() {
        let sid = "test-sid-queue-panel-3";
        let res = json!({ "status": "rejected" });
        let signal = on_queue_rpc_response(&format!("queue.mutate:{}", sid), true, &res, None);
        assert_eq!(signal, Some((sid.to_string(), true)));
        let (items, err) = queue_items_for_slot(779);
        let _ = items;
        let _ = err;
    }

    #[test]
    fn queue_rpc_response_refetch_flag_matches_list_vs_mutate_contract() {
        let sid = "test-sid-queue-refetch-contract";
        // queue.list success MUST NOT trigger refetch (prevents infinite daemon.get_queue loop)
        let list_ok = on_queue_rpc_response(
            &format!("queue.list:{}", sid),
            true,
            &json!({ "steering": ["s1"], "followUp": ["f1"] }),
            None,
        );
        assert_eq!(list_ok, Some((sid.to_string(), false)));

        // queue.list error MUST NOT trigger refetch either
        let list_err = on_queue_rpc_response(
            &format!("queue.list:{}", sid),
            false,
            &json!({}),
            Some("timeout".into()),
        );
        assert_eq!(list_err, Some((sid.to_string(), false)));

        // queue.mutate success MUST trigger one authoritative refetch
        let mut_ok = on_queue_rpc_response(
            &format!("queue.mutate:{}", sid),
            true,
            &json!({ "status": "ok" }),
            None,
        );
        assert_eq!(mut_ok, Some((sid.to_string(), true)));

        // queue.mutate error MUST also trigger refetch to reconcile authoritative state
        let mut_err = on_queue_rpc_response(
            &format!("queue.mutate:{}", sid),
            false,
            &json!({}),
            Some("failed".into()),
        );
        assert_eq!(mut_err, Some((sid.to_string(), true)));
    }

    #[test]
    fn queue_list_in_flight_guard_deduplicates_until_response() {
        let sid = "test-sid-queue-inflight-guard";
        release_queue_list_in_flight(sid);
        assert!(try_acquire_queue_list_in_flight(sid), "first request acquires in-flight slot");
        assert!(!try_acquire_queue_list_in_flight(sid), "duplicate request for same sid is blocked");
        let sig = on_queue_rpc_response(&format!("queue.list:{}", sid), true, &json!({}), None);
        assert_eq!(sig, Some((sid.to_string(), false)));
        assert!(try_acquire_queue_list_in_flight(sid), "slot released after list response");
        clear_in_flight_queue_requests();
        assert!(try_acquire_queue_list_in_flight(sid), "clear_in_flight_queue_requests releases slot");
        release_queue_list_in_flight(sid);
    }

    #[test]
    fn preview_strips_newlines_and_is_utf8_safe() {
        let s = one_line_preview("第一行\n第二行   第三行", 5);
        assert!(!s.contains('\n'));
        assert!(s.ends_with("..."));
    }

    #[test]
    fn lane_switch_and_delete_rpc_payload_contract() {
        let q_item = QueuedPromptItem { lane: "followUp", index: 2, text: "after turn".to_string() };
        let p1 = build_mutation_params("sid-123", &q_item, build_lane_switch_mutation(&q_item, "steering"));
        assert_eq!(p1["lane"], "followUp");
        assert_eq!(p1["index"], 2);
        assert_eq!(p1["expectedText"], "after turn");
        assert_eq!(p1["mutation"]["type"], "replace");
        assert_eq!(p1["mutation"]["lane"], "steering");
        assert_eq!(p1["mutation"]["text"], "after turn");

        let s_item = QueuedPromptItem { lane: "steering", index: 0, text: "now please".to_string() };
        let p2 = build_mutation_params("sid-123", &s_item, build_lane_switch_mutation(&s_item, "queue"));
        assert_eq!(p2["lane"], "steering");
        assert_eq!(p2["mutation"]["lane"], "followUp");

        let p3 = build_mutation_params("sid-123", &s_item, json!({ "type": "delete" }));
        assert_eq!(p3["mutation"]["type"], "delete");
        assert_eq!(p3["sessionId"], "sid-123");
        assert_eq!(p3["activeSessionId"], "sid-123");
    }


    #[gpui_kit::test]
    fn queue_panel_renders_and_clicks_switch_and_refresh_without_panic(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx_win) = cx.add_window_view(|w, cx| crate::state::PrimeAgentApp::new(w, cx));
        let palette = cx_win.update(|_, cx| app_ent.read(cx).theme().clone());

        let slot = 4242;
        note_slot_session_id(slot, "sid-qp-render-test");
        apply_snapshot_lists("sid-qp-render-test", vec!["steer now".into()], vec!["queue later".into()]);

        struct Host {
            app_ent: gpui_kit::Entity<crate::state::PrimeAgentApp>,
            slot: usize,
            palette: crate::theme::ThemePalette,
        }
        impl gpui_kit::Render for Host {
            fn render(&mut self, _w: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                let el = self.app_ent.update(cx, |_app, app_cx| {
                    super::render_queue_panel(self.slot, Some("sid-qp-render-test".into()), &self.palette, app_cx)
                });
                div().w(px(640.)).h(px(320.)).flex().flex_col().children(el)
            }
        }
        let (_h, wcx) = cx.add_window_view(|_w, _cx| Host { app_ent: app_ent.clone(), slot, palette: palette.clone() });
        for _ in 0..3 { wcx.update(|w, cx| crate::test_redraw(w, cx)); wcx.run_until_parked(); }

        // Panel header refresh & both item switch buttons & delete buttons must exist in rendered UI
        assert!(wcx.debug_bounds("queue-panel-refresh").is_some(), "queue panel refresh button rendered");
        assert!(wcx.debug_bounds("queue-item-switch-0").is_some(), "first item switch button rendered");
        assert!(wcx.debug_bounds("queue-item-switch-1").is_some(), "second item switch button rendered");
        assert!(wcx.debug_bounds("queue-item-del-0").is_some(), "delete button rendered");

        // Simulate clicking the Queue item's "To Steer" switch button (no bridge connected -> safe no-op, no panic)
        if let Some(b) = wcx.debug_bounds("queue-item-switch-1") {
            wcx.simulate_click(b.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
        }
        // Simulate clicking Refresh
        if let Some(b) = wcx.debug_bounds("queue-panel-refresh") {
            wcx.simulate_click(b.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
        }

        // Empty queue renders nothing (bounds absent)
        apply_snapshot_lists("sid-qp-render-test", vec![], vec![]);
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
        assert!(wcx.debug_bounds("queue-panel-refresh").is_none(), "panel disappears when queue is empty");
    }

    #[test]
    fn preview_collapsed_whitespace_does_not_falsely_truncate() {
        assert_eq!(one_line_preview("a      b", 5), "a b");
        assert_eq!(one_line_preview("你好世界测试", 4), "你好世界...");
    }

    #[test]
    fn note_slot_session_id_cleans_stale_reverse_mapping() {
        note_slot_session_id(77, "sid-old-77");
        note_slot_session_id(77, "sid-new-77");
        assert_eq!(sid_for_slot(77).as_deref(), Some("sid-new-77"));
        let old_slot = SID_TO_SLOT.with(|m| m.borrow().get("sid-old-77").copied());
        assert_eq!(old_slot, None);
    }

    #[test]
    fn watched_session_action_update_without_payload_sid_clears_target_among_multiple_sessions() {
        // Seed 3 distinct sessions in QUEUE_STORE so single-key fallback cannot apply.
        let s1 = "act-multi-clear-1";
        let s2 = "act-multi-clear-2";
        let s3 = "act-multi-clear-3";
        note_slot_session_id(8101, s1);
        note_slot_session_id(8102, s2);
        note_slot_session_id(8103, s3);
        apply_snapshot_lists(s1, vec!["steer 1".into()], vec![]);
        apply_snapshot_lists(s2, vec!["steer 2".into()], vec!["queue 2".into()]);
        note_local_submission(8102, Some(s2), "local echo steer 2", "steer");
        apply_snapshot_lists(s3, vec![], vec!["queue 3".into()]);

        let store_len = QUEUE_STORE.with(|m| m.borrow().len());
        assert!(store_len >= 3, "expected at least 3 sessions in QUEUE_STORE");

        // Watched event has NO activeSessionId and NO sessionId in either `data` or `inner`.
        let inner = json!({
            "type": "session_action_update",
            "actions": {
                "queuedCount": 0,
                "steering": [],
                "followUps": []
            }
        });
        let data = json!({
            "type": "session_event",
            "event": inner.clone()
        });

        assert!(on_session_action_event_resolved(Some(s2), Some(8102), &data, &inner));
        assert!(queue_items_for_slot(8102).0.is_empty(), "target session cleared");
        assert!(!has_pending_items_for_sid(s2), "target session has no pending items");

        // Other sessions remain untouched.
        assert_eq!(queue_items_for_slot(8101).0.len(), 1);
        assert_eq!(queue_items_for_slot(8103).0.len(), 1);
        assert!(has_pending_items_for_sid(s1));
        assert!(has_pending_items_for_sid(s3));

        // Resolving via slot_idx alone (canonical_sid = None) also clears the right session.
        assert!(on_session_action_event_resolved(None, Some(8101), &data, &inner));
        assert!(queue_items_for_slot(8101).0.is_empty());
        assert!(!has_pending_items_for_sid(s1));
        assert!(has_pending_items_for_sid(s3));
    }

    #[test]
    fn alias_migration_clears_stale_persistent_uuid_items_on_canonical_update() {
        let slot = 8201;
        let persistent_uuid = "pers-uuid-8201";
        let canonical_sid = "act-canonical-8201";

        // Simulate stale state where SLOT_SID[slot] held persistent UUID with pending store + echo items.
        note_slot_session_id(slot, persistent_uuid);
        apply_snapshot_lists(persistent_uuid, vec!["stale steer".into()], vec![]);
        note_local_submission(slot, Some(persistent_uuid), "optimistic steer", "steer");
        assert!(has_pending_items_for_sid(persistent_uuid));
        assert_eq!(queue_items_for_slot(slot).0.len(), 2);

        let inner = json!({
            "type": "session_action_update",
            "actions": {
                "queuedCount": 0,
                "steering": [],
                "followUps": []
            }
        });
        let data = json!({
            "type": "session_event",
            "event": inner.clone()
        });

        assert!(on_session_action_event_resolved(Some(canonical_sid), Some(slot), &data, &inner));

        // Slot now maps to canonical activeSessionId and both canonical + old persistent alias are clean.
        assert_eq!(sid_for_slot(slot).as_deref(), Some(canonical_sid));
        assert!(queue_items_for_slot(slot).0.is_empty());
        assert!(!has_pending_items_for_sid(canonical_sid));
        assert!(!has_pending_items_for_sid(persistent_uuid));
        assert_eq!(SID_TO_SLOT.with(|m| m.borrow().get(persistent_uuid).copied()), None);
        assert_eq!(SID_TO_SLOT.with(|m| m.borrow().get(canonical_sid).copied()), Some(slot));
    }

    #[test]
    fn sync_slot_session_ids_rebuilds_mappings_across_reorders() {
        note_slot_session_id(0, "act-sync-a");
        note_slot_session_id(1, "act-sync-b");
        note_slot_session_id(2, "act-sync-c");
        apply_snapshot_lists("act-sync-a", vec!["item A".into()], vec![]);
        apply_snapshot_lists("act-sync-b", vec!["item B".into()], vec![]);

        let mut reordered: HashMap<usize, String> = HashMap::new();
        reordered.insert(0, "act-sync-b".to_string());
        reordered.insert(1, "act-sync-a".to_string());
        reordered.insert(2, "   ".to_string()); // empty/whitespace entries must be ignored

        sync_slot_session_ids(&reordered);

        assert_eq!(sid_for_slot(0).as_deref(), Some("act-sync-b"));
        assert_eq!(sid_for_slot(1).as_deref(), Some("act-sync-a"));
        assert_eq!(sid_for_slot(2), None);
        assert_eq!(SID_TO_SLOT.with(|m| m.borrow().get("act-sync-b").copied()), Some(0));
        assert_eq!(SID_TO_SLOT.with(|m| m.borrow().get("act-sync-a").copied()), Some(1));
        assert_eq!(SID_TO_SLOT.with(|m| m.borrow().get("act-sync-c").copied()), None);

        let (items_0, _) = queue_items_for_slot(0);
        let (items_1, _) = queue_items_for_slot(1);
        assert_eq!(items_0.len(), 1);
        assert_eq!(items_0[0].text, "item B");
        assert_eq!(items_1.len(), 1);
        assert_eq!(items_1[0].text, "item A");
        assert!(queue_items_for_slot(2).0.is_empty());
    }

    #[test]
    fn has_pending_items_for_sid_tracks_store_and_local_echo_lifecycle() {
        let sid = "act-pending-lifecycle-8301";
        assert!(!has_pending_items_for_sid(""));
        assert!(!has_pending_items_for_sid("   "));
        assert!(!has_pending_items_for_sid(sid));

        // Optimistic LOCAL_ECHO only -> true
        note_local_submission(8301, Some(sid), "queued echo", "followUp");
        assert!(has_pending_items_for_sid(sid));

        // Authoritative non-empty snapshot supersedes LOCAL_ECHO -> still true
        apply_snapshot_lists(sid, vec!["steer live".into()], vec![]);
        assert!(has_pending_items_for_sid(sid));

        // Empty authoritative snapshot clears store and echo -> false
        apply_snapshot_lists(sid, vec![], vec![]);
        assert!(!has_pending_items_for_sid(sid));
    }
}
