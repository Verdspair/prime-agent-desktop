//! Live backend bridge: spawns/attaches `gui-host` over Named Pipe and pumps real events.

use std::collections::HashMap;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Process-global handle for the spawned `gui-host` child process so app quit
/// hooks (`cx.on_app_quit`), updater swaps, and `BridgeController::drop` can all
/// cleanly terminate it without leaking an orphaned `node` process.
static GLOBAL_GUI_HOST_CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// Paired weak references for a live `BridgeController` so single-controller release
/// tears down only its own worker/children without disturbing a newer window's bridge,
/// while full app shutdown (`shutdown_bridge_children`) stops and drains all active pools.
struct ActiveBridgeEntry {
    stop: Weak<AtomicBool>,
    children: Weak<Mutex<Vec<Child>>>,
}

static ACTIVE_BRIDGES: Mutex<Vec<ActiveBridgeEntry>> = Mutex::new(Vec::new());

const SESSION_REFRESH_THROTTLE: Duration = Duration::from_secs(2);
const SESSION_REFRESH_LEASE_TIMEOUT: Duration = Duration::from_secs(15);

fn register_active_bridge(stop: &Arc<AtomicBool>, children: &Arc<Mutex<Vec<Child>>>) {
    if let Ok(mut entries) = ACTIVE_BRIDGES.lock() {
        entries.retain(|e| e.stop.strong_count() > 0 || e.children.strong_count() > 0);
        let stop_ptr = Arc::as_ptr(stop);
        if !entries.iter().any(|e| e.stop.as_ptr() == stop_ptr) {
            entries.push(ActiveBridgeEntry {
                stop: Arc::downgrade(stop),
                children: Arc::downgrade(children),
            });
        }
    }
}

fn drain_child_pool(pool: &Mutex<Vec<Child>>) -> Vec<Child> {
    pool.lock()
        .map(|mut children| children.drain(..).collect())
        .unwrap_or_default()
}

fn terminate_children(children: impl IntoIterator<Item = Child>) {
    for mut child in children {
        crate::platform::terminate_child_gracefully(&mut child);
    }
}

/// Tear down a single `BridgeController`'s stop flag and `spawned_children`, and terminate
/// `GLOBAL_GUI_HOST_CHILD` ONLY when no other registered active bridge controller remains.
/// Returns `true` iff no other active controller remained (so global teardown was permitted).
fn release_bridge_controller(
    stop: &Arc<AtomicBool>,
    spawned_children: &Arc<Mutex<Vec<Child>>>,
) -> bool {
    stop.store(true, Ordering::Release);
    let mut to_terminate = drain_child_pool(spawned_children);
    let stop_ptr = Arc::as_ptr(stop);
    let mut any_other_active = false;
    if let Ok(mut entries) = ACTIVE_BRIDGES.lock() {
        entries.retain(|e| {
            if e.stop.as_ptr() == stop_ptr {
                return false;
            }
            if let Some(flag) = e.stop.upgrade() {
                if !flag.load(Ordering::Acquire) {
                    any_other_active = true;
                }
                true
            } else {
                e.children.strong_count() > 0
            }
        });
        // Hold ACTIVE_BRIDGES while taking GLOBAL_GUI_HOST_CHILD so a concurrent
        // `start_worker()` cannot race between checking `any_other_active` and taking the handle.
        if !any_other_active {
            if let Some(global_child) = GLOBAL_GUI_HOST_CHILD
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                to_terminate.push(global_child);
            }
        }
    }
    terminate_children(to_terminate);
    !any_other_active
}

/// Gracefully terminate any `gui-host` child process spawned by this desktop process
/// and signal all active bridge worker threads to stop respawning.
pub fn shutdown_bridge_children() {
    let mut tracked_children: Vec<Child> = Vec::new();
    if let Ok(mut entries) = ACTIVE_BRIDGES.lock() {
        entries.retain(|e| {
            let mut alive = false;
            if let Some(flag) = e.stop.upgrade() {
                flag.store(true, Ordering::Release);
                alive = true;
            }
            if let Some(pool) = e.children.upgrade() {
                tracked_children.extend(drain_child_pool(&pool));
                alive = true;
            }
            alive
        });
        if let Some(global_child) = GLOBAL_GUI_HOST_CHILD
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            tracked_children.push(global_child);
        }
    } else if let Some(global_child) = GLOBAL_GUI_HOST_CHILD
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
    {
        tracked_children.push(global_child);
    }
    terminate_children(tracked_children);
}

use serde_json::{json, Value};

use crate::bridge_client::{materialize_base64_image, BridgeClient, BridgeEvent};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block, VarNode};
use crate::protocol::{convert_session_event_for, MessageBlock, ProtocolUpdate};
use crate::state::PrimeAgentApp;

pub type StreamBlock = crate::mock::Block;

/// Canonical cross-platform `gui-host` bridge endpoint (Named Pipe on Windows, Unix domain socket on macOS/Linux).
pub fn desktop_bridge_endpoint() -> String {
    crate::platform::default_bridge_endpoint()
}

#[derive(Clone, Debug, PartialEq)]
pub enum BridgeConnectionState {
    OfflineMock,
    Connecting,
    Connected,
    Error(String),
}

impl BridgeConnectionState {
    pub fn label(&self) -> String {
        match self {
            BridgeConnectionState::Connected => "daemon connected".to_string(),
            BridgeConnectionState::Connecting => "connecting...".to_string(),
            BridgeConnectionState::OfflineMock => "pending connection".to_string(),
            BridgeConnectionState::Error(e) => {
                if e.is_empty() { "pending connection".to_string() } else { format!("connection error: {}", e) }
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, BridgeConnectionState::Connected)
    }
}

pub struct PendingCell {
    pub session_idx: usize,
    pub session_id: Option<String>,
    pub started: Instant,
    pub timeout: Duration,
    pub code: String,
}

pub struct BridgeController {
    pub state: Arc<Mutex<BridgeConnectionState>>,
    pub client: Arc<Mutex<Option<Arc<BridgeClient>>>>,
    pub session_ids: Arc<Mutex<HashMap<usize, String>>>,
    pub active_session_id: Arc<Mutex<Option<String>>>,
    pub pending_cells: Arc<Mutex<HashMap<String, PendingCell>>>,
    /// Persistent toolCallId -> (toolName, code/command) cache so tool_execution_end / toolResult
    /// never lose the original cell code even if protocol's temporary args cache was consumed.
    pub tool_code_by_id: Arc<Mutex<HashMap<String, (String, String)>>>,
    pub last_inspect: Arc<Mutex<Instant>>,
    pub inspect_attach_pending: Arc<Mutex<std::collections::HashSet<String>>>,
    pub stop: Arc<AtomicBool>,
    pub spawned_children: Arc<Mutex<Vec<Child>>>,
    pub worker_started: AtomicBool,
    /// Pending async RPC request id -> operation tag (e.g. `inspect.list:<sid>`, `inspect.eval`, `inspect.detail:<name>`, `models.list`, `history:<sid>`).
    pub pending_ops: Arc<Mutex<HashMap<String, String>>>,
    /// Maps activeSessionId -> last list item metadata, and reverse lookup of slot index.
    pub session_list_cache: Arc<Mutex<HashMap<String, Value>>>,
    pub last_full_sync: Arc<Mutex<Option<Instant>>>,
    pub initial_state_cache: Arc<Mutex<Option<Value>>>,
    pub needs_full_sync: Arc<Mutex<bool>>,
    pub last_list_refresh: Arc<Mutex<Instant>>,
    pub list_refresh_in_flight: Arc<Mutex<bool>>,
    /// Trailing-edge dirty flag set when a `sessions.list` refresh (e.g. from `roster.update`)
    /// is skipped while another refresh is in flight or within the 2s throttle window.
    pub pending_sessions_refresh: Arc<AtomicBool>,
    /// Timestamp when the current `sessions.list.refresh` RPC started (stale-lease guard).
    pub session_refresh_started_at: Arc<Mutex<Option<Instant>>>,
    pub last_stats_refresh: Arc<Mutex<Instant>>,
    pub last_history_refresh: Arc<Mutex<HashMap<String, Instant>>>,
    /// Maps persistent sessionId (or any alias) -> activeSessionId for exact stream routing.
    pub session_alias_ids: Arc<Mutex<HashMap<String, String>>>,
    /// Maps slot index -> known persistent sessionId (UUID), kept separately from activeSessionId
    /// so events carrying either id form resolve to the same slot.
    pub persistent_session_ids: Arc<Mutex<HashMap<usize, String>>>,
    /// Last focused session file path preserved across daemon disconnect/reconnect so
    /// `daemon.connect` re-attaches the user's session rather than jumping to an unrelated/empty one.
    pub last_focused_session_path: Arc<Mutex<Option<String>>>,
    /// Monotonic start timestamp of the most recently applied `sessions.list` snapshot, used to
    /// prevent in-flight polls from clobbering fresher live streaming events or local sends.
    pub last_sessions_list_fetched_at: Arc<Mutex<Option<Instant>>>,
    /// Latest live execution event timestamp per canonical session ID (agent_start, deltas,
    /// tool start/update/end, compaction_start, auto_retry_start). Cleared on terminal Idle.
    pub last_live_event_by_sid: Arc<Mutex<HashMap<String, Instant>>>,
}

pub(crate) fn is_session_item_recovering(item: &Value) -> bool {
    ["lifecycle", "workerState", "statusLabel", "status"]
        .into_iter()
        .filter_map(|k| item.get(k).and_then(Value::as_str))
        .any(|v| v.eq_ignore_ascii_case("recovering"))
}

fn build_daemon_connect_params(cwd: &str, session_path: Option<&str>) -> Value {
    let mut params = json!({ "cwd": cwd });
    if let Some(sp) = session_path.map(str::trim).filter(|s| !s.is_empty()) {
        params["sessionPath"] = json!(sp);
    }
    params
}

fn is_python_tool_name(name: &str) -> bool {
    matches!(name.trim(), "ipython" | "python" | "repl")
}

/// Collapse whitespace to a compact single-line preview (UTF-8 safe, <= 160 chars) for Kernel Status.
fn compact_kernel_code_preview(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    if compact.chars().count() <= 160 {
        return Some(compact);
    }
    let mut out: String = compact.chars().take(157).collect();
    out.push_str("...");
    Some(out)
}

impl BridgeController {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BridgeConnectionState::OfflineMock)),
            client: Arc::new(Mutex::new(None)),
            session_ids: Arc::new(Mutex::new(HashMap::new())),
            active_session_id: Arc::new(Mutex::new(None)),
            pending_cells: Arc::new(Mutex::new(HashMap::new())),
            tool_code_by_id: Arc::new(Mutex::new(HashMap::new())),
            last_inspect: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(10))),
            inspect_attach_pending: Arc::new(Mutex::new(std::collections::HashSet::new())),
            stop: Arc::new(AtomicBool::new(false)),
            spawned_children: Arc::new(Mutex::new(Vec::new())),
            worker_started: AtomicBool::new(false),
            pending_ops: Arc::new(Mutex::new(HashMap::new())),
            session_list_cache: Arc::new(Mutex::new(HashMap::new())),
            last_full_sync: Arc::new(Mutex::new(None)),
            initial_state_cache: Arc::new(Mutex::new(None)),
            needs_full_sync: Arc::new(Mutex::new(false)),
            last_list_refresh: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(60))),
            list_refresh_in_flight: Arc::new(Mutex::new(false)),
            pending_sessions_refresh: Arc::new(AtomicBool::new(false)),
            session_refresh_started_at: Arc::new(Mutex::new(None)),
            last_stats_refresh: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(60))),
            last_history_refresh: Arc::new(Mutex::new(HashMap::new())),
            session_alias_ids: Arc::new(Mutex::new(HashMap::new())),
            persistent_session_ids: Arc::new(Mutex::new(HashMap::new())),
            last_focused_session_path: Arc::new(Mutex::new(None)),
            last_sessions_list_fetched_at: Arc::new(Mutex::new(None)),
            last_live_event_by_sid: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn set_last_focused_session_path(&self, path: Option<String>) {
        if let Some(p) = path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            if let Ok(mut g) = self.last_focused_session_path.lock() {
                *g = Some(p);
            }
        }
    }

    pub fn get_last_focused_session_path(&self) -> Option<String> {
        self.last_focused_session_path.lock().ok().and_then(|g| g.clone())
    }

    pub fn clear_last_focused_session_path(&self) {
        if let Ok(mut g) = self.last_focused_session_path.lock() {
            *g = None;
        }
    }

    pub fn is_session_recovering(&self, sid: &str) -> bool {
        if sid.trim().is_empty() {
            return false;
        }
        if let Ok(cache) = self.session_list_cache.lock() {
            if let Some(item) = cache.get(sid) {
                return is_session_item_recovering(item);
            }
            for item in cache.values() {
                if item.get("sessionId").and_then(Value::as_str) == Some(sid)
                    || item.get("activeSessionId").and_then(Value::as_str) == Some(sid)
                {
                    return is_session_item_recovering(item);
                }
            }
        }
        false
    }

    pub fn set_state(&self, s: BridgeConnectionState) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = s;
        }
    }

    pub fn current_state(&self) -> BridgeConnectionState {
        self.state.lock().map(|g| g.clone()).unwrap_or(BridgeConnectionState::OfflineMock)
    }

    pub fn get_client(&self) -> Option<Arc<BridgeClient>> {
        self.client.lock().ok().and_then(|g| g.clone())
    }

    pub fn send_rpc(&self, method: &str, params: Value) {
        let _ = self.send_rpc_tracked(method, params, None);
    }

    /// Sends a fire-and-forget RPC and records its request id so its async response can be routed to UI state.
    pub fn send_rpc_tracked(&self, method: &str, params: Value, op_tag: Option<String>) -> Option<String> {
        if !self.current_state().is_connected() { return None; }
        let c = self.get_client()?;
        match c.send_request(method, params) {
            Ok(id) => {
                if let Some(tag) = op_tag {
                    if let Ok(mut map) = self.pending_ops.lock() {
                        if map.len() > 2048 { map.clear(); }
                        map.insert(id.clone(), tag);
                    }
                }
                Some(id)
            }
            Err(e) => {
                log_bridge(&format!("send_request {} failed: {}", method, e));
                None
            }
        }
    }


    /// Stop this controller and kill only its own child processes (plus global `gui-host`
    /// only when no other active controller remains).
    pub fn kill_spawned_children_now(&self) {
        release_bridge_controller(&self.stop, &self.spawned_children);
    }

    pub fn session_id_for(&self, idx: usize) -> Option<String> {
        if let Ok(map) = self.session_ids.lock() {
            if let Some(s) = map.get(&idx) { return Some(s.clone()); }
        }
        None
    }

    pub fn active_session_id_for_slot(&self, idx: usize) -> Option<String> {
        // Prefer the slot's direct registered activeSessionId first (no nested locks).
        let slot_sid = self
            .session_ids
            .lock()
            .ok()
            .and_then(|map| map.get(&idx).filter(|s| !s.is_empty()).cloned());
        let cached_keys: Vec<String> = self
            .session_list_cache
            .lock()
            .map(|cache| cache.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(ref s) = slot_sid {
            if cached_keys.iter().any(|k| k == s) {
                return Some(s.clone());
            }
        }
        if !cached_keys.is_empty() {
            let mut matches: Vec<String> = cached_keys
                .into_iter()
                .filter(|asid| self.session_index_for_id(asid) == Some(idx))
                .collect();
            matches.sort();
            if let Some(first) = matches.into_iter().next() {
                return Some(first);
            }
        }
        if let Some(s) = slot_sid {
            if let Ok(aliases) = self.session_alias_ids.lock() {
                if let Some(asid) = aliases.get(s.as_str()).filter(|a| !a.is_empty()) {
                    return Some(asid.clone());
                }
            }
            return Some(s);
        }
        None
    }

    pub fn prune_stale_aliases_for_active(&self, active_sid: &str, keep_psid: Option<&str>) {
        let trimmed = active_sid.trim();
        if trimmed.is_empty() {
            return;
        }
        let keep = keep_psid.map(str::trim).filter(|s| !s.is_empty());
        if let Ok(mut aliases) = self.session_alias_ids.lock() {
            aliases.retain(|k, v| {
                if k == trimmed {
                    return false;
                }
                if v == trimmed {
                    return keep.map(|kp| k.as_str() == kp).unwrap_or(false);
                }
                true
            });
            if let Some(kp) = keep {
                if kp != trimmed {
                    aliases.insert(kp.to_string(), trimmed.to_string());
                }
            }
        }
    }

    pub fn persistent_session_id_for(&self, idx: usize) -> Option<String> {
        if let Ok(map) = self.persistent_session_ids.lock() {
            if let Some(s) = map.get(&idx).filter(|s| !s.is_empty()) { return Some(s.clone()); }
        }
        if let Some(asid) = self.active_session_id_for_slot(idx) {
            if let Ok(cache) = self.session_list_cache.lock() {
                if let Some(item) = cache.get(&asid) {
                    if let Some(ps) = item.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        return Some(ps.to_string());
                    }
                }
            }
        }
        None
    }

    pub fn register_persistent_session_id(&self, idx: usize, psid: &str) {
        if psid.trim().is_empty() { return; }
        if let Ok(mut map) = self.persistent_session_ids.lock() {
            map.insert(idx, psid.to_string());
        }
    }

    pub fn session_index_for_id(&self, sid: &str) -> Option<usize> {
        if sid.is_empty() { return None; }
        if let Ok(map) = self.session_ids.lock() {
            for (&idx, v) in map.iter() {
                if v == sid { return Some(idx); }
            }
        }
        if let Ok(map) = self.persistent_session_ids.lock() {
            for (&idx, v) in map.iter() {
                if v == sid { return Some(idx); }
            }
        }
        // Release `session_alias_ids` before acquiring `session_ids` to avoid AB-BA lock inversion.
        let alias_target = self.session_alias_ids.lock().ok().and_then(|a| a.get(sid).cloned());
        if let Some(target) = alias_target {
            if let Ok(map) = self.session_ids.lock() {
                for (&idx, v) in map.iter() {
                    if v == &target { return Some(idx); }
                }
            }
        }
        None
    }

    pub fn register_session_index(&self, idx: usize, sid: &str) {
        crate::components::queue_panel::note_slot_session_id(idx, sid);
        if let Ok(mut map) = self.session_ids.lock() {
            map.insert(idx, sid.to_string());
        }
    }

    pub fn unwatch_all_except(&self, keep_sids: &[String]) {
        if let Some(c) = self.get_client() {
            let to_unwatch: Vec<String> = self
                .session_ids
                .lock()
                .map(|map| {
                    map.values()
                        .filter(|sid| !keep_sids.iter().any(|k| k == *sid))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for sid in to_unwatch {
                let _ = c.send_request("session.unwatch", json!({ "sessionId": sid }));
            }
        }
    }

    pub fn submit_prompt(&self, idx: usize, text: &str) -> bool {
        self.submit_prompt_with_images(idx, text, &[])
    }

    pub fn submit_prompt_with_images(&self, idx: usize, text: &str, images: &[Value]) -> bool {
        let Some(client) = self.get_client() else { return false; };
        if !self.current_state().is_connected() { return false; }
        // Prefer activeSessionId for prompt.send because TS `requireEntry` resolves attached entries
        // by activeSessionId/key. Also pass activeSessionId explicitly alongside sessionId.
        let active_sid = self.active_session_id_for_slot(idx).or_else(|| self.session_id_for(idx));
        let persistent_sid = self.persistent_session_id_for(idx);
        let mut params = json!({ "text": text });
        if let Some(s) = &active_sid {
            params["sessionId"] = json!(s);
            params["activeSessionId"] = json!(s);
        }
        if let Some(ps) = persistent_sid.filter(|p| active_sid.as_deref() != Some(p.as_str())) {
            params["persistentSessionId"] = json!(ps);
        }
        if !images.is_empty() { params["images"] = Value::Array(images.to_vec()); }
        client.send_request("prompt.send", params).is_ok()
    }

    pub fn submit_python(&self, idx: usize, code: &str, timeout_ms: u64) -> Option<String> {
        let client = self.get_client()?;
        if !self.current_state().is_connected() { return None; }
        let sid = self.active_session_id_for_slot(idx).or_else(|| self.session_id_for(idx));
        let params = match sid.as_deref() {
            Some(s) => json!({ "code": code, "sessionId": s, "activeSessionId": s, "timeoutMs": timeout_ms }),
            None => json!({ "code": code, "timeoutMs": timeout_ms }),
        };
        match client.send_request("python.exec", params) {
            Ok(req_id) => {
                // Exceeds gui-host's `timeoutMs + 5_000` RPC grace window so Desktop does not time out early.
                let dur = Duration::from_millis(timeout_ms.saturating_add(10_000));
                if let Ok(mut map) = self.pending_cells.lock() {
                    map.insert(req_id.clone(), PendingCell { session_idx: idx, session_id: sid, started: Instant::now(), timeout: dur, code: code.to_string() });
                }
                Some(req_id)
            }
            Err(_) => None,
        }
    }

    pub fn send_inspect_list_tracked(&self, agent_idx: usize, session_id: Option<String>) {
        if !self.current_state().is_connected() { return; }
        let sid_opt = session_id.or_else(|| self.session_id_for(agent_idx));
        if let Some(sid) = sid_opt {
            if !crate::components::inspect::try_acquire_inspect_in_flight(&sid) {
                return;
            }
            // Route strictly by session id in the tag so reordering app.sessions can never misroute results.
            if self
                .send_rpc_tracked("inspect.list", json!({ "sessionId": sid }), Some(format!("inspect.list:{}", sid)))
                .is_none()
            {
                crate::components::inspect::release_inspect_in_flight(&sid);
                return;
            }
        } else {
            self.send_rpc_tracked("inspect.list", json!({}), Some(format!("inspect.list.idx:{}", agent_idx)));
        }
        if let Ok(mut t) = self.last_inspect.lock() { *t = Instant::now(); }
    }

    /// Request `inspect.list` for a specific session id (tracked by `pending_ops`),
    /// deduplicated against `INSPECT_FETCH_IN_FLIGHT` so overlapping fetches never pile up.
    pub fn request_inspect_refresh_for(&self, sid: &str) {
        if sid.trim().is_empty() || !self.current_state().is_connected() { return; }
        if !crate::components::inspect::try_acquire_inspect_in_flight(sid) {
            return;
        }
        if self
            .send_rpc_tracked("inspect.list", json!({ "sessionId": sid }), Some(format!("inspect.list:{}", sid)))
            .is_none()
        {
            crate::components::inspect::release_inspect_in_flight(sid);
            return;
        }
        if let Ok(mut t) = self.last_inspect.lock() { *t = Instant::now(); }
    }

    /// Look up sessionFile for a sid from the cached sessions.list payload (used for auto-attach).
    pub fn session_file_for_id(&self, sid: &str) -> Option<String> {
        if let Ok(cache) = self.session_list_cache.lock() {
            if let Some(item) = cache.get(sid) {
                if let Some(f) = item.get("sessionFile").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    return Some(f.to_string());
                }
            }
            for item in cache.values() {
                if item.get("sessionId").and_then(Value::as_str) == Some(sid) {
                    if let Some(f) = item.get("sessionFile").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        return Some(f.to_string());
                    }
                }
            }
        }
        None
    }

    /// Ensure a session is attached in gui-host with `setPrimary: false` (non-destructive to current focus).
    pub fn request_inspect_session_attach(&self, sid: &str) {
        if sid.is_empty() || !self.current_state().is_connected() { return; }
        if let Ok(mut pending) = self.inspect_attach_pending.lock() {
            if pending.contains(sid) { return; }
            pending.insert(sid.to_string());
        }
        let Some(session_path) = self.session_file_for_id(sid) else {
            if let Ok(mut pending) = self.inspect_attach_pending.lock() { pending.remove(sid); }
            return;
        };
        let params = json!({ "sessionId": sid, "sessionPath": session_path, "setPrimary": false });
        if self.send_rpc_tracked("session.open", params, Some(format!("inspect.open:{}", sid))).is_none() {
            if let Ok(mut pending) = self.inspect_attach_pending.lock() { pending.remove(sid); }
        }
    }

    pub fn request_inspect_refresh(&self) {
        if !self.current_state().is_connected() { return; }
        if let Some(sid) = self.active_session_id.lock().ok().and_then(|g| g.clone()) {
            self.request_inspect_refresh_for(&sid);
        }
    }

    pub fn assign_var_for(&self, session_idx: usize, name: &str, code: &str) {
        let mut params = json!({ "code": code, "sessionIdx": session_idx });
        if let Some(s) = self.session_id_for(session_idx) { params["sessionId"] = json!(s); }
        let tag = format!("inspect.assign.op:{}:{}", session_idx, name);
        self.send_rpc_tracked("inspect.assign", params, Some(tag));
    }

    pub fn delete_var_for(&self, session_idx: usize, name: &str) {
        let mut params = json!({ "name": name, "sessionIdx": session_idx });
        if let Some(s) = self.session_id_for(session_idx) { params["sessionId"] = json!(s); }
        let tag = format!("inspect.delete.op:{}:{}", session_idx, name);
        self.send_rpc_tracked("inspect.delete", params, Some(tag));
    }

    pub fn start_worker(self: &Arc<Self>) {
        if self.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        register_active_bridge(&self.stop, &self.spawned_children);
        self.set_state(BridgeConnectionState::Connecting);
        let ctrl = Arc::clone(self);
        let spawned_children: Arc<Mutex<Vec<Child>>> = self.spawned_children.clone();
        let child_handle = spawned_children.clone();
        let ctrl_for_thread = ctrl.clone();
        std::thread::Builder::new()
            .name("pa-bridge-connector".into())
            .spawn(move || {
                run_connection_loop(&ctrl_for_thread, &child_handle);
            })
            .ok();
        // Keep child handles reaped in a background thread and ensure termination on stop.
        std::thread::Builder::new()
            .name("pa-bridge-child-guard".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let stopped = ctrl.stop.load(Ordering::Acquire);
                    // Reap exited child handles so zombies are cleaned promptly.
                    let _ = has_live_gui_host_child(&spawned_children);
                    if stopped {
                        release_bridge_controller(&ctrl.stop, &spawned_children);
                        break;
                    }
                }
            })
            .ok();
    }
}

impl Drop for BridgeController {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.worker_started.load(Ordering::Acquire) {
            release_bridge_controller(&self.stop, &self.spawned_children);
        } else {
            terminate_children(drain_child_pool(&self.spawned_children));
        }
    }
}

/// Build an augmented macOS `PATH` for `gui-host` and its spawned daemons so
/// Finder/Dock launches (which inherit only `/usr/bin:/bin:/usr/sbin:/sbin`)
/// still discover Homebrew, `uv`, `node`, and user-installed CLI tools.
#[cfg(any(target_os = "macos", test))]
fn build_macos_augmented_path(
    existing_path: Option<&str>,
    home_dir: Option<&std::path::Path>,
    node_dir: Option<&std::path::Path>,
) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = if trimmed.len() > 1 {
            trimmed.trim_end_matches('/')
        } else {
            trimmed
        };
        if !entries.iter().any(|e| e == normalized) {
            entries.push(normalized.to_string());
        }
    };

    if let Some(existing) = existing_path {
        for part in existing.split(':') {
            push_unique(part);
        }
    }
    if let Some(nd) = node_dir {
        let s = nd.to_string_lossy();
        push_unique(&s);
    }
    push_unique("/opt/homebrew/bin");
    push_unique("/opt/homebrew/sbin");
    push_unique("/usr/local/bin");
    if let Some(home) = home_dir {
        let home_s = home.to_string_lossy();
        let home_trimmed = home_s.trim_end_matches('/');
        if !home_trimmed.is_empty() {
            push_unique(&format!("{}/.local/bin", home_trimmed));
            push_unique(&format!("{}/.cargo/bin", home_trimmed));
        }
    }
    push_unique("/usr/bin");
    push_unique("/bin");
    push_unique("/usr/sbin");
    push_unique("/sbin");

    entries.join(":")
}

/// Return `true` if a spawned `gui-host` child process is still running, pruning any exited handles.
fn has_live_gui_host_child(children: &Arc<Mutex<Vec<Child>>>) -> bool {
    let mut alive = false;
    if let Ok(mut slot) = GLOBAL_GUI_HOST_CHILD.lock() {
        if let Some(child) = slot.as_mut() {
            match child.try_wait() {
                Ok(None) => alive = true,
                Ok(Some(_)) | Err(_) => {
                    *slot = None;
                }
            }
        }
    }
    if let Ok(mut list) = children.lock() {
        let mut i = 0;
        while i < list.len() {
            match list[i].try_wait() {
                Ok(None) => {
                    alive = true;
                    i += 1;
                }
                Ok(Some(_)) | Err(_) => {
                    list.remove(i);
                }
            }
        }
    }
    alive
}

/// Exponential backoff controller for `gui-host` respawn attempts after unexpected exits.
struct RespawnBackoff {
    consecutive_attempts: u32,
    next_allowed_at: Option<Instant>,
}

impl RespawnBackoff {
    fn new() -> Self {
        Self {
            consecutive_attempts: 0,
            next_allowed_at: None,
        }
    }

    fn can_attempt_at(&self, now: Instant) -> bool {
        self.next_allowed_at.map(|t| now >= t).unwrap_or(true)
    }

    fn record_attempt(&mut self, now: Instant, spawn_succeeded: bool) {
        self.consecutive_attempts = self.consecutive_attempts.saturating_add(1);
        let delay_secs = if spawn_succeeded {
            match self.consecutive_attempts {
                1 => 3,
                2 => 5,
                3 => 10,
                4 => 15,
                _ => 30,
            }
        } else {
            match self.consecutive_attempts {
                1 => 5,
                2 => 10,
                3 => 20,
                _ => 30,
            }
        };
        self.next_allowed_at = Some(now + Duration::from_secs(delay_secs));
    }

    fn reset(&mut self) {
        self.consecutive_attempts = 0;
        self.next_allowed_at = None;
    }
}

/// Apply desktop kernel-venv isolation env vars to a spawned `gui-host` command.
///
/// Desktop isolates its managed Python venv solely through `PRIME_AGENT_KERNEL_VENV` so
/// `coding-agent`'s bootstrap retains full ownership of runtime upgrades and Python skill syncing.
/// Any inherited `PRIME_AGENT_KERNEL_PYTHON` is cleared unless explicitly opted in via
/// a non-empty `PA_KERNEL_PYTHON`.
fn apply_desktop_kernel_env(
    cmd: &mut Command,
    kernel_venv: &std::path::Path,
    opt_in_kernel_python: Option<&str>,
) {
    cmd.env("PRIME_AGENT_KERNEL_VENV", kernel_venv);
    match opt_in_kernel_python.map(str::trim).filter(|s| !s.is_empty()) {
        Some(python) => {
            cmd.env("PRIME_AGENT_KERNEL_PYTHON", python);
        }
        None => {
            cmd.env_remove("PRIME_AGENT_KERNEL_PYTHON");
        }
    }
}

fn spawn_gui_host_child() -> Result<(), String> {
    let bridge_endpoint = crate::platform::default_bridge_endpoint();
    // Avoid spawning duplicates if a gui-host endpoint is already listening.
    // On Unix, intentionally do NOT unlink a stale socket here; gui-host handles
    // atomic stale-socket probing and cleanup to avoid concurrent launch races.
    if BridgeClient::connect(&bridge_endpoint).is_ok() {
        return Ok(());
    }
    let script = crate::platform::resolve_gui_host_script()
        .ok_or_else(|| "gui-host script not found".to_string())?;
    let node_bin = crate::platform::resolve_node_bin();

    // Canonical isolated desktop home, runtime dir, prefs, and kernel-venv (Section 4.2 contract).
    let desktop_home = crate::platform::desktop_data_dir();
    let desktop_runtime = crate::platform::desktop_runtime_dir();
    let desktop_agent_dir = crate::platform::desktop_agent_dir();
    let desktop_session_dir = crate::platform::desktop_session_dir();
    let desktop_prefs_path = crate::platform::desktop_prefs_file();
    let desktop_daemon_socket = crate::platform::default_desktop_daemon_socket();
    let pipe_file = crate::platform::default_bridge_pipe_file();
    let kernel_venv = crate::platform::desktop_kernel_venv_dir();

    let mut cmd = Command::new(&node_bin);
    cmd.arg(&script);
    cmd.env("PA_DESKTOP_MODE", "1")
        .env("PA_DESKTOP_PARENT_PID", std::process::id().to_string())
        .env("PA_DESKTOP_HOME", &desktop_home)
        .env("PA_DESKTOP_RUNTIME_DIR", &desktop_runtime)
        .env("PA_DESKTOP_AGENT_DIR", &desktop_agent_dir)
        .env("PA_DESKTOP_SESSION_DIR", &desktop_session_dir)
        .env("PA_DESKTOP_PREFS_PATH", &desktop_prefs_path)
        .env("PA_GUI_PIPE", &bridge_endpoint)
        .env("PA_GUI_PIPE_FILE", &pipe_file)
        .env("PA_DAEMON_SOCKET", &desktop_daemon_socket)
        .env("PRIME_AGENT_CODING_AGENT_DIR", &desktop_agent_dir)
        .env("PRIME_AGENT_SESSION_DIR", &desktop_session_dir)
        .env("PYTHONUTF8", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(target_os = "macos")]
    {
        let existing_path = std::env::var("PATH").ok();
        let home_dir = crate::platform::home_dir();
        let node_dir = node_bin.parent().filter(|p| !p.as_os_str().is_empty());
        let augmented = build_macos_augmented_path(
            existing_path.as_deref(),
            home_dir.as_deref(),
            node_dir,
        );
        cmd.env("PATH", augmented);
    }

    let opt_in_kernel_python = std::env::var("PA_KERNEL_PYTHON").ok();
    apply_desktop_kernel_env(&mut cmd, &kernel_venv, opt_in_kernel_python.as_deref());

    if let Some(cli_entry) = crate::platform::resolve_cli_entry() {
        cmd.env("PA_CLI_ENTRY", &cli_entry);
    }

    crate::platform::apply_no_window(&mut cmd);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn node ({}) gui-host: {}", node_bin.display(), e))?;
    log_bridge(&format!(
        "spawned gui-host child pid={} node={} script={} endpoint={}",
        child.id(),
        node_bin.display(),
        script.display(),
        bridge_endpoint
    ));
    let previous = GLOBAL_GUI_HOST_CHILD
        .lock()
        .ok()
        .and_then(|mut slot| slot.replace(child));
    if let Some(mut old_child) = previous {
        if !matches!(old_child.try_wait(), Ok(Some(_))) {
            crate::platform::terminate_child_gracefully(&mut old_child);
        }
    }
    Ok(())
}

fn run_connection_loop(ctrl: &Arc<BridgeController>, children: &Arc<Mutex<Vec<Child>>>) {
    let mut respawn_backoff = RespawnBackoff::new();
    let mut last_spawn_error: Option<String> = None;
    while !ctrl.stop.load(Ordering::Acquire) {
        if let Some(client) = ctrl.get_client() {
            if ctrl.current_state().is_connected() {
                std::thread::sleep(Duration::from_millis(1000));
                let _ = &client;
                continue;
            }
        }

        let now = Instant::now();
        if !has_live_gui_host_child(children) && respawn_backoff.can_attempt_at(now) {
            match spawn_gui_host_child() {
                Ok(()) => {
                    last_spawn_error = None;
                    respawn_backoff.record_attempt(Instant::now(), true);
                }
                Err(err) => {
                    log_bridge(&format!("spawn_gui_host_child failed: {}", err));
                    last_spawn_error = Some(err.clone());
                    ctrl.set_state(BridgeConnectionState::Error(err));
                    respawn_backoff.record_attempt(Instant::now(), false);
                }
            }
        }
        if last_spawn_error.is_none() {
            ctrl.set_state(BridgeConnectionState::Connecting);
        }
        let bridge_endpoint = crate::platform::default_bridge_endpoint();
        match BridgeClient::connect(&bridge_endpoint) {
            Ok(client) => {
                last_spawn_error = None;
                respawn_backoff.reset();
                log_bridge(&format!("connected to gui-host endpoint {}", bridge_endpoint));
                // Register this bridge connection with GuiCommandRelay so Python `gui` commands
                // are pushed to this Rust desktop client (`gui.command` notifications).
                let _ = client.send_request("gui.registerDesktop", json!({ "label": "prime-agent-desktop-gpui" }));
                let cwd = crate::platform::initial_workspace_cwd();
                let reconnect_session_path = ctrl.get_last_focused_session_path();
                let connect_params = build_daemon_connect_params(&cwd, reconnect_session_path.as_deref());
                let connect_res = match client.call_blocking("daemon.connect", connect_params, Duration::from_secs(90)) {
                    Ok(res) => Ok(res),
                    Err(e) if reconnect_session_path.is_some() => {
                        let low = e.to_ascii_lowercase();
                        let missing_file = low.contains("enoent")
                            || low.contains("not found")
                            || low.contains("does not exist")
                            || low.contains("invalid session");
                        if missing_file && client.is_connected() {
                            log_bridge(&format!(
                                "daemon.connect with saved sessionPath failed ({}); retrying without sessionPath",
                                e
                            ));
                            ctrl.clear_last_focused_session_path();
                            client.call_blocking("daemon.connect", build_daemon_connect_params(&cwd, None), Duration::from_secs(90))
                        } else {
                            Err(e)
                        }
                    }
                    Err(e) => Err(e),
                };
                match connect_res {
                    Ok(res) => {
                        let state_obj = res.get("state").cloned().unwrap_or(res.clone());
                        let active_sid = state_obj.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string());
                        if let Ok(mut g) = ctrl.active_session_id.lock() {
                            *g = active_sid.clone();
                        }
                        if let Ok(mut slot) = ctrl.client.lock() {
                            *slot = Some(client.clone());
                        }
                        log_bridge(&format!("daemon.connect ok, activeSessionId={:?}", active_sid));

                        // Subscribe to daemon roster updates so newly spawned/completed subagents appear immediately.
                        let _ = client.send_request("daemon.roster", json!({ "action": "subscribe" }));

                        // Fetch sessions.list and create a session if the daemon has none yet.
                        let list_res = client.call_blocking("sessions.list", json!({}), Duration::from_secs(20));
                        let list_empty = match &list_res {
                            Ok(v) => v.get("sessions").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true),
                            Err(_) => false,
                        };
                        if list_empty {
                            log_bridge("sessions.list empty; calling session.new");
                            let _ = client.call_blocking("session.new", json!({ "cwd": cwd }), Duration::from_secs(60));
                        }
                        let init_list_started = Instant::now();
                        if let Ok(list) = client.call_blocking("sessions.list", json!({}), Duration::from_secs(20)) {
                            if let Some(arr) = list.get("sessions").and_then(Value::as_array) {
                                if let Ok(mut cache) = ctrl.session_list_cache.lock() {
                                    cache.clear();
                                    for item in arr {
                                        if let Some(sid) = item.get("activeSessionId").and_then(Value::as_str) {
                                            cache.insert(sid.to_string(), item.clone());
                                        }
                                    }
                                }
                                if let Ok(mut fetched) = ctrl.last_sessions_list_fetched_at.lock() {
                                    *fetched = Some(fetched.map(|p| p.max(init_list_started)).unwrap_or(init_list_started));
                                }
                            }
                        }
                        // Watch every known session for streaming events, plus active sid.
                        let mut watch_ids: Vec<String> = Vec::new();
                        if let Ok(cache) = ctrl.session_list_cache.lock() {
                            watch_ids.extend(cache.keys().cloned());
                        }
                        if let Some(sid) = &active_sid {
                            if !watch_ids.contains(sid) { watch_ids.push(sid.clone()); }
                        }
                        for sid in &watch_ids {
                            let _ = client.send_request("session.watch", json!({ "sessionId": sid }));
                        }

                        // Cache state snapshot for sync_app_connection to apply on UI thread.
                        if let Ok(mut snap) = ctrl.initial_state_cache.lock() {
                            *snap = Some(state_obj);
                        }
                        if let Ok(mut need_sync) = ctrl.needs_full_sync.lock() {
                            *need_sync = true;
                        }
                        ctrl.set_state(BridgeConnectionState::Connected);

                        // Stay here monitoring connection liveness until UI clears client.
                        loop {
                            if ctrl.stop.load(Ordering::Acquire) { return; }
                            if ctrl.get_client().is_none() {
                                ctrl.set_state(BridgeConnectionState::OfflineMock);
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(500));
                        }
                    }
                    Err(e) => {
                        ctrl.set_state(BridgeConnectionState::Error(e.clone()));
                        log_bridge(&format!("daemon.connect failed: {}", e));
                        if let Ok(mut slot) = ctrl.client.lock() { *slot = None; }
                        std::thread::sleep(Duration::from_secs(3));
                    }
                }
            }
            Err(_) => {
                if let Some(err) = last_spawn_error.as_ref() {
                    ctrl.set_state(BridgeConnectionState::Error(err.clone()));
                } else {
                    ctrl.set_state(BridgeConnectionState::OfflineMock);
                }
                std::thread::sleep(Duration::from_millis(1500));
            }
        }
    }
}

fn log_bridge(msg: &str) {
    let path = std::env::temp_dir().join("pa-gui-bridge.log");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", msg);
    }
}

fn now_time_label() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let hm = (secs % 86400) / 60;
    format!("{:02}:{:02}", hm / 60, hm % 60)
}

fn format_timestamp_label(msg: &Value) -> String {
    if let Some(ts) = msg.get("timestamp") {
        if let Some(ms) = ts.as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
            let secs = (ms / 1000.0) as u64;
            let hm = (secs % 86400) / 60;
            return format!("{:02}:{:02}", hm / 60, hm % 60);
        }
        if let Some(s) = ts.as_str() {
            // ISO8601: take HH:MM portion safely by char count (never byte-slice multi-byte UTF-8)
            if let Some(tpos) = s.find('T') {
                let rest = &s[tpos + 1..];
                let hhmm: String = rest.chars().take(5).collect();
                if hhmm.chars().count() == 5 { return hhmm; }
            }
            let char_count = s.chars().count();
            if char_count >= 16 {
                return s.chars().skip(char_count - 5).collect();
            }
        }
    }
    now_time_label()
}

fn value_to_display_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn split_diff_line(l: &str) -> (char, String) {
    let mut chars = l.chars();
    match chars.next() {
        Some(c @ ('+' | '-' | ' ')) => (c, l[c.len_utf8()..].to_string()),
        _ => (' ', l.to_string()),
    }
}

fn extract_persistent_vars_from_value(details: &Value) -> Vec<String> {
    let arr = details.get("persistentVars").or_else(|| details.get("persistent_vars")).or_else(|| details.get("addedVars")).and_then(Value::as_array);
    let mut out = Vec::new();
    if let Some(arr) = arr {
        for v in arr {
            match v {
                Value::String(s) => out.push(s.clone()),
                Value::Object(_) => {
                    if let Some(n) = v.get("name").and_then(Value::as_str) { out.push(n.to_string()); }
                }
                _ => {}
            }
        }
    }
    out
}

fn format_duration_ms(ms: Option<u64>) -> String {
    match ms {
        Some(ms) => format!("{:.2}s", ms as f64 / 1000.0),
        None => "--".to_string(),
    }
}

fn diff_value_to_block(v: &Value, fallback_file: &str) -> Option<Block> {
    let file = v.get("path").and_then(Value::as_str)
        .or_else(|| v.get("file").and_then(Value::as_str))
        .unwrap_or(fallback_file).to_string();
    let diff_text = v.get("diff").and_then(Value::as_str)
        .or_else(|| v.get("patch").and_then(Value::as_str))
        .unwrap_or("");
    let mut adds = v.get("adds").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut dels = v.get("dels").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut lines: Vec<(char, String)> = Vec::new();
    for l in diff_text.lines() {
        if l.starts_with("+++") || l.starts_with("---") || l.starts_with("@@") || l.starts_with("diff ") || l.starts_with("index ") {
            continue;
        }
        let (kind, content) = split_diff_line(l);
        if kind == '+' { adds += 1; } else if kind == '-' { dels += 1; }
        lines.push((kind, content));
    }
    if lines.is_empty() && diff_text.is_empty() { return None; }
    Some(Block::DiffCard { file, adds, dels, lines })
}

pub(crate) fn push_image_values_for_state(blocks: &mut Vec<Block>, images: &[Value], caption_prefix: &str) {
    push_image_values(blocks, images, caption_prefix);
}

fn normalized_block_image_path(p: &str) -> String {
    crate::protocol::normalized_image_path(p)
}

fn push_unique_image_card(
    blocks: &mut Vec<Block>,
    path: String,
    caption: String,
    dimensions: String,
) {
    let norm = normalized_block_image_path(&path);
    if norm.is_empty() {
        return;
    }
    // Idempotency window: only the trailing run of ImageCards (the current image
    // strip after the last text/code/thinking block). A new cell or text block
    // between two executions resets the strip, so separate runs still render.
    // Caption is intentionally ignored: AppendImage ("Attachment") and UpsertTool
    // ("Tool image") pushing the same image into one strip must collapse to one.
    let tail_dup = blocks
        .iter()
        .rev()
        .take_while(|b| matches!(b, Block::ImageCard { .. }))
        .any(|b| match b {
            Block::ImageCard { path: existing_p, .. } => {
                normalized_block_image_path(existing_p) == norm
            }
            _ => false,
        });
    if !tail_dup {
        blocks.push(Block::ImageCard {
            path,
            caption: if caption.is_empty() { "Image output".into() } else { caption },
            dimensions,
        });
    }
}

fn push_image_values(blocks: &mut Vec<Block>, images: &[Value], caption_prefix: &str) {
    let mut seen_in_batch = std::collections::HashSet::new();
    for img in images {
        let b64 = img
            .get("dataBase64")
            .or_else(|| img.get("data"))
            .and_then(Value::as_str)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let mime = img.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
        let caption = img
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or(caption_prefix)
            .to_string();

        // Base64-bearing images: materialize deterministically to hash-named file so
        // identical payloads from details vs content vs path produce one path key.
        if let Some(data) = b64 {
            let mut h: u64 = 0xcbf29ce484222325;
            for b in data.as_bytes() { h ^= *b as u64; h = h.wrapping_mul(0x100000001b3); }
            let dedup_key = format!("b64:{h:016x}:{}", data.len());
            if !seen_in_batch.insert(dedup_key) {
                continue;
            }
            if let Some(path) = materialize_base64_image(mime, data) {
                push_unique_image_card(
                    blocks,
                    path.to_string_lossy().to_string(),
                    caption,
                    mime.to_string(),
                );
            }
            continue;
        }

        // Path-only image (or non-materializable fallback with path).
        if let Some(p) = img.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
            if !std::path::Path::new(p).exists() {
                continue;
            }
            let norm_p = normalized_block_image_path(p);
            if !seen_in_batch.insert(format!("path:{norm_p}")) {
                continue;
            }
            push_unique_image_card(
                blocks,
                p.to_string(),
                caption,
                img.get("mimeType").and_then(Value::as_str).unwrap_or("").to_string(),
            );
        }
    }
}


thread_local! {
    /// History responses that arrived before their session appeared in `app.sessions`:
    /// (canonical asid, tag sid, result payload, received_at).
    static PENDING_HISTORY_BY_SID: std::cell::RefCell<HashMap<String, (String, String, Value, Instant)>> = std::cell::RefCell::new(HashMap::new());
    static LIVE_TOOL_CELL_MAP: std::cell::RefCell<HashMap<(String, String), usize>> = std::cell::RefCell::new(HashMap::new());
    /// Tracks non-cell generic tool cards by (canonical_session_key, tool_call_id) -> (block_index, signature).
    static LIVE_TOOL_CARD_MAP: std::cell::RefCell<HashMap<(String, String), (usize, String)>> = std::cell::RefCell::new(HashMap::new());
    static STREAM_OPEN_BLOCKS: std::cell::RefCell<HashMap<String, StreamOpenBlock>> = std::cell::RefCell::new(HashMap::new());
    /// Starting block index in `session.blocks` for the currently streaming assistant message,
    /// used by `ReconcileAssistantMessage` so reconciliation never touches earlier turns.
    static STREAM_TURN_START_IDX: std::cell::RefCell<HashMap<String, usize>> = std::cell::RefCell::new(HashMap::new());
    /// Block indices created by non-persisted `user_python` runs per canonical session key,
    /// excluded from agent-cell positional reconciliation against `session.history`.
    static USER_PYTHON_CELL_INDICES: std::cell::RefCell<HashMap<String, std::collections::HashSet<usize>>> = std::cell::RefCell::new(HashMap::new());
    /// Canonical/alias session keys whose mid-turn `session.resynced` fired while `blocks` was empty,
    /// requiring prior history hydration even if live streaming deltas arrive before `resync_history:` returns.
    static RESYNC_NEEDS_HISTORY_HYDRATION: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
    /// Recent `(socket_key, active_session_id, timestamp)` for deduplicating rapid double-trigger
    /// between `daemon.switched` notification and the `daemons.connect` RPC response.
    static LAST_DAEMON_SWITCH_RESYNC: std::cell::RefCell<Option<(String, String, Instant)>> = const { std::cell::RefCell::new(None) };
}

fn note_user_python_cell_index(session_key: &str, ix: usize) {
    if session_key.is_empty() { return; }
    USER_PYTHON_CELL_INDICES.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 256 && !map.contains_key(session_key) {
            map.clear();
        }
        map.entry(session_key.to_string()).or_default().insert(ix);
    });
}

fn mark_resync_needs_history_hydration(keys: &[&str]) {
    RESYNC_NEEDS_HISTORY_HYDRATION.with(|s| {
        let mut set = s.borrow_mut();
        for &k in keys {
            if !k.trim().is_empty() {
                set.insert(k.to_string());
            }
        }
    });
}

fn take_resync_needs_history_hydration(keys: &[String]) -> bool {
    RESYNC_NEEDS_HISTORY_HYDRATION.with(|s| {
        let mut set = s.borrow_mut();
        let mut found = false;
        for k in keys {
            if set.remove(k) {
                found = true;
            }
        }
        found
    })
}

fn shift_session_live_tracking(keys: &[String], delta: usize) {
    if delta == 0 || keys.is_empty() {
        return;
    }
    let key_set: std::collections::HashSet<&str> = keys.iter().map(String::as_str).collect();
    STREAM_OPEN_BLOCKS.with(|m| {
        let mut map = m.borrow_mut();
        for (k, st) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                st.block_idx = st.block_idx.saturating_add(delta);
            }
        }
    });
    STREAM_TURN_START_IDX.with(|m| {
        let mut map = m.borrow_mut();
        for (k, start) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                *start = start.saturating_add(delta);
            }
        }
    });
    LIVE_TOOL_CELL_MAP.with(|m| {
        let mut map = m.borrow_mut();
        for ((k, _), ix) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                *ix = ix.saturating_add(delta);
            }
        }
    });
    LIVE_TOOL_CARD_MAP.with(|m| {
        let mut map = m.borrow_mut();
        for ((k, _), (ix, _)) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                *ix = ix.saturating_add(delta);
            }
        }
    });
    USER_PYTHON_RUN_CELL.with(|m| {
        let mut map = m.borrow_mut();
        for ((k, _), ix) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                *ix = ix.saturating_add(delta);
            }
        }
    });
    USER_PYTHON_CELL_INDICES.with(|m| {
        let mut map = m.borrow_mut();
        for (k, set) in map.iter_mut() {
            if key_set.contains(k.as_str()) {
                let shifted: std::collections::HashSet<usize> =
                    set.iter().map(|&ix| ix.saturating_add(delta)).collect();
                *set = shifted;
            }
        }
    });
}

fn record_live_event_for_session(app: &PrimeAgentApp, idx_opt: Option<usize>, sid_opt: Option<&str>) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    let now = Instant::now();
    let mut keys: Vec<String> = Vec::new();
    if let Some(s) = sid_opt.filter(|s| !s.trim().is_empty()) {
        keys.push(s.to_string());
        let canon = canonical_session_id(app, s);
        if !keys.contains(&canon) {
            keys.push(canon);
        }
    }
    if let Some(idx) = idx_opt {
        for k in slot_known_ids(app, idx) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    if keys.is_empty() {
        return;
    }
    if let Ok(mut map) = ctrl.last_live_event_by_sid.lock() {
        if map.len() > 512 {
            map.retain(|_, ts| ts.elapsed() < Duration::from_secs(3600));
        }
        for k in keys {
            map.insert(k, now);
        }
    }
}

fn clear_live_event_for_session(app: &PrimeAgentApp, idx_opt: Option<usize>, sid_opt: Option<&str>) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    let mut keys: Vec<String> = Vec::new();
    if let Some(s) = sid_opt.filter(|s| !s.trim().is_empty()) {
        keys.push(s.to_string());
        let canon = canonical_session_id(app, s);
        if !keys.contains(&canon) {
            keys.push(canon);
        }
    }
    if let Some(idx) = idx_opt {
        for k in slot_known_ids(app, idx) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    if keys.is_empty() {
        return;
    }
    if let Ok(mut map) = ctrl.last_live_event_by_sid.lock() {
        for k in &keys {
            map.remove(k);
        }
    }
}

fn latest_live_event_for_sids(app: &PrimeAgentApp, sids: &[&str], idx_opt: Option<usize>) -> Option<Instant> {
    let mut latest = idx_opt.and_then(crate::components::activity_status::latest_live_activity_instant);
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.last_live_event_by_sid.lock() {
            for &sid in sids {
                if sid.is_empty() { continue; }
                if let Some(&ts) = map.get(sid) {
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

/// Tracks which trailing block the live stream is currently appending to, keyed by
/// session id. Only the exact block opened by this stream tracker is eligible for
/// append, so deltas never glue onto a prior turn's or history load's trailing block.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StreamOpenBlock {
    is_thinking: bool,
    content_index: usize,
    block_idx: usize,
    expected_len: usize,
}

fn set_stream_turn_start_idx(session_key: &str, idx: usize) {
    STREAM_TURN_START_IDX.with(|m| {
        let mut g = m.borrow_mut();
        if g.len() > 1024 && !g.contains_key(session_key) {
            g.clear();
        }
        g.insert(session_key.to_string(), idx);
    });
}

fn ensure_stream_turn_start_idx(session_key: &str, idx: usize) {
    STREAM_TURN_START_IDX.with(|m| {
        let mut g = m.borrow_mut();
        if g.len() > 1024 && !g.contains_key(session_key) {
            g.clear();
        }
        g.entry(session_key.to_string()).or_insert(idx);
    });
}

fn clear_stream_turn_start_idx(session_key: &str) {
    STREAM_TURN_START_IDX.with(|m| {
        m.borrow_mut().remove(session_key);
    });
}

fn reset_stream_open_block(session_key: &str) {
    STREAM_OPEN_BLOCKS.with(|m| { m.borrow_mut().remove(session_key); });
    clear_stream_turn_start_idx(session_key);
}

fn clear_session_live_tracking(session_key: &str) {
    if session_key.is_empty() { return; }
    reset_stream_open_block(session_key);
    LIVE_TOOL_CELL_MAP.with(|m| m.borrow_mut().retain(|(k, _), _| k != session_key));
    LIVE_TOOL_CARD_MAP.with(|m| m.borrow_mut().retain(|(k, _), _| k != session_key));
    USER_PYTHON_RUN_CELL.with(|m| m.borrow_mut().retain(|(k, _), _| k != session_key));
    USER_PYTHON_CELL_INDICES.with(|m| { m.borrow_mut().remove(session_key); });
    RESYNC_NEEDS_HISTORY_HYDRATION.with(|s| { s.borrow_mut().remove(session_key); });
    crate::protocol::clear_session_protocol_state(session_key);
}

/// Convert one raw AgentMessage from `session.history` / `session.getMessages` into display Blocks.
pub fn convert_history_message(msg: &Value) -> Vec<Block> {
    convert_history_message_with_lookup(msg, None)
}

fn convert_history_message_with_lookup(msg: &Value, lookup: Option<&SessionLookup>) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    convert_history_message_into(msg, &mut out, lookup, None);
    out
}

fn resolve_cell_persistent_vars(backend_vars: &[String], code: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in backend_vars {
        let name = v.trim();
        if !name.is_empty() && !name.starts_with('_') && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    if out.is_empty() {
        out = crate::state::extract_code_assigned_vars(code);
    }
    out
}

/// Internal harness/kernel notes meant for the model only; never show them as chat cards.
fn is_internal_harness_note_text(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("[python-skills-unavailable]")
        || t.starts_with("[harness-digest]")
        || t.starts_with("[python_skills_unavailable]")
        || t.starts_with("[python-state")
}

fn is_internal_harness_custom_type(ct: &str) -> bool {
    let c = ct.trim().to_ascii_lowercase();
    c == "harness_digest"
        || c == "python-skills-unavailable"
        || c == "python_skills_unavailable"
        || c.starts_with("python-state")
}

fn convert_history_message_into(msg: &Value, out: &mut Vec<Block>, lookup: Option<&SessionLookup>, slot_key: Option<&str>) {
    let role_for_filter = msg.get("role").and_then(Value::as_str).unwrap_or("");
    let ct_for_filter = msg.get("customType").and_then(Value::as_str).unwrap_or("");
    if is_internal_harness_custom_type(ct_for_filter) {
        return;
    }
    if role_for_filter == "custom" || role_for_filter == "system" {
        if is_internal_harness_note_text(&content_text(&msg.get("content").cloned().unwrap_or(Value::Null)))
            || is_internal_harness_note_text(&msg.get("text").and_then(Value::as_str).unwrap_or(""))
        {
            return;
        }
    }
    // Unwrap `{ message: {...} }` envelope if present (raw session entries vs AgentMessage).
    let m = if msg.get("role").is_some() { msg } else if let Some(inner) = msg.get("message") { inner } else { msg };
    let role = m.get("role").and_then(Value::as_str).unwrap_or("");
    let custom_type = m.get("customType").and_then(Value::as_str).unwrap_or("");
    let time = format_timestamp_label(m);
    // Refinement outcome notices (raw `type: "custom_message"` entries or `{ role: "custom" }`).
    if let Some(card) = crate::components::refinement_card::parse_refinement_message(m, time.clone()) {
        out.push(card);
        return;
    }

    // Agent-to-agent custom messages (role == "custom", customType == "agent_message").
    if role == "custom" {
        if custom_type == "agent_message" {
            let details = m.get("details").cloned().unwrap_or(Value::Null);
            let body = details.get("message").and_then(Value::as_str)
                .map(|s| s.to_string())
                .or_else(|| m.get("content").and_then(Value::as_str).map(|s| s.to_string()))
                .unwrap_or_default();
            if body.trim().is_empty() { return; }
            let peer_name = details.get("from").and_then(|f| f.get("sessionName")).and_then(Value::as_str)
                .or_else(|| details.get("sender").and_then(|f| f.get("sessionName")).and_then(Value::as_str))
                .or_else(|| details.get("peerName").and_then(Value::as_str))
                .unwrap_or("agent").to_string();
            let rel = details.get("fromRelationship").and_then(Value::as_str)
                .or_else(|| details.get("peerRole").and_then(Value::as_str))
                .unwrap_or("sibling").to_string();
            let peer_role = match rel.as_str() {
                "parent" | "child" | "sibling" => rel,
                _ => "sibling".into(),
            };
            let peer_asid = details.get("from").and_then(|f| f.get("activeSessionId")).and_then(Value::as_str).unwrap_or("");
            let peer_sid = details.get("from").and_then(|f| f.get("sessionId")).and_then(Value::as_str).unwrap_or("");
            let peer_idx = lookup.map(|l| l.find_index(&[peer_asid, peer_sid], &peer_name)).unwrap_or(usize::MAX);
            let is_spawn_task = details.get("id").and_then(Value::as_str).map(|s| s.starts_with("spawn:")).unwrap_or(false);
            if is_spawn_task && peer_role == "parent" {
                out.push(Block::AgentMessage {
                    direction: "in".into(), peer_name, peer_role, peer_agent_idx: peer_idx,
                    label: "Task from parent".into(), body, delivery: "received".into(), time,
                });
            } else {
                out.push(Block::AgentMessage {
                    direction: "in".into(), peer_name, peer_role, peer_agent_idx: peer_idx,
                    label: "Agent message".into(), body, delivery: "delivered".into(), time,
                });
            }
        } else if let Some(card) = crate::components::refinement_card::parse_refinement_message(m, time.clone()) {
            out.push(card);
        } else if m.get("display").and_then(Value::as_bool).unwrap_or(false) {
            let text = content_text(&m.get("content").cloned().unwrap_or(Value::Null));
            if !text.trim().is_empty() {
                out.push(Block::AssistantText { text });
            }
        }
        return;
    }

    match role {
        "user" => {
            let content = m.get("content").cloned().unwrap_or(Value::Null);
            let text = content_text(&content);
            let mut imgs = Vec::new();
            if let Some(arr) = content.as_array() {
                for c in arr {
                    if c.get("type").and_then(Value::as_str) == Some("image") || c.get("type").and_then(Value::as_str) == Some("image_url") {
                        imgs.push(c.clone());
                    }
                }
            }
            // Also check image attachments in details if present
            if let Some(arr) = m.get("details").and_then(|d| d.get("attachments")).and_then(Value::as_array) {
                imgs.extend(arr.iter().cloned());
            }
            if (!text.trim().is_empty() && !is_internal_harness_note_text(&text)) || !imgs.is_empty() {
                if !is_internal_harness_note_text(&text) {
                    out.push(Block::UserText { text, time: time.clone() });
                }
                push_image_values(out, &imgs, "Attached image");
            }
        }
        "assistant" => {
            let mut has_tool_calls = false;
            if let Some(arr) = m.get("content").and_then(Value::as_array) {
                for c in arr {
                    let ct = c.get("type").and_then(Value::as_str).unwrap_or("");
                    match ct {
                        "text" => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                            if !t.trim().is_empty() && !is_internal_harness_note_text(&t) {
                                out.push(Block::AssistantText { text: t });
                            }
                        }
                        "thinking" => {
                            let t = c.get("thinking").and_then(Value::as_str)
                                .or_else(|| c.get("text").and_then(Value::as_str)).unwrap_or("").to_string();
                            if !t.trim().is_empty() {
                                out.push(Block::Thinking { text: t });
                            }
                        }
                        "image" => {
                            push_image_values(out, std::slice::from_ref(c), "Image output");
                        }
                        "toolCall" | "tool_call" => {
                            has_tool_calls = true;
                            let tname = c.get("name").and_then(Value::as_str)
                                .or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("tool");
                            let tc_id = c.get("id").and_then(Value::as_str).unwrap_or("");
                            let args = c.get("arguments").cloned().or_else(|| c.get("args").cloned()).unwrap_or(Value::Null);
                            if let Some(code) = tool_args_code(tname, Some(&args)) {
                                let sk = slot_key.unwrap_or("__default__").to_string();
                                HISTORY_LAST_TOOL_CODE.with(|h| {
                                    let mut hm = h.borrow_mut();
                                    if hm.len() > 8192 { hm.clear(); }
                                    hm.insert((sk, tc_id.to_string()), (tname.to_string(), code));
                                });
                            }
                            if tname == "ipython" || tname == "bash" || tname == "python" {
                                let code = tool_args_code(tname, Some(&args))
                                    .unwrap_or_else(|| value_to_display_string(&args));
                                let pv = crate::state::extract_code_assigned_vars(&code);
                                out.push(Block::CodeCell {
                                    code, status: "running".into(), duration: "--".into(),
                                    stdout: String::new(), result: String::new(), stderr: String::new(),
                                    internal_tools: Vec::new(), persistent_vars: pv,
                                });
                            } else {
                                let summary = if args.is_null() { String::new() } else {
                                    let s = value_to_display_string(&args);
                                    s.chars().take(160).collect::<String>()
                                };
                                if !summary.is_empty() {
                                    // Attach non-ipython tool summary onto a running cell's internal_tools if one is open.
                                    if let Some(Block::CodeCell { internal_tools, .. }) = out.last_mut() {
                                        internal_tools.push((tname.to_string(), summary));
                                    } else {
                                        out.push(Block::AssistantText { text: format!("[{}] {}", tname, summary) });
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(s) = m.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    out.push(Block::AssistantText { text: s.to_string() });
                }
            }
            let stop_reason = m
                .get("stopReason")
                .or_else(|| m.get("stop_reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let error_msg = m
                .get("errorMessage")
                .or_else(|| m.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(err_block) = crate::components::error_card::error_block_from_assistant_message(
                stop_reason,
                error_msg,
                has_tool_calls,
                time.clone(),
            ) {
                crate::components::error_card::push_error_card_dedup(out, err_block);
            }
        }
        "toolResult" => {
            let tname = m.get("toolName").and_then(Value::as_str).unwrap_or("");
            let is_error = m.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let details = m.get("details").cloned().unwrap_or(Value::Null);
            let content = m.get("content").cloned().unwrap_or(Value::Null);
            let stdout = details.get("stdout").and_then(Value::as_str).map(|s| s.to_string())
                .unwrap_or_else(|| if tname == "ipython" { String::new() } else { content_text(&content) });
            let stderr = details.get("stderr").and_then(Value::as_str).unwrap_or("").to_string();
            let raw_result = details.get("result").and_then(Value::as_str).map(|s| s.to_string())
                .or_else(|| details.get("resultRepr").and_then(Value::as_str).map(|s| s.to_string()))
                .unwrap_or_else(|| {
                    if tname == "ipython" && details.get("stdout").is_none() { content_text(&content) } else { String::new() }
                });
            let result_text = if tname == "ipython" {
                crate::protocol::dedup_code_cell_result(Some(raw_result), &stdout).unwrap_or_default()
            } else { raw_result };
            let duration_ms = details.get("durationMs").and_then(Value::as_f64).map(|d| d as u64);
            let dur_label = format_duration_ms(duration_ms);
            let status = if is_error || details.get("status").and_then(Value::as_str) == Some("error") { "error" } else { "ok" }.to_string();

            let tc_id_for_cell = m.get("toolCallId").and_then(Value::as_str).unwrap_or("");
            let cached_code = history_tool_code_lookup(slot_key, tc_id_for_cell, tname);
            let resolved_code = cached_code.as_ref().map(|(_, code)| code.clone()).unwrap_or_default();
            // Find the matching open tool cell: exact code match first, then most recent running cell.
            let is_py_tool = matches!(tname, "ipython" | "python" | "repl");
            let open_idx = if is_py_tool || tname == "bash" {
                if !resolved_code.is_empty() {
                    out.iter().rposition(|b| matches!(b, Block::CodeCell { status, code, .. } if status == "running" && code == &resolved_code))
                        .or_else(|| out.iter().rposition(|b| matches!(b, Block::CodeCell { status, .. } if status == "running")))
                } else {
                    out.iter().rposition(|b| matches!(b, Block::CodeCell { status, .. } if status == "running"))
                }
            } else { None };
            if let Some(ix) = open_idx {
                if let Block::CodeCell { code: cell_code, status: st, duration, stdout: so, result: rs, stderr: se, persistent_vars, .. } = &mut out[ix] {
                    *st = status;
                    if duration_ms.is_some() { *duration = dur_label.clone(); }
                    if !stdout.is_empty() {
                        if !so.is_empty() { so.push('\n'); }
                        so.push_str(&stdout);
                    }
                    if !stderr.is_empty() {
                        if !se.is_empty() { se.push('\n'); }
                        se.push_str(&stderr);
                    }
                    if !result_text.is_empty() {
                        rs.clear();
                        rs.push_str(&result_text);
                    }
                    // For non-ipython tools that produced error text without stdout/stderr, put content into stderr if error.
                    if tname != "ipython" && tname != "bash" && rs.is_empty() && so.is_empty() {
                        let t = content_text(&content);
                        if !t.is_empty() {
                            if *st == "error" { *se = t; } else { *rs = t; }
                        }
                    }
                    if !cell_code.is_empty() {
                        *persistent_vars = resolve_cell_persistent_vars(&extract_persistent_vars_from_value(&details), cell_code);
                    }
                }
            } else if (tname == "ipython" || tname == "bash" || is_error)
                && !(stdout.trim().is_empty() && stderr.trim().is_empty() && result_text.trim().is_empty() && !is_error)
            {
                let fallback_code = if !resolved_code.is_empty() { resolved_code } else {
                    let t = content_text(&content);
                    if is_error && !t.is_empty() { t.chars().take(120).collect::<String>() } else { String::new() }
                };
                out.push(Block::CodeCell {
                    code: fallback_code, status, duration: dur_label,
                    stdout, result: result_text, stderr, internal_tools: Vec::new(),
                    persistent_vars: Vec::new(),
                });
            } else {
                let t = content_text(&content);
                if !t.is_empty() && tname != "edit" {
                    // Summarize non-ipython tool output compactly.
                    let short: String = t.chars().take(200).collect();
                    out.push(Block::AssistantText { text: format!("[{}] {}", if tname.is_empty() { "tool" } else { tname }, short) });
                }
            }

            // Diffs from edit/write tools -> DiffCard.
            if let Some(diffs) = details.get("diffs").and_then(Value::as_array) {
                for d in diffs {
                    if let Some(dc) = diff_value_to_block(d, "") { out.push(dc); }
                }
            }
            if let Some(diff_str) = details.get("diff").and_then(Value::as_str) {
                if !diff_str.is_empty() {
                    let dv = json!({ "diff": diff_str });
                    if let Some(dc) = diff_value_to_block(&dv, "") { out.push(dc); }
                }
            }

            // Images from details.attachments (and image content parts) -> materialized ImageCard.
            let mut images: Vec<Value> = Vec::new();
            if let Some(arr) = details.get("attachments").and_then(Value::as_array) { images.extend(arr.iter().cloned()); }
            if let Some(arr) = content.as_array() {
                for c in arr {
                    if c.get("type").and_then(Value::as_str) == Some("image") { images.push(c.clone()); }
                }
            }
            push_image_values(out, &images, if tname.is_empty() { "Image output" } else { tname });

            // details.sentAgentMessages -> Block::AgentMessage (direction out)
            if let Some(sent) = details.get("sentAgentMessages").and_then(Value::as_array) {
                for sm in sent {
                    let body = sm.get("message").and_then(Value::as_str)
                        .or_else(|| sm.get("body").and_then(Value::as_str)).unwrap_or("").to_string();
                    if body.is_empty() { continue; }
                    let peer_name = sm.get("target").and_then(|t| t.get("sessionName")).and_then(Value::as_str)
                        .or_else(|| sm.get("peerName").and_then(Value::as_str)).unwrap_or("agent").to_string();
                    let peer_role = sm.get("receiverRole").and_then(Value::as_str)
                        .or_else(|| sm.get("peerRole").and_then(Value::as_str)).unwrap_or("sibling").to_string();
                    let peer_role = match peer_role.as_str() { "parent" | "child" | "sibling" => peer_role, _ => "sibling".into() };
                    let delivery = sm.get("deliveryStatus").and_then(Value::as_str).unwrap_or("sent").to_string();
                    let target_asid = sm.get("target").and_then(|t| t.get("activeSessionId")).and_then(Value::as_str).unwrap_or("");
                    let target_sid = sm.get("target").and_then(|t| t.get("sessionId")).and_then(Value::as_str).unwrap_or("");
                    let peer_idx = lookup.map(|l| l.find_index(&[target_asid, target_sid], &peer_name)).unwrap_or(usize::MAX);
                    out.push(Block::AgentMessage {
                        direction: "out".into(), peer_name, peer_role, peer_agent_idx: peer_idx,
                        label: "Sent agent message".into(), body, delivery, time: time.clone(),
                    });
                }
            }
        }
        _ => {
            if let Some(s) = m.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() { out.push(Block::AssistantText { text: s.to_string() }); }
            }
        }
    }
}

fn content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() { return s.to_string(); }
    if let Some(arr) = content.as_array() {
        let parts: Vec<&str> = arr.iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("text") || c.get("text").is_some())
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect();
        return parts.join("\n");
    }
    String::new()
}

/// Convert a full history payload (`{messages: [...]}` or raw array) into a Vec of Blocks.
pub fn convert_history_blocks(result: &Value) -> Vec<Block> {
    convert_history_blocks_with_lookup(result, None, None)
}

fn convert_history_blocks_with_lookup(result: &Value, lookup: Option<&SessionLookup>, slot_key: Option<&str>) -> Vec<Block> {
    convert_history_blocks_with_cell_ids(result, lookup, slot_key).0
}

fn convert_history_blocks_with_cell_ids(
    result: &Value,
    lookup: Option<&SessionLookup>,
    slot_key: Option<&str>,
) -> (Vec<Block>, HashMap<String, usize>) {
    let msgs: Vec<&Value> = if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else if let Some(arr) = result.get("messages").and_then(Value::as_array) {
        arr.iter().collect()
    } else {
        Vec::new()
    };
    let mut all_blocks: Vec<Block> = Vec::new();

    fn unwrap_inner(m: &Value) -> &Value {
        if m.get("role").is_some() { m } else if m.get("message").and_then(|x| x.get("role")).is_some() { &m["message"] } else { m }
    }
    let is_hidden_custom = |inner: &Value| -> bool {
        let role = inner.get("role").and_then(Value::as_str).unwrap_or("");
        let custom_type = inner.get("customType").and_then(Value::as_str).unwrap_or("");
        if is_internal_harness_custom_type(custom_type) { return true; }
        if role == "custom" || role == "system" {
            let ctext = content_text(&inner.get("content").cloned().unwrap_or(Value::Null));
            if is_internal_harness_note_text(&ctext) || is_internal_harness_note_text(&inner.get("text").and_then(Value::as_str).unwrap_or("")) {
                return true;
            }
        }
        let is_refine = custom_type == "refinement_outcome";
        (role == "custom" || (is_refine && role.is_empty())) && custom_type != "agent_message" && !is_refine && inner.get("display").and_then(Value::as_bool) != Some(true)
    };

    // Pass 1: index toolResults by toolCallId and toolCalls by id for exact pairing (independent of message adjacency).
    let mut tool_results_by_id: HashMap<String, &Value> = HashMap::new();
    let mut known_tool_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in &msgs {
        let inner = unwrap_inner(m);
        let role = inner.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "toolResult" {
            if let Some(tc_id) = inner.get("toolCallId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                tool_results_by_id.entry(tc_id.to_string()).or_insert(inner);
            }
        } else if role == "assistant" {
            if let Some(arr) = inner.get("content").and_then(Value::as_array) {
                for c in arr {
                    if matches!(c.get("type").and_then(Value::as_str), Some("toolCall" | "tool_call")) {
                        if let Some(id) = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            known_tool_call_ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
    }

    backfill_history_tool_codes(&msgs, slot_key);
    let mut consumed_tool_results: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut open_cell_by_tool_id: HashMap<String, usize> = HashMap::new();
    let mut hist_cell_by_tool_id: HashMap<String, usize> = HashMap::new();
    for m in &msgs {
        let inner = unwrap_inner(m);
        if is_hidden_custom(inner) { continue; }
        let role = inner.get("role").and_then(Value::as_str).unwrap_or("");

        if role == "assistant" {
            let mut has_tool_calls = false;
            if let Some(arr) = inner.get("content").and_then(Value::as_array) {
                for c in arr {
                    let ct = c.get("type").and_then(Value::as_str).unwrap_or("");
                    match ct {
                        "text" => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                            if !t.trim().is_empty() && !is_internal_harness_note_text(&t) {
                                all_blocks.push(Block::AssistantText { text: t });
                            }
                        }
                        "thinking" => {
                            let t = c.get("thinking").and_then(Value::as_str)
                                .or_else(|| c.get("text").and_then(Value::as_str)).unwrap_or("").to_string();
                            if !t.trim().is_empty() {
                                all_blocks.push(Block::Thinking { text: t });
                            }
                        }
                        "image" => {
                            push_image_values(&mut all_blocks, std::slice::from_ref(c), "Image output");
                        }
                        "toolCall" | "tool_call" => {
                            has_tool_calls = true;
                            let tc_id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let tname = c.get("name").and_then(Value::as_str)
                                .or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("tool");
                            let args = c.get("arguments").cloned().or_else(|| c.get("args").cloned()).unwrap_or(Value::Null);
                            if let Some(code) = tool_args_code(tname, Some(&args)) {
                                if !tc_id.is_empty() {
                                    if let Some(sk) = slot_key {
                                        remember_session_tool_code(sk, &tc_id, tname, Some(&args));
                                    }
                                    HISTORY_LAST_TOOL_CODE.with(|h| {
                                        let mut hm = h.borrow_mut();
                                        if hm.len() > 8192 { hm.clear(); }
                                        hm.insert((slot_key.unwrap_or("__default__").to_string(), tc_id.to_string()), (tname.to_string(), code));
                                    });
                                }
                            }
                            if tname == "ipython" || tname == "bash" || tname == "python" {
                                let code = tool_args_code(tname, Some(&args))
                                    .unwrap_or_else(|| value_to_display_string(&args));
                                let pv = crate::state::extract_code_assigned_vars(&code);
                                // If matching toolResult exists, pair immediately into one complete cell.
                                if let Some(tr) = tool_results_by_id.get(&tc_id) {
                                    let mut tmp: Vec<Block> = Vec::new();
                                    let seed = Block::CodeCell {
                                        code: code.clone(), status: "running".into(), duration: "--".into(),
                                        stdout: String::new(), result: String::new(), stderr: String::new(),
                                        internal_tools: Vec::new(), persistent_vars: pv.clone(),
                                    };
                                    tmp.push(seed);
                                    convert_history_message_into(tr, &mut tmp, lookup, slot_key);
                                    consumed_tool_results.insert(tc_id.clone());
                                    let cell_pos = all_blocks.len();
                                    for b in tmp {
                                        all_blocks.push(b);
                                    }
                                    if !tc_id.is_empty() && matches!(all_blocks.get(cell_pos), Some(Block::CodeCell { .. })) {
                                        hist_cell_by_tool_id.insert(tc_id.clone(), cell_pos);
                                    }
                                } else {
                                    let pos = all_blocks.len();
                                    all_blocks.push(Block::CodeCell {
                                        code, status: "running".into(), duration: "--".into(),
                                        stdout: String::new(), result: String::new(), stderr: String::new(),
                                        internal_tools: Vec::new(), persistent_vars: pv,
                                    });
                                    if !tc_id.is_empty() {
                                        open_cell_by_tool_id.insert(tc_id.clone(), pos);
                                        hist_cell_by_tool_id.insert(tc_id, pos);
                                    }
                                }
                            } else {
                                let summary = if args.is_null() { String::new() } else {
                                    let s = value_to_display_string(&args);
                                    s.chars().take(160).collect::<String>()
                                };
                                if !summary.is_empty() {
                                    if let Some(Block::CodeCell { internal_tools, .. }) = all_blocks.last_mut() {
                                        internal_tools.push((tname.to_string(), summary));
                                    } else {
                                        all_blocks.push(Block::AssistantText { text: format!("[{}] {}", tname, summary) });
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(s) = inner.get("content").and_then(Value::as_str) {
                if !s.trim().is_empty() && !is_internal_harness_note_text(s) {
                    all_blocks.push(Block::AssistantText { text: s.to_string() });
                }
            }
            let stop_reason = inner
                .get("stopReason")
                .or_else(|| inner.get("stop_reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let error_msg = inner
                .get("errorMessage")
                .or_else(|| inner.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let time = {
                let t = format_timestamp_label(inner);
                if t.is_empty() { format_timestamp_label(m) } else { t }
            };
            if let Some(err_block) = crate::components::error_card::error_block_from_assistant_message(
                stop_reason,
                error_msg,
                has_tool_calls,
                time,
            ) {
                crate::components::error_card::push_error_card_dedup(&mut all_blocks, err_block);
            }
            continue;
        }

        if role == "toolResult" {
            let tc_id = inner.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
            if !tc_id.is_empty() && consumed_tool_results.contains(&tc_id) {
                continue; // Already merged into the exact toolCall cell.
            }
            if !tc_id.is_empty() && known_tool_call_ids.contains(&tc_id) && !open_cell_by_tool_id.contains_key(&tc_id) {
                // Matched a non-ipython toolCall: emit compact summary / diffs / images without touching open python cells.
                let mut tmp: Vec<Block> = Vec::new();
                convert_history_message_into(inner, &mut tmp, lookup, slot_key);
                // Strip CodeCells (avoid merging into unrelated running cell); keep diffs/images/messages.
                all_blocks.extend(tmp.into_iter().filter(|b| !matches!(b, Block::CodeCell { .. })));
                consumed_tool_results.insert(tc_id);
                continue;
            }
            if !tc_id.is_empty() {
                if let Some(&ix) = open_cell_by_tool_id.get(&tc_id) {
                    if ix < all_blocks.len() {
                        // `convert_history_message_into` takes `&mut Vec<Block>` so run on a 1-cell vec and copy back:
                        let mut one = vec![all_blocks[ix].clone()];
                        // Find whether merge consumed it (status changed or len grew)
                        convert_history_message_into(inner, &mut one, lookup, slot_key);
                        all_blocks[ix] = one[0].clone();
                        consumed_tool_results.insert(tc_id.clone());
                        continue;
                    }
                }
            }
            let before_len = all_blocks.len();
            convert_history_message_into(inner, &mut all_blocks, lookup, slot_key);
            if !tc_id.is_empty() {
                if let Some(rel_ix) = all_blocks[before_len..].iter().position(|b| matches!(b, Block::CodeCell { .. })) {
                    hist_cell_by_tool_id.entry(tc_id).or_insert(before_len + rel_ix);
                }
            }
            continue;
        }

        let mut tmp: Vec<Block> = Vec::new();
        convert_history_message_into(inner, &mut tmp, lookup, slot_key);
        all_blocks.extend(tmp);
    }
    (all_blocks, hist_cell_by_tool_id)
}

/// Merge incoming CodeCell stdout/result into existing values without losing non-empty
/// output on partial updates, and strip any result text already rendered via stdout.
fn merge_code_cell_output_fields(
    prev_stdout: &str,
    prev_result: &str,
    stdout: Option<String>,
    result: Option<String>,
) -> (String, String) {
    let merged_stdout = match stdout.filter(|s| !s.trim().is_empty()) {
        Some(s) => {
            // Avoid duplicating when an update resends cumulative text we already hold.
            if prev_stdout.trim().is_empty() || prev_stdout.trim() == s.trim() || s.trim().starts_with(prev_stdout.trim()) {
                s
            } else if prev_stdout.trim().ends_with(s.trim()) {
                prev_stdout.to_string()
            } else {
                s
            }
        }
        None => prev_stdout.to_string(),
    };
    let merged_result = result
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| prev_result.to_string());
    let clean_result = crate::protocol::dedup_code_cell_result(Some(merged_result), &merged_stdout)
        .unwrap_or_default();
    (merged_stdout, clean_result)
}

fn apply_message_block(blocks: &mut Vec<Block>, b: MessageBlock, lookup: &SessionLookup) {
    match b {
        MessageBlock::UserText { text, .. } => {
            let already = matches!(blocks.last(), Some(Block::UserText { text: t, .. }) if t == &text);
            if !already && !text.trim().is_empty() && !is_internal_harness_note_text(&text) {
                blocks.push(Block::UserText { text, time: now_time_label() });
            }
        }
        MessageBlock::AssistantText { text } => {
            if !text.is_empty() && !is_internal_harness_note_text(&text) { blocks.push(Block::AssistantText { text }); }
        }
        MessageBlock::AgentMessage { direction, peer_name, peer_role, peer_session_id, body, delivery, time } => {
            let peer_idx = lookup.find_index(&[&peer_session_id], &peer_name);
            blocks.push(Block::AgentMessage {
                direction, peer_name, peer_role, peer_agent_idx: peer_idx,
                label: "Agent".into(), body, delivery, time,
            });
        }
        MessageBlock::Spawn { child_session_id, child_name, task } => {
            let child_idx = lookup.find_index(&[&child_session_id], &child_name);
            let model = lookup.model_for(child_idx, &child_session_id);
            if let Some(existing) = blocks.iter_mut().rev().find(|b| matches!(b, Block::Spawn { child_name: cn, .. } if cn == &child_name)) {
                if let Block::Spawn { child_agent_idx: ca, model: cm, task: tb, .. } = existing {
                    *ca = child_idx;
                    if !model.is_empty() { *cm = model; }
                    if tb.is_empty() && !task.is_empty() { *tb = task; }
                }
            } else {
                blocks.push(Block::Spawn { child_name, child_agent_idx: child_idx, task, model });
            }
        }
        MessageBlock::CodeCell { code, status, duration_ms, result, stdout, stderr, persistent_vars, .. } => {
            let dur = format_duration_ms(duration_ms);
            let pv = resolve_cell_persistent_vars(&persistent_vars, &code);
            let (so_m, rs_m) = merge_code_cell_output_fields("", "", stdout, result);
            blocks.push(Block::CodeCell {
                code, status, duration: dur,
                stdout: so_m, result: rs_m,
                stderr: stderr.unwrap_or_default(), internal_tools: Vec::new(),
                persistent_vars: pv,
            });
        }
        MessageBlock::ImageCard { path: Some(p), caption, width, height, .. } => {
            let dims = match (width, height) { (Some(w), Some(h)) => format!("{}x{}", w, h), _ => String::new() };
            push_unique_image_card(blocks, p, caption, dims);
        }
        MessageBlock::ImageCard { data_base64: Some(d), mime_type, caption, .. } => {
            if let Some(p) = materialize_base64_image(&mime_type, &d) {
                push_unique_image_card(blocks, p.to_string_lossy().to_string(), caption, mime_type);
            }
        }
        MessageBlock::DiffCard { file, adds, dels, lines } => {
            let dl = lines.into_iter().map(|l| split_diff_line(&l)).collect();
            blocks.push(Block::DiffCard { file, adds: adds as usize, dels: dels as usize, lines: dl });
        }
        MessageBlock::Refinement { summary, scope, edits, time } => {
            let dup = matches!(blocks.last(), Some(Block::Refinement { summary: prev_s, edits: prev_e, .. }) if prev_s == &summary && prev_e == &edits);
            if !dup {
                blocks.push(Block::Refinement { summary, scope, edits, time });
            }
        }
        MessageBlock::ErrorCard { kind, title, message, detail, time } => {
            let eff_time = if time.trim().is_empty() { now_time_label() } else { time };
            crate::components::error_card::push_error_card_dedup(
                blocks,
                Block::ErrorCard { kind, title, message, detail, time: eff_time },
            );
        }
        _ => {}
    }
}

fn push_dedup_tool_images(blocks: &mut Vec<Block>, images: &[crate::protocol::ImageAttachment]) {
    for im in images {
        let vals: Vec<Value> = serde_json::to_value(im).ok().into_iter().collect();
        push_image_values(blocks, &vals, "Tool image");
    }
}



fn history_tool_code_lookup(slot_key: Option<&str>, tc_id: &str, _tool_name: &str) -> Option<(String, String)> {
    if let Some(key) = slot_key {
        if let Some(pair) = session_cached_tool_code(key, tc_id) {
            return Some(pair);
        }
    }
    // Also check thread-local fallback keyed by toolCallId for single-message conversions.
    let from_last = HISTORY_LAST_TOOL_CODE.with(|c| {
        c.borrow().get(&(slot_key.unwrap_or("__default__").to_string(), tc_id.to_string())).cloned()
    });
    if from_last.is_some() { return from_last; }
    global_cached_tool_code_by_id(tc_id)
        .or_else(|| crate::protocol::cached_tool_code_for_tool_id(tc_id))
        .map(|c| (String::new(), c))
}

thread_local! {
    static HISTORY_LAST_TOOL_CODE: std::cell::RefCell<HashMap<(String, String), (String, String)>> =
        std::cell::RefCell::new(HashMap::new());
}

fn tool_args_code(tool_name: &str, args: Option<&Value>) -> Option<String> {
    crate::protocol::extract_tool_code_str(tool_name, args)
}

fn remember_tool_code_in_map(map: &mut HashMap<String, (String, String)>, tool_call_id: &str, tool_name: &str, args: Option<&Value>) {
    if tool_call_id.is_empty() { return; }
    if let Some(code) = tool_args_code(tool_name, args) {
        if map.len() >= 4096 && !map.contains_key(tool_call_id) {
            map.clear();
        }
        map.insert(tool_call_id.to_string(), (tool_name.to_string(), code));
    }
}

fn remember_tool_code(app: &PrimeAgentApp, tool_call_id: &str, tool_name: &str, args: Option<&Value>) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    if let Ok(mut map) = ctrl.tool_code_by_id.lock() {
        remember_tool_code_in_map(&mut map, tool_call_id, tool_name, args);
    }
}

fn lookup_cached_tool_code_opt(app: Option<&PrimeAgentApp>, tool_call_id: &str) -> Option<(String, String)> {
    app.and_then(|a| lookup_cached_tool_code(a, tool_call_id))
}

fn lookup_cached_tool_code(app: &PrimeAgentApp, tool_call_id: &str) -> Option<(String, String)> {
    if tool_call_id.is_empty() { return None; }
    app.bridge.as_ref().and_then(|ctrl| {
        ctrl.tool_code_by_id.lock().ok().and_then(|m| m.get(tool_call_id).cloned())
    })
}

fn clear_tool_code_cache_for_slot(app: &PrimeAgentApp, slot_idx: usize) {
    let sids = slot_known_ids(app, slot_idx);
    LIVE_TOOL_CELL_MAP.with(|m| {
        let mut g = m.borrow_mut();
        g.retain(|(k, _), _| !sids.iter().any(|s| s == k));
    });
    LIVE_TOOL_CARD_MAP.with(|m| {
        let mut g = m.borrow_mut();
        g.retain(|(k, _), _| !sids.iter().any(|s| s == k));
    });
    STREAM_OPEN_BLOCKS.with(|m| {
        let mut g = m.borrow_mut();
        for s in &sids { g.remove(s); }
    });
    STREAM_TURN_START_IDX.with(|m| {
        let mut g = m.borrow_mut();
        for s in &sids { g.remove(s); }
    });
}

fn backfill_history_tool_codes(msgs: &[&Value], slot_key: Option<&str>) {
    // Seed from assistant toolCall args in this history batch so toolResult cells get exact code.
    let mut found: Vec<(String, String, String)> = Vec::new();
    for m in msgs {
        let inner = if m.get("role").is_some() { *m } else if m.get("message").and_then(|x| x.get("role")).is_some() { &m["message"] } else { *m };
        if inner.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(arr) = inner.get("content").and_then(Value::as_array) {
                for c in arr {
                    if matches!(c.get("type").and_then(Value::as_str), Some("toolCall" | "tool_call")) {
                        let tc_id = c.get("id").and_then(Value::as_str).unwrap_or("");
                        let tname = c.get("name").and_then(Value::as_str).or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("tool");
                        let args = c.get("arguments").or_else(|| c.get("args"));
                        if let Some(code) = tool_args_code(tname, args) {
                            found.push((tc_id.to_string(), tname.to_string(), code));
                        }
                    }
                }
            }
        }
    }
    if found.is_empty() { return; }
    if let Some(key) = slot_key {
        for (id, tn, code) in &found {
            if !id.is_empty() {
                insert_session_tool_code(key, id, tn, code);
            }
        }
    }
}

thread_local! {
    /// Session-scoped toolCallId -> (toolName, code) fallback cache for history conversion and
    /// unit calls that run without a BridgeController.
    static TOOL_CODE_BY_SESSION: std::cell::RefCell<HashMap<String, HashMap<String, (String, String)>>> =
        std::cell::RefCell::new(HashMap::new());
    /// Global toolCallId -> code fallback so session_key / conv_key / active-vs-persistent id
    /// mismatches never prevent finding code already observed on this thread.
    static TOOL_CODE_BY_ID_GLOBAL: std::cell::RefCell<HashMap<String, String>> =
        std::cell::RefCell::new(HashMap::new());
}

fn remember_global_tool_code_by_id(tool_call_id: &str, code: &str) {
    if tool_call_id.is_empty() || code.trim().is_empty() { return; }
    TOOL_CODE_BY_ID_GLOBAL.with(|m| {
        let mut g = m.borrow_mut();
        if g.len() > 8192 { g.clear(); }
        g.insert(tool_call_id.to_string(), code.to_string());
    });
}

fn global_cached_tool_code_by_id(tool_call_id: &str) -> Option<String> {
    if tool_call_id.is_empty() { return None; }
    TOOL_CODE_BY_ID_GLOBAL.with(|m| m.borrow().get(tool_call_id).cloned())
        .filter(|s| !s.trim().is_empty())
}

fn session_cached_tool_code(session_key: &str, tool_call_id: &str) -> Option<(String, String)> {
    if tool_call_id.is_empty() { return None; }
    let local = TOOL_CODE_BY_SESSION.with(|c| {
        c.borrow().get(session_key).and_then(|m| m.get(tool_call_id).cloned())
    }).filter(|(_, code)| !code.trim().is_empty());
    if local.is_some() { return local; }
    global_cached_tool_code_by_id(tool_call_id)
        .or_else(|| crate::protocol::cached_tool_code_for_tool_id(tool_call_id))
        .map(|c| (String::new(), c))
}

fn insert_session_tool_code(session_key: &str, tool_call_id: &str, tool_name: &str, code: &str) {
    if tool_call_id.is_empty() || code.trim().is_empty() { return; }
    remember_global_tool_code_by_id(tool_call_id, code);
    TOOL_CODE_BY_SESSION.with(|c| {
        let mut cm = c.borrow_mut();
        if cm.len() > 64 && !cm.contains_key(session_key) { cm.clear(); }
        let map = cm.entry(session_key.to_string()).or_default();
        if map.len() > 4096 && !map.contains_key(tool_call_id) { map.clear(); }
        map.insert(tool_call_id.to_string(), (tool_name.to_string(), code.to_string()));
    });
}

fn remember_session_tool_code(session_key: &str, tool_call_id: &str, tool_name: &str, args: Option<&Value>) {
    if tool_call_id.is_empty() { return; }
    if let Some(code) = tool_args_code(tool_name, args) {
        insert_session_tool_code(session_key, tool_call_id, tool_name, &code);
    }
}

fn summarize_args_fallback(a: &Value) -> String {
    match a {
        Value::String(s) => s.chars().take(120).collect(),
        other => {
            let s = serde_json::to_string(other).unwrap_or_default();
            s.chars().take(120).collect()
        }
    }
}

fn short_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

thread_local! {
    static TOOL_SEEN_IMAGE_PATHS: std::cell::RefCell<HashMap<(String, String), std::collections::HashSet<String>>> =
        std::cell::RefCell::new(HashMap::new());
}

fn filter_tool_images_not_seen_for_tool(
    session_key: &str,
    tool_call_id: &str,
    status: &str,
    images: &[crate::protocol::ImageAttachment],
) -> Vec<crate::protocol::ImageAttachment> {
    if images.is_empty() {
        return Vec::new();
    }
    let key = (session_key.to_string(), tool_call_id.to_string());
    TOOL_SEEN_IMAGE_PATHS.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 1024 {
            map.clear();
        }
        let seen = map.entry(key).or_default();
        if status == "running" {
            seen.clear();
        }
        let mut fresh = Vec::new();
        for im in images {
            let mut probe: Vec<Block> = Vec::new();
            let vals: Vec<Value> = serde_json::to_value(im).ok().into_iter().collect();
            push_image_values(&mut probe, &vals, "");
            let paths: Vec<String> = probe
                .iter()
                .filter_map(|b| match b {
                    Block::ImageCard { path, .. } => Some(normalized_block_image_path(path)),
                    _ => None,
                })
                .collect();
            if paths.iter().any(|p| seen.contains(p)) {
                continue;
            }
            for p in paths {
                seen.insert(p);
            }
            fresh.push(im.clone());
        }
        fresh
    })
}

fn apply_protocol_updates(
    session_key: &str,
    session: &mut AgentSessionData,
    updates: Vec<ProtocolUpdate>,
    lookup: &SessionLookup,
) {
    let mut last_tool_idx: Option<usize> = None;
    for u in updates {
        match u {
            ProtocolUpdate::AssistantMessageStart => {
                // Close any open streaming block; record start index of this assistant turn.
                reset_stream_open_block(session_key);
                set_stream_turn_start_idx(session_key, session.blocks.len());
            }
            ProtocolUpdate::ReconcileAssistantMessage { texts, thinkings } => {
                reconcile_assistant_message_blocks(session_key, &mut session.blocks, &texts, &thinkings);
            }
            ProtocolUpdate::AssistantMessageEnd => {
                // Close any open streaming block; never append onto prior message content.
                reset_stream_open_block(session_key);
            }
            ProtocolUpdate::AppendText { text } => {
                if is_internal_harness_note_text(&text) { continue; }
                append_stream_block(session_key, &mut session.blocks, &text, false, 0);
            }
            ProtocolUpdate::AppendTextWithIndex { text, content_index } => {
                if is_internal_harness_note_text(&text) { continue; }
                append_stream_block(session_key, &mut session.blocks, &text, false, content_index);
            }
            ProtocolUpdate::AppendThinking { text, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, &mut session.blocks, &text, true, 0);
                }
            }
            ProtocolUpdate::AppendThinkingWithIndex { text, content_index, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, &mut session.blocks, &text, true, content_index);
                }
            }
            ProtocolUpdate::AppendBlock { block } => apply_message_block(&mut session.blocks, block, lookup),
            ProtocolUpdate::AgentMessage { block } => apply_message_block(&mut session.blocks, block, lookup),
            ProtocolUpdate::AppendImage { image } => {
                let v = serde_json::to_value(&image).unwrap_or(Value::Null);
                push_image_values(&mut session.blocks, &[v], "Attachment");
            }
            ProtocolUpdate::UpsertTool { tool_call_id, name, summary, args, output, is_error, status, code_block, images } => {
                let map_key: (String, String) = (session_key.to_string(), tool_call_id.clone());
                let images = filter_tool_images_not_seen_for_tool(session_key, &tool_call_id, &status, &images);

                if let Some(cb) = code_block {
                    match cb {
                        MessageBlock::CodeCell { mut code, status: cs, duration_ms, result, stdout, stderr, persistent_vars, .. } => {
                            if code.is_empty() && !tool_call_id.is_empty() {
                                if let Some((_, cached)) = session_cached_tool_code(session_key, &tool_call_id) {
                                    code = cached;
                                }
                            }
                            let mapped = if !tool_call_id.is_empty() {
                                LIVE_TOOL_CELL_MAP.with(|m| m.borrow().get(&map_key).copied())
                                    .filter(|&ix| ix < session.blocks.len() && matches!(session.blocks[ix], Block::CodeCell { .. }))
                            } else { None };
                            // Also match an existing CodeCell with same code whose map entry was cleared or history-loaded.
                            let existing = mapped.or_else(|| {
                                session.blocks.iter().enumerate().rev().find_map(|(ix, b)| match b {
                                    Block::CodeCell { code: c, status: st, .. } if st == "running" => {
                                        let already_mapped = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().iter().any(|(k, v)| k.0 == session_key && *v == ix));
                                        if !already_mapped && !code.is_empty() && c.as_str() == code.as_str() { Some(ix) } else { None }
                                    }
                                    _ => None,
                                })
                            }).or_else(|| {
                                // Supplement-only completion (`code` empty, no args) after a cell was already closed:
                                // merge into a recent CodeCell that shows the same stdout instead of pushing a blank-code duplicate card.
                                if code.trim().is_empty() {
                                    if let Some(so_ref) = stdout.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                        return session.blocks.iter().enumerate().rev().take(4).find_map(|(ix, b)| match b {
                                            Block::CodeCell { stdout: existing_so, .. } if existing_so.trim() == so_ref => Some(ix),
                                            _ => None,
                                        });
                                    }
                                }
                                None
                            });
                            let target_ix = existing.unwrap_or(session.blocks.len());
                            if !tool_call_id.is_empty() {
                                LIVE_TOOL_CELL_MAP.with(|m| m.borrow_mut().insert(map_key.clone(), target_ix));
                            }
                            if !code.is_empty() { remember_global_tool_code_by_id(&tool_call_id, &code); }
                            let prev_status = existing.map(|ix| match &session.blocks[ix] { Block::CodeCell { status: pst, .. } => pst.clone(), _ => String::new() }).unwrap_or_default();
                            let eff_status = if cs == "running" && (prev_status == "ok" || prev_status == "error") { prev_status } else { cs.clone() };
                            let prev_dur = existing.map(|ix| match &session.blocks[ix] { Block::CodeCell { duration, .. } => duration.clone(), _ => String::new() }).unwrap_or_default();
                            let dur = if duration_ms.is_some() { format_duration_ms(duration_ms) }
                                else if cs == "running" && !prev_dur.is_empty() { prev_dur }
                                else { format_duration_ms(None) };
                            let pv = resolve_cell_persistent_vars(&persistent_vars, &code);
                            let (prev_so, prev_rs) = existing.map(|ix| match &session.blocks[ix] {
                                Block::CodeCell { stdout: pso, result: prs, .. } => (pso.as_str(), prs.as_str()),
                                _ => ("", ""),
                            }).unwrap_or(("", ""));
                            let (so_m, rs_m) = merge_code_cell_output_fields(prev_so, prev_rs, stdout, result);
                            let cell = Block::CodeCell {
                                code: if code.trim().is_empty() { existing.map(|ix| match &session.blocks[ix] { Block::CodeCell { code: oc, .. } => oc.clone(), _ => String::new() }).unwrap_or_default() } else { code },
                                status: eff_status,
                                duration: dur,
                                stdout: so_m, result: rs_m,
                                stderr: stderr.unwrap_or_default(), internal_tools: Vec::new(),
                                persistent_vars: pv,
                            };
                            if let Some(ix) = existing { session.blocks[ix] = cell; } else { session.blocks.push(cell); }
                            last_tool_idx = Some(target_ix);
                            if !images.is_empty() {
                                // Only push images when they are not already on a prior ImageCard for this tool (dedup by path or base64).
                                push_dedup_tool_images(&mut session.blocks, &images);
                            }
                        }
                        other => {
                            if last_tool_idx.is_none() { apply_message_block(&mut session.blocks, other, lookup); }
                        }
                    }
                } else {
                    // Non-CodeCell tool result/update: pair with an existing CodeCell mapped to this toolCallId
                    // or an unmapped running CodeCell (covers RichValue dict results where details.result is missing).
                    let mut cell_ix = if !tool_call_id.is_empty() {
                        LIVE_TOOL_CELL_MAP.with(|m| m.borrow().get(&map_key).copied())
                            .filter(|&ix| ix < session.blocks.len() && matches!(session.blocks[ix], Block::CodeCell { .. }))
                    } else { None };
                    if cell_ix.is_none() && status != "running" {
                        let arg_code = args.as_ref().and_then(|a| a.get("code")).and_then(Value::as_str).filter(|s| !s.is_empty());
                        let unmapped_running: Vec<usize> = session.blocks.iter().enumerate().filter_map(|(ix, b)| match b {
                            Block::CodeCell { status: st, .. } if st == "running" => {
                                let already_mapped = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().iter().any(|(k, v)| k.0 == session_key && *v == ix));
                                if !already_mapped { Some(ix) } else { None }
                            }
                            _ => None,
                        }).collect();
                        cell_ix = if let Some(ac) = arg_code {
                            unmapped_running.iter().copied().find(|&ix| matches!(&session.blocks[ix], Block::CodeCell { code: c, .. } if c == ac))
                        } else if unmapped_running.len() == 1 {
                            unmapped_running.first().copied()
                        } else {
                            None
                        };
                    }
                    if let Some(ix) = cell_ix {
                        let cached_for_ix = session_cached_tool_code(session_key, &tool_call_id).map(|(_, c)| c)
                            .or_else(|| global_cached_tool_code_by_id(&tool_call_id))
                            .or_else(|| crate::protocol::cached_tool_code_for_tool_id(&tool_call_id))
                            .filter(|c| !c.trim().is_empty());
                        if let Block::CodeCell { code: cell_code_ref, status: st, duration, result: rs, stdout: _so, stderr: se, persistent_vars: pv_ref, .. } = &mut session.blocks[ix] {
                            if cell_code_ref.trim().is_empty() {
                                if let Some(cc) = cached_for_ix {
                                    if pv_ref.is_empty() { *pv_ref = resolve_cell_persistent_vars(&[], &cc); }
                                    *cell_code_ref = cc;
                                }
                            }
                            *st = if status == "running" { st.clone() } else { status.clone() };
                            if status != "running" && (duration.is_empty() || duration == "..." || duration == "--") {
                                *duration = format_duration_ms(None);
                            }
                            if let Some(out_txt) = output.as_deref().filter(|s| !s.trim().is_empty()) {
                                if _so.trim().is_empty() && (status == "running" || !is_error) {
                                    // Pure print/stdout payload with no separate result field: keep stdout populated, avoid duplicating in result.
                                    if rs.is_empty() {
                                        *_so = out_txt.to_string();
                                    } else {
                                        *rs = out_txt.to_string();
                                    }
                                } else if let Some(dedup) = crate::protocol::dedup_code_cell_result(Some(out_txt.to_string()), _so) {
                                    *rs = dedup;
                                }
                            }
                            if rs.trim() == _so.trim() && !_so.trim().is_empty() {
                                rs.clear();
                            }
                            if is_error && !rs.is_empty() && !se.contains(rs.as_str()) {
                                *se = rs.clone();
                            }
                        }
                        if !tool_call_id.is_empty() {
                            LIVE_TOOL_CELL_MAP.with(|m| m.borrow_mut().insert(map_key.clone(), ix));
                        }
                        if !images.is_empty() {
                            push_dedup_tool_images(&mut session.blocks, &images);
                        }
                    } else {
                        // Generic non-python tool: render/update a compact tool card block so tool_execution_end
                        // with code_block: None still updates visible state instead of being silently dropped.
                        let mut summary = summary;
                        if summary.is_empty() {
                            if let Some(a) = &args { summary = summarize_args_fallback(a); }
                        }
                        let body_text = output.clone().unwrap_or_else(|| summary.clone());
                        let label = if tool_call_id.is_empty() { name.clone() } else { format!("{} [{}]", name, short_chars(&tool_call_id, 8)) };
                        let text = if status == "running" {
                            format!("[tool running] {}", short_chars(&summary, 120))
                        } else if is_error || status == "error" {
                            format!("[{}] {}", label, body_text)
                        } else {
                            format!("[{}] {}", if name.is_empty() { "tool" } else { name.as_str() }, short_chars(&body_text, 200))
                        };
                        if !text.is_empty() {
                            let mapped_card = if !tool_call_id.is_empty() {
                                LIVE_TOOL_CARD_MAP.with(|m| m.borrow().get(&map_key).cloned())
                                    .filter(|(ix, _)| *ix < session.blocks.len() && matches!(session.blocks[*ix], Block::AssistantText { .. }))
                            } else { None };
                            if let Some((ix, _)) = mapped_card {
                                if let Block::AssistantText { text: cur } = &mut session.blocks[ix] {
                                    *cur = text;
                                }
                            } else {
                                let pos = session.blocks.len();
                                session.blocks.push(Block::AssistantText { text: text.clone() });
                                if !tool_call_id.is_empty() {
                                    LIVE_TOOL_CARD_MAP.with(|m| m.borrow_mut().insert(map_key, (pos, text)));
                                }
                            }
                        }
                        if !images.is_empty() {
                            push_dedup_tool_images(&mut session.blocks, &images);
                        }
                    }
                }
            }
            ProtocolUpdate::UpdateStats { context_percent, reset_context_percent, is_streaming } => {
                if let Some(pct) = context_percent {
                    session.set_context_percent(Some(pct as f64));
                } else if reset_context_percent {
                    session.set_context_percent(None);
                }
                if let Some(streaming) = is_streaming {
                    session.status = if streaming { AgentStatus::Running } else { AgentStatus::Idle };
                }
            }
            ProtocolUpdate::ClearStreaming => {
                session.status = AgentStatus::Idle;
                clear_stream_turn_start_idx(session_key);
            }
            ProtocolUpdate::SessionInfo { info } => {
                if !info.model.is_empty() { session.model = info.model; }
                if let Some(cp) = info.context_percent {
                    session.set_context_percent(Some(cp as f64));
                }
                session.status = if info.is_streaming { AgentStatus::Running } else { AgentStatus::Idle };
            }
            ProtocolUpdate::StatusNotice { level, message } => {
                if let Some(err_block) = crate::components::error_card::error_block_from_notice(
                    &level,
                    None,
                    &message,
                    now_time_label(),
                ) {
                    crate::components::error_card::push_error_card_dedup(&mut session.blocks, err_block);
                }
            }
            ProtocolUpdate::SpawnChild { child_session_id, child_name, task, .. } => {
                // Topology polls (roster / child updates) emit SpawnChild repeatedly; never insert new cards into chat from polls.
                // Only update metadata on an existing Spawn card (spawn cards come from real tool call blocks via MessageBlock::Spawn).
                let child_idx = lookup.find_index(&[&child_session_id], &child_name);
                let model = lookup.model_for(child_idx, &child_session_id);
                if let Some(b) = session.blocks.iter_mut().rev().find(|b| matches!(b, Block::Spawn { child_name: cn, .. } if cn == &child_name)) {
                    if let Block::Spawn { child_agent_idx: ca, model: cm, task: tb, .. } = b {
                        if *ca == usize::MAX { *ca = child_idx; }
                        if !model.is_empty() { *cm = model; }
                        if tb.is_empty() { if let Some(t) = task.as_deref() { if !t.is_empty() { *tb = t.to_string(); } } }
                    }
                }
            }
            _ => {}
        }
    }
}


fn reconcile_assistant_message_blocks(
    session_key: &str,
    blocks: &mut Vec<Block>,
    texts: &[String],
    thinkings: &[String],
) {
    let clean_texts: Vec<&str> = texts
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && !is_internal_harness_note_text(t))
        .collect();
    let clean_thinkings: Vec<&str> = thinkings
        .iter()
        .map(String::as_str)
        .filter(|t| !t.trim().is_empty())
        .collect();
    if clean_texts.is_empty() && clean_thinkings.is_empty() {
        return;
    }

    let open_idx_opt = STREAM_OPEN_BLOCKS.with(|m| {
        m.borrow()
            .get(session_key)
            .map(|o| o.block_idx)
            .filter(|&ix| ix < blocks.len())
    });

    let start_idx = match STREAM_TURN_START_IDX
        .with(|m| m.borrow().get(session_key).copied())
        .filter(|&ix| ix <= blocks.len())
    {
        Some(ix) => ix,
        None => {
            let Some(mut ix) = open_idx_opt else {
                return;
            };
            while ix > 0
                && matches!(
                    blocks[ix - 1],
                    Block::AssistantText { .. } | Block::Thinking { .. }
                )
            {
                ix -= 1;
            }
            ix
        }
    };

    if start_idx >= blocks.len() {
        return;
    }

    // Reconcile only the latest contiguous Thinking/AssistantText run inside
    // `start_idx..blocks.len()`, never crossing or touching tool/code/user blocks.
    let mut run_end = blocks.len();
    while run_end > start_idx
        && !matches!(
            blocks[run_end - 1],
            Block::AssistantText { .. } | Block::Thinking { .. }
        )
    {
        run_end -= 1;
    }
    if run_end <= start_idx {
        return;
    }
    let mut run_start = run_end;
    while run_start > start_idx
        && matches!(
            blocks[run_start - 1],
            Block::AssistantText { .. } | Block::Thinking { .. }
        )
    {
        run_start -= 1;
    }

    let mut text_indices: Vec<usize> = Vec::new();
    let mut thinking_indices: Vec<usize> = Vec::new();
    for ix in run_start..run_end {
        match &blocks[ix] {
            Block::AssistantText { .. } => text_indices.push(ix),
            Block::Thinking { .. } => thinking_indices.push(ix),
            _ => {}
        }
    }

    // Only collapse duplicate split blocks when this run is at the tail of `blocks`
    // so existing LIVE_TOOL_CELL_MAP / LIVE_TOOL_CARD_MAP indices after the run are never shifted.
    let can_collapse_tail = run_end == blocks.len();
    let mut to_remove: Vec<usize> = Vec::new();
    let mut mutated = false;

    if !clean_texts.is_empty() && !text_indices.is_empty() {
        let final_text = clean_texts.join("\n\n");
        let first_ix = text_indices[0];
        if let Block::AssistantText { text } = &mut blocks[first_ix] {
            if *text != final_text {
                *text = final_text;
                mutated = true;
            }
        }
        if can_collapse_tail && text_indices.len() > 1 {
            to_remove.extend_from_slice(&text_indices[1..]);
            mutated = true;
        }
    }

    if !clean_thinkings.is_empty() && !thinking_indices.is_empty() {
        let final_thinking = clean_thinkings.join("\n\n");
        let first_ix = thinking_indices[0];
        if let Block::Thinking { text } = &mut blocks[first_ix] {
            if *text != final_thinking {
                *text = final_thinking;
                mutated = true;
            }
        }
        if can_collapse_tail && thinking_indices.len() > 1 {
            to_remove.extend_from_slice(&thinking_indices[1..]);
            mutated = true;
        }
    }

    if !to_remove.is_empty() {
        to_remove.sort_unstable_by(|a, b| b.cmp(a));
        to_remove.dedup();
        for ix in to_remove {
            if ix < blocks.len() {
                blocks.remove(ix);
            }
        }
    }

    if mutated {
        STREAM_OPEN_BLOCKS.with(|m| {
            m.borrow_mut().remove(session_key);
        });
    }
}

fn append_stream_block(
    session_key: &str,
    blocks: &mut Vec<Block>,
    text: &str,
    is_thinking: bool,
    content_index: usize,
) {
    let mut created_idx: Option<usize> = None;
    STREAM_OPEN_BLOCKS.with(|m| {
        let Ok(mut map) = m.try_borrow_mut() else { return; };
        let open = map.get(session_key);
        let valid = open.and_then(|o| {
            if o.is_thinking != is_thinking || o.content_index != content_index || o.block_idx >= blocks.len() {
                return None;
            }
            let cur_len = match &blocks[o.block_idx] {
                Block::Thinking { text: t } if is_thinking => t.len(),
                Block::AssistantText { text: t } if !is_thinking => t.len(),
                _ => return None,
            };
            // If another path (e.g. history load) replaced/truncated the block, do not append to it.
            if cur_len != o.expected_len { return None; }
            Some(o.block_idx)
        });
        let block_idx = match valid {
            Some(ix) => {
                match &mut blocks[ix] {
                    Block::Thinking { text: t } => t.push_str(text),
                    Block::AssistantText { text: t } => t.push_str(text),
                    _ => {}
                }
                ix
            }
            None => {
                blocks.push(if is_thinking {
                    Block::Thinking { text: text.to_string() }
                } else {
                    Block::AssistantText { text: text.to_string() }
                });
                let idx = blocks.len() - 1;
                created_idx = Some(idx);
                idx
            }
        };
        let new_len = match &blocks[block_idx] {
            Block::Thinking { text: t } | Block::AssistantText { text: t } => t.len(),
            _ => 0,
        };
        map.insert(session_key.to_string(), StreamOpenBlock {
            is_thinking,
            content_index,
            block_idx,
            expected_len: new_len,
        });
    });
    if let Some(ix) = created_idx {
        ensure_stream_turn_start_idx(session_key, ix);
    }
}

#[derive(Clone)]
struct SessionLookupEntry {
    active_sid: String,
    session_id: String,
    name: String,
    model: String,
}

#[derive(Default, Clone)]
struct SessionLookup {
    entries: Vec<SessionLookupEntry>,
    extra_sids: Vec<(String, String)>, // (any known sessionId, activeSessionId)
    extra_models: HashMap<String, String>, // activeSessionId -> model label
}

impl SessionLookup {
    fn from_app(app: &PrimeAgentApp) -> Self {
        let mut entries = Vec::with_capacity(app.sessions.len());
        for (i, s) in app.sessions.iter().enumerate() {
            let active_sid = active_session_id_for_slot(app, i).unwrap_or_default();
            let psid = app.bridge.as_ref().and_then(|b| b.persistent_session_id_for(i)).unwrap_or_default();
            entries.push(SessionLookupEntry {
                active_sid,
                session_id: psid,
                name: s.name.clone(),
                model: s.model.clone(),
            });
        }
        let mut extra_sids = Vec::new();
        for (k, &i) in app.session_id_to_index.iter() {
            if i < entries.len() {
                extra_sids.push((k.clone(), entries[i].active_sid.clone()));
            }
        }
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(aliases) = ctrl.session_alias_ids.lock() {
                for (k, v) in aliases.iter() {
                    extra_sids.push((k.clone(), v.clone()));
                }
            }
        }
        let mut extra_models = HashMap::new();
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                for (asid, item) in cache.iter() {
                    let sids = item.get("sessionId").and_then(Value::as_str).unwrap_or("");
                    if !sids.is_empty() {
                        extra_sids.push((sids.to_string(), asid.clone()));
                        for e in entries.iter_mut() {
                            if e.active_sid.as_str() == asid.as_str() && e.session_id.is_empty() {
                                e.session_id = sids.to_string();
                            }
                        }
                    }
                    if let Some(m) = crate::mock::extract_model_label(item.get("model")) {
                        extra_models.insert(asid.clone(), m);
                    }
                }
            }
        }
        Self { entries, extra_sids, extra_models }
    }

    fn find_index(&self, ids: &[&str], name: &str) -> usize {
        for id in ids.iter().copied().filter(|s| !s.trim().is_empty()) {
            for (i, e) in self.entries.iter().enumerate() {
                if e.active_sid == id || (!e.session_id.is_empty() && e.session_id == id) { return i; }
            }
            for (sid, asid) in &self.extra_sids {
                if sid == id {
                    if let Some(i) = self.entries.iter().position(|e| &e.active_sid == asid) { return i; }
                }
            }
        }
        let clean_name = name.trim();
        if !clean_name.is_empty() && clean_name != "agent" && clean_name != "child" && clean_name != "Connecting..." {
            if let Some(i) = self.entries.iter().position(|e| e.name == clean_name) { return i; }
        }
        usize::MAX
    }

    fn model_for(&self, idx: usize, sid: &str) -> String {
        if idx < self.entries.len() {
            let m = self.entries[idx].model.trim();
            if !m.is_empty() && m != "..." { return m.to_string(); }
        }
        if !sid.is_empty() {
            if let Some(m) = self.extra_models.get(sid) {
                if !m.is_empty() && m != "..." { return m.clone(); }
            }
            if let Some((_, asid)) = self.extra_sids.iter().find(|(s, _)| s == sid) {
                if let Some(m) = self.extra_models.get(asid) {
                    if !m.is_empty() && m != "..." { return m.clone(); }
                }
            }
        }
        String::new()
    }
}

fn map_inspect_vars(value: &Value) -> Option<Vec<VarNode>> {
    let arr = value.get("variables").and_then(Value::as_array)
        .or_else(|| value.get("vars").and_then(Value::as_array))
        .or_else(|| value.get("items").and_then(Value::as_array))
        .or_else(|| value.as_array())?;
    let mut out = Vec::new();
    for v in arr {
        let name = v.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() || name.starts_with("__pa_") { continue; }
        let ty = v.get("type").and_then(Value::as_str)
            .or_else(|| v.get("typeName").and_then(Value::as_str))
            .or_else(|| v.get("type_name").and_then(Value::as_str)).unwrap_or("object").to_string();
        let preview = v.get("reprPreview").and_then(Value::as_str)
            .or_else(|| v.get("repr").and_then(Value::as_str))
            .or_else(|| v.get("preview").and_then(Value::as_str)).unwrap_or("").to_string();
        let shape = v.get("shape").and_then(Value::as_str).unwrap_or("");
        let size_hint = if !shape.is_empty() { shape.to_string() } else { String::new() };
        let children = extract_detail_children(v);
        let dirty_kind = None;
        out.push(VarNode { name, type_name: ty, preview, children, size_hint, dirty_kind });
    }
    Some(out)
}

/// Build child VarNodes ONLY from real child data in inspect.detail (`children` / `items` array or dict `value`).
/// Returns an empty Vec when the backend payload contains no child items (no fake arrows).
fn extract_detail_children(detail: &Value) -> Vec<VarNode> {
    fn child_from_value(name: String, v: &Value) -> VarNode {
        let (type_name, preview, dirty_kind, children) = match v {
            Value::Object(map) if map.get("type").is_some() || map.get("reprPreview").is_some() || map.get("repr").is_some() => {
                let ty = map.get("type").or_else(|| map.get("typeName")).and_then(Value::as_str).unwrap_or("object").to_string();
                let pv = map.get("reprPreview").or_else(|| map.get("repr")).or_else(|| map.get("preview")).map(value_to_display_string).unwrap_or_default();
                let dk = if map.get("added").and_then(Value::as_bool).unwrap_or(false) { Some("added".into()) }
                    else if map.get("modified").and_then(Value::as_bool).unwrap_or(false) { Some("modified".into()) } else { None };
                (ty, pv, dk, extract_detail_children(v))
            }
            other => {
                let ty = match other {
                    Value::String(_) => "str",
                    Value::Number(n) => if n.is_f64() { "float" } else { "int" },
                    Value::Bool(_) => "bool",
                    Value::Null => "NoneType",
                    Value::Array(_) => "list",
                    Value::Object(_) => "dict",
                }.to_string();
                let pv = match other {
                    Value::String(s) => format!("{:?}", s.chars().take(120).collect::<String>()),
                    Value::Array(a) => format!("[{}]", a.iter().take(4).map(value_to_display_string).collect::<Vec<_>>().join(", ")),
                    Value::Object(m) => format!("{{{} keys}}", m.len()),
                    Value::Null => "None".into(),
                    _ => other.to_string(),
                };
                (ty, pv, None, Vec::new())
            }
        };
        let size_hint = if children.is_empty() { String::new() } else { format!("{}", children.len()) };
        VarNode { name, type_name, preview, children, size_hint, dirty_kind }
    }

    let mut out = Vec::new();
    if let Some(arr) = detail.get("children").and_then(Value::as_array).or_else(|| detail.get("items").and_then(Value::as_array)) {
        for (i, item) in arr.iter().enumerate() {
            let (name, val) = if let Some(obj) = item.as_object() {
                if let Some(n) = obj.get("name").or_else(|| obj.get("key")).and_then(Value::as_str) {
                    (n.to_string(), obj.get("value").cloned().unwrap_or_else(|| item.clone()))
                } else {
                    (format!("[{}]", i), item.clone())
                }
            } else {
                (format!("[{}]", i), item.clone())
            };
            out.push(child_from_value(name, &val));
        }
        return out;
    }
    if let Some(obj) = detail.get("value").and_then(Value::as_object) {
        for (k, v) in obj.iter().take(200) {
            let key_label = if k.chars().all(|c| c.is_alphanumeric() || c == '_') { format!("'{}'", k) } else { format!("{:?}", k) };
            out.push(child_from_value(key_label, v));
        }
        return out;
    }
    if let Some(arr) = detail.get("value").and_then(Value::as_array) {
        for (i, v) in arr.iter().take(200).enumerate() {
            out.push(child_from_value(format!("[{}]", i), v));
        }
        return out;
    }
    out
}

/// Insert `children` into the VarNode tree at `path` (`a.b` or top-level `a`), matching simple segments.
fn insert_children_at_path(vars: &mut Vec<VarNode>, path: &str, children: Vec<VarNode>) -> bool {
    if path.is_empty() { return false; }
    if let Some(node) = vars.iter_mut().find(|v| v.name == path) {
        node.children = children;
        return true;
    }
    for i in 0..vars.len() {
        let vname = vars[i].name.clone();
        if path.starts_with(&(vname.clone() + ".")) {
            let rest = &path[vname.len() + 1..];
            return insert_child_segment(&mut vars[i].children, rest, children);
        }
        if path.starts_with(&(vname.clone() + "[")) {
            let rest = &path[vname.len()..];
            return insert_child_segment(&mut vars[i].children, rest, children);
        }
    }
    false
}

fn insert_child_segment(nodes: &mut Vec<VarNode>, subpath: &str, children: Vec<VarNode>) -> bool {
    if subpath.is_empty() { return false; }
    // Parse first segment: either bracket [...] or dotted identifier up to next '.' or '['
    let (seg, rest) = if subpath.starts_with('[') {
        let end = find_matching_bracket(subpath).unwrap_or(subpath.len());
        let end_excl = if end < subpath.len() { end + 1 } else { end };
        let seg_s = &subpath[..end_excl.min(subpath.len())];
        let rem_s = subpath[seg_s.len()..].strip_prefix('.').unwrap_or(&subpath[seg_s.len()..]);
        (seg_s, rem_s)
    } else {
        let mut cut = subpath.len();
        for (idx, ch) in subpath.char_indices() {
            if ch == '.' || ch == '[' { cut = idx; break; }
        }
        let seg_s = &subpath[..cut];
        let mut rem_s = &subpath[cut..];
        if let Some(stripped) = rem_s.strip_prefix('.') { rem_s = stripped; }
        (seg_s, rem_s)
    };
    let strip_key = |raw: &str| -> String {
        let mut s = raw.trim();
        if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 { s = s[1..s.len()-1].trim(); }
        s.trim_matches('\'').trim_matches('"').to_string()
    };
    let seg_key = strip_key(seg);
    let seg_indexed = if seg.starts_with('[') { seg.to_string() } else { format!("[{}]", seg) };
    let target = nodes.iter_mut().find(|v| {
        v.name == seg || v.name == seg_indexed || strip_key(&v.name) == seg_key
    });
    let Some(n) = target else { return false; };
    if rest.is_empty() {
        n.children = children;
        return true;
    }
    insert_child_segment(&mut n.children, rest, children)
}

fn find_matching_bracket(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch { '[' => depth += 1, ']' => { depth -= 1; if depth == 0 { return Some(i); } }, _ => {} }
    }
    None
}

fn find_pending_cell_index(blocks: &[Block], session_hint: usize) -> Option<usize> {
    blocks.iter().enumerate().rev().find_map(|(i, b)| {
        if let Block::CodeCell { status, .. } = b {
            if status == "running" { return Some(i); }
        }
        None
    }).or_else(|| {
        let _ = session_hint;
        None
    })
}

fn normalize_inspect_detail(mut result: Value) -> Value {
    if !result.is_object() { return result; }
    if let Some(obj) = result.as_object_mut() {
        if !obj.contains_key("repr") {
            if let Some(p) = obj.get("reprPreview").cloned() {
                obj.insert("repr".into(), p);
            } else if let Some(v) = obj.get("value").cloned() {
                let s = match &v { Value::String(s) => s.clone(), other => other.to_string() };
                obj.insert("repr".into(), Value::String(s));
            }
        }
        let has_img = obj.get("image").and_then(|im| im.get("dataBase64").or_else(|| im.get("data"))).and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false);
        obj.insert("isImage".into(), Value::Bool(has_img));
        if has_img {
            if let Some(im) = obj.get("image").cloned() {
                let b64 = im.get("dataBase64").or_else(|| im.get("data")).and_then(Value::as_str).unwrap_or("");
                let mime = im.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                if let Some(p) = materialize_base64_image(mime, b64) {
                    obj.insert("imagePath".into(), Value::String(p.to_string_lossy().to_string()));
                }
            }
        }
        if obj.get("table").is_none() {
            if let Some(df) = obj.get("dataframe").cloned() {
                if df.is_object() {
                    obj.insert("table".into(), df);
                }
            }
        }
        let has_table = obj.get("table").and_then(|t| t.get("columns")).and_then(Value::as_array).map(|c| !c.is_empty()).unwrap_or(false);
        obj.insert("isDataFrame".into(), Value::Bool(has_table));
        if obj.get("sizeLabel").is_none() {
            if let Some(sh) = obj.get("shape").and_then(Value::as_str) {
                obj.insert("sizeLabel".into(), Value::String(sh.to_string()));
            }
        }
    }
    result
}

fn extract_context_percent(v: &Value) -> Option<f64> {
    if let Some(n) = v.get("contextPercent").and_then(Value::as_f64) { return Some(n); }
    if v.get("contextPercent").map(|x| x.is_null()).unwrap_or(false) { return None; }
    for path in ["/contextUsage/percent", "/stats/contextUsage/percent", "/context/percent", "/usage/percent", "/contextUsage/contextPercent"] {
        if let Some(n) = v.pointer(path).and_then(Value::as_f64) { return Some(n); }
    }
    for base in ["/contextUsage", "/stats/contextUsage", "/context"] {
        if let Some(u) = v.pointer(base) {
            let tokens = u.get("tokens").and_then(Value::as_f64).or_else(|| u.get("used").and_then(Value::as_f64)).or_else(|| u.get("totalTokens").and_then(Value::as_f64));
            let win = u.get("contextWindow").and_then(Value::as_f64).or_else(|| u.get("maxTokens").and_then(Value::as_f64));
            if let (Some(t), Some(w)) = (tokens, win) {
                if w > 0.0 { return Some(t * 100.0 / w); }
            }
        }
    }
    if let Some(u) = v.get("contextUsage") {
        if u.is_null() { return None; }
    }
    None
}

fn extract_eval_result_text(result: &Value) -> Option<String> {
    if let Some(err) = result.get("error").and_then(Value::as_str) {
        return Some(format!("Error: {}", err));
    }
    if let Some(r) = result.get("repr").and_then(Value::as_str) { return Some(r.to_string()); }
    if let Some(r) = result.get("reprPreview").and_then(Value::as_str) { return Some(r.to_string()); }
    if let Some(r) = result.get("result").and_then(Value::as_str) { return Some(r.to_string()); }
    if let Some(val) = result.get("value") {
        return Some(match val { Value::String(s) => s.clone(), other => other.to_string() });
    }
    if let Some(df) = result.get("dataframe") {
        let cols: Vec<String> = df.get("columns").and_then(Value::as_array).map(|a| a.iter().map(|x| x.as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
        if !cols.is_empty() {
            return Some(format!("columns: [{}]", cols.join(", ")));
        }
    }
    None
}

fn extract_model_id_list(result: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let arr: Option<&Vec<Value>> = result.get("models").and_then(Value::as_array).or_else(|| result.as_array());
    if let Some(items) = arr {
        for m in items {
            if let Some(s) = m.as_str() {
                if !s.trim().is_empty() { out.push(s.to_string()); }
                continue;
            }
            let id = m.get("id").and_then(Value::as_str).or_else(|| m.get("modelId").and_then(Value::as_str)).unwrap_or("");
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let provider = m.get("provider").and_then(Value::as_str).unwrap_or("");
            let candidate = if !id.is_empty() {
                if !provider.is_empty() && !id.contains('/') { format!("{}/{}", provider, id) } else { id.to_string() }
            } else if !name.is_empty() {
                name.to_string()
            } else { continue; };
            if !out.contains(&candidate) { out.push(candidate); }
        }
    }
    out
}

/// Collect all session identifier candidates from envelope (`params.sessionId` outer envelope,
/// top-level `sessionId`/`activeSessionId`, and inner `event.*` / `data.*` payloads).
/// Order prefers explicit `activeSessionId`, then transport `session_id` (gui-host push arg), then `sessionId`.
fn event_session_ids(session_id: Option<&str>, data: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(obj) = data.get("params").and_then(Value::as_object) {
        if let Some(s) = obj.get("activeSessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
    }
    if let Some(s) = data.get("activeSessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
    if let Some(s) = session_id { push_unique_str(&mut out, s); }
    if let Some(s) = data.get("sessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
    if let Some(obj) = data.get("params").and_then(Value::as_object) {
        if let Some(s) = obj.get("sessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
    }
    for sub in [data.get("event"), data.get("data"), data.get("params").and_then(|p| p.get("event"))] {
        if let Some(obj) = sub.and_then(Value::as_object) {
            if let Some(s) = obj.get("activeSessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
            if let Some(s) = obj.get("sessionId").and_then(Value::as_str) { push_unique_str(&mut out, s); }
        }
    }
    out
}

/// Session-id resolution from event envelope (backward-compatible single value).
fn event_session_id(session_id: Option<&str>, data: &Value) -> Option<String> {
    event_session_ids(session_id, data).into_iter().next()
}

/// All known id aliases for a given session id (active, persistent, path/file, aliases map).
fn push_unique_str(out: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() && !out.iter().any(|x| x == t) {
        out.push(t.to_string());
    }
}
fn known_active_session_ids(app: &PrimeAgentApp) -> std::collections::HashSet<String> {
    let mut active = std::collections::HashSet::new();
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.session_ids.lock() {
            for v in map.values() {
                let t = v.trim();
                if !t.is_empty() {
                    active.insert(t.to_string());
                }
            }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for k in cache.keys() {
                let t = k.trim();
                if !t.is_empty() {
                    active.insert(t.to_string());
                }
            }
        }
    }
    active
}

fn related_session_ids(app: &PrimeAgentApp, sid: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let trimmed = sid.trim();
    if trimmed.is_empty() { return out; }
    push_unique_str(&mut out, trimmed);
    let known_active = known_active_session_ids(app);
    // Determine the single activeSessionId owner (if any) so alias expansion never bridges two distinct active sessions.
    let mut owner_active: Option<String> = if known_active.contains(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    };
    if let Some(ctrl) = app.bridge.as_ref() {
        if owner_active.is_none() {
            if let Ok(aliases) = ctrl.session_alias_ids.lock() {
                if let Some(target) = aliases.get(trimmed).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    if known_active.contains(target) {
                        owner_active = Some(target.to_string());
                    }
                }
            }
        }
        if owner_active.is_none() {
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                for (asid, item) in cache.iter() {
                    let matched = asid == trimmed
                        || ["sessionId", "id", "sessionFile", "rlmChildId"]
                            .into_iter()
                            .filter_map(|k| item.get(k).and_then(Value::as_str))
                            .any(|v| v == trimmed);
                    if matched {
                        owner_active = Some(asid.clone());
                        break;
                    }
                }
            }
        }
        let blocks_other_active = |candidate: &str, owner: &Option<String>| -> bool {
            if !known_active.contains(candidate) {
                return false;
            }
            match owner.as_deref() {
                Some(o) => candidate != o,
                None => false,
            }
        };
        if let Ok(aliases) = ctrl.session_alias_ids.lock() {
            let mut frontier = out.clone();
            for _ in 0..4 {
                let mut next = Vec::new();
                for cur in frontier {
                    if let Some(t) = aliases.get(&cur) {
                        if !blocks_other_active(t, &owner_active) && !out.iter().any(|x| x == t) {
                            if owner_active.is_none() && known_active.contains(t) {
                                owner_active = Some(t.clone());
                            }
                            push_unique_str(&mut out, t);
                            next.push(t.clone());
                        }
                    }
                    for (k, v) in aliases.iter() {
                        if v == &cur && !blocks_other_active(k, &owner_active) && !out.iter().any(|x| x == k) {
                            push_unique_str(&mut out, k);
                            next.push(k.clone());
                        }
                    }
                }
                if next.is_empty() { break; }
                frontier = next;
            }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (asid, item) in cache.iter() {
                if blocks_other_active(asid, &owner_active) {
                    continue;
                }
                let mut ids = vec![asid.as_str()];
                for k in ["sessionId", "id", "sessionFile", "rlmChildId"] {
                    if let Some(s) = item.get(k).and_then(Value::as_str) { ids.push(s); }
                }
                if ids.iter().any(|id| out.iter().any(|x| x.as_str() == *id)) {
                    if owner_active.is_none() {
                        owner_active = Some(asid.clone());
                    }
                    for id in ids {
                        if !blocks_other_active(id, &owner_active) {
                            push_unique_str(&mut out, id);
                        }
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn canonical_session_id(app: &PrimeAgentApp, sid: &str) -> String {
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(aliases) = ctrl.session_alias_ids.lock() {
            if let Some(asid) = aliases.get(sid).filter(|s| !s.is_empty()) { return asid.clone(); }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (asid, item) in cache.iter() {
                if asid == sid || item.get("sessionId").and_then(Value::as_str) == Some(sid) {
                    return asid.clone();
                }
            }
        }
    }
    sid.to_string()
}

fn active_session_id_for_slot(app: &PrimeAgentApp, idx: usize) -> Option<String> {
    if idx >= app.sessions.len() { return None; }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.session_ids.lock() {
            if let Some(s) = map.get(&idx).filter(|s| !s.is_empty()) { return Some(s.clone()); }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            let mut matches: Vec<&String> = cache.keys().filter(|asid| {
                app.session_id_to_index.get(asid.as_str()) == Some(&idx) || ctrl.session_index_for_id(asid) == Some(idx)
            }).collect();
            matches.sort();
            if let Some(first) = matches.first() { return Some((*first).clone()); }
        }
    }
    if let Some(sid) = app.session_id_for_agent(idx).filter(|s| !s.is_empty()) {
        return Some(sid);
    }
    None
}

/// Known id strings belonging to a specific slot index.
fn slot_known_ids(app: &PrimeAgentApp, idx: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let known_active = known_active_session_ids(app);
    let slot_active = active_session_id_for_slot(app, idx);
    let blocks_other_active = |candidate: &str| -> bool {
        if !known_active.contains(candidate) {
            return false;
        }
        slot_active.as_deref().map(|sa| candidate != sa).unwrap_or(false)
    };
    for (k, &i) in app.session_id_to_index.iter() {
        if i == idx && !blocks_other_active(k) { push_unique_str(&mut out, k); }
    }
    if let Some(s) = app.session_id_for_agent(idx) {
        if !blocks_other_active(&s) { push_unique_str(&mut out, &s); }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Some(s) = ctrl.session_id_for(idx) { push_unique_str(&mut out, &s); }
        if let Some(s) = ctrl.persistent_session_id_for(idx) {
            if !blocks_other_active(&s) { push_unique_str(&mut out, &s); }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (asid, item) in cache.iter() {
                if blocks_other_active(asid) {
                    continue;
                }
                let psid = item.get("sessionId").and_then(Value::as_str);
                if out.iter().any(|id| id.as_str() == asid.as_str()) || psid.map(|p| out.iter().any(|id| id.as_str() == p)).unwrap_or(false) {
                    push_unique_str(&mut out, asid);
                    if let Some(p) = psid {
                        if !blocks_other_active(p) { push_unique_str(&mut out, p); }
                    }
                    for k in ["id", "sessionFile", "rlmChildId"] {
                        if let Some(s) = item.get(k).and_then(Value::as_str) {
                            if !blocks_other_active(s) { push_unique_str(&mut out, s); }
                        }
                    }
                }
            }
        }
        if let Ok(aliases) = ctrl.session_alias_ids.lock() {
            let snapshot = out.clone();
            for (k, v) in aliases.iter() {
                if blocks_other_active(k) || blocks_other_active(v) {
                    continue;
                }
                if snapshot.iter().any(|id| id == k || id == v) {
                    push_unique_str(&mut out, k);
                    push_unique_str(&mut out, v);
                }
            }
        }
    }
    out
}

/// Check whether any candidate id (or its aliases) belongs to slot `idx`.
fn slot_matches_ids(app: &PrimeAgentApp, idx: usize, candidates: &[String]) -> bool {
    let known = slot_known_ids(app, idx);
    for c in candidates {
        if known.iter().any(|k| k == c) { return true; }
        for rel in related_session_ids(app, c) {
            if known.iter().any(|k| k == &rel) { return true; }
        }
    }
    false
}

fn direct_slot_index_for_id(app: &PrimeAgentApp, sid: &str) -> Option<usize> {
    let trimmed = sid.trim();
    if trimmed.is_empty() { return None; }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(map) = ctrl.session_ids.lock() {
            if let Some((&idx, _)) = map.iter().find(|(&i, v)| i < app.sessions.len() && v.as_str() == trimmed) {
                return Some(idx);
            }
        }
    }
    if let Some(&idx) = app.session_id_to_index.get(trimmed) {
        if idx < app.sessions.len() {
            return Some(idx);
        }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(pmap) = ctrl.persistent_session_ids.lock() {
            if let Some((&idx, _)) = pmap.iter().find(|(&i, v)| i < app.sessions.len() && v.as_str() == trimmed) {
                return Some(idx);
            }
        }
    }
    None
}

fn session_index_by_sid(app: &PrimeAgentApp, sid: &str) -> Option<usize> {
    let trimmed = sid.trim();
    if trimmed.is_empty() { return None; }
    // 1. Direct exact slot match first so an activeSessionId/sessionId can never be hijacked by another slot's aliases.
    if let Some(idx) = direct_slot_index_for_id(app, trimmed) {
        return Some(idx);
    }
    // 2. Direct forward alias lookup (persistent sessionId / rlmChildId -> activeSessionId).
    if let Some(ctrl) = app.bridge.as_ref() {
        let alias_target = ctrl.session_alias_ids.lock().ok().and_then(|a| a.get(trimmed).cloned());
        if let Some(target) = alias_target {
            if let Some(idx) = direct_slot_index_for_id(app, &target) {
                return Some(idx);
            }
        }
    }
    // 3. Guarded alias closure fallback.
    let aliases = related_session_ids(app, trimmed);
    if let Some(i) = (0..app.sessions.len()).find(|&i| slot_matches_ids(app, i, &aliases)) {
        return Some(i);
    }
    crate::components::subagent_runtime::resolve_slot_index_by_aliases(app, &[trimmed])
}

/// Resolve slot index from an event using ALL id fields (outer session_id, activeSessionId, sessionId,
/// nested params/event/data) plus `session_id_for_agent` and `session_id_to_index` and `SessionLookup`.
fn resolve_slot_index_for_event(app: &PrimeAgentApp, data: &Value, session_id: Option<&str>) -> Option<usize> {
    let cands = event_session_ids(session_id, data);
    for c in &cands {
        if let Some(i) = session_index_by_sid(app, c) {
            return Some(i);
        }
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Some(i) = ctrl.session_index_for_id(c) {
                if i < app.sessions.len() { return Some(i); }
            }
        }
    }
    for (k, &i) in app.session_id_to_index.iter() {
        if i < app.sessions.len() && cands.iter().any(|c| c == k) {
            return Some(i);
        }
    }
    None
}

fn session_id_of_slot(app: &PrimeAgentApp, idx: usize) -> Option<String> {
    active_session_id_for_slot(app, idx).or_else(|| app.session_id_for_agent(idx)).or_else(|| {
        app.bridge.as_ref().and_then(|b| b.session_id_for(idx))
    })
}


fn drain_pending_histories_for_app(app: &mut PrimeAgentApp) {
    let now = Instant::now();
    let mut entries: Vec<(String, String, Value, Instant)> = Vec::new();
    PENDING_HISTORY_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        map.retain(|_, v| now.duration_since(v.3) < Duration::from_secs(30));
        for v in map.values() {
            if !entries.iter().any(|e| e.0 == v.0) {
                entries.push(v.clone());
            }
        }
    });
    for (asid, tag_sid, payload, _) in entries {
        let idx = session_index_by_sid(app, &asid).or_else(|| session_index_by_sid(app, &tag_sid));
        if let Some(i) = idx {
            apply_history_payload_to_slot(app, i, &payload);
            app.history_loaded_sids.insert(asid.clone());
            app.history_loaded_sids.insert(tag_sid.clone());
            if let Some(sid) = session_id_of_slot(app, i) { app.history_loaded_sids.insert(sid); }
            app.clear_session_loading_for_agent(i);
            PENDING_HISTORY_BY_SID.with(|m| {
                let mut map = m.borrow_mut();
                map.retain(|_, v| !(v.0 == asid && v.2.get("totalCount") == payload.get("totalCount")));
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryRequestKind {
    /// Normal background history fetch (throttled 900ms, skipped while Running if already loaded).
    Standard,
    /// Authoritative completion/resync-idle fetch (`agent_end`, failed `auto_retry_end`,
    /// inactive `session.resynced`): bypasses the 900ms throttle so final turn output is never dropped.
    Authoritative,
    /// Non-destructive mid-stream resync fetch (`resync_history:`): bypasses the shared
    /// `last_history_refresh` cooldown (deduped only against an already in-flight `resync_history:` RPC)
    /// and never stamps `last_history_refresh` so a turn finishing <900ms later is never throttled.
    MidstreamResync,
}

fn send_history_rpc(app: &PrimeAgentApp, sid: &str, kind: HistoryRequestKind) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    if sid.trim().is_empty() { return; }
    let canonical = canonical_session_id(app, sid);
    let slot_idx = session_index_by_sid(app, sid);
    if kind == HistoryRequestKind::Standard {
        if let Some(idx) = slot_idx {
            let is_running = app.sessions.get(idx).map(|s| s.status == AgentStatus::Running).unwrap_or(false)
                || crate::components::activity_status::activity_for_agent(idx).is_some();
            if is_running && app.history_loaded_sids.contains(&canonical) {
                return;
            }
        }
    }
    let tag = match kind {
        HistoryRequestKind::MidstreamResync => format!("resync_history:{}", sid),
        HistoryRequestKind::Standard | HistoryRequestKind::Authoritative => format!("history:{}", sid),
    };
    if kind == HistoryRequestKind::MidstreamResync {
        // Avoid stacking duplicate concurrent resync_history RPCs for the same session,
        // without sharing the 900ms drop-on-throttle `last_history_refresh` window.
        let canonical_tag = format!("resync_history:{}", canonical);
        let already_in_flight = ctrl
            .pending_ops
            .lock()
            .map(|ops| ops.values().any(|t| t == &tag || t == &canonical_tag))
            .unwrap_or(false);
        if already_in_flight {
            return;
        }
    } else {
        let now = Instant::now();
        let throttle_keys = [sid.to_string(), canonical.clone()];
        if let Ok(mut map) = ctrl.last_history_refresh.lock() {
            if kind == HistoryRequestKind::Standard {
                for k in &throttle_keys {
                    if let Some(prev) = map.get(k) {
                        if now.duration_since(*prev) < Duration::from_millis(900) {
                            return;
                        }
                    }
                }
            }
            for k in &throttle_keys {
                map.insert(k.clone(), now);
            }
        }
    }
    let mut params = json!({ "sessionId": sid });
    if canonical != sid {
        params["activeSessionId"] = json!(canonical);
    } else if let Some(asid) = slot_idx.and_then(|i| active_session_id_for_slot(app, i)) {
        params["activeSessionId"] = json!(asid);
    }
    ctrl.send_rpc_tracked("session.history", params, Some(tag));
}

fn request_history_for_sid(app: &PrimeAgentApp, sid: &str) {
    send_history_rpc(app, sid, HistoryRequestKind::Standard);
}

/// Authoritative history refresh used on turn completion (`agent_end`, failed `auto_retry_end`,
/// or `session.resynced` reporting inactive) that must never be dropped by the 900ms cooldown.
fn request_history_for_sid_authoritative(app: &PrimeAgentApp, sid: &str) {
    send_history_rpc(app, sid, HistoryRequestKind::Authoritative);
}

/// Request a non-destructive mid-stream history snapshot after `session.resynced` so any
/// dropped `tool_execution_end` cell or empty block list can be reconciled in-place without
/// clearing existing conversation history or disturbing live streaming text.
fn request_resync_history_for_sid(app: &PrimeAgentApp, sid: &str) {
    send_history_rpc(app, sid, HistoryRequestKind::MidstreamResync);
}

fn finalize_running_cells_in_blocks(blocks: &mut Vec<Block>) {
    for b in blocks.iter_mut() {
        if let Block::CodeCell { status, duration, .. } = b {
            if status == "running" {
                *status = "ok".into();
                if duration.is_empty() || duration == "..." || duration == "--" {
                    *duration = format_duration_ms(None);
                }
            }
        }
    }
}

/// Prepend hydrated prior history blocks in front of live streaming tail blocks that arrived
/// before `resync_history:` returned, deduplicating a shared seam block if present.
/// Returns `(merged_blocks, prepended_count)` where `prepended_count` is the index delta by
/// which live tail block indices shifted forward.
fn merge_history_with_live_tail(mut hist_blocks: Vec<Block>, mut live_blocks: Vec<Block>) -> (Vec<Block>, usize) {
    if hist_blocks.is_empty() {
        return (live_blocks, 0);
    }
    if live_blocks.is_empty() {
        return (hist_blocks, 0);
    }
    let seam_overlaps = match (hist_blocks.last(), live_blocks.first()) {
        (Some(Block::AssistantText { text: ht }), Some(Block::AssistantText { text: lt })) => {
            !ht.is_empty() && !lt.is_empty() && (lt.starts_with(ht.as_str()) || ht.starts_with(lt.as_str()))
        }
        (Some(Block::Thinking { text: ht }), Some(Block::Thinking { text: lt })) => {
            !ht.is_empty() && !lt.is_empty() && (lt.starts_with(ht.as_str()) || ht.starts_with(lt.as_str()))
        }
        (Some(Block::UserText { text: ht, .. }), Some(Block::UserText { text: lt, .. })) => ht == lt,
        (Some(Block::CodeCell { code: hc, .. }), Some(Block::CodeCell { code: lc, .. })) => {
            !hc.trim().is_empty() && hc.trim() == lc.trim()
        }
        _ => false,
    };
    if seam_overlaps {
        if let Some(last_hist) = hist_blocks.pop() {
            match (&last_hist, live_blocks.first_mut()) {
                (Block::AssistantText { text: ht }, Some(Block::AssistantText { text: lt }))
                | (Block::Thinking { text: ht }, Some(Block::Thinking { text: lt })) => {
                    if ht.len() > lt.len() {
                        *lt = ht.clone();
                    }
                }
                (Block::CodeCell { .. }, Some(live_cell @ Block::CodeCell { .. })) => {
                    let _ = apply_code_cell_reconcile(live_cell, &last_hist);
                }
                _ => {}
            }
        }
    }
    let prepended = hist_blocks.len();
    hist_blocks.extend(live_blocks);
    (hist_blocks, prepended)
}

fn apply_code_cell_reconcile(live_block: &mut Block, hist_block: &Block) -> bool {
    let (
        Block::CodeCell {
            code,
            status,
            duration,
            result: res_out,
            stdout,
            stderr,
            persistent_vars,
            ..
        },
        Block::CodeCell {
            code: hc,
            status: hst,
            duration: hdur,
            result: hres,
            stdout: hso,
            stderr: hse,
            persistent_vars: hpv,
            ..
        },
    ) = (live_block, hist_block)
    else {
        return false;
    };
    if status != "running" || hst == "running" {
        return false;
    }
    *status = hst.clone();
    if code.trim().is_empty() && !hc.trim().is_empty() {
        *code = hc.clone();
    }
    if !hso.is_empty() && hso.len() >= stdout.len() {
        *stdout = hso.clone();
    }
    if !hse.is_empty() && hse.len() >= stderr.len() {
        *stderr = hse.clone();
    }
    if !hres.is_empty() {
        *res_out = hres.clone();
    }
    if !hdur.is_empty() && hdur != "..." && hdur != "--" {
        *duration = hdur.clone();
    }
    if !hpv.is_empty() {
        *persistent_vars = hpv.clone();
    } else if persistent_vars.is_empty() && !code.trim().is_empty() {
        *persistent_vars = resolve_cell_persistent_vars(&[], code);
    }
    true
}

/// Safely reconcile stuck `"running"` agent `CodeCell`s against a mid-turn `resync_history:` snapshot:
/// 1. Exact `toolCallId` identity via `LIVE_TOOL_CELL_MAP` -> `hist_cell_by_tool_id` (immune to shifts).
/// 2. Safe positional fallback ONLY when non-`user_python` live cell count == history cell count.
/// 3. Unambiguous non-empty exact-code 1-to-1 fallback (after pairing already-completed live cells)
///    when counts diverge (e.g., non-persisted `user_python` cells), refusing empty code or ambiguous
///    dropped-start histories where an earlier completed cell could overwrite a still-running cell.
fn reconcile_running_cells_safely(
    live_blocks: &mut [Block],
    hist_blocks: &[Block],
    hist_cell_by_tool_id: &HashMap<String, usize>,
    slot_keys: &[String],
) {
    let key_set: std::collections::HashSet<&str> = slot_keys.iter().map(String::as_str).collect();
    let mut user_python_indices: std::collections::HashSet<usize> = std::collections::HashSet::new();
    USER_PYTHON_CELL_INDICES.with(|m| {
        for (k, set) in m.borrow().iter() {
            if key_set.contains(k.as_str()) {
                user_python_indices.extend(set.iter().copied());
            }
        }
    });
    USER_PYTHON_RUN_CELL.with(|m| {
        for ((k, _), &ix) in m.borrow().iter() {
            if key_set.contains(k.as_str()) {
                user_python_indices.insert(ix);
            }
        }
    });
    let mut live_tool_id_by_block_idx: HashMap<usize, String> = HashMap::new();
    LIVE_TOOL_CELL_MAP.with(|m| {
        for ((k, tid), &ix) in m.borrow().iter() {
            if key_set.contains(k.as_str()) && ix < live_blocks.len() && !tid.is_empty() {
                live_tool_id_by_block_idx.entry(ix).or_insert_with(|| tid.clone());
            }
        }
    });

    let live_agent_cells: Vec<usize> = live_blocks
        .iter()
        .enumerate()
        .filter_map(|(ix, b)| {
            (matches!(b, Block::CodeCell { .. }) && !user_python_indices.contains(&ix)).then_some(ix)
        })
        .collect();
    let hist_cells: Vec<usize> = hist_blocks
        .iter()
        .enumerate()
        .filter_map(|(ix, b)| matches!(b, Block::CodeCell { .. }).then_some(ix))
        .collect();

    let mut used_hist: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut matched_live: std::collections::HashSet<usize> = std::collections::HashSet::new();

    // Tier 1: Exact toolCallId identity match.
    for &live_ix in &live_agent_cells {
        if let Some(tid) = live_tool_id_by_block_idx.get(&live_ix) {
            if let Some(&h_ix) = hist_cell_by_tool_id.get(tid) {
                used_hist.insert(h_ix);
                matched_live.insert(live_ix);
                let _ = apply_code_cell_reconcile(&mut live_blocks[live_ix], &hist_blocks[h_ix]);
            }
        }
    }

    // Tier 2: Safe positional fallback ONLY when non-user_python live and history cell counts match.
    if live_agent_cells.len() == hist_cells.len() {
        for (pos, &live_ix) in live_agent_cells.iter().enumerate() {
            if matched_live.contains(&live_ix) || live_tool_id_by_block_idx.contains_key(&live_ix) {
                continue;
            }
            let h_ix = hist_cells[pos];
            if used_hist.contains(&h_ix) {
                continue;
            }
            let code_compatible = match (&live_blocks[live_ix], &hist_blocks[h_ix]) {
                (Block::CodeCell { code, status, .. }, Block::CodeCell { code: hc, status: hst, .. })
                    if status == "running" && hst != "running" =>
                {
                    code.trim().is_empty() || hc.trim().is_empty() || code.trim() == hc.trim()
                }
                _ => false,
            };
            if code_compatible && apply_code_cell_reconcile(&mut live_blocks[live_ix], &hist_blocks[h_ix]) {
                used_hist.insert(h_ix);
                matched_live.insert(live_ix);
            }
        }
        return;
    }

    // Tier 3: Divergent counts (e.g. unpersisted user_python cells or dropped earlier starts).
    // First consume already-completed live cells against earliest matching completed history cells.
    for &live_ix in &live_agent_cells {
        if matched_live.contains(&live_ix) {
            continue;
        }
        let live_done_code = match &live_blocks[live_ix] {
            Block::CodeCell { code, status, .. } if status != "running" && !code.trim().is_empty() => {
                code.trim().to_string()
            }
            _ => continue,
        };
        if let Some(&h_ix) = hist_cells.iter().find(|&&h| {
            !used_hist.contains(&h)
                && matches!(
                    &hist_blocks[h],
                    Block::CodeCell { code: hc, status: hst, .. }
                        if hst != "running" && hc.trim() == live_done_code
                )
        }) {
            used_hist.insert(h_ix);
            matched_live.insert(live_ix);
        }
    }

    // Group remaining unmatched running live cells with non-empty code and no toolCallId map.
    let mut running_by_code: HashMap<String, Vec<usize>> = HashMap::new();
    for &live_ix in &live_agent_cells {
        if matched_live.contains(&live_ix) || live_tool_id_by_block_idx.contains_key(&live_ix) {
            continue;
        }
        if let Block::CodeCell { code, status, .. } = &live_blocks[live_ix] {
            let trimmed = code.trim();
            if status == "running" && !trimmed.is_empty() {
                running_by_code.entry(trimmed.to_string()).or_default().push(live_ix);
            }
        }
    }

    let hist_has_more = hist_cells.len() > live_agent_cells.len();
    for (code_key, live_indices) in running_by_code {
        let hist_matches: Vec<usize> = hist_cells
            .iter()
            .copied()
            .filter(|&h| {
                !used_hist.contains(&h)
                    && matches!(&hist_blocks[h], Block::CodeCell { code: hc, .. } if hc.trim() == code_key)
            })
            .collect();
        if hist_matches.len() != live_indices.len() {
            continue;
        }
        if hist_matches.iter().any(|&h| {
            matches!(&hist_blocks[h], Block::CodeCell { status: hst, .. } if hst == "running")
        }) {
            continue;
        }
        if hist_has_more {
            let last_h = *hist_matches.last().unwrap_or(&0);
            let later_running_hist = hist_cells.iter().any(|&h| {
                h > last_h
                    && !used_hist.contains(&h)
                    && matches!(&hist_blocks[h], Block::CodeCell { status: hst, .. } if hst == "running")
            });
            if later_running_hist {
                continue;
            }
        }
        for (live_ix, h_ix) in live_indices.into_iter().zip(hist_matches.into_iter()) {
            if apply_code_cell_reconcile(&mut live_blocks[live_ix], &hist_blocks[h_ix]) {
                used_hist.insert(h_ix);
                matched_live.insert(live_ix);
            }
        }
    }
}

pub(crate) fn apply_history_payload_to_slot(app: &mut PrimeAgentApp, idx: usize, result: &Value) {
    let _ = apply_history_payload_to_slot_inner(app, idx, result, false);
}

/// Apply a `session.history` payload to `app.sessions[idx]`.
/// Returns `true` when prior conversation history was hydrated (full replace or empty-blocks
/// mid-turn prepend) so callers only mark `history_loaded_sids` when history actually landed.
fn apply_history_payload_to_slot_inner(
    app: &mut PrimeAgentApp,
    idx: usize,
    result: &Value,
    reconcile_running_cells: bool,
) -> bool {
    if idx >= app.sessions.len() { return false; }
    let slot_key = session_id_of_slot(app, idx).map(|s| canonical_session_id(app, &s));
    let mut slot_keys: Vec<String> = slot_known_ids(app, idx);
    if let Some(sk) = slot_key.as_ref() {
        if !slot_keys.contains(sk) {
            slot_keys.push(sk.clone());
        }
    }
    // Seed caches with toolCallId -> code from history BEFORE converting so toolResult cells resolve code.
    if let Some(sk) = slot_key.as_deref() {
        let raw_msgs: Vec<&Value> = result.as_array().map(|a| a.iter().collect())
            .or_else(|| result.get("messages").and_then(Value::as_array).map(|a| a.iter().collect()))
            .unwrap_or_default();
        backfill_history_tool_codes(&raw_msgs, Some(sk));
        for m in &raw_msgs {
            let inner = if m.get("role").is_some() { *m } else if m.get("message").and_then(|x| x.get("role")).is_some() { &m["message"] } else { *m };
            if inner.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(arr) = inner.get("content").and_then(Value::as_array) {
                    for c in arr {
                        if matches!(c.get("type").and_then(Value::as_str), Some("toolCall" | "tool_call")) {
                            let tc_id = c.get("id").and_then(Value::as_str).unwrap_or("");
                            let tname = c.get("name").and_then(Value::as_str).or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("tool");
                            let args = c.get("arguments").or_else(|| c.get("args"));
                            remember_session_tool_code(sk, tc_id, tname, args);
                        }
                    }
                }
            }
        }
    }
    let (mut blocks, hist_cell_by_tool_id) =
        convert_history_blocks_with_cell_ids(result, Some(&SessionLookup::from_app(app)), slot_key.as_deref());
    let payload_active = crate::mock::summary_is_active(result) == Some(true);
    let was_streaming = app.sessions[idx].status == AgentStatus::Running
        || crate::components::activity_status::activity_for_agent(idx).is_some()
        || payload_active;
    let already_has_live_blocks = !app.sessions[idx].blocks.is_empty();
    let resync_requested_hydration = take_resync_needs_history_hydration(&slot_keys);
    let history_unloaded = slot_key
        .as_deref()
        .map(|sk| !app.history_loaded_sids.contains(sk))
        .unwrap_or(false)
        && !slot_keys.iter().any(|k| app.history_loaded_sids.contains(k));

    // Never regress an already-known non-empty code on a live cell back to empty placeholder.
    let old_codes: Vec<String> = app.sessions[idx].blocks.iter().filter_map(|b| match b {
        Block::CodeCell { code, .. } => Some(code.clone()),
        _ => None,
    }).collect();
    let hist_codes: Vec<String> = blocks.iter().filter_map(|b| match b {
        Block::CodeCell { code, .. } => Some(code.clone()),
        _ => None,
    }).collect();

    let mut hydrated = false;
    if !(was_streaming && already_has_live_blocks) {
        hydrated = true;
        if !old_codes.is_empty() {
            let mut n = 0usize;
            for b in blocks.iter_mut() {
                if let Block::CodeCell { code, persistent_vars, .. } = b {
                    if code.trim().is_empty() && n < old_codes.len() && !old_codes[n].trim().is_empty() {
                        *code = old_codes[n].clone();
                        if persistent_vars.is_empty() { *persistent_vars = resolve_cell_persistent_vars(&[], &code.clone()); }
                    }
                    n += 1;
                }
            }
        }
        app.sessions[idx].blocks = blocks;
        if !was_streaming {
            // A non-streaming history snapshot should never leave orphaned Running cells behind.
            finalize_running_cells_in_blocks(&mut app.sessions[idx].blocks);
        }
        for key in &slot_keys {
            reset_stream_open_block(key);
            LIVE_TOOL_CELL_MAP.with(|m| m.borrow_mut().retain(|(k, _), _| k != key));
            LIVE_TOOL_CARD_MAP.with(|m| m.borrow_mut().retain(|(k, _), _| k != key));
            USER_PYTHON_CELL_INDICES.with(|m| { m.borrow_mut().remove(key); });
        }
    } else if reconcile_running_cells && (resync_requested_hydration || history_unloaded) && !blocks.is_empty() {
        hydrated = true;
        // Empty-blocks mid-turn `session.resynced` raced with incoming live deltas:
        // prepend the missing historical turns while preserving the live streaming tail
        // and shifting all live block trackers so subsequent deltas continue cleanly.
        let live_tail = std::mem::take(&mut app.sessions[idx].blocks);
        let (merged, prepended) = merge_history_with_live_tail(blocks, live_tail);
        app.sessions[idx].blocks = merged;
        shift_session_live_tracking(&slot_keys, prepended);
    } else {
        // Mid-stream history refresh: merge missing code from history into live cells without disturbing live output/status.
        let sk_str = slot_key.clone().unwrap_or_default();
        // 1) Exact toolCallId-based resolution via LIVE_TOOL_CELL_MAP first (safe regardless of position).
        let empty_mapped: Vec<(usize, String)> = LIVE_TOOL_CELL_MAP.with(|m| {
            m.borrow().iter().filter_map(|(k, &ix)| {
                if k.0 == sk_str && ix < app.sessions[idx].blocks.len() {
                    if let Block::CodeCell { code, .. } = &app.sessions[idx].blocks[ix] {
                        if code.trim().is_empty() { return Some((ix, k.1.clone())); }
                    }
                }
                None
            }).collect()
        });
        for (ix, tid) in empty_mapped {
            if let Some(hc) = session_cached_tool_code(&sk_str, &tid).map(|(_, c)| c)
                .or_else(|| global_cached_tool_code_by_id(&tid))
                .filter(|c| !c.trim().is_empty())
            {
                if let Block::CodeCell { code, persistent_vars, .. } = &mut app.sessions[idx].blocks[ix] {
                    if code.trim().is_empty() {
                        *code = hc.clone();
                        if persistent_vars.is_empty() { *persistent_vars = resolve_cell_persistent_vars(&[], &hc); }
                    }
                }
            }
        }
        // 2) Positional fallback ONLY when history and live CodeCell counts match (never cross-assign code).
        let live_cell_count = app.sessions[idx].blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).count();
        if hist_codes.len() == live_cell_count {
            let live_blocks = &mut app.sessions[idx].blocks;
            let mut pos = 0usize;
            for b in live_blocks.iter_mut() {
                if let Block::CodeCell { code, persistent_vars, .. } = b {
                    if code.trim().is_empty() && !hist_codes[pos].trim().is_empty() {
                        *code = hist_codes[pos].clone();
                        if persistent_vars.is_empty() { *persistent_vars = resolve_cell_persistent_vars(&[], code); }
                    }
                    pos += 1;
                }
            }
        }
        // 3) After a same-session `session.resynced` mid-turn, reconcile any `running` CodeCell
        //    whose `tool_execution_end` was dropped under backpressure, matching by identity first.
        if reconcile_running_cells {
            reconcile_running_cells_safely(
                &mut app.sessions[idx].blocks,
                &blocks,
                &hist_cell_by_tool_id,
                &slot_keys,
            );
        }
    }
    if !was_streaming {
        app.sessions[idx].status = AgentStatus::Idle;
    }
    if was_streaming {
        app.sessions[idx].status = AgentStatus::Running;
    }
    hydrated
}
thread_local! {
    static STATS_REQ_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static STATS_APPLIED_GEN: std::cell::RefCell<HashMap<String, u64>> = std::cell::RefCell::new(HashMap::new());
}

/// Process-wide monotonic request generation paired with per-canonical-session
/// applied watermarks (`STATS_APPLIED_GEN`), so alias remaps or reconnects can
/// never reset a newer request below an already-applied generation.
pub(crate) fn next_stats_request_gen(_sid: &str) -> u64 {
    STATS_REQ_GEN.with(|c| {
        let next = c.get().saturating_add(1);
        c.set(next);
        next
    })
}

fn should_apply_stats_gen(sid: &str, gen: Option<u64>) -> bool {
    let Some(g) = gen else {
        return true;
    };
    STATS_APPLIED_GEN.with(|m| {
        let mut map = m.borrow_mut();
        let last = map.get(sid).copied().unwrap_or(0);
        if g < last {
            return false;
        }
        map.insert(sid.to_string(), g);
        true
    })
}

#[cfg(all(test, feature = "test-support"))]
fn reset_stats_generations_for_test() {
    STATS_REQ_GEN.with(|c| c.set(0));
    STATS_APPLIED_GEN.with(|m| m.borrow_mut().clear());
}

pub(crate) fn parse_stats_rpc_tag(rest: &str) -> (Option<u64>, &str) {
    if let Some((gen_s, sid)) = rest.split_once(':') {
        if let Ok(g) = gen_s.parse::<u64>() {
            if !sid.is_empty() {
                return (Some(g), sid);
            }
        }
    }
    (None, rest)
}

/// Single authoritative Desktop stats ingestion path shared by `stats:{gen}:{sid}`
/// background refreshes and popover `context_card_stats:{gen}:{sid}` fetches.
pub(crate) fn apply_session_stats_payload(
    app: &mut PrimeAgentApp,
    requested_sid: &str,
    result: &Value,
    gen: Option<u64>,
) -> bool {
    let raw_sid = if !requested_sid.is_empty() {
        requested_sid.to_string()
    } else {
        result
            .get("activeSessionId")
            .or_else(|| result.get("sessionId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if raw_sid.is_empty() {
        return false;
    }
    let effective_sid = canonical_session_id(app, &raw_sid);
    if !should_apply_stats_gen(&effective_sid, gen) {
        return false;
    }
    // Always keep the per-session stats JSON cache in sync under both requested and canonical keys.
    crate::ui_orchestrator::set_cached_context_stats(&effective_sid, result.clone());
    if raw_sid != effective_sid {
        crate::ui_orchestrator::set_cached_context_stats(&raw_sid, result.clone());
    }

    let (has_ctx, pct, win) = crate::mock::parse_context_usage_from_value(result);
    let mut changed = false;
    let resolved_idx = session_index_by_sid(app, &effective_sid)
        .or_else(|| session_index_by_sid(app, &raw_sid));
    if let Some(idx) = resolved_idx {
        if has_ctx {
            app.sessions[idx].set_context_percent(pct);
        }
        if let Some(w) = win {
            app.sessions[idx].ctx_window = Some(w);
        }
        let active_opt = crate::mock::summary_is_active(result)
            .or_else(|| result.get("stats").and_then(crate::mock::summary_is_active));
        if let Some(active) = active_opt {
            if active {
                app.sessions[idx].status = AgentStatus::Running;
            } else {
                let live_recent = latest_live_event_for_sids(app, &[&effective_sid, &raw_sid], Some(idx))
                    .map(|ts| ts.elapsed() < Duration::from_secs(4))
                    .unwrap_or(false);
                if !live_recent
                    && !crate::components::activity_status::is_send_grace_active(idx, 4000)
                    && crate::components::activity_status::activity_for_agent(idx).is_none()
                {
                    app.sessions[idx].status = AgentStatus::Idle;
                }
            }
        }
        let pending_guard = app.is_model_change_pending_for(Some(idx), Some(&effective_sid));
        if let Some(m) = crate::mock::extract_model_label(result.get("model")) {
            if !pending_guard {
                app.sessions[idx].model = m.clone();
                if idx == app.focus_agent_idx {
                    app.model_name = m;
                }
            }
        }
        let tl = crate::thinking_levels::parse_thinking_level_value(result.get("thinkingLevel"));
        let avail = crate::thinking_levels::extract_available_levels_from_payload(result);
        if !pending_guard && (tl.is_some() || avail.is_some()) {
            app.apply_session_thinking_state(idx, tl, avail);
        }
        changed = true;
    }

    let is_focused_sid = resolved_idx == Some(app.focus_agent_idx)
        || app.active_session_id.as_deref() == Some(effective_sid.as_str())
        || app.active_session_id.as_deref() == Some(raw_sid.as_str());
    if is_focused_sid {
        if let Some(w) = win {
            app.context_window = Some(w);
        }
        app.context_card_data = crate::ui_orchestrator::build_context_card_data_for_app(app);
        changed = true;
    }
    changed
}

pub(crate) fn request_stats_for_sid(app: &PrimeAgentApp, sid: &str) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    let canonical = canonical_session_id(app, sid);
    let gen = next_stats_request_gen(&canonical);
    ctrl.send_rpc_tracked(
        "session.stats",
        json!({ "sessionId": sid }),
        Some(format!("stats:{}:{}", gen, canonical)),
    );
}

const PUMP_TIME_BUDGET: Duration = Duration::from_millis(8);
const PUMP_MAX_NON_DELTA_PER_TICK: usize = 512;

thread_local! {
    /// Leftover BridgeEvents that exceeded this tick's time/count budget. Preserved FIFO for next tick.
    static PUMP_DEFERRED_EVENTS: std::cell::RefCell<std::collections::VecDeque<BridgeEvent>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
    static PUMP_LAST_REDRAW_AT: std::cell::RefCell<Instant> =
        std::cell::RefCell::new(Instant::now() - Duration::from_secs(1));
}

#[derive(Default)]
pub struct BridgePumpStats {
    pub examined: usize,
    pub processed: usize,
    pub deferred_remaining: usize,
    pub deltas_coalesced: usize,
    pub delta_batches_applied: usize,
    pub time_budget_hit: bool,
    pub elapsed_micros: u64,
}

fn pump_deferred_len() -> usize {
    PUMP_DEFERRED_EVENTS.with(|q| q.borrow().len())
}

fn take_deferred_batch() -> Vec<BridgeEvent> {
    PUMP_DEFERRED_EVENTS.with(|q| q.borrow_mut().drain(..).collect())
}

fn stash_deferred_events(events: impl IntoIterator<Item = BridgeEvent>) {
    PUMP_DEFERRED_EVENTS.with(|q| {
        let mut g = q.borrow_mut();
        for ev in events { g.push_back(ev); }
    });
}

fn clear_deferred_events() {
    PUMP_DEFERRED_EVENTS.with(|q| q.borrow_mut().clear());
}

fn handle_bridge_disconnect(app: &mut PrimeAgentApp, reason: Option<&str>) {
    // Capture currently focused session's file path BEFORE clearing session_list_cache so
    // `run_connection_loop` can pass `sessionPath` to `daemon.connect` on reconnect.
    app.record_focused_session_path_for_reconnect();
    app.session_refresh_in_flight = false;
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(mut slot) = ctrl.client.lock() { *slot = None; }
        ctrl.set_state(BridgeConnectionState::OfflineMock);
        if let Ok(mut f) = ctrl.list_refresh_in_flight.lock() { *f = false; }
        ctrl.pending_sessions_refresh.store(false, Ordering::SeqCst);
        if let Ok(mut started) = ctrl.session_refresh_started_at.lock() { *started = None; }
        if let Ok(mut t) = ctrl.last_list_refresh.lock() {
            *t = std::time::Instant::now() - std::time::Duration::from_secs(20);
        }
        if let Ok(mut ops) = ctrl.pending_ops.lock() { ops.clear(); }
        if let Ok(mut pending) = ctrl.inspect_attach_pending.lock() { pending.clear(); }
        // Clear stale active-session cache so inactive saved sessions are never hidden
        // by ghost entries across disconnect/reconnect.
        if let Ok(mut cache) = ctrl.session_list_cache.lock() { cache.clear(); }
        if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() { pmap.clear(); }
        if let Ok(mut live) = ctrl.last_live_event_by_sid.lock() { live.clear(); }
        if let Ok(mut fetched) = ctrl.last_sessions_list_fetched_at.lock() { *fetched = None; }
    }
    USER_PYTHON_CELL_INDICES.with(|m| m.borrow_mut().clear());
    RESYNC_NEEDS_HISTORY_HYDRATION.with(|s| s.borrow_mut().clear());
    LAST_DAEMON_SWITCH_RESYNC.with(|r| *r.borrow_mut() = None);
    crate::components::sidebar::invalidate_saved_sessions_cache();
    crate::components::queue_panel::clear_in_flight_queue_requests();
    crate::components::inspect::clear_all_inspect_in_flight_and_backoff();
    clear_deferred_events();
    if let Some(msg) = reason {
        log_bridge(&format!("bridge disconnected: {}", msg));
    }
    app.bridge_connected = false;
    app.bridge_state_label = "pending connection".into();
    app.bridge_status_color = 0x94a3b8;
    crate::components::activity_status::clear_all_activities();
    for s in app.sessions.iter_mut() {
        if s.status == AgentStatus::Running { s.status = AgentStatus::Idle; }
    }
}

/// Fast-path slot resolution for stream deltas. Avoids `related_session_ids` graph walk and
/// `session_list_cache` scans when the envelope already carries a directly-mapped id.
fn fast_slot_index_for_stream(app: &PrimeAgentApp, data: &Value, session_id: Option<&str>) -> Option<usize> {
    let mut candidates: Vec<&str> = Vec::with_capacity(4);
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) { candidates.push(sid); }
    for k in ["activeSessionId", "sessionId", "session_id"] {
        if let Some(s) = data.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            candidates.push(s);
        }
    }
    if let Some(ev) = data.get("event") {
        for k in ["activeSessionId", "sessionId"] {
            if let Some(s) = ev.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                candidates.push(s);
            }
        }
    }
    for c in &candidates {
        if let Some(&idx) = app.session_id_to_index.get(*c) {
            if idx < app.sessions.len() { return Some(idx); }
        }
        if let Some(ctrl) = app.bridge.as_ref() {
            // Cheap lock lookups only (no graph traversal).
            if let Ok(map) = ctrl.session_ids.lock() {
                if let Some((&idx, _)) = map.iter().find(|(_, v)| v.as_str() == *c) {
                    if idx < app.sessions.len() { return Some(idx); }
                }
            }
            if let Ok(aliases) = ctrl.session_alias_ids.lock() {
                if let Some(target) = aliases.get(*c) {
                    if let Some(&idx) = app.session_id_to_index.get(target) {
                        if idx < app.sessions.len() { return Some(idx); }
                    }
                    if let Ok(map) = ctrl.session_ids.lock() {
                        if let Some((&idx, _)) = map.iter().find(|(_, v)| v.as_str() == target.as_str()) {
                            if idx < app.sessions.len() { return Some(idx); }
                        }
                    }
                }
            }
        }
    }
    if candidates.is_empty() {
        // No routing id on delta: fall back to focused/active slot.
        if let Some(sid) = app.active_session_id.as_deref() {
            if let Some(&idx) = app.session_id_to_index.get(sid) {
                if idx < app.sessions.len() { return Some(idx); }
            }
        }
        if app.sessions.len() == 1 { return Some(0); }
    }
    None
}

fn is_text_or_thinking_delta_ev(ev: &BridgeEvent) -> bool {
    let BridgeEvent::Notification { event, data, .. } = ev else { return false; };
    if event != "session.event" && event != "observed_session_event" { return false; }
    // Cheap check without allocating clone: check data / data.event / data.assistantMessageEvent type tags.
    fn check(v: &Value, depth: usize) -> bool {
        if depth > 3 { return false; }
        let t = v.get("type").and_then(Value::as_str).unwrap_or("");
        if t == "message_update" {
            let st = v.get("assistantMessageEvent").and_then(|a| a.get("type")).and_then(Value::as_str).unwrap_or("");
            return st == "text_delta" || st == "thinking_delta";
        }
        if t == "session_event" || t == "observed_session_event" || t == "session.event" || v.get("event").is_some() {
            if let Some(inner) = v.get("event") { return check(inner, depth + 1); }
        }
        false
    }
    check(data, 0)
}

/// Extract (conv_key_hint, delta_kind, content_index, delta_text) from a pure message_update delta
/// without cloning the JSON payload.
fn borrow_delta_info<'a>(data: &'a Value) -> Option<(usize, bool, &'a str)> {
    fn find_ame(v: &Value, depth: usize) -> Option<&Value> {
        if depth > 3 { return None; }
        let t = v.get("type").and_then(Value::as_str).unwrap_or("");
        if t == "message_update" { return v.get("assistantMessageEvent"); }
        v.get("event").and_then(|inner| find_ame(inner, depth + 1))
    }
    let ame = find_ame(data, 0)?;
    let st = ame.get("type").and_then(Value::as_str)?;
    let is_thinking = match st { "text_delta" => false, "thinking_delta" => true, _ => return None };
    let txt = ame.get("delta").and_then(Value::as_str).unwrap_or("");
    if txt.is_empty() { return None; }
    let ci = ame.get("contentIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
    Some((ci, is_thinking, txt))
}

fn resolve_delta_conv_key(app: &PrimeAgentApp, data: &Value, session_id: Option<&str>, target_idx: Option<usize>) -> String {
    if let Some(idx) = target_idx {
        if let Some(sid) = active_session_id_for_slot(app, idx) {
            return canonical_session_id(app, &sid);
        }
    }
    if let Some(sid) = event_session_id(session_id, data) {
        return canonical_session_id(app, &sid);
    }
    app.active_session_id.as_deref().map(|s| canonical_session_id(app, s)).unwrap_or_else(|| "__default__".to_string())
}

/// Classify whether an event is live streaming output or turn lifecycle that must be rendered immediately.
fn is_realtime_stream_event(ev: &BridgeEvent) -> bool {
    match ev {
        BridgeEvent::Disconnected(_) | BridgeEvent::Connected | BridgeEvent::Response { .. } => true,
        BridgeEvent::Notification { event, data, .. } => {
            // Session state / turn / python lifecycle must never wait behind backlog
            if matches!(
                event.as_str(),
                "session.closed"
                    | "session.replaced"
                    | "session.resynced"
                    | "daemon.ready"
                    | "daemon.disconnected"
                    | "python.kernel_status"
            ) {
                return true;
            }
            let inner = borrow_inner_session_event(data);
            let t = inner.get("type").and_then(Value::as_str).unwrap_or("");
            if is_text_or_thinking_delta_ev(ev) {
                return true;
            }
            matches!(
                t,
                "message_start" | "message_end" | "agent_start" | "agent_end" | "agent_settled"
                    | "turn_start" | "turn_end"
                    | "tool_execution_start" | "tool_execution_end"
                    | "auto_retry_start" | "auto_retry_end"
                    | "compaction_start" | "compaction_end"
                    | "user_python_start" | "user_python_output" | "user_python_end"
                    | "session_action_update" | "session_info_changed"
            )
        }
    }
}

#[derive(Default)]
struct DeltaCoalescer {
    groups: Vec<(usize, String, bool, usize, String)>,
    bytes: usize,
}

impl DeltaCoalescer {
    fn push(&mut self, idx: usize, conv_key: String, content_index: usize, is_thinking: bool, txt: &str) {
        if let Some(last) = self.groups.last_mut() {
            if last.0 == idx && last.2 == is_thinking && last.3 == content_index && last.1 == conv_key {
                last.4.push_str(txt);
                self.bytes += txt.len();
                return;
            }
        }
        // Check small group cache (up to 16 interleaved groups).
        let limit = self.groups.len().min(16);
        let start_g = self.groups.len() - limit;
        for g in self.groups[start_g..].iter_mut() {
            if g.0 == idx && g.2 == is_thinking && g.3 == content_index && g.1 == conv_key {
                g.4.push_str(txt);
                self.bytes += txt.len();
                return;
            }
        }
        self.groups.push((idx, conv_key, is_thinking, content_index, txt.to_string()));
        self.bytes += txt.len();
    }

    fn flush(&mut self, app: &mut PrimeAgentApp) -> usize {
        if self.groups.is_empty() { return 0; }
        let mut n = 0;
        for (d_idx, d_key, d_think, d_ci, mut d_buf) in self.groups.drain(..) {
            flush_delta_group(app, d_idx, &d_key, d_think, d_ci, &mut d_buf);
            n += 1;
        }
        self.bytes = 0;
        n
    }
}


/// Apply a merged delta buffer for `(conv_key, is_thinking, content_index)` to session `idx` in ONE push_str.
/// Uses `convert_session_event_for` once per merged batch so sequence/dedup flags remain accurate,
/// or directly appends when no sequence tracking is needed and sets the delta flag via one call.
fn flush_delta_group(
    app: &mut PrimeAgentApp,
    idx: usize,
    conv_key: &str,
    is_thinking: bool,
    content_index: usize,
    merged: &mut String,
) {
    if merged.is_empty() || idx >= app.sessions.len() { merged.clear(); return; }
    let kind = if is_thinking { "thinking_delta" } else { "text_delta" };
    let ev = json!({
        "type": "message_update",
        "assistantMessageEvent": { "type": kind, "delta": merged.as_str(), "contentIndex": content_index }
    });
    let updates = convert_session_event_for(&ev, Some(conv_key));
    apply_delta_updates_only(conv_key, &mut app.sessions[idx].blocks, &updates);
    merged.clear();
}


/// Non-blocking event pump called from `PrimeAgentApp::render` and from the timer in `start_for_app`.
pub fn pump_bridge_events(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) -> bool {
    // Catch any panic here so it NEVER unwinds through GPUI's extern "system" WndProc callback
    // (which triggers STATUS_STACK_BUFFER_OVERRUN 0xc0000409 "panic in a function that cannot unwind").
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pump_bridge_events_inner(app, cx, true).0
    }));
    // Deferred queue refresh + initial backlog fetch (pure RPC send, no App RefCell borrow)
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::components::queue_panel::pump_deferred_queue_refresh_throttled(app);
    }));
    res.unwrap_or(false)
}

/// Unbounded / budgeted pump variant for stress tests and benchmarks. Returns stats.
pub fn pump_bridge_events_with_stats(
    app: &mut PrimeAgentApp,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
    budgeted: bool,
) -> (bool, BridgePumpStats) {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pump_bridge_events_inner(app, cx, budgeted)))
        .unwrap_or((false, BridgePumpStats::default()))
}

fn pump_bridge_events_inner(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>, budgeted: bool) -> (bool, BridgePumpStats) {
    let pump_t0 = Instant::now();
    let mut stats = BridgePumpStats::default();
    // Only sync peek var snapshot when a peek or hover is active (avoid O(sessions*vars) cache rebuild on every pump).
    // Only refresh peek snapshot when a peek overlay is active (layout.rs also updates it during render).
    if crate::components::code_vars::active_peek().is_some() {
        crate::components::code_vars::update_peek_snapshot(app);
    }
    for (agent_idx, var_name) in crate::components::code_vars::take_pending_inspect_refresh() {
        if app
            .sessions
            .get(agent_idx)
            .map(|s| s.status == AgentStatus::Running)
            .unwrap_or(false)
        {
            continue;
        }
        if let Some(sid) = app.session_id_for_agent(agent_idx) {
            if !crate::components::inspect::is_inspect_in_flight_for_sid(&sid)
                && !crate::components::inspect::is_inspect_in_backoff(&sid)
            {
                if let Some(ctrl) = app.bridge.as_ref() {
                    ctrl.request_inspect_refresh_for(&sid);
                }
            }
        }
        app.request_inspect_detail_for(agent_idx, &var_name, cx);
    }
    let polled: Vec<BridgeEvent> = {
        let client = app.bridge.as_ref().and_then(|ctrl| ctrl.get_client());
        match client {
            Some(c) => {
                // Drain a generous batch (up to 8192) so a burst of waking/history events cannot
                // sit ahead of live deltas in the mpsc channel (500-cap caused multi-second latency
                // on waking long-context sessions!).
                let mut v = c.poll_events_limit(8192);
                // Also do one more pull if still full, to catch real-time deltas behind a big burst
                if v.len() >= 8192 {
                    let extra = c.poll_events_limit(4096);
                    if !extra.is_empty() { v.extend(extra); }
                }
                v
            }
            None => Vec::new(),
        }
    };

    // Expire stale pending python cells so UI never gets stuck on running.
    let mut changed = false;
    let expired_cells: Vec<(usize, Option<String>, String)> = app.bridge.as_ref().map(|ctrl| {
        ctrl.pending_cells.lock().map(|mut pending| {
            let keys: Vec<String> = pending.iter()
                .filter(|(_, p)| p.started.elapsed() > p.timeout)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| pending.remove(&k).map(|p| (p.session_idx, p.session_id, p.code)))
                .collect()
        }).unwrap_or_default()
    }).unwrap_or_default();
    for (fallback_idx, cell_sid, code) in expired_cells {
        let idx = cell_sid.as_deref()
            .and_then(|s| session_index_by_sid(app, s))
            .unwrap_or(fallback_idx);
        if let Some(session) = app.sessions.get_mut(idx) {
            let ix_opt = session.blocks.iter().enumerate().rev().find_map(|(i, b)| {
                match b { Block::CodeCell { code: c, status, .. } if status == "running" && c == &code => Some(i), _ => None }
            }).or_else(|| find_pending_cell_index(&session.blocks, idx));
            if let Some(ix) = ix_opt {
                if let Block::CodeCell { status, stderr, .. } = &mut session.blocks[ix] {
                    *status = "error".into();
                    *stderr = "python.exec timed out".into();
                    changed = true;
                }
            }
        }
    }

    // Priority-lane separation: real-time stream deltas and turn/tool lifecycle boundaries must NEVER
    // queue behind thousands of waking/history non-delta events (root cause of waking-session stream stall).
    let mut deferred_old = take_deferred_batch();
    let mut all_incoming: Vec<BridgeEvent> = Vec::with_capacity(deferred_old.len() + polled.len());
    all_incoming.append(&mut deferred_old);
    all_incoming.extend(polled);

    let mut realtime_lane: std::collections::VecDeque<BridgeEvent> = std::collections::VecDeque::new();
    let mut backlog_lane: std::collections::VecDeque<BridgeEvent> = std::collections::VecDeque::new();
    for ev in all_incoming {
        if is_realtime_stream_event(&ev) {
            realtime_lane.push_back(ev);
        } else {
            backlog_lane.push_back(ev);
        }
    }
    // Process realtime lane FIRST, then process as many non-realtime events from backlog as fit in budget.
    let mut work: std::collections::VecDeque<BridgeEvent> = realtime_lane;
    work.extend(backlog_lane);
    let mut coalescer = DeltaCoalescer::default();
    let mut non_delta_count: usize = 0usize;

    macro_rules! flush_deltas {
        () => {{
            stats.delta_batches_applied += coalescer.flush(app);
        }};
    }

    while let Some(ev) = work.pop_front() {
        stats.examined += 1;
        // Realtime stream events bypass time budget so tokens never stall during waking bursts.
        let ev_is_realtime = is_realtime_stream_event(&ev);
        if !ev_is_realtime && budgeted && (stats.examined & 31 == 0) {
            if pump_t0.elapsed() >= PUMP_TIME_BUDGET {
                flush_deltas!();
                stash_deferred_events(std::iter::once(ev).chain(work.into_iter()));
                stats.time_budget_hit = true;
                break;
            }
        }
        if !ev_is_realtime && budgeted && non_delta_count >= PUMP_MAX_NON_DELTA_PER_TICK {
            flush_deltas!();
            stash_deferred_events(std::iter::once(ev).chain(work.into_iter()));
            break;
        }

        // Coalesce pure text/thinking deltas before running the full match arm.
        let is_delta = matches!(ev, BridgeEvent::Notification { .. }) && is_text_or_thinking_delta_ev(&ev);
        if is_delta {
            if let BridgeEvent::Notification { session_id, data, .. } = &ev {
                let target_idx = fast_slot_index_for_stream(app, data, session_id.as_deref())
                    .or_else(|| resolve_slot_index_for_event(app, data, session_id.as_deref()));
                if let Some(d_idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                    if let Some((d_ci, d_think, d_txt)) = borrow_delta_info(data) {
                        let inner_ref = borrow_inner_session_event(data);
                        let conv_key = resolve_delta_conv_key(app, data, session_id.as_deref(), Some(d_idx));
                        // Deduplicate by `(generation, sequence)` on the outer `data` envelope BEFORE merging
                        // so replayed deltas (whose cursor/sequence live on `data.meta.cursor` / `data.cursor` /
                        // `data.sequence`) never enter the merged string or flip activity status.
                        // (flush_delta_group calls convert_session_event_for on a synthetic sequence-less event which
                        // skips sequence check and only updates delta_flag_set, so sequence is checked exactly once here.)
                        if crate::protocol::is_duplicate_event_sequence(&conv_key, data) {
                            continue;
                        }
                        // Activity strip must still see every non-duplicate delta so phase updates Thinking -> Writing immediately.
                        app.sessions[d_idx].status = AgentStatus::Running;
                        record_live_event_for_session(app, Some(d_idx), Some(&conv_key));
                        crate::components::activity_status::on_session_activity_event_with_running(
                            d_idx,
                            "message_update",
                            inner_ref,
                            true,
                        );
                        coalescer.push(d_idx, conv_key, d_ci, d_think, d_txt);
                        stats.deltas_coalesced += 1;
                        stats.processed += 1;
                        changed = true;
                        if coalescer.bytes >= 131_072 || (!budgeted && work.is_empty()) {
                            flush_deltas!();
                        }
                        continue;
                    }
                }
            }
        }

        // Non-delta boundary: flush buffered deltas first to preserve cross-block/event ordering.
        flush_deltas!();
        if !ev_is_realtime { non_delta_count += 1; }
        stats.processed += 1;
        let __ev_kind_key = match &ev {
            BridgeEvent::Disconnected(_) => "disconnected".to_string(),
            BridgeEvent::Notification { data, .. } => format!("evt:{}", data.get("type").and_then(Value::as_str).unwrap_or("unknown")),
            BridgeEvent::Response { .. } => "response".to_string(),
            BridgeEvent::Connected => "connected".to_string(),
        };
        let ev_outcome = crate::diagnostics::run_guarded(&format!("bridge-event:{}", __ev_kind_key), "poison-event", || {
            let mut __ev_changed = false;
                    match ev {
            BridgeEvent::Disconnected(msg) => {
                handle_bridge_disconnect(app, Some(&msg));
                __ev_changed = true;
            }
            BridgeEvent::Response { id, ok, result, error } => {
                // 1) Python.exec cells tracked in pending_cells
                let pending_hit = app.bridge.as_ref().and_then(|ctrl| {
                    ctrl.pending_cells.lock().ok().and_then(|mut m| m.remove(&id))
                });
                if let Some(p) = pending_hit {
                    let target_slot_idx = p.session_id.as_deref()
                        .and_then(|s| session_index_by_sid(app, s))
                        .unwrap_or(p.session_idx);
                    if let Some(session) = app.sessions.get_mut(target_slot_idx) {
                        let duration_s = p.started.elapsed().as_secs_f32();
                        let ix_opt = session.blocks.iter().enumerate().rev().find_map(|(i, b)| {
                            match b {
                                Block::CodeCell { code, status, .. } if status == "running" && code == &p.code => Some(i),
                                _ => None,
                            }
                        }).or_else(|| find_pending_cell_index(&session.blocks, target_slot_idx));
                        let code_s = ix_opt.and_then(|ix| match &session.blocks[ix] { Block::CodeCell { code, .. } => Some(code.clone()), _ => None }).unwrap_or_else(|| p.code.clone());
                        let dur_ms = result.get("durationMs").and_then(Value::as_f64).map(|ms| ms as f32 / 1000.0).unwrap_or(duration_s);
                        let err_msg = result.get("error").and_then(Value::as_str).unwrap_or("").to_string();
                        let stderr_s = if !ok {
                            error.clone().unwrap_or_else(|| "python.exec failed".into())
                        } else {
                            let se = result.get("stderr").and_then(Value::as_str).unwrap_or("").to_string();
                            if err_msg.is_empty() { se } else if se.is_empty() { err_msg.clone() } else { format!("{}\n{}", se, err_msg) }
                        };
                        let st_s = if ok && err_msg.is_empty() { "ok" } else { "error" }.to_string();
                        let prev_pv = ix_opt.map(|ix| match &session.blocks[ix] { Block::CodeCell { persistent_vars, .. } => persistent_vars.clone(), _ => Vec::new() }).unwrap_or_default();
                        let pv = resolve_cell_persistent_vars(&extract_persistent_vars_from_value(&result), &code_s);
                        let pv = if !pv.is_empty() { pv } else { prev_pv };
                        let exec_stdout = result.get("stdout").and_then(Value::as_str).unwrap_or("").to_string();
                        let exec_raw_result = result.get("result").and_then(Value::as_str).or_else(|| result.get("resultRepr").and_then(Value::as_str)).map(str::to_string);
                        let exec_result = crate::protocol::dedup_code_cell_result(exec_raw_result, &exec_stdout).unwrap_or_default();
                        let cell = Block::CodeCell {
                            code: code_s,
                            status: st_s,
                            duration: format!("{:.2}s", dur_ms),
                            stdout: exec_stdout,
                            result: exec_result,
                            stderr: stderr_s,
                            internal_tools: Vec::new(),
                            persistent_vars: pv,
                        };
                        if let Some(ix) = ix_opt { session.blocks[ix] = cell; } else { session.blocks.push(cell); }
                        if let Some(imgs) = result.get("images").and_then(Value::as_array) {
                            push_image_values(&mut session.blocks, imgs, "Output image");
                        }
                        session.status = AgentStatus::Idle;
                        if let Some(sid) = session_id_of_slot(app, target_slot_idx) {
                            crate::components::inspect::reset_inspect_backoff(&sid);
                            app.mark_vars_dirty(sid.clone());
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.send_inspect_list_tracked(target_slot_idx, Some(sid));
                            }
                        }
                        __ev_changed = true;
                    }
                    return false;
                }

                // 2) Tracked async RPC operations in pending_ops
                let op_tag = app.bridge.as_ref().and_then(|ctrl| {
                    ctrl.pending_ops.lock().ok().and_then(|mut m| m.remove(&id))
                });
                if let Some(tag) = op_tag {
                    if tag.starts_with("agent.abort:") {
                        if handle_agent_abort_rpc_response(app, ok, &result, error.as_deref()) {
                            __ev_changed = true;
                        }
                    } else if tag.starts_with("queue.list:") || tag.starts_with("queue.mutate:") {
                        if let Some((key, refetch)) = crate::components::queue_panel::on_queue_rpc_response(&tag, ok, &result, error.clone()) {
                            if refetch {
                                crate::components::queue_panel::request_queue_list(app, &key);
                            }
                        }
                        __ev_changed = true;
                    } else if crate::components::settings_real::is_settings_rpc_tag(&tag) {
                        crate::components::settings_real::on_settings_rpc_response(&tag, ok, &result, error.clone());
                        __ev_changed = true;
                    } else if tag.starts_with("session.stats_detail:") {
                        let key = tag["session.stats_detail:".len()..].to_string();
                        crate::components::session_manager_modal::handle_session_stats_detail(app, &key, ok, &result, error.as_deref());
                        __ev_changed = true;
                    } else if tag.starts_with("session.delete_saved:") {
                        crate::components::session_manager_modal::handle_session_mgmt_rpc_result(app, "session.delete_saved", ok, &result, error.as_deref());
                        __ev_changed = true;
                    } else if tag.starts_with("session.export:") {
                        crate::components::session_manager_modal::handle_session_mgmt_rpc_result(app, "session.export", ok, &result, error.as_deref());
                        __ev_changed = true;
                    } else if tag.starts_with("session.import:") {
                        crate::components::session_manager_modal::handle_session_mgmt_rpc_result(app, "session.import", ok, &result, error.as_deref());
                        __ev_changed = true;
                    } else if tag == "daemons.list" || tag == "daemons.connect" || tag.starts_with("daemons.connect:") {
                        crate::components::settings_real::on_settings_rpc_response(&tag, ok, &result, error.clone());
                        if ok && (tag == "daemons.connect" || tag.starts_with("daemons.connect:")) {
                            trigger_daemon_switch_resync(app, Some(&result), true);
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.detail.sid:") || tag.starts_with("inspect.detail:") {
                        // Parse optional sid: our tag is `inspect.detail.sid:<sid>:<name>`; C group uses `inspect.detail:<name>`.
                        let (tag_sid, name) = if let Some(rest) = tag.strip_prefix("inspect.detail.sid:") {
                            if let Some((s, n)) = rest.split_once(':') { (s.to_string(), n.to_string()) } else { (String::new(), rest.to_string()) }
                        } else {
                            (String::new(), tag["inspect.detail:".len()..].to_string())
                        };
                        let resolved_sid = if !tag_sid.is_empty() { Some(tag_sid) } else {
                            session_id_of_slot(app, app.inspect_state.target_agent_idx.unwrap_or(app.focus_agent_idx))
                        };
                        if ok {
                            let normalized = if result.get("error").is_some() {
                                result.clone()
                            } else {
                                normalize_inspect_detail(result.clone())
                            };
                            let has_error = normalized.get("error").map(|e| e.is_string()).unwrap_or(false);
                            if !has_error && !name.is_empty() {
                                let children = extract_detail_children(&normalized);
                                if !children.is_empty() {
                                    if let Some(sid) = resolved_sid.as_ref() {
                                        if let Some(vars) = app.vars_by_session.get_mut(sid) {
                                            insert_children_at_path(vars, &name, children.clone());
                                        }
                                        if let Some(idx) = session_index_by_sid(app, sid) {
                                            if let Some(s) = app.sessions.get_mut(idx) {
                                                insert_children_at_path(&mut s.vars, &name, children);
                                            }
                                        }
                                    }
                                }
                            }
                            app.inspect_detail = Some(normalized);
                        } else if error.as_deref().unwrap_or("").contains("method_not_found") {
                            if let Some(sid) = resolved_sid {
                                if let Some(ctrl) = app.bridge.as_ref() {
                                    ctrl.send_rpc_tracked("inspect.eval", json!({ "expr": name, "sessionId": sid }), Some(format!("inspect.detail_fallback:{}", name)));
                                }
                            }
                        } else if error.as_deref().unwrap_or("").contains("session_not_found") || error.as_deref().unwrap_or("").contains("Session is not attached") {
                            if let (Some(sid), Some(ctrl)) = (resolved_sid, app.bridge.as_ref()) {
                                ctrl.request_inspect_session_attach(&sid);
                            }
                        } else {
                            app.inspect_detail = Some(json!({ "error": error.unwrap_or_else(|| "inspect.detail failed".into()) }));
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.detail_fallback:") {
                        if ok {
                            let children = extract_detail_children(&result);
                            let name = result.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            app.inspect_detail = Some(normalize_inspect_detail(result));
                            if !children.is_empty() && !name.is_empty() {
                                let target_idx = app.inspect_state.target_agent_idx.unwrap_or(app.focus_agent_idx);
                                if let Some(sid) = session_id_of_slot(app, target_idx) {
                                    if let Some(vars) = app.vars_by_session.get_mut(&sid) {
                                        insert_children_at_path(vars, &name, children.clone());
                                    }
                                    if let Some(idx) = session_index_by_sid(app, &sid) {
                                        if let Some(s) = app.sessions.get_mut(idx) {
                                            insert_children_at_path(&mut s.vars, &name, children);
                                        }
                                    }
                                }
                            }
                        } else {
                            app.inspect_detail = Some(json!({ "error": error.unwrap_or_else(|| "inspect.eval failed".into()) }));
                        }
                        __ev_changed = true;
                    } else if tag == "inspect.eval" {
                        if ok {
                            if let Some(err) = result.get("error").and_then(Value::as_str) {
                                app.inspect_state.eval_result = Some(err.to_string());
                            } else if let Some(txt) = extract_eval_result_text(&result) {
                                app.inspect_state.eval_result = Some(txt);
                            } else {
                                app.inspect_state.eval_result = Some(result.to_string());
                            }
                            // Also surface eval detail for variable detail viewers.
                            app.inspect_detail = Some(normalize_inspect_detail(result));
                        } else {
                            app.inspect_state.eval_result = Some(format!("Error: {}", error.unwrap_or_else(|| "inspect.eval failed".into())));
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.open:") {
                        let sid = tag["inspect.open:".len()..].to_string();
                        if let Some(ctrl) = app.bridge.as_ref() {
                            if let Ok(mut pending) = ctrl.inspect_attach_pending.lock() { pending.remove(&sid); }
                        }
                        let attached_sid = result.get("activeSessionId").and_then(Value::as_str)
                            .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str))
                            .unwrap_or(&sid).to_string();
                        if ok {
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.request_inspect_refresh_for(&attached_sid);
                                if attached_sid != sid {
                                    ctrl.request_inspect_refresh_for(&sid);
                                }
                            }
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.list:") || tag.starts_with("inspect.list.idx:") {
                        let (tag_sid_opt, fallback_idx) = if let Some(rest_idx) = tag.strip_prefix("inspect.list.idx:") {
                            match rest_idx.split_once(':') {
                                Some((a, b)) => (Some(b.to_string()), a.parse::<usize>().ok()),
                                None => (None, rest_idx.parse::<usize>().ok()),
                            }
                        } else {
                            (Some(tag["inspect.list:".len()..].to_string()), None)
                        };
                        if let Some(ref ts) = tag_sid_opt {
                            crate::components::inspect::release_inspect_in_flight(ts);
                        }
                        let backend_err = result.get("error").and_then(Value::as_str).filter(|s| !s.is_empty());
                        if ok && backend_err.is_none() {
                            let resp_sid = result.get("sessionId").or_else(|| result.get("activeSessionId")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string());
                            let sid_opt = tag_sid_opt.or_else(|| resp_sid.clone()).or_else(|| fallback_idx.and_then(|i| session_id_of_slot(app, i)));
                            if let Some(sid) = sid_opt {
                                crate::components::inspect::release_inspect_in_flight(&sid);
                                crate::components::inspect::record_inspect_success(&sid);
                                if let Some(vars) = map_inspect_vars(&result) {
                                    if let Some(idx) = session_index_by_sid(app, &sid) {
                                        let merged = crate::components::inspect::merge_root_vars(app.vars_for_agent(idx), vars);
                                        let aliases = app.session_id_aliases_for(idx);
                                        for key in &aliases {
                                            app.vars_by_session.insert(key.clone(), merged.clone());
                                            crate::components::inspect::record_inspect_success(key);
                                        }
                                        app.vars_by_session.insert(sid.clone(), merged.clone());
                                        app.sessions[idx].vars = merged;
                                        for a in &aliases { app.vars_dirty_sids.remove(a); }
                                    } else {
                                        app.vars_by_session.insert(sid.clone(), vars);
                                    }
                                    app.vars_dirty_sids.remove(&sid);
                                    if let Some(ctrl) = app.bridge.as_ref() {
                                        if let Ok(mut pending) = ctrl.inspect_attach_pending.lock() { pending.remove(&sid); }
                                    }
                                    __ev_changed = true;
                                }
                            }
                        } else {
                            let err_s: String = error.clone().or_else(|| backend_err.map(|s| s.to_string())).unwrap_or_default();
                            let req_sid = tag_sid_opt.or_else(|| fallback_idx.and_then(|i| session_id_of_slot(app, i)));
                            if let Some(ref sid) = req_sid {
                                crate::components::inspect::release_inspect_in_flight(sid);
                                crate::components::inspect::record_inspect_failure(sid, &err_s);
                            }
                            // Fetch failed (kernel error or attach error): never wipe existing cached vars with [].
                            // Keep previous vars on transient failure; retry after backoff / on-change / manual refresh.
                            if err_s.contains("session_not_found") || err_s.contains("Session is not attached") {
                                if let (Some(sid), Some(ctrl)) = (req_sid, app.bridge.as_ref()) {
                                    // Do not clear vars_by_session on attach failure; auto-attach non-destructively and retry.
                                    ctrl.request_inspect_session_attach(&sid);
                                    app.mark_vars_dirty(sid);
                                }
                            } else if err_s.contains("method_not_found") {
                                if let Some(sid) = req_sid {
                                    app.vars_by_session.entry(sid).or_default();
                                }
                            }
                        }
                    } else if tag.starts_with("slash.exec:") {
                        let cmd_method = tag["slash.exec:".len()..].to_string();
                        if ok {
                            request_sessions_refresh(app, true);
                            request_initial_state_refresh(app);
                            let model_guard = app.is_model_change_pending_for(Some(app.focus_agent_idx), app.active_session_id.as_deref());
                            let slash_model = crate::mock::extract_model_label(result.get("model")).or_else(|| {
                                (cmd_method == "daemon.set_model")
                                    .then(|| crate::mock::extract_model_label(Some(&result)))
                                    .flatten()
                            });
                            if let Some(m) = slash_model {
                                if !model_guard {
                                    app.model_name = m.clone();
                                    if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) { s.model = m; }
                                }
                            }
                            let tl = crate::thinking_levels::parse_thinking_level_value(
                                result.get("thinkingLevel").or_else(|| result.get("level")),
                            );
                            let avail = crate::thinking_levels::extract_available_levels_from_payload(&result).or_else(|| {
                                (cmd_method == "daemon.set_model")
                                    .then(|| crate::thinking_levels::compute_supported_levels_from_model_json(&result))
                                    .flatten()
                            });
                            if tl.is_some() || avail.is_some() {
                                app.apply_session_thinking_state(app.focus_agent_idx, tl, avail);
                            }
                            if let Some(sid) = app.active_session_id.clone() {
                                request_history_for_sid(app, &sid);
                                if let Some(ctrl) = app.bridge.as_ref() {
                                    ctrl.send_inspect_list_tracked(0, Some(sid));
                                }
                            }
                            if let Some(p) = result.get("path").and_then(Value::as_str) {
                                if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) {
                                    s.blocks.push(Block::AssistantText { text: format!("Exported: {}", p) });
                                }
                            } else if cmd_method == "daemon.set_session_name" {
                                crate::components::sidebar::invalidate_saved_sessions_cache();
                            } else if cmd_method == "daemon.new_session" || cmd_method == "daemon.fork" || cmd_method == "daemon.import_jsonl" {
                                app.history_loaded_sids.clear();
                            }
                            __ev_changed = true;
                        } else {
                            let err = error.unwrap_or_else(|| "command failed".into());
                            if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) {
                                s.blocks.push(Block::AssistantText { text: format!("[slash] {}", err) });
                            }
                            __ev_changed = true;
                        }
                        } else if tag.starts_with("history:") || tag.starts_with("resync_history:") {
                        let is_resync_history = tag.starts_with("resync_history:");
                        let tag_sid = if is_resync_history {
                            tag["resync_history:".len()..].to_string()
                        } else {
                            tag["history:".len()..].to_string()
                        };
                        let resp_sid_opt = result.get("activeSessionId").and_then(Value::as_str)
                            .or_else(|| result.get("sessionId").and_then(Value::as_str))
                            .filter(|s| !s.is_empty()).map(|s| s.to_string());
                        let resp_sid = resp_sid_opt.clone().unwrap_or_else(|| tag_sid.clone());
                        let tag_idx = session_index_by_sid(app, &tag_sid);
                        let resp_idx = session_index_by_sid(app, &resp_sid);
                        let target_idx = match (tag_idx, resp_idx) {
                            (Some(t), Some(r)) if t != r => Some(r),
                            (Some(t), _) => Some(t),
                            (None, Some(r)) => Some(r),
                            (None, None) => None,
                        };
                        if ok {
                        let fallback_mismatch = matches!((tag_idx, resp_idx), (Some(t), Some(r)) if t != r);
                            if let Some(idx) = target_idx {
                                let hydrated = apply_history_payload_to_slot_inner(app, idx, &result, is_resync_history);
                                if hydrated {
                                    let asid = session_id_of_slot(app, idx);
                                    if !fallback_mismatch {
                                        app.history_loaded_sids.insert(tag_sid.clone());
                                    }
                                    app.history_loaded_sids.insert(resp_sid.clone());
                                    if let Some(a) = asid { app.history_loaded_sids.insert(a); }
                                    if let Some(asid_str) = active_session_id_for_slot(app, idx) {
                                        app.history_loaded_sids.insert(asid_str);
                                    }
                                }
                                if !fallback_mismatch {
                                    app.clear_session_loading_for_agent(idx);
                                    if let Some(l) = app.session_loading.as_ref() {
                                        if l.agent_idx == idx || l.target_sid.as_deref() == Some(tag_sid.as_str()) {
                                            app.session_loading = None;
                                        }
                                    }
                                }
                            } else {
                                // Slot not present yet in app.sessions (e.g. history arrived before sessions.list):
                                // cache pending history keyed by all known ids so sessions.list / later arrival applies it.
                                let resp_active = resp_sid_opt.clone().unwrap_or_else(|| resp_sid.clone());
                                let entry = (resp_active.clone(), tag_sid.clone(), result.clone(), Instant::now());
                                PENDING_HISTORY_BY_SID.with(|m| {
                                    let mut map = m.borrow_mut();
                                    for k in [resp_active.clone(), resp_sid.clone(), tag_sid.clone()] {
                                        map.insert(k, entry.clone());
                                    }
                                });
                                request_sessions_refresh(app, true);
                            }
                            if let Some(idx) = target_idx {
                                if !fallback_mismatch && app.sessions.get(idx).map(|s| s.status != AgentStatus::Running).unwrap_or(false) {
                                    crate::components::activity_status::clear_activity_by_sid(app.sessions.len(), idx);
                                }
                            }
                        } else {
                            // On failure also clear loading state so sidebar click never sticks on blank/Waking page.
                            if let Some(idx) = session_index_by_sid(app, &tag_sid) {
                                app.clear_session_loading_for_agent(idx);
                            }
                            if app.session_loading.as_ref().and_then(|l| l.target_sid.as_deref()).map(|tsid| tsid == tag_sid || tsid == resp_sid).unwrap_or(false) {
                                app.session_loading = None;
                            }
                        }
                        crate::components::sidebar::clear_optimistic_saved_open_notice();
                        crate::components::session_manager_modal::set_optimistic_switch_agent(None);
                        __ev_changed = true;

                    } else if tag.starts_with("stats:") {
                        let (gen, sid_ref) = parse_stats_rpc_tag(&tag["stats:".len()..]);
                        let sid = sid_ref.to_string();
                        if ok {
                            if apply_session_stats_payload(app, &sid, &result, gen) {
                                __ev_changed = true;
                            }
                        } else if error.as_deref().unwrap_or("").contains("method_not_found") {
                            // Fallback to daemon.get_session_stats / daemon.get_state via daemon.raw
                            if let Some(ctrl) = app.bridge.as_ref() {
                                let fb_tag = match gen {
                                    Some(g) => format!("stats_fallback:{}:{}", g, sid),
                                    None => format!("stats_fallback:{}", sid),
                                };
                                ctrl.send_rpc_tracked("daemon.raw", json!({ "type": "get_session_stats", "activeSessionId": sid }), Some(fb_tag));
                            }
                        }
                    } else if tag.starts_with("stats_fallback:") {
                        if ok {
                            let (gen, sid_ref) = parse_stats_rpc_tag(&tag["stats_fallback:".len()..]);
                            let sid = sid_ref.to_string();
                            let data = result.get("data").cloned().unwrap_or_else(|| result.clone());
                            if apply_session_stats_payload(app, &sid, &data, gen) {
                                __ev_changed = true;
                            }
                        }
                    } else if tag == "sessions.list.refresh" {
                        app.session_refresh_in_flight = false;
                        let fetched_at = app
                            .bridge
                            .as_ref()
                            .and_then(|ctrl| ctrl.session_refresh_started_at.lock().ok().and_then(|mut s| s.take()))
                            .unwrap_or_else(Instant::now);
                        if ok {
                            if let Some(ctrl) = app.bridge.as_ref() {
                                if let Ok(mut t) = ctrl.last_list_refresh.lock() { *t = Instant::now(); }
                            }
                            apply_sessions_list_result_at(app, &result, fetched_at, cx);
                            __ev_changed = true;
                        }
                        // If a `roster.update` arrived while this refresh was in flight,
                        // flush immediately if throttle allows; otherwise `sync_app_connection`
                        // will dispatch one trailing refresh as soon as the 2s window expires.
                        let has_pending = app
                            .bridge
                            .as_ref()
                            .map(|c| c.pending_sessions_refresh.load(Ordering::SeqCst))
                            .unwrap_or(false);
                        if has_pending {
                            request_sessions_refresh(app, false);
                        }
                    } else if tag == "models.list" {
                        if ok {
                            let list = extract_model_id_list(&result);
                            if !list.is_empty() {
                                // Prioritize models from the currently active provider so the dropdown is immediately useful.
                                let cur_provider = app
                                    .model_name
                                    .split_once('/')
                                    .map(|(p, _)| p.to_string())
                                    .unwrap_or_default();
                                let mut reordered = list;
                                if !cur_provider.is_empty() {
                                    reordered.sort_by_key(|m| if m.starts_with(&format!("{}/", cur_provider)) { 0 } else { 1 });
                                }
                                // Only mark changed when the visible model list or rich catalog actually changed;
                                // identical poll results must NOT trigger re-sort or redraw flicker.
                                let new_catalog = crate::components::model_selector::parse_models_from_json(&result);
                                let catalog_sig = crate::components::model_selector::models_catalog_cache();
                                let catalog_changed = catalog_sig.len() != new_catalog.len()
                                    || catalog_sig.iter().zip(new_catalog.iter()).any(|(a, b)| {
                                        a.combined_id() != b.combined_id()
                                            || a.name != b.name
                                            || a.context_window != b.context_window
                                            || a.reasoning != b.reasoning
                                            || a.supported_thinking_levels != b.supported_thinking_levels
                                    });
                                if app.available_models != reordered {
                                    app.available_models = reordered;
                                    __ev_changed = true;
                                }
                                if catalog_changed || catalog_sig.is_empty() {
                                    crate::components::model_selector::set_models_catalog_cache(new_catalog);
                                    __ev_changed = true;
                                }
                            }
                        }
                    } else if tag.starts_with("session.new:") {
                        let res_sid = result.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string())
                            .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string()));
                        let placeholder_error = app.pending_workspaces.mark_rpc_result(
                            tag.as_str(),
                            ok,
                            res_sid.clone(),
                            error.clone(),
                            crate::ui_orchestrator::now_ms(),
                        );
                        if let Some(err_msg) = placeholder_error {
                            push_model_or_ws_toast(app, format!("Create session failed: {}", err_msg));
                        }
                        if ok {
                            request_sessions_refresh(app, true);
                            if let Some(res_sid) = res_sid {
                                app.pending_focus_sid = Some(res_sid);
                            }
                        } else {
                            log_bridge(&format!("session.new failed: {:?}", error));
                        }
                        __ev_changed = true;
                    } else if tag == "sidebar.session.open" {
                        let backend_err = result.get("error").and_then(Value::as_str).filter(|s| !s.is_empty());
                        if ok && backend_err.is_none() {
                            let res_sid = result.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string())
                                .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string()));
                            let res_psid = result.get("state").and_then(|s| s.get("sessionId")).and_then(Value::as_str)
                                .or_else(|| result.get("sessionId").and_then(Value::as_str)).map(|s| s.to_string());
                            request_sessions_refresh(app, true);
                            if let Some(ref asid) = res_sid {
                                if let Some(ps) = &res_psid {
                                    register_session_alias(app, ps, asid);
                                    if let Some(ctrl) = app.bridge.as_ref() {
                                        if let Ok(mut c) = ctrl.session_list_cache.lock() {
                                            c.entry(asid.clone()).or_insert_with(|| json!({ "activeSessionId": asid, "sessionId": ps }));
                                        }
                                    }
                                }
                            }
                            if let Some(res_sid) = res_sid {
                                app.active_session_id = Some(res_sid.clone());
                                if let Some(ctrl) = app.bridge.as_ref() {
                                    if let Ok(mut g) = ctrl.active_session_id.lock() { *g = Some(res_sid.clone()); }
                                }
                                if let Some(idx) = session_index_by_sid(app, &res_sid) {
                                    // Non-destructive history request (don't route setPrimary for history).
                                    request_history_for_sid(app, &res_sid);
                                    request_stats_for_sid(app, &res_sid);
                                    if app.sessions[idx].status == AgentStatus::Inactive {
                                        app.sessions[idx].status = AgentStatus::Idle;
                                    }
                                    if !app.sessions[idx].blocks.is_empty() {
                                        app.clear_session_loading_for_agent(idx);
                                    }
                                } else {
                                    request_history_for_sid(app, &res_sid);
                                    request_stats_for_sid(app, &res_sid);
                                }
                                let now_ms = crate::ui_orchestrator::now_ms();
                                app.gui_deferred_session_focus.push((res_sid.clone(), "focused".to_string(), now_ms + 8000));
                                app.pending_focus_sid = Some(res_sid);
                            }
                        } else {
                            let msg = error
                                .clone()
                                .or_else(|| backend_err.map(|s| s.to_string()))
                                .unwrap_or_else(|| "unknown error".into());
                            handle_sidebar_session_open_failure(app, msg);
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("session.fork:") {
                        if ok && result.get("cancelled").and_then(Value::as_bool) != Some(true) {
                            let res_sid = result.get("activeSessionId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string())
                                .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string()));
                            let res_psid = result.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string())
                                .or_else(|| result.get("state").and_then(|s| s.get("sessionId")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string()));
                            crate::components::sidebar::invalidate_saved_sessions_cache();
                            crate::ui_orchestrator::invalidate_context_stats_cache();
                            if let Some(res_sid) = res_sid {
                                if let Some(ctrl) = app.bridge.as_ref() {
                                    ctrl.prune_stale_aliases_for_active(&res_sid, res_psid.as_deref());
                                    if let Ok(mut map) = ctrl.last_history_refresh.lock() {
                                        map.remove(&res_sid);
                                        if let Some(ref ps) = res_psid { map.remove(ps); }
                                    }
                                    if let Ok(mut g) = ctrl.active_session_id.lock() {
                                        *g = Some(res_sid.clone());
                                    }
                                }
                                clear_session_live_tracking(&res_sid);
                                app.history_loaded_sids.remove(&res_sid);
                                if let Some(ref ps) = res_psid {
                                    app.history_loaded_sids.remove(ps);
                                }
                                app.pending_focus_sid = Some(res_sid.clone());
                                app.active_session_id = Some(res_sid.clone());
                                let now_ms = crate::ui_orchestrator::now_ms();
                                app.gui_deferred_session_focus.push((res_sid.clone(), "focused".to_string(), now_ms + 8000));
                                request_history_for_sid(app, &res_sid);
                                request_stats_for_sid(app, &res_sid);
                            }
                            request_sessions_refresh(app, true);
                        } else if !ok {
                            let err_msg = error.clone().unwrap_or_else(|| "Fork failed".into());
                            log_bridge(&format!("session.fork failed: {:?}", error));
                            push_model_or_ws_toast(app, format!("Fork failed: {}", err_msg));
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("agentgui.") {
                        crate::agent_gui::handle_bridge_rpc_callback(app, &tag, ok, &result, error.as_deref(), cx);
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.assign.op:") || tag.starts_with("inspect.delete.op:") {
                        let run_err = result.get("error").and_then(Value::as_str).map(str::to_string)
                            .or_else(|| if !ok { error.clone() } else { None })
                            .or_else(|| if result.get("ok").and_then(Value::as_bool) == Some(false) { Some("Python operation failed".into()) } else { None });
                        let target_idx = tag.split(':').nth(1).and_then(|s| s.parse::<usize>().ok())
                            .or(app.inspect_state.target_agent_idx).unwrap_or(app.focus_agent_idx);
                        if let Some(err_msg) = run_err {
                            app.inspect_state.eval_result = Some(format!("Error: {}", err_msg));
                            push_model_or_ws_toast(app, format!("Inspect edit failed: {}", err_msg));
                        } else {
                            app.inspect_state.editing_var = None;
                            app.inspect_state.confirm_delete = None;
                            // Keep previous vars on transient failure; retry on next on-change event or manual refresh.
                            app.request_inspect_refresh_for(target_idx, cx);
                        }
                        __ev_changed = true;
                    } else if tag.starts_with("session.rename:") {
                        handle_session_rename_rpc_response(app, ok, &result, error.as_deref());
                        __ev_changed = true;
                    } else if tag.starts_with("model.set:") || tag.starts_with("thinking.set:") || tag.starts_with("inspect.assign:") || tag.starts_with("inspect.delete:") {
                        request_sessions_refresh(app, true);
                        if crate::components::settings_real::is_settings_rpc_tag(&tag) {
                        crate::components::settings_real::on_settings_rpc_response(&tag, ok, &result, error.clone());
                        __ev_changed = true;
                    } else if tag.starts_with("inspect.assign:") || tag.starts_with("inspect.delete:") {
                        // Keep previous vars on transient failure; retry on next on-change event or manual refresh.
                    }
                        if tag.starts_with("model.set:") || tag.starts_with("thinking.set:") {
                            handle_model_or_thinking_rpc_response(app, &tag, ok, &result, error.as_deref());
                        }
                        __ev_changed = true;
                    } else if tag == "state.refresh" {
                        if ok {
                            apply_daemon_state_to_app(app, &result.get("state").cloned().unwrap_or(result.clone()));
                            __ev_changed = true;
                        }
                    }
                } else if ok && result.get("variables").is_some() {
                    // Untracked inspect.list response: ONLY route when the response carries an explicit sessionId/activeSessionId.
                    // Never guess from current UI focus (background polls for session A must never overwrite session B).
                    let resp_sid = result.get("sessionId").or_else(|| result.get("activeSessionId")).and_then(Value::as_str).unwrap_or("").to_string();
                    if !resp_sid.is_empty() {
                        if let Some(vars) = map_inspect_vars(&result) {
                            app.vars_by_session.insert(resp_sid.clone(), vars.clone());
                            if let Some(idx) = session_index_by_sid(app, &resp_sid) {
                                app.sessions[idx].vars = vars;
                            }
                            __ev_changed = true;
                        }
                    }
                }
            }
            BridgeEvent::Notification { event, session_id, data } => {
                if event == "extension_ui_request" {
                    let sid = event_session_id(session_id.as_deref(), &data).or_else(|| data.get("sessionId").and_then(Value::as_str).map(str::to_string));
                    crate::agent_gui::handle_extension_ui_request_event(app, sid, &data, cx);
                    __ev_changed = true;
                } else if event == "session.event" || event == "observed_session_event" {
                    // Feed activity strip with inner event BEFORE mutating app (inner unwrapped helper, pure).
                    let raw_inner = unwrap_inner_session_event(&data);
                    let raw_t = raw_inner.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                    if raw_t == "session_action_update" {
                        let action_sid = event_session_id(session_id.as_deref(), &data)
                            .map(|s| canonical_session_id(app, &s));
                        let action_slot = resolve_slot_index_for_event(app, &data, session_id.as_deref());
                        if crate::components::queue_panel::on_session_action_event_resolved(
                            action_sid.as_deref(),
                            action_slot,
                            &data,
                            &raw_inner,
                        ) {
                            __ev_changed = true;
                        }
                    }
                    let activity_idx = resolve_slot_index_for_event(app, &data, session_id.as_deref())
                        .or_else(|| event_session_id(session_id.as_deref(), &data).and_then(|s| session_index_by_sid(app, &s)));
                    let will_retry_on_end = raw_inner.get("willRetry").and_then(Value::as_bool) == Some(true);
                    let retry_end_failed = raw_t == "auto_retry_end"
                        && raw_inner.get("success").and_then(Value::as_bool) == Some(false);
                    if let Some(agi) = activity_idx {
                        let slot_is_running = app
                            .sessions
                            .get(agi)
                            .map(|s| s.status == AgentStatus::Running)
                            .unwrap_or(false);
                        crate::components::activity_status::on_session_activity_event_with_running(
                            agi,
                            &raw_t,
                            &raw_inner,
                            slot_is_running,
                        );
                        // agent_message / custom inbound messages do NOT mean turn end; leave status to agent_end/agent_settled.
                        if matches!(
                            raw_t.as_str(),
                            "agent_start" | "turn_start" | "auto_retry_start" | "compaction_start"
                        ) || (raw_t == "auto_retry_end" && !retry_end_failed)
                        {
                            if let Some(s) = app.sessions.get_mut(agi) { s.status = AgentStatus::Running; }
                        } else if (matches!(raw_t.as_str(), "agent_end" | "agent_settled") && !will_retry_on_end)
                            || retry_end_failed
                        {
                            crate::components::activity_status::clear_activity_by_sid(app.sessions.len(), agi);
                        } else if raw_t == "thinking_level_changed" {
                            let tl = crate::thinking_levels::parse_thinking_level_value(
                                raw_inner.get("level").or_else(|| raw_inner.get("thinkingLevel")),
                            );
                            let avail = crate::thinking_levels::extract_available_levels_from_payload(&raw_inner);
                            if tl.is_some() || avail.is_some() {
                                app.apply_session_thinking_state(agi, tl, avail);
                                __ev_changed = true;
                            }
                        }
                    }

                    let (any_applied, sid_opt, ev_type) = apply_session_stream_event_inner(app, &data, session_id.as_deref());
                    let canonical_sid = sid_opt.as_deref().map(|s| canonical_session_id(app, s));
                    let finished_turn = (matches!(ev_type.as_str(), "agent_end" | "agent_settled") && !will_retry_on_end)
                        || retry_end_failed;
                    let target_idx = activity_idx.or_else(|| canonical_sid.as_deref().and_then(|s| session_index_by_sid(app, s)));

                    if matches!(
                        ev_type.as_str(),
                        "agent_start"
                            | "turn_start"
                            | "message_start"
                            | "message_update"
                            | "tool_execution_start"
                            | "tool_execution_update"
                            | "tool_execution_end"
                            | "bash_start"
                            | "bash_end"
                            | "compaction_start"
                            | "auto_retry_start"
                            | "user_python_start"
                            | "user_python_output"
                    ) || (ev_type == "auto_retry_end" && !retry_end_failed)
                        || (matches!(ev_type.as_str(), "agent_end" | "agent_settled") && will_retry_on_end)
                    {
                        record_live_event_for_session(app, target_idx, canonical_sid.as_deref());
                    }

                    if canonical_sid.is_some() || target_idx.is_some() || any_applied {
                        __ev_changed = true;
                    }
                    if ev_type == "session_info_changed"
                        && apply_session_info_changed(app, target_idx, canonical_sid.as_deref(), &raw_inner)
                    {
                        __ev_changed = true;
                    }
                    if finished_turn {
                        let known_idx = target_idx;
                        if let Some(idx) = known_idx {
                            if let Some(s) = app.sessions.get_mut(idx) {
                                s.status = AgentStatus::Idle;
                                finalize_running_cells_in_blocks(&mut s.blocks);
                            }
                            crate::components::activity_status::clear_activity_by_sid(app.sessions.len(), idx);
                        }
                        clear_live_event_for_session(app, known_idx, canonical_sid.as_deref());
                        if let Some(sid) = &canonical_sid {
                            crate::components::inspect::reset_inspect_backoff(sid);
                            request_history_for_sid_authoritative(app, sid);
                            if let Some(ctrl) = app.bridge.as_ref() {
                                if !crate::components::inspect::is_inspect_in_flight_for_sid(sid) {
                                    ctrl.request_inspect_refresh_for(sid);
                                }
                            }
                            request_stats_for_sid(app, sid);
                        }
                        __ev_changed = true;
                    } else if matches!(ev_type.as_str(), "tool_execution_end" | "message_end" | "user_python_end" | "compaction_end" | "turn_end") {
                        let is_python_tool_end = if ev_type == "user_python_end" {
                            true
                        } else if ev_type == "tool_execution_end" {
                            let tname = raw_inner
                                .get("toolName")
                                .or_else(|| raw_inner.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            is_python_tool_name(tname)
                        } else {
                            false
                        };
                        if is_python_tool_end {
                            if let Some(sid) = &canonical_sid {
                                // Python execution finished: reset inspect cooldown backoff and mark dirty.
                                crate::components::inspect::reset_inspect_backoff(sid);
                                app.mark_vars_dirty(sid.clone());
                                // Debounced on-change refresh: only for Python/ipython tools, never stacked in-flight.
                                let should_pull = !crate::components::inspect::is_inspect_in_flight_for_sid(sid)
                                    && crate::components::inspect::notify_cell_finished(app, sid);
                                if should_pull {
                                    if let Some(ctrl) = app.bridge.as_ref() {
                                        ctrl.request_inspect_refresh_for(sid);
                                    }
                                }
                            }
                        }
                        if let Some(sid) = &canonical_sid {
                            request_stats_for_sid(app, sid);
                        }
                    }
                    if let Some(sid) = canonical_sid.as_deref() {
                        match raw_t.as_str() {
                            "tool_execution_start" => {
                                let tname = raw_inner
                                    .get("toolName")
                                    .or_else(|| raw_inner.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let preview = raw_inner
                                    .get("args")
                                    .and_then(|a| {
                                        a.get("code")
                                            .or_else(|| a.get("script"))
                                            .and_then(Value::as_str)
                                    })
                                    .and_then(|s| compact_kernel_code_preview(Some(s)));
                                crate::components::inspect::record_kernel_tool_start(sid, tname, preview.as_deref());
                            }
                            "tool_execution_end" => {
                                let tname = raw_inner
                                    .get("toolName")
                                    .or_else(|| raw_inner.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                crate::components::inspect::record_kernel_tool_end(sid, tname);
                            }
                            "user_python_start" => {
                                let preview = compact_kernel_code_preview(
                                    raw_inner.get("code").and_then(Value::as_str),
                                );
                                crate::components::inspect::record_user_python_start(sid, preview.as_deref());
                            }
                            "user_python_end" => {
                                crate::components::inspect::record_user_python_end(sid);
                            }
                            _ => {}
                        }
                        let should_reconcile_queue = finished_turn
                            || raw_t == "agent_start"
                            || raw_t == "turn_start"
                            || (raw_t == "message_end"
                                && matches!(
                                    raw_inner
                                        .get("message")
                                        .and_then(|m| m.get("role"))
                                        .and_then(Value::as_str),
                                    Some("user" | "custom")
                                ));
                        if should_reconcile_queue
                            && crate::components::queue_panel::has_pending_items_for_sid(sid)
                        {
                            crate::components::queue_panel::request_queue_list_reconcile(app, sid);
                        }
                    }
                    // If daemon emitted `agent_end` inside a `session_event` wrapper or custom event type ended turn,
                    // finished_turn already matched ev_type above via inner_ev extraction.

                } else if event == "session.replaced" || event == "session.resynced" || event == "session.closed" {
                    let replaced_sid = event_session_id(session_id.as_deref(), &data)
                        .or_else(|| data.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string()))
                        .or_else(|| data.get("snapshot").and_then(|s| s.get("state")).and_then(|st| st.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string()));
                    if let Some(rs) = replaced_sid {
                        let canonical_rs = canonical_session_id(app, &rs);
                        let replaced_state = data
                            .get("state")
                            .or_else(|| data.pointer("/snapshot/state"));
                        let new_psid = replaced_state
                            .and_then(|st| st.get("sessionId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());
                        let slot_opt = session_index_by_sid(app, &rs).or_else(|| session_index_by_sid(app, &canonical_rs));
                        let old_psid = slot_opt.and_then(|si| {
                            app.bridge.as_ref().and_then(|ctrl| ctrl.persistent_session_id_for(si))
                        });
                        let psid_changed = matches!(
                            (old_psid.as_deref(), new_psid),
                            (Some(old_p), Some(new_p)) if old_p != new_p
                        );
                        // Distinguish same-session catch-up resyncs (backpressure / reconnect) from
                        // wholesale session replacements (/new, /resume, /switch, in-place /fork).
                        // Also handle legacy gui-host frames that emit `session.replaced` with
                        // `data.type == "session_resynced"` for the same persistent session.
                        let is_resync = (event == "session.resynced"
                            || (event == "session.replaced"
                                && data.get("type").and_then(Value::as_str) == Some("session_resynced")))
                            && !psid_changed;
                        let is_replaced = (event == "session.replaced" || event == "session.resynced") && !is_resync;

                        if is_resync {
                            // Non-destructive catch-up: NEVER clear `s.blocks`, context stats, or
                            // tool caches on a same-session resync; doing so wipes history mid-turn
                            // and causes the page to flash to an empty/new conversation until agent_end.
                            let resync_model = replaced_state
                                .and_then(|st| crate::mock::extract_model_label(st.get("model")))
                                .filter(|m| !m.is_empty());
                            let resync_tl = replaced_state.and_then(|st| {
                                crate::thinking_levels::parse_thinking_level_value(st.get("thinkingLevel"))
                            });
                            let resync_avail = replaced_state
                                .and_then(crate::thinking_levels::extract_available_levels_from_payload);
                            let resync_active = replaced_state
                                .and_then(crate::mock::summary_is_active)
                                .or_else(|| crate::mock::summary_is_active(&data));

                            let mut needs_midstream_reconcile = false;
                            let mut needs_empty_hydration = false;
                            if let Some(si) = slot_opt {
                                if let Some(ps) = new_psid {
                                    if let Some(ctrl) = app.bridge.as_ref() {
                                        if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() {
                                            pmap.entry(si).or_insert_with(|| ps.to_string());
                                        }
                                    }
                                    app.session_id_to_index.entry(ps.to_string()).or_insert(si);
                                }
                                if let Some(s) = app.sessions.get_mut(si) {
                                    if let Some(ref m) = resync_model {
                                        s.model = m.clone();
                                    }
                                    match resync_active {
                                        Some(false) => {
                                            s.status = AgentStatus::Idle;
                                            finalize_running_cells_in_blocks(&mut s.blocks);
                                        }
                                        Some(true) => {
                                            s.status = AgentStatus::Running;
                                            needs_empty_hydration = s.blocks.is_empty();
                                            needs_midstream_reconcile = needs_empty_hydration
                                                || s.blocks.iter().any(|b| {
                                                    matches!(b, Block::CodeCell { status, .. } if status == "running")
                                                });
                                        }
                                        None => {
                                            needs_empty_hydration = s.blocks.is_empty();
                                            needs_midstream_reconcile = needs_empty_hydration
                                                || (s.status == AgentStatus::Running
                                                    && s.blocks.iter().any(|b| {
                                                        matches!(b, Block::CodeCell { status, .. } if status == "running")
                                                    }));
                                        }
                                    }
                                }
                                if let Some(m) = resync_model {
                                    if si == app.focus_agent_idx {
                                        app.model_name = m;
                                    }
                                }
                                if resync_tl.is_some() || resync_avail.is_some() {
                                    app.apply_session_thinking_state(si, resync_tl, resync_avail);
                                }
                                if resync_active == Some(false) {
                                    crate::components::activity_status::clear_activity_by_sid(app.sessions.len(), si);
                                    clear_live_event_for_session(app, Some(si), Some(&canonical_rs));
                                } else if resync_active == Some(true) {
                                    record_live_event_for_session(app, Some(si), Some(&canonical_rs));
                                }
                            } else {
                                needs_empty_hydration = true;
                                needs_midstream_reconcile = true;
                            }

                            if resync_active == Some(false) {
                                crate::components::inspect::clear_kernel_status_for(&rs);
                                crate::components::inspect::clear_kernel_status_for(&canonical_rs);
                                request_history_for_sid_authoritative(app, &canonical_rs);
                                request_stats_for_sid(app, &canonical_rs);
                            } else if needs_midstream_reconcile {
                                if needs_empty_hydration {
                                    app.history_loaded_sids.remove(&rs);
                                    app.history_loaded_sids.remove(&canonical_rs);
                                    if let Some(ps) = new_psid {
                                        app.history_loaded_sids.remove(ps);
                                    }
                                    mark_resync_needs_history_hydration(&[
                                        rs.as_str(),
                                        canonical_rs.as_str(),
                                        new_psid.unwrap_or(""),
                                    ]);
                                }
                                request_resync_history_for_sid(app, &canonical_rs);
                            }
                            __ev_changed = true;
                        } else {
                            clear_session_live_tracking(&canonical_rs);
                            clear_session_live_tracking(&rs);
                            crate::components::inspect::clear_kernel_status_for(&rs);
                            crate::components::inspect::clear_kernel_status_for(&canonical_rs);
                            app.history_loaded_sids.remove(&rs);
                            app.history_loaded_sids.remove(&canonical_rs);
                            if let Some(ps) = new_psid {
                                app.history_loaded_sids.remove(ps);
                            }
                            if let Some(ctrl) = app.bridge.as_ref() {
                                if is_replaced {
                                    ctrl.prune_stale_aliases_for_active(&canonical_rs, new_psid);
                                    if rs != canonical_rs {
                                        ctrl.prune_stale_aliases_for_active(&rs, new_psid);
                                    }
                                }
                                if let Ok(mut map) = ctrl.last_history_refresh.lock() {
                                    map.remove(&rs);
                                    map.remove(&canonical_rs);
                                    if let Some(ps) = new_psid { map.remove(ps); }
                                }
                            }
                            if let Some(si) = slot_opt {
                                clear_tool_code_cache_for_slot(app, si);
                                if is_replaced {
                                    if let Some(ctrl) = app.bridge.as_ref() {
                                        if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() {
                                            if let Some(old_ps) = pmap.remove(&si) {
                                                app.history_loaded_sids.remove(&old_ps);
                                                app.session_id_to_index.remove(&old_ps);
                                            }
                                            if let Some(ps) = new_psid {
                                                pmap.insert(si, ps.to_string());
                                                app.session_id_to_index.insert(ps.to_string(), si);
                                            }
                                        }
                                    }
                                    let replaced_model = replaced_state
                                        .and_then(|st| crate::mock::extract_model_label(st.get("model")))
                                        .filter(|m| !m.is_empty());
                                    let replaced_tl = replaced_state.and_then(|st| {
                                        crate::thinking_levels::parse_thinking_level_value(st.get("thinkingLevel"))
                                    });
                                    let replaced_avail = replaced_state
                                        .and_then(crate::thinking_levels::extract_available_levels_from_payload);
                                    let slot_key = format!("slot:{}", si);
                                    app.clear_session_thinking_tracking(&[&rs, &canonical_rs, &slot_key]);
                                    if let Some(s) = app.sessions.get_mut(si) {
                                        s.blocks.clear();
                                        s.status = AgentStatus::Idle;
                                        s.ctx_percent = None;
                                        s.ctx_label = "--%".into();
                                        s.ctx_window = None;
                                        s.thinking_level = None;
                                        s.available_thinking_levels = None;
                                        if let Some(ref m) = replaced_model {
                                            s.model = m.clone();
                                        }
                                    }
                                    if let Some(m) = replaced_model {
                                        if si == app.focus_agent_idx {
                                            app.model_name = m;
                                        }
                                    }
                                    if replaced_tl.is_some() || replaced_avail.is_some() {
                                        app.apply_session_thinking_state(si, replaced_tl, replaced_avail);
                                    } else if si == app.focus_agent_idx {
                                        app.thinking_level = "--".into();
                                    }
                                    app.vars_by_session.remove(&rs);
                                    app.vars_by_session.remove(&canonical_rs);
                                    app.mark_vars_dirty(canonical_rs.clone());
                                } else {
                                    let slot_key = format!("slot:{}", si);
                                    app.clear_session_thinking_tracking(&[&rs, &canonical_rs, &slot_key]);
                                }
                            } else {
                                app.clear_session_thinking_tracking(&[&rs, &canonical_rs]);
                            }
                            if is_replaced {
                                let mut inv: Vec<&str> = vec![rs.as_str(), canonical_rs.as_str()];
                                if let Some(ps) = new_psid {
                                    inv.push(ps);
                                }
                                crate::ui_orchestrator::invalidate_context_stats_cache_for_sids(&inv);
                                if slot_opt == Some(app.focus_agent_idx) {
                                    app.context_window = None;
                                    app.context_card_data = crate::ui_orchestrator::build_context_card_data_for_app(app);
                                }
                                crate::components::sidebar::invalidate_saved_sessions_cache();
                                request_history_for_sid(app, &canonical_rs);
                                request_stats_for_sid(app, &canonical_rs);
                                request_sessions_refresh(app, true);
                            } else {
                                request_history_for_sid(app, &canonical_rs);
                                request_sessions_refresh(app, false);
                            }
                            __ev_changed = true;
                        }
                    }
                } else if event == "daemon.disconnected" {
                    handle_bridge_disconnect(app, None);
                    __ev_changed = true;
                } else if event == "daemon.ready" {
                    app.session_refresh_in_flight = false;
                    if let Some(ctrl) = app.bridge.as_ref() {
                        if let Ok(mut started) = ctrl.session_refresh_started_at.lock() { *started = None; }
                        ctrl.set_state(BridgeConnectionState::Connected);
                        if let Ok(mut ns) = ctrl.needs_full_sync.lock() { *ns = true; }
                    }
                    if let Some(sid) = data.get("activeSessionId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.to_string()) {
                        app.active_session_id = Some(sid.clone());
                        if let Some(ctrl) = app.bridge.as_ref() {
                            if let Ok(mut g) = ctrl.active_session_id.lock() { *g = Some(sid); }
                        }
                    }
                    __ev_changed = true;
                } else if event == "daemon.switched" {
                    trigger_daemon_switch_resync(app, Some(&data), false);
                    __ev_changed = true;
                } else if event == "roster.update" {
                    request_sessions_refresh(app, false);
                    __ev_changed = true;
                } else if event == "python.kernel_status" {
                    let sid = event_session_id(session_id.as_deref(), &data)
                        .map(|s| canonical_session_id(app, &s));
                    if let Some(sid) = sid {
                        crate::components::inspect::apply_kernel_status_payload(&sid, &data);
                        __ev_changed = true;
                    }
                } else if event == "gui.command" {
                    let (req_id, res_val) = crate::agent_gui::handle_remote_gui_command(app, &data, cx);
                    let is_ok = res_val.get("ok").and_then(Value::as_bool).unwrap_or(true);
                    let reply_params = if is_ok {
                        json!({ "requestId": req_id, "ok": true, "result": res_val })
                    } else {
                        let err = res_val.get("error").cloned().unwrap_or(res_val);
                        json!({ "requestId": req_id, "ok": false, "error": err })
                    };
                    if let Some(ctrl) = app.bridge.as_ref() {
                        ctrl.send_rpc("gui.command.result", reply_params);
                    }
                    __ev_changed = true;
                }
            }
            BridgeEvent::Connected => {}
        }
            __ev_changed
        });
        match ev_outcome {
            crate::diagnostics::HealOutcome::Ok(ch) => { if ch { changed = true; } }
            crate::diagnostics::HealOutcome::TransientRetry { summary } => {
                // Poison-pill skip self-healing: drop ONLY this failing event and continue processing subsequent events.
                crate::diagnostics::append_event_log("poison-pill-skip", &summary);
            }
            crate::diagnostics::HealOutcome::FallbackRecommended { summary } => {
                crate::diagnostics::append_event_log("poison-pill-quarantined", &summary);
            }
        }
    }

    // Drain dynamic card button clicks -> forward to gui-host -> Python `gui` event listeners.
    let _ = crate::diagnostics::run_guarded("pump-tail-widget-actions", "pump-tail", || {
        crate::agent_gui::flush_widget_action_events(app.bridge.as_ref());
        crate::agent_gui::apply_deferred_session_focus(app, cx);
    });
    if !PENDING_HISTORY_BY_SID.with(|m| m.borrow().is_empty()) {
        drain_pending_histories_for_app(app);
        changed = true;
    }
    // Safety net for session_loading stuck on a session whose blocks already exist and is Idle/Running.
    // Never auto-clear an explicit error state so failed saved-session open banners stay visible.
    if let Some(l) = app.session_loading.as_ref().filter(|l| l.error.is_none()) {
        let target_ok = (l.agent_idx < app.sessions.len()) && {
            let s = &app.sessions[l.agent_idx];
            !s.blocks.is_empty() || matches!(s.status, AgentStatus::Idle | AgentStatus::Running)
        };
        // Only auto-clear Idle/Running if blocks exist (avoid clearing instant wake placeholder before history).
        if target_ok && l.started_at.elapsed() >= Duration::from_millis(800) {
            let has_loaded = app.history_loaded_sids.iter().any(|hsid| {
                session_index_by_sid(app, hsid) == Some(l.agent_idx)
            });
            if has_loaded {
                app.clear_session_loading_for_agent(l.agent_idx);
                changed = true;
            }
        }
    }

    flush_deltas!();
    // Stash any unprocessed leftovers (e.g. budgeted == false loop ended naturally, leftover only if we broke out).
    stats.deferred_remaining = pump_deferred_len();
    stats.elapsed_micros = pump_t0.elapsed().as_micros() as u64;

    if changed {
        cx.notify();
        // Coalesced UI frame redraw: request window redraw when visible data changed, throttled to ~60fps max.
        let should_redraw = if !budgeted {
            true
        } else {
            PUMP_LAST_REDRAW_AT.with(|t| {
                let mut g = t.borrow_mut();
                if g.elapsed() >= Duration::from_millis(15) {
                    *g = Instant::now();
                    true
                } else {
                    false
                }
            })
        };
        if should_redraw {
            cx.refresh_windows();
        }
    }
    (changed, stats)
}

fn extract_daemon_switch_dedup_key(payload: Option<&Value>) -> (String, String) {
    let sock = payload
        .and_then(|v| {
            v.get("socketPath")
                .or_else(|| v.get("daemonSocket"))
                .or_else(|| v.get("targetSocket"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let sid = payload
        .and_then(|v| {
            v.get("activeSessionId")
                .and_then(Value::as_str)
                .or_else(|| v.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str))
        })
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    (sock, sid)
}

fn daemon_switch_keys_match(prev_sock: &str, prev_sid: &str, sock: &str, sid: &str) -> bool {
    if !sock.is_empty() && !prev_sock.is_empty() {
        if sock != prev_sock {
            return false;
        }
        if !sid.is_empty() && !prev_sid.is_empty() {
            return sid == prev_sid;
        }
        return true;
    }
    if !sid.is_empty() && !prev_sid.is_empty() {
        return sid == prev_sid;
    }
    prev_sock == sock && prev_sid == sid
}

fn trigger_daemon_switch_resync(app: &mut PrimeAgentApp, payload: Option<&Value>, from_rpc_response: bool) {
    let (sock_key, sid_key) = extract_daemon_switch_dedup_key(payload);
    let now = Instant::now();
    if from_rpc_response {
        let is_duplicate = LAST_DAEMON_SWITCH_RESYNC.with(|r| {
            r.borrow()
                .as_ref()
                .map(|(ps, pid, ts)| {
                    now.duration_since(*ts) < Duration::from_secs(1)
                        && daemon_switch_keys_match(ps, pid, &sock_key, &sid_key)
                })
                .unwrap_or(false)
        });
        if is_duplicate {
            return;
        }
    }
    LAST_DAEMON_SWITCH_RESYNC.with(|r| *r.borrow_mut() = Some((sock_key, sid_key.clone(), now)));

    app.session_refresh_in_flight = false;
    app.history_loaded_sids.clear();
    app.last_models_catalog_request = None;
    if !sid_key.is_empty() {
        app.active_session_id = Some(sid_key.clone());
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(mut g) = ctrl.active_session_id.lock() {
                *g = Some(sid_key);
            }
        }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(mut f) = ctrl.list_refresh_in_flight.lock() {
            *f = false;
        }
        ctrl.pending_sessions_refresh.store(false, Ordering::SeqCst);
        if let Ok(mut started) = ctrl.session_refresh_started_at.lock() {
            *started = None;
        }
        if let Ok(mut t) = ctrl.last_list_refresh.lock() {
            *t = now - Duration::from_secs(60);
        }
        if let Ok(mut ns) = ctrl.needs_full_sync.lock() {
            *ns = true;
        }
        if let Ok(mut map) = ctrl.last_history_refresh.lock() {
            map.clear();
        }
        if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() {
            pmap.clear();
        }
        if let Ok(mut cache) = ctrl.session_list_cache.lock() {
            cache.clear();
        }
        if let Ok(mut aliases) = ctrl.session_alias_ids.lock() {
            aliases.clear();
        }
        if let Ok(mut pending) = ctrl.inspect_attach_pending.lock() {
            pending.clear();
        }
        if let Ok(mut live) = ctrl.last_live_event_by_sid.lock() {
            live.clear();
        }
        if let Ok(mut fetched) = ctrl.last_sessions_list_fetched_at.lock() {
            *fetched = None;
        }
        if let Ok(mut ops) = ctrl.pending_ops.lock() {
            ops.retain(|_, tag| {
                !tag.starts_with("history:")
                    && !tag.starts_with("resync_history:")
                    && !tag.starts_with("stats:")
                    && !tag.starts_with("stats_fallback:")
                    && tag != "sessions.list.refresh"
            });
        }
        if let Some(client) = ctrl.get_client() {
            let _ = client.send_request("daemon.roster", json!({ "action": "subscribe" }));
        }
    }
    PENDING_HISTORY_BY_SID.with(|m| m.borrow_mut().clear());
    RESYNC_NEEDS_HISTORY_HYDRATION.with(|s| s.borrow_mut().clear());
    USER_PYTHON_CELL_INDICES.with(|m| m.borrow_mut().clear());
    crate::ui_orchestrator::invalidate_context_stats_cache();
    crate::components::sidebar::clear_for_daemon_switch();
    crate::components::activity_status::clear_all_activities();
    crate::components::inspect::clear_all_inspect_in_flight_and_backoff();
    crate::components::queue_panel::clear_in_flight_queue_requests();
    clear_deferred_events();
    request_sessions_refresh(app, true);
}

pub(crate) fn request_sessions_refresh(app: &mut PrimeAgentApp, force: bool) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    if !ctrl.current_state().is_connected() { return; }
    if app.session_refresh_in_flight {
        let lease_expired = ctrl
            .session_refresh_started_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|started| started.elapsed() >= SESSION_REFRESH_LEASE_TIMEOUT)
            .unwrap_or(false);
        if lease_expired {
            app.session_refresh_in_flight = false;
            if let Ok(mut started) = ctrl.session_refresh_started_at.lock() {
                *started = None;
            }
        } else {
            // Coalesce into one trailing-edge refresh once the in-flight RPC settles.
            ctrl.pending_sessions_refresh.store(true, Ordering::SeqCst);
            return;
        }
    }
    if !force {
        if let Ok(t) = ctrl.last_list_refresh.lock() {
            if t.elapsed() < SESSION_REFRESH_THROTTLE {
                // Remember that a refresh was requested during the 2s throttle window
                // so `sync_app_connection` dispatches one trailing refresh on expiry.
                ctrl.pending_sessions_refresh.store(true, Ordering::SeqCst);
                return;
            }
        }
    }
    ctrl.pending_sessions_refresh.store(false, Ordering::SeqCst);
    app.session_refresh_in_flight = true;
    if let Ok(mut started) = ctrl.session_refresh_started_at.lock() {
        *started = Some(Instant::now());
    }
    if ctrl.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into())).is_none() {
        app.session_refresh_in_flight = false;
        if let Ok(mut started) = ctrl.session_refresh_started_at.lock() {
            *started = None;
        }
    }
}

pub(crate) fn request_state_refresh_for_sid(app: &mut PrimeAgentApp, target_sid: Option<&str>) {
    if let Some(ctrl) = app.bridge.as_ref() {
        let sid = target_sid
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| app.session_id_for_agent(app.focus_agent_idx))
            .or_else(|| app.active_session_id.clone());
        let mut cmd = json!({ "type": "get_connection_state" });
        if let Some(sid) = sid {
            cmd["activeSessionId"] = json!(sid);
        }
        ctrl.send_rpc_tracked("daemon.raw", cmd, Some("state.refresh".into()));
    }
}

fn request_initial_state_refresh(app: &mut PrimeAgentApp) {
    request_state_refresh_for_sid(app, None);
}

pub(crate) fn handle_model_or_thinking_rpc_response(
    app: &mut PrimeAgentApp,
    tag: &str,
    ok: bool,
    result: &Value,
    error: Option<&str>,
) {
    let is_model = tag.starts_with("model.set:");
    let prefix = if is_model { "model.set:" } else { "thinking.set:" };
    let (tag_sid, requested_val) = crate::thinking_levels::parse_scoped_rpc_tag(tag, prefix);
    let resp_sid = result
        .get("activeSessionId")
        .or_else(|| result.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(tag_sid);
    // Only fall back to currently focused slot when the RPC had no target session id;
    // if a targeted session closed while in flight, never clobber another pane.
    let target_idx = match resp_sid {
        Some(sid) => session_index_by_sid(app, sid),
        None => Some(app.focus_agent_idx),
    };
    let prev_key = target_idx
        .map(|i| app.thinking_tracking_key(i, resp_sid))
        .or_else(|| resp_sid.map(str::to_string));

    request_state_refresh_for_sid(app, resp_sid);

    if is_model {
        let prev_thinking = prev_key
            .as_deref()
            .and_then(|k| app.model_switch_prev_thinking.remove(k));
        let prev_model_and_avail = prev_key
            .as_deref()
            .and_then(|k| app.model_switch_prev_model_and_avail.remove(k));
        if ok {
            let confirmed_model = crate::mock::extract_model_label(result.get("model"));
            let guard = app.is_model_change_pending_for(target_idx, resp_sid);
            if let Some(m) = confirmed_model.as_ref().filter(|m| !m.is_empty()) {
                if guard {
                    if let Some(idx) = target_idx {
                        if let Some(s) = app.sessions.get_mut(idx) {
                            s.model = m.clone();
                        }
                        if idx == app.focus_agent_idx {
                            app.model_name = m.clone();
                        }
                    } else if resp_sid.is_none() {
                        app.model_name = m.clone();
                    }
                }
            }
            app.clear_model_change_pending_for(prev_key.as_deref());

            let effective_tl = crate::thinking_levels::parse_thinking_level_value(result.get("thinkingLevel"));
            let avail = crate::thinking_levels::extract_available_levels_from_payload(result);
            if let Some(idx) = target_idx {
                if effective_tl.is_some() || avail.is_some() {
                    app.apply_session_thinking_state(idx, effective_tl.clone(), avail);
                }
            }
            if let (Some(prev), Some(eff)) = (prev_thinking.as_deref(), effective_tl.as_deref()) {
                if !prev.eq_ignore_ascii_case(eff) {
                    let display_model = confirmed_model.as_deref().unwrap_or(requested_val);
                    app.bridge_state_label = crate::thinking_levels::model_switch_clamped_notice(eff, display_model);
                }
            }
        } else {
            app.clear_model_change_pending_for(prev_key.as_deref());
            if let Some(idx) = target_idx {
                if let Some((prev_model, prev_avail)) = prev_model_and_avail {
                    if let Some(s) = app.sessions.get_mut(idx) {
                        if !prev_model.is_empty() {
                            s.model = prev_model;
                        }
                        s.available_thinking_levels = prev_avail;
                    }
                } else if let Some(s) = app.sessions.get_mut(idx) {
                    s.available_thinking_levels = None;
                }
                if let Some(prev) = prev_thinking {
                    app.apply_session_thinking_state(idx, Some(prev), None);
                }
                if idx == app.focus_agent_idx {
                    if let Some(m) = app.sessions.get(idx).map(|s| s.model.clone()).filter(|m| m != "..." && !m.is_empty()) {
                        app.model_name = m;
                    }
                }
            }
            push_model_or_ws_toast(
                app,
                format!("Switch model failed: {}", error.unwrap_or("model.set failed")),
            );
        }
    } else {
        let prev_level = prev_key
            .as_deref()
            .and_then(|k| app.thinking_level_prev_by_sid.remove(k));
        if ok {
            let effective_tl = crate::thinking_levels::parse_thinking_level_value(result.get("thinkingLevel"));
            let avail = crate::thinking_levels::extract_available_levels_from_payload(result);
            if let Some(idx) = target_idx {
                if effective_tl.is_some() || avail.is_some() {
                    app.apply_session_thinking_state(idx, effective_tl.clone(), avail);
                }
            }
            let clamped = result.get("clamped").and_then(Value::as_bool).unwrap_or(false)
                || matches!(
                    effective_tl.as_deref(),
                    Some(eff) if !requested_val.is_empty() && !eff.eq_ignore_ascii_case(requested_val)
                );
            if clamped {
                if let Some(eff) = effective_tl.as_deref() {
                    app.bridge_state_label = crate::thinking_levels::clamped_notice(eff, requested_val);
                }
            }
        } else {
            if let (Some(idx), Some(prev)) = (target_idx, prev_level) {
                app.apply_session_thinking_state(idx, Some(prev), None);
            }
            push_model_or_ws_toast(
                app,
                format!("Set thinking level failed: {}", error.unwrap_or("thinking.set failed")),
            );
        }
    }
}

fn push_model_or_ws_toast(app: &mut PrimeAgentApp, message: String) {
    app.gui_toasts.push(crate::agent_gui::GuiToast {
        id: format!("ws-toast-{}", crate::ui_orchestrator::now_ms()),
        message,
        level: "error".to_string(),
        expires_at: Instant::now() + Duration::from_millis(6_000),
    });
    while app.gui_toasts.len() > 5 { app.gui_toasts.remove(0); }
}

fn handle_agent_abort_rpc_response(
    app: &mut PrimeAgentApp,
    ok: bool,
    result: &Value,
    error: Option<&str>,
) -> bool {
    let backend_err = result.get("error").and_then(Value::as_str).filter(|s| !s.is_empty());
    if !ok || backend_err.is_some() {
        let msg = error
            .map(str::to_string)
            .or_else(|| backend_err.map(str::to_string))
            .unwrap_or_else(|| "Failed to stop agent".to_string());
        push_model_or_ws_toast(app, format!("Stop failed: {}", msg));
        return true;
    }
    false
}

fn handle_sidebar_session_open_failure(app: &mut PrimeAgentApp, msg: String) {
    push_model_or_ws_toast(app, format!("Open session failed: {}", msg));
    let notice = crate::components::sidebar::take_optimistic_saved_open_notice();
    crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
    if let Some(ref n) = notice {
        crate::components::sidebar::clear_pending_opened_session_path(&n.path);
    }
    if let Some(l) = app.session_loading.as_mut() {
        l.error = Some(msg);
    } else if let Some(n) = notice {
        let target_idx = app.focus_agent_idx.min(app.sessions.len().saturating_sub(1));
        app.begin_session_loading(target_idx, n.name, None, Some(n.path));
        if let Some(l) = app.session_loading.as_mut() {
            l.error = Some(msg);
        }
    }
}

fn handle_session_rename_rpc_response(
    app: &mut PrimeAgentApp,
    ok: bool,
    result: &Value,
    error: Option<&str>,
) {
    if !ok {
        let err_msg = error
            .map(str::to_string)
            .or_else(|| result.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| "Unknown rename error".to_string());
        push_model_or_ws_toast(app, format!("Rename failed: {}", err_msg));
    }
    request_sessions_refresh(app, true);
    crate::components::sidebar::invalidate_saved_sessions_cache();
}

fn apply_session_info_changed(
    app: &mut PrimeAgentApp,
    target_idx: Option<usize>,
    canonical_sid: Option<&str>,
    raw_inner: &Value,
) -> bool {
    let Some(name) = raw_inner
        .get("name")
        .or_else(|| raw_inner.get("sessionName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let resolved_idx = target_idx.or_else(|| canonical_sid.and_then(|sid| session_index_by_sid(app, sid)));
    if let Some(idx) = resolved_idx {
        if let Some(s) = app.sessions.get_mut(idx) {
            s.name = name.to_string();
        }
    }
    let sf_opt = raw_inner
        .get("sessionFile")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| canonical_sid.and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(sid))))
        .or_else(|| {
            resolved_idx
                .and_then(|idx| app.session_id_for_agent(idx))
                .and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(&sid)))
        });
    if let Some(sf) = sf_opt {
        crate::components::sidebar::update_saved_session_name_optimistic(&sf, name);
    }
    true
}

pub(crate) fn apply_daemon_state_to_app(app: &mut PrimeAgentApp, state: &Value) {
    let state = if state.get("data").and_then(Value::as_object).is_some() && state.get("model").is_none() {
        state.get("data").unwrap_or(state)
    } else { state };
    // Never hijack `app.active_session_id` from a background state query that
    // happens to return a different (e.g. primary) session. Route model/thinking
    // to the session the state actually belongs to.
    let state_sid = state.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string());
    let focused_sid = app
        .session_id_for_agent(app.focus_agent_idx)
        .or_else(|| app.active_session_id.clone());
    let targets_focused = match (state_sid.as_deref(), focused_sid.as_deref()) {
        (Some(s), Some(f)) => s == f,
        (None, _) => true,
        (Some(_), None) => true,
    };
    if state_sid.is_some() && focused_sid.is_none() {
        app.active_session_id = state_sid.clone();
        if let (Some(asid), Some(ctrl)) = (state_sid.clone(), app.bridge.as_ref()) {
            if let Ok(mut g) = ctrl.active_session_id.lock() { *g = Some(asid); }
        }
    }
    let state_target_idx = state_sid
        .as_deref()
        .and_then(|sid| session_index_by_sid(app, sid))
        .or_else(|| targets_focused.then_some(app.focus_agent_idx));
    let model_pending_guard = app.is_model_change_pending_for(state_target_idx, state_sid.as_deref());
    if let Some(m) = crate::mock::extract_model_label(state.get("model")) {
        if !model_pending_guard {
            if let Some(sid) = state_sid.as_deref().or(focused_sid.as_deref()) {
                if let Some(idx) = session_index_by_sid(app, sid) {
                    app.sessions[idx].model = m.clone();
                }
            } else if let Some(s) = app.sessions.get_mut(0) {
                s.model = m.clone();
            }
        }
        if !model_pending_guard && targets_focused {
            app.model_name = m;
        }
    }
    let tl = crate::thinking_levels::parse_thinking_level_value(state.get("thinkingLevel"));
    let avail = crate::thinking_levels::extract_available_levels_from_payload(state);
    if !model_pending_guard && (tl.is_some() || avail.is_some()) {
        if let Some(idx) = state_target_idx {
            app.apply_session_thinking_state(idx, tl, avail);
        } else if targets_focused {
            if let Some(tl) = tl {
                app.thinking_level = tl;
            }
        }
    }
    if let Some(sname) = state
        .get("sessionName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(sid) = state_sid.as_deref().or(focused_sid.as_deref()) {
            if let Some(idx) = session_index_by_sid(app, sid) {
                if let Some(s) = app.sessions.get_mut(idx) {
                    s.name = sname.to_string();
                }
            }
        } else if targets_focused {
            if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) {
                s.name = sname.to_string();
            }
        }
    }
    if let Some(cwd) = state.get("cwd").and_then(Value::as_str) {
        if let Some(s) = app.sessions.get_mut(0) {
            if s.cwd.is_empty() { s.cwd = cwd.to_string(); }
        }
    }
    if let Some(pct) = extract_context_percent(state) {
        let idx = state_sid.as_deref().and_then(|sid| session_index_by_sid(app, sid))
            .or_else(|| if targets_focused { Some(app.focus_agent_idx) } else { None })
            .unwrap_or(0);
        if let Some(s) = app.sessions.get_mut(idx) { s.set_context_percent(Some(pct)); }
    } else if state.get("contextUsage").is_some() {
        let idx = state_sid.as_deref().and_then(|sid| session_index_by_sid(app, sid))
            .or_else(|| if targets_focused { Some(app.focus_agent_idx) } else { None })
            .unwrap_or(0);
        if let Some(s) = app.sessions.get_mut(idx) { s.set_context_percent(None); }
    }
}

/// Filter raw `sessions.list` JSON entries to those with a non-empty `activeSessionId` or `sessionId`,
/// ensuring sequential 0..N slot indices never drift when malformed items are skipped.
fn extract_valid_session_items(arr: &[Value]) -> Vec<(&Value, String)> {
    arr.iter()
        .filter_map(|item| {
            let sid = item
                .get("activeSessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })?;
            Some((item, sid.to_string()))
        })
        .collect()
}

/// Map `sessions.list` result into `app.sessions`, preserving blocks/vars already fetched by activeSessionId.
pub fn apply_sessions_list_result(app: &mut PrimeAgentApp, result: &Value, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    apply_sessions_list_result_at(app, result, Instant::now(), cx);
}

fn apply_sessions_list_result_at(
    app: &mut PrimeAgentApp,
    result: &Value,
    fetched_at: Instant,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) {
    let Some(arr) = result.get("sessions").and_then(Value::as_array) else { return; };
    let valid_items = extract_valid_session_items(arr);
    let old_idx_to_sid_map: HashMap<usize, String> = (0..app.sessions.len())
        .filter_map(|i| app.session_id_for_agent(i).map(|sid| (i, sid)))
        .collect();
    let fallback_model = app.model_name.clone();
    let daemon_primary_sid = result.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string());
    if app.active_session_id.is_none() {
        app.active_session_id = daemon_primary_sid.clone();
    }
    let prev_focus_idx = app.focus_agent_idx;
    let prev_focus_sids: Vec<String> = app.session_id_to_index.iter()
        .filter(|(_, &i)| i == prev_focus_idx).map(|(sid, _)| sid.clone())
        .chain(std::iter::once(app.active_session_id.clone().unwrap_or_default()))
        .filter(|s| !s.is_empty()).collect();

    let mut old_by_sid: HashMap<String, AgentSessionData> = HashMap::new();
    let mut old_idx_by_sid: HashMap<String, usize> = HashMap::new();
    let mut old_psid_by_sid: HashMap<String, String> = HashMap::new();
    for (i, s) in app.sessions.iter().enumerate() {
        if let Some(sid) = app.session_id_for_agent(i) {
            if let Some(psid) = app.bridge.as_ref().and_then(|c| c.persistent_session_id_for(i)) {
                old_idx_by_sid.entry(psid.clone()).or_insert(i);
                old_psid_by_sid.insert(sid.clone(), psid);
            }
            old_idx_by_sid.insert(sid.clone(), i);
            old_by_sid.insert(sid, s.clone());
        }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (asid, cached_item) in cache.iter() {
                if let Some(psid) = cached_item.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    old_psid_by_sid.entry(asid.clone()).or_insert_with(|| psid.to_string());
                }
            }
        }
    }
    let new_vars_by_sid: HashMap<String, Vec<VarNode>> = HashMap::new();
    let mut new_sessions: Vec<AgentSessionData> = Vec::with_capacity(valid_items.len());
    let mut new_ids: HashMap<usize, String> = HashMap::new();
    let mut sid_to_idx: HashMap<String, usize> = HashMap::new();
    let mut replaced_sids: Vec<String> = Vec::new();
    let mut slot_remap: Vec<(usize, usize)> = Vec::new();
    let mut settled_idle_slots: Vec<(usize, String)> = Vec::new();

    for &(item, ref sid) in &valid_items {
        let slot_idx = new_sessions.len();
        let mut s = crate::mock::AgentSessionData::from_session_summary(item, &fallback_model);
        let new_psid = item.get("sessionId").and_then(Value::as_str).filter(|p| !p.is_empty());
        let replaced_in_place = matches!(
            (old_psid_by_sid.get(sid), new_psid),
            (Some(old_p), Some(new_p)) if old_p != new_p
        );
        let (has_incoming_ctx, _, _) = crate::mock::parse_context_usage_from_value(item);
        if replaced_in_place {
            replaced_sids.push(sid.clone());
            clear_session_live_tracking(sid);
            let mut inv: Vec<&str> = vec![sid.as_str()];
            app.history_loaded_sids.remove(sid);
            if let Some(old_p) = old_psid_by_sid.get(sid) {
                inv.push(old_p.as_str());
                app.history_loaded_sids.remove(old_p);
            }
            if let Some(new_p) = new_psid {
                inv.push(new_p);
                app.history_loaded_sids.remove(new_p);
            }
            crate::ui_orchestrator::invalidate_context_stats_cache_for_sids(&inv);
            if let Some(ctrl) = app.bridge.as_ref() {
                if let Ok(mut map) = ctrl.last_history_refresh.lock() {
                    map.remove(sid);
                }
            }
            app.vars_by_session.remove(sid);
            app.clear_session_thinking_tracking(&[sid]);
            app.mark_vars_dirty(sid.clone());
        } else {
            let prev_idx_opt = old_idx_by_sid.get(sid).copied().or_else(|| {
                new_psid.and_then(|psid| old_idx_by_sid.get(psid).copied())
            });
            if let Some(prev_idx) = prev_idx_opt {
                slot_remap.push((prev_idx, slot_idx));
            }
            let prev_opt = old_by_sid.get(sid).or_else(|| {
                new_psid.and_then(|psid| old_by_sid.get(psid))
            });
            if let Some(prev) = prev_opt {
                if !prev.blocks.is_empty() { s.blocks = prev.blocks.clone(); }
                // Preserve Running status against stale in-flight sessions.list polls, missing activity
                // fields, or optimistic send grace; only flip Running -> Idle when the summary explicitly
                // reports inactive AND was fetched strictly after the latest live event + grace window.
                if prev.status == AgentStatus::Running && s.status != AgentStatus::Running {
                    let summary_active = crate::mock::summary_is_active(item);
                    let send_grace = prev_idx_opt
                        .map(|i| crate::components::activity_status::is_send_grace_active(i, 4000))
                        .unwrap_or(false);
                    let latest_live = latest_live_event_for_sids(
                        app,
                        &[sid.as_str(), new_psid.unwrap_or("")],
                        prev_idx_opt,
                    );
                    let summary_fresh_after_live = match latest_live {
                        Some(live_t) => fetched_at >= live_t + Duration::from_secs(4),
                        None => true,
                    };
                    if summary_active != Some(false) || send_grace || !summary_fresh_after_live {
                        s.status = AgentStatus::Running;
                    } else {
                        settled_idle_slots.push((slot_idx, sid.clone()));
                    }
                }
                // Trust incoming contextUsage/contextPercent from sessions.list (including post-compaction null);
                // only carry forward prev.ctx_percent when the summary omitted context usage entirely.
                if !has_incoming_ctx && prev.ctx_percent.is_some() {
                    s.ctx_percent = prev.ctx_percent;
                    s.ctx_label = prev.ctx_label.clone();
                }
                if s.ctx_window.is_none() {
                    s.ctx_window = prev.ctx_window;
                }
                if s.vars.is_empty() { s.vars = prev.vars.clone(); }
                if s.thinking_level.is_none() {
                    s.thinking_level = prev.thinking_level.clone();
                }
                if s.available_thinking_levels.is_none() && prev.model == s.model {
                    s.available_thinking_levels = prev.available_thinking_levels.clone();
                }
                // During model.set pending window, keep optimistic model/thinking state on this session if the
                // list poll was already in flight before the switch and still returns old model.
                if app.is_model_change_pending_for(session_index_by_sid(app, sid), Some(sid))
                    && prev.model != s.model && prev.model != "..."
                {
                    s.model = prev.model.clone();
                    if prev.thinking_level.is_some() {
                        s.thinking_level = prev.thinking_level.clone();
                    }
                    if prev.available_thinking_levels.is_some() {
                        s.available_thinking_levels = prev.available_thinking_levels.clone();
                    }
                }
            }
            if let Some(vs) = app.vars_by_session.get(sid) { s.vars = vs.clone(); }
        }
        if has_incoming_ctx {
            crate::ui_orchestrator::sync_cached_context_usage_from_summary(sid, item);
            if let Some(psid) = new_psid.filter(|p| *p != sid.as_str()) {
                crate::ui_orchestrator::sync_cached_context_usage_from_summary(psid, item);
            }
        }
        sid_to_idx.insert(sid.clone(), slot_idx);
        if let Some(psid) = new_psid {
            sid_to_idx.entry(psid.to_string()).or_insert(slot_idx);
        }
        if let Some(path_s) = item.get("sessionFile").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            sid_to_idx.entry(path_s.to_string()).or_insert(slot_idx);
        }
        new_ids.insert(slot_idx, sid.clone());
        new_sessions.push(s);
    }

    // Resolve parent_idx by parentActiveSessionId / parentSessionId / parentSessionPath.
    // Forked top-level sessions (runtimeKind == "top-level", rlmDepth == 0, no parentActiveSessionId/parentSessionId)
    // stay peer roots rather than being collapsed into RLM subagents of their source session.
    for (slot_idx, &(item, _)) in valid_items.iter().enumerate() {
        let has_explicit_parent_id = ["parentActiveSessionId", "parentSessionId"]
            .into_iter()
            .filter_map(|k| item.get(k).and_then(Value::as_str).map(str::trim))
            .any(|s| !s.is_empty());
        let is_top_level_fork = !has_explicit_parent_id
            && item.get("runtimeKind").and_then(Value::as_str) == Some("top-level")
            && item.get("rlmDepth").and_then(Value::as_u64) == Some(0);
        if is_top_level_fork {
            new_sessions[slot_idx].parent_idx = None;
            new_sessions[slot_idx].role = AgentRole::Root;
            continue;
        }
        let parent_keys: Vec<&str> = ["parentActiveSessionId", "parentSessionId", "parentSessionPath"]
            .into_iter()
            .filter_map(|k| item.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
            .collect();
        if !parent_keys.is_empty() {
            let resolved_parent = parent_keys
                .iter()
                .find_map(|pk| sid_to_idx.get(*pk).copied())
                .or_else(|| {
                    parent_keys.iter().find_map(|pk| {
                        valid_items.iter().position(|(other, _)| {
                            ["activeSessionId", "sessionId", "sessionFile"]
                                .into_iter()
                                .filter_map(|ok| other.get(ok).and_then(Value::as_str))
                                .any(|v| crate::components::subagent_runtime::session_keys_equal(v, pk))
                        })
                    })
                })
                .filter(|&p| p < new_sessions.len() && p != slot_idx);
            if let Some(pi) = resolved_parent {
                new_sessions[slot_idx].parent_idx = Some(pi);
                new_sessions[slot_idx].role = AgentRole::Child;
            }
        } else {
            new_sessions[slot_idx].parent_idx = None;
            new_sessions[slot_idx].role = AgentRole::Root;
        }
    }

    // Choose focus: pending_focus_sid > prev focused aliases > saved last_focused_session_path > current active_session_id > primary > 0.
    let reconnect_path_sid = app
        .bridge
        .as_ref()
        .and_then(|ctrl| ctrl.get_last_focused_session_path())
        .and_then(|saved_path| {
            valid_items.iter().find_map(|(item, sid)| {
                let sf = item
                    .get("sessionFile")
                    .or_else(|| item.get("sessionPath"))
                    .and_then(Value::as_str)?;
                if crate::components::subagent_runtime::session_keys_equal(sf, &saved_path) {
                    Some(sid.clone())
                } else {
                    None
                }
            })
        });
    let target_sid = app.pending_focus_sid.take()
        .or_else(|| prev_focus_sids.iter().find(|sid| sid_to_idx.contains_key(*sid)).cloned())
        .or_else(|| prev_focus_sids.iter().map(|sid| canonical_session_id(app, sid)).find(|sid| sid_to_idx.contains_key(sid.as_str())))
        .or_else(|| reconnect_path_sid.filter(|sid| sid_to_idx.contains_key(sid)))
        .or_else(|| app.active_session_id.clone().filter(|sid| sid_to_idx.contains_key(sid)))
        .or_else(|| daemon_primary_sid.clone().filter(|sid| sid_to_idx.contains_key(sid.as_str())))
        .or_else(|| new_ids.get(&0).cloned());
    if new_sessions.is_empty() {
        // Keep one explicit connecting shell (empty blocks, no mock content) when daemon has zero sessions.
        let mut pending = AgentSessionData::new_pending("Connecting...", "");
        if app.model_name != "..." { pending.model = app.model_name.clone(); }
        app.sessions = vec![pending];
        app.session_id_to_index.clear();
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(mut m) = ctrl.session_ids.lock() { m.clear(); }
            if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() { pmap.clear(); }
            // Clear stale session_list_cache even on empty list so saved sessions are never hidden.
            if let Ok(mut cache) = ctrl.session_list_cache.lock() { cache.clear(); }
            if let Ok(mut ts) = ctrl.last_sessions_list_fetched_at.lock() { *ts = Some(fetched_at); }
        }
        crate::components::activity_status::clear_all_activities();
        app.focus_agent_idx = 0;
        app.thinking_level = "--".into();
        app.thinking_level_prev_by_sid.clear();
        app.model_switch_prev_thinking.clear();
        app.model_switch_prev_model_and_avail.clear();
        app.model_change_pending_by_sid.clear();
        app.model_change_pending_at = None;
        app.context_window = None;
        app.context_card_data = Default::default();
        app.history_loaded_sids.clear();
        cx.notify();
        return;
    }
    let focus_idx = target_sid.as_deref().and_then(|sid| sid_to_idx.get(sid)).copied()
        .or_else(|| target_sid.as_deref().and_then(|sid| session_index_by_sid(app, sid)))
        .or_else(|| target_sid.as_deref().and_then(|sid| {
            let c = canonical_session_id(app, sid);
            sid_to_idx.get(&c).copied()
        }))
        .unwrap_or(0);
    if let Some(fsid) = new_ids.get(&focus_idx).cloned() {
        app.active_session_id = Some(fsid);
    }

    // Snapshot old bindings and old index->sid map BEFORE overwriting app.sessions.
    let old_bindings_snapshot = app.bindings.clone();


    // Track removed sids to drop stale vars, keep others.
    let valid_sids: std::collections::HashSet<String> = new_ids.values().cloned().collect();
    let keep_tracking_key = |k: &String| {
        valid_sids.contains(k)
            || k.strip_prefix("slot:")
                .and_then(|s| s.parse::<usize>().ok())
                .map(|i| i < new_sessions.len())
                .unwrap_or(false)
    };
    app.thinking_level_prev_by_sid.retain(|k, _| keep_tracking_key(k));
    app.model_switch_prev_thinking.retain(|k, _| keep_tracking_key(k));
    app.model_switch_prev_model_and_avail.retain(|k, _| keep_tracking_key(k));
    app.model_change_pending_by_sid.retain(|k, _| keep_tracking_key(k));
    app.vars_by_session.retain(|sid, _| valid_sids.contains(sid));
    for (sid, vs) in new_vars_by_sid { app.vars_by_session.entry(sid).or_insert(vs); }
    for (&idx, sid) in &new_ids {
        if let Some(vs) = app.vars_by_session.get(sid) {
            if idx < new_sessions.len() { new_sessions[idx].vars = vs.clone(); }
        }
    }

    // Update id maps first so session_id_for_agent uses new indices.
    app.session_id_to_index = sid_to_idx.clone();
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(mut map) = ctrl.session_ids.lock() { *map = new_ids.clone(); }
        if let Ok(mut pmap) = ctrl.persistent_session_ids.lock() {
            pmap.clear();
            for (slot_idx, &(item, _)) in valid_items.iter().enumerate() {
                if let Some(psid) = item.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    pmap.insert(slot_idx, psid.to_string());
                }
            }
        }
        if let Ok(mut cache) = ctrl.session_list_cache.lock() {
            cache.clear();
            for &(item, ref sid) in &valid_items {
                cache.insert(sid.clone(), item.clone());
            }
        }
        if let Ok(mut ts) = ctrl.last_sessions_list_fetched_at.lock() {
            *ts = Some(ts.map(|prev| prev.max(fetched_at)).unwrap_or(fetched_at));
        }
        if let Ok(mut aliases) = ctrl.session_alias_ids.lock() {
            let active_sids: std::collections::HashSet<&str> = valid_items.iter().map(|(_, s)| s.as_str()).collect();
            let mut claimed_keys: std::collections::HashSet<&str> = active_sids.clone();
            for &(item, _) in &valid_items {
                for key in ["sessionId", "rlmChildId"] {
                    if let Some(v) = item.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        claimed_keys.insert(v);
                    }
                }
            }
            // Drop any stale alias pointing to/from an active session in this authoritative snapshot (e.g. pre-fork
            // persistent sessionId), while keeping unrelated pre-registered aliases for sessions still opening.
            aliases.retain(|k, v| {
                !active_sids.contains(v.as_str())
                    && !active_sids.contains(k.as_str())
                    && !claimed_keys.contains(k.as_str())
            });
            for &(item, ref sid) in &valid_items {
                for key in ["sessionId", "rlmChildId"] {
                    if let Some(alias_id) = item.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if alias_id != sid.as_str() {
                            aliases.insert(alias_id.to_string(), sid.clone());
                        }
                    }
                }
            }
        }
        if let Some(client) = ctrl.get_client() {
            for sid in new_ids.values() {
                let _ = client.send_request("session.watch", json!({ "sessionId": sid }));
            }
        }
    }
    crate::components::queue_panel::sync_slot_session_ids(&new_ids);
    crate::components::activity_status::remap_agent_indices(&slot_remap);

    app.sessions = new_sessions;
    for (slot_idx, sid) in settled_idle_slots {
        crate::components::activity_status::clear_activity(slot_idx);
        clear_live_event_for_session(app, Some(slot_idx), Some(&sid));
    }
    app.focus_agent_idx = focus_idx;
    app.context_window = app.sessions.get(focus_idx).and_then(|s| s.ctx_window);
    app.context_card_data = crate::ui_orchestrator::build_context_card_data_for_app(app);
    app.record_focused_session_path_for_reconnect();
    let focused_sid = app.session_id_for_agent(focus_idx);
    let model_pending_guard = app.is_model_change_pending_for(Some(focus_idx), focused_sid.as_deref());
    if !model_pending_guard {
        if let Some(s) = app.sessions.get(focus_idx) {
            if s.model != "..." && !s.model.is_empty() && app.model_name != s.model {
                app.model_name = s.model.clone();
            }
        }
        app.sync_focused_thinking_level();
    }

    // Remap bindings by real session id so panes stay on the same session across reorders.
    app.bindings.clear();
    for (leaf, old_i) in old_bindings_snapshot {
        let mut found_new: Option<usize> = None;
        if let Some(sid) = old_idx_to_sid_map.get(&old_i) {
            found_new = sid_to_idx.get(sid).copied();
            if found_new.is_none() {
                // Try matching via persistent sessionId alias in new list payload
                if let Some(item) = arr.iter().find(|it| it.get("sessionId").and_then(Value::as_str) == Some(sid.as_str())) {
                    if let Some(asid) = item.get("activeSessionId").and_then(Value::as_str) {
                        found_new = sid_to_idx.get(asid).copied();
                    }
                }
            }
        }
        if found_new.is_none() && (old_i as usize) < new_ids.len().max(app.sessions.len()) {
            // Last-resort fallback by original slot position only if still valid (never leave primary unbound)
            if let Some(sid) = new_ids.get(&old_i) { found_new = sid_to_idx.get(sid).copied(); }
        }
        if let Some(ni) = found_new {
            app.bindings.insert(leaf, ni);
        }
    }
    rebind_bindings_to_sessions(app, focus_idx);

    // Remap locked tool-slot agent indices by session id as well.
    let remapped_locked: HashMap<String, usize> = app.leaf_locked_agents.iter()
        .filter_map(|(leaf, old_i)| old_idx_to_sid_map.get(old_i).and_then(|sid| sid_to_idx.get(sid)).map(|&ni| (leaf.clone(), ni)))
        .collect();
    app.leaf_locked_agents = remapped_locked;

    // Remap relationship jump indices on existing blocks by session id so reorders never retarget to wrong agent.
    let name_index: Vec<String> = app.sessions.iter().map(|s| s.name.clone()).collect();
    let model_list: Vec<String> = app.sessions.iter().map(|s| s.model.clone()).collect();
    for s in app.sessions.iter_mut() {
        for b in s.blocks.iter_mut() {
            match b {
                Block::AgentMessage { peer_agent_idx, peer_name, .. } => {
                    let remapped = old_idx_to_sid_map.get(peer_agent_idx)
                        .and_then(|sid| sid_to_idx.get(sid))
                        .copied();
                    if let Some(ni) = remapped {
                        *peer_agent_idx = ni;
                    } else if *peer_agent_idx != usize::MAX || !peer_name.is_empty() {
                        *peer_agent_idx = name_index.iter().position(|n| n == peer_name && !peer_name.is_empty() && peer_name != "agent").unwrap_or(usize::MAX);
                    }
                }
                Block::Spawn { child_agent_idx, child_name, model, .. } => {
                    let remapped = old_idx_to_sid_map.get(child_agent_idx)
                        .and_then(|sid| sid_to_idx.get(sid))
                        .copied();
                    if let Some(ni) = remapped {
                        *child_agent_idx = ni;
                    } else {
                        *child_agent_idx = name_index.iter().position(|n| n == child_name && !child_name.is_empty() && child_name != "child").unwrap_or(usize::MAX);
                    }
                    if model.is_empty() {
                        if let Some(m) = model_list.get(*child_agent_idx) {
                            if m != "..." && !m.is_empty() { *model = m.clone(); }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Request history & stats & inspect for sessions that need it.
    let mut to_load: Vec<String> = Vec::new();
    if let Some(fsid) = new_ids.get(&focus_idx).cloned() { to_load.push(fsid); }
    for rsid in &replaced_sids {
        if !to_load.contains(rsid) {
            to_load.push(rsid.clone());
        }
    }
    // Also prefetch other sessions with messageCount > 0 so switching agent is instant.
    for (i, &(item, ref sid)) in valid_items.iter().enumerate() {
        if i == focus_idx { continue; }
        let count = item.get("messageCount").and_then(Value::as_u64).unwrap_or(0);
        if count > 0 && !app.history_loaded_sids.contains(sid) && !to_load.contains(sid) {
            to_load.push(sid.clone());
        }
    }
    for sid in to_load {
        request_history_for_sid(app, &sid);
        request_stats_for_sid(app, &sid);
    }
    drain_pending_histories_for_app(app);
    // Clear stale session_loading when focused slot already has blocks or history loaded.
    // Never auto-clear an explicit error state so failed saved-session open banners stay visible.
    if let Some(l) = app.session_loading.as_ref().filter(|l| l.error.is_none()) {
        let lidx = session_index_by_sid(app, l.target_sid.as_deref().unwrap_or("")).unwrap_or(l.agent_idx);
        if let Some(s) = app.sessions.get(lidx) {
            let loaded = !s.blocks.is_empty() || app.history_loaded_sids.iter().any(|hsid| session_index_by_sid(app, hsid) == Some(lidx));
            if loaded && s.status != AgentStatus::Inactive {
                app.clear_session_loading_for_agent(lidx);
            }
        }
    }
    // Request inspect.list for focused session when its vars are not loaded yet,
    // skipping while the session is Running, already in flight, or in error/busy backoff.
    if let Some(fsid) = new_ids.get(&focus_idx).cloned() {
        let is_running = app
            .sessions
            .get(focus_idx)
            .map(|s| s.status == AgentStatus::Running)
            .unwrap_or(false);
        let need_vars = !app.vars_by_session.contains_key(&fsid) || app.vars_dirty_sids.contains(&fsid);
        if need_vars
            && !is_running
            && !crate::components::inspect::is_inspect_in_flight_for_sid(&fsid)
            && !crate::components::inspect::is_inspect_in_backoff(&fsid)
        {
            if let Some(ctrl) = app.bridge.as_ref() {
                ctrl.request_inspect_refresh_for(&fsid);
            }
        }
    }
    cx.notify();
}

fn rebind_bindings_to_sessions(app: &mut PrimeAgentApp, focus_idx: usize) {
    let n = app.sessions.len();
    if n == 0 { return; }
    for v in app.bindings.values_mut() {
        if *v >= n { *v = focus_idx; }
    }
    fn first_conv_leaf(t: &crate::state::TileNode) -> Option<String> {
        match t {
            crate::state::TileNode::Leaf { id, pane_type, .. } if *pane_type == crate::state::PaneType::Conversation => Some(id.clone()),
            crate::state::TileNode::Leaf { .. } => None,
            crate::state::TileNode::Split { first, second, .. } => first_conv_leaf(first).or_else(|| first_conv_leaf(second)),
        }
    }
    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
        if let Some(leaf_id) = first_conv_leaf(tree) {
            if !app.bindings.contains_key(&leaf_id) {
                app.bindings.insert(leaf_id, focus_idx);
            }
        }
    }
}

/// Synchronize connection label, perform full initial sync on connect, and periodic background refresh.
pub fn sync_app_connection(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    let Some(ctrl_arc) = app.bridge.clone() else { return; };
    let ctrl = ctrl_arc.as_ref();
    let st = ctrl.current_state();
    let label = st.label();
    if label != app.bridge_state_label || st.is_connected() != app.bridge_connected {
        app.bridge_state_label = label;
        app.bridge_connected = st.is_connected();
        app.bridge_status_color = match &st {
            BridgeConnectionState::Connected => 0x34d399,
            BridgeConnectionState::Connecting => 0xfbbf24,
            BridgeConnectionState::OfflineMock => 0x94a3b8,
            BridgeConnectionState::Error(_) => 0xf87171,
        };
        if !st.is_connected() {
            // Never leave stale live content labeled as live after disconnect; keep real blocks only if fetched, mark status idle.
            for s in app.sessions.iter_mut() {
                if s.status == AgentStatus::Running { s.status = AgentStatus::Idle; }
            }
        }
        cx.notify();
    }

    if st.is_connected() {
        let need_sync = ctrl.needs_full_sync.lock().map(|mut g| { let v = *g; *g = false; v }).unwrap_or(false);
        if need_sync || !app.bridge_real_sessions_seeded {
            app.bridge_real_sessions_seeded = true;
            if let Some(initial) = ctrl.initial_state_cache.lock().ok().and_then(|mut g| g.take()) {
                // Reconnect `daemon.connect` returns the re-attached session's fresh activeSessionId;
                // preserve focus on it across daemon restarts when activeSessionId changed.
                if let Some(reattached_sid) = initial
                    .get("activeSessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if app.pending_focus_sid.is_none() {
                        app.pending_focus_sid = Some(reattached_sid.to_string());
                    }
                    app.active_session_id = Some(reattached_sid.to_string());
                }
                apply_daemon_state_to_app(app, &initial);
            }
            request_sessions_refresh(app, true);
            request_initial_state_refresh(app);
            app.request_models_catalog(cx);
            if let Some(sid) = app.active_session_id.clone() {
                request_history_for_sid(app, &sid);
                request_stats_for_sid(app, &sid);
            }
            let focused_running = app
                .sessions
                .get(app.focus_agent_idx)
                .map(|s| s.status == AgentStatus::Running)
                .unwrap_or(false);
            if !focused_running {
                ctrl.request_inspect_refresh();
            }
            cx.notify();
        }

        // Periodic lightweight sync (~10s) plus trailing-edge flush for throttled `roster.update`
        // notifications as soon as the 2s throttle window expires.
        let has_pending_refresh = ctrl.pending_sessions_refresh.load(Ordering::SeqCst);
        let list_elapsed = ctrl
            .last_list_refresh
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or(Duration::from_secs(60));
        let should_list = list_elapsed >= Duration::from_secs(10)
            || (has_pending_refresh && list_elapsed >= SESSION_REFRESH_THROTTLE);
        if should_list {
            request_sessions_refresh(app, false);
        }
        // On-change policy: do NOT poll Inspect namespaces on a timer. Inspecting triggers only on
        // cell execution end / variable edit / delete / manual refresh.
        let stats_due = ctrl.last_stats_refresh.lock().map(|t| t.elapsed() >= Duration::from_secs(5)).unwrap_or(false);
        if stats_due {
            if let Ok(mut t) = ctrl.last_stats_refresh.lock() { *t = Instant::now(); }
            // Refresh stats for active session, visible split-pane sessions, and any streaming session.
            let mut sids: Vec<String> = Vec::new();
            if let Some(s) = session_id_of_slot(app, app.focus_agent_idx) { sids.push(s); }
            for &bound_idx in app.bindings.values() {
                if let Some(sid) = session_id_of_slot(app, bound_idx) {
                    if !sids.contains(&sid) { sids.push(sid); }
                }
            }
            for (i, sess) in app.sessions.iter().enumerate() {
                if sess.status == AgentStatus::Running {
                    if let Some(sid) = session_id_of_slot(app, i) {
                        if !sids.contains(&sid) { sids.push(sid); }
                    }
                }
            }
            for sid in sids { request_stats_for_sid(app, &sid); }
        }
        // Load history for focused session if not yet loaded (e.g. session.new just completed).
        if let Some(sid) = session_id_of_slot(app, app.focus_agent_idx) {
            if !app.history_loaded_sids.contains(&sid) {
                request_history_for_sid(app, &sid);
            }
        }
    }
}

fn merge_stream_or_snapshot(existing: &str, incoming: &str) -> String {
    if incoming.is_empty() { return existing.to_string(); }
    if existing.is_empty() { return incoming.to_string(); }
    let in_trim = incoming.trim();
    if in_trim.is_empty() { return existing.to_string(); }
    // Snapshot update (e.g. bash tool_execution_update resends cumulative stdout snapshot):
    if incoming.starts_with(existing) { return incoming.to_string(); }
    // Exact delta already at tail -> skip duplicate.
    if existing.ends_with(incoming) { return existing.to_string(); }
    // Check overlap of tail with prefix of incoming (for cumulative chunk boundaries):
    let max_overlap = existing.len().min(incoming.len()).min(4096);
    let mut overlap = 0usize;
    // Only check char boundaries
    let bytes_e = existing.as_bytes();
    let bytes_i = incoming.as_bytes();
    let mut k = max_overlap;
    while k > 0 {
        if existing.is_char_boundary(existing.len() - k) && incoming.is_char_boundary(k) && bytes_e[existing.len() - k..] == bytes_i[..k] {
            overlap = k;
            break;
        }
        k -= 1;
    }
    let mut out = String::with_capacity(existing.len() + incoming.len() - overlap);
    out.push_str(existing);
    out.push_str(&incoming[overlap..]);
    out
}

/// Locate the CodeCell to receive live tool/user-python output.
/// Preference order:
/// 1. Running CodeCell with `tool_call_id` mapped in LIVE_TOOL_CELL_MAP.
/// 2. Running CodeCell with non-empty matching `code` (for user_python / bash).
/// 3. Most recent unmapped running CodeCell near the tail (bounded reverse scan, fallback full scan).
fn find_running_cell_for_stream(
    blocks: &[Block],
    session_key: &str,
    tool_call_id: &str,
    run_id: &str,
    _is_user_python: bool,
) -> Option<usize> {
    if !tool_call_id.is_empty() {
        let map_key = (session_key.to_string(), tool_call_id.to_string());
        if let Some(ix) = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().get(&map_key).copied()) {
            if ix < blocks.len() && matches!(blocks[ix], Block::CodeCell { .. }) {
                return Some(ix);
            }
        }
    }
    if !run_id.is_empty() {
        if let Some(ix) = USER_PYTHON_RUN_CELL.with(|m| m.borrow().get(&(session_key.to_string(), run_id.to_string())).copied()) {
            if ix < blocks.len() && matches!(blocks[ix], Block::CodeCell { .. }) {
                return Some(ix);
            }
        }
    }
    let mapped_indices: Vec<usize> = LIVE_TOOL_CELL_MAP.with(|m| {
        m.borrow().iter().filter(|((k, _), _)| k == session_key).map(|(_, &v)| v).collect()
    });
    // Bounded tail scan first (last 64 blocks), then full scan if needed.
    let scan_range = blocks.len().saturating_sub(64)..blocks.len();
    let match_tail = |unmapped_only: bool| -> Option<usize> {
        blocks[scan_range.clone()].iter().enumerate().rev().find_map(|(off, b)| {
            let ix = scan_range.start + off;
            if let Block::CodeCell { status, .. } = b {
                if status != "running" { return None; }
                if unmapped_only && mapped_indices.contains(&ix) { return None; }
                Some(ix)
            } else { None }
        })
    };
    match_tail(true).or_else(|| match_tail(false))
}

thread_local! {
    static USER_PYTHON_RUN_CELL: std::cell::RefCell<HashMap<(String, String), usize>> = std::cell::RefCell::new(HashMap::new());
}

fn apply_user_python_start(blocks: &mut Vec<Block>, session_key: &str, code: &str, run_id: &str) {
    // Reuse an already-running cell with the exact same code (e.g. pushed by submit_python before RPC response),
    // otherwise push a new CodeCell so user_python_output has a target.
    let existing_ix = if !code.is_empty() {
        blocks.iter().enumerate().rev().find_map(|(ix, b)| match b {
            Block::CodeCell { code: c, status, .. } if status == "running" && c == code => Some(ix),
            _ => None,
        })
    } else {
        find_running_cell_for_stream(blocks, session_key, "", "", true)
    };
    let ix = existing_ix.unwrap_or_else(|| {
        let pv = crate::state::extract_code_assigned_vars(code);
        blocks.push(Block::CodeCell {
            code: code.to_string(),
            status: "running".into(),
            duration: "--".into(),
            stdout: String::new(),
            result: String::new(),
            stderr: String::new(),
            internal_tools: Vec::new(),
            persistent_vars: pv,
        });
        blocks.len() - 1
    });
    note_user_python_cell_index(session_key, ix);
    if !run_id.is_empty() {
        USER_PYTHON_RUN_CELL.with(|m| m.borrow_mut().insert((session_key.to_string(), run_id.to_string()), ix));
    }
}

fn append_live_cell_output(
    blocks: &mut Vec<Block>,
    session_key: &str,
    target_id: &str,
    name: &str,
    chunk: &str,
    is_user_python: bool,
) {
    if chunk.is_empty() { return; }
    // Try lookup via runId cache first (user python), then running CodeCell scan.
    let ix = if is_user_python && !target_id.is_empty() {
        find_running_cell_for_stream(blocks, session_key, "", target_id, true)
    } else {
        find_running_cell_for_stream(blocks, session_key, "", "", is_user_python)
    };
    let Some(ix) = ix else { return; };
    if let Block::CodeCell { stdout, stderr, .. } = &mut blocks[ix] {
        if name == "stderr" {
            stderr.push_str(chunk);
        } else {
            stdout.push_str(chunk);
        }
    }
}

fn append_live_tool_output(
    blocks: &mut Vec<Block>,
    session_key: &str,
    tool_call_id: &str,
    chunk: &str,
    name: &str,
    is_snapshot: bool,
) {
    if chunk.is_empty() { return; }
    let ix = find_running_cell_for_stream(blocks, session_key, tool_call_id, "", false);
    let ix = ix.or_else(|| {
        // Last-resort: most recent running CodeCell at tail.
        blocks.iter().enumerate().rev().find_map(|(i, b)| match b {
            Block::CodeCell { status, .. } if status == "running" => Some(i),
            _ => None,
        })
    });
    let Some(ix) = ix else { return; };
    if let Block::CodeCell { stdout, stderr, .. } = &mut blocks[ix] {
        if name == "stderr" {
            if is_snapshot { *stderr = merge_stream_or_snapshot(stderr, chunk); } else { stderr.push_str(chunk); }
        } else if is_snapshot {
            *stdout = merge_stream_or_snapshot(stdout, chunk);
        } else {
            stdout.push_str(chunk);
        }
    }
}

fn finalize_user_python_cell(blocks: &mut Vec<Block>, session_key: &str, result: &Value, run_id: &str) {
    let ix = find_running_cell_for_stream(blocks, session_key, "", run_id, true)
        .or_else(|| blocks.iter().enumerate().rev().find_map(|(i, b)| match b {
            Block::CodeCell { status, .. } if status == "running" => Some(i),
            _ => None,
        }));
    let Some(ix) = ix else { return; };
    let final_so = result.get("stdout").and_then(Value::as_str).unwrap_or("");
    let final_se = result.get("stderr").and_then(Value::as_str).unwrap_or("");
    let res_txt = result.get("result").or_else(|| result.get("resultRepr")).and_then(Value::as_str).unwrap_or("");
    let dur_ms = result.get("durationMs").and_then(Value::as_u64);
    let is_err = result.get("status").and_then(Value::as_str) == Some("error")
        || result.get("error").map(|e| !e.is_null()).unwrap_or(false);
    if let Block::CodeCell { status, duration, stdout, result: r_field, stderr, persistent_vars, code, .. } = &mut blocks[ix] {
        // Overwrite with authoritative final output to deduplicate streamed chunks (never double-append).
        if !final_so.is_empty() || !stdout.is_empty() { *stdout = final_so.to_string(); }
        if !final_se.is_empty() || !stderr.is_empty() { *stderr = final_se.to_string(); }
        if res_txt.is_empty() {
            if r_field.is_empty() { r_field.clear(); }
        } else {
            *r_field = crate::protocol::dedup_code_cell_result(Some(res_txt.to_string()), stdout).unwrap_or_default();
        }
        if let Some(err) = result.get("error") {
            if stderr.is_empty() && is_err {
                let tb = err.get("traceback").and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                let ev = err.get("evalue").and_then(Value::as_str).unwrap_or("");
                *stderr = if tb.is_empty() { ev.to_string() } else { tb };
            }
        }
        *status = if is_err { "error".into() } else { "ok".into() };
        *duration = format_duration_ms(dur_ms);
        if persistent_vars.is_empty() && !code.is_empty() {
            *persistent_vars = crate::state::extract_code_assigned_vars(code);
        }
    }
    note_user_python_cell_index(session_key, ix);
    if !run_id.is_empty() {
        USER_PYTHON_RUN_CELL.with(|m| m.borrow_mut().remove(&(session_key.to_string(), run_id.to_string())));
    }
}


fn backfill_code_cells_for_tool_id(
    blocks: &mut Vec<Block>,
    session_key: &str,
    tool_call_id: &str,
    code: &str,
) -> bool {
    if code.trim().is_empty() || tool_call_id.is_empty() { return false; }
    let map_key = (session_key.to_string(), tool_call_id.to_string());
    let mapped_ix = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().get(&map_key).copied())
        .filter(|&ix| ix < blocks.len() && matches!(blocks[ix], Block::CodeCell { .. }));
    let target_ix = mapped_ix.or_else(|| {
        // Only fall back to an unambiguous unmapped empty-code running cell near the tail.
        let tail_start = blocks.len().saturating_sub(12);
        let candidates: Vec<usize> = blocks.iter().enumerate().skip(tail_start).filter_map(|(ix, b)| match b {
            Block::CodeCell { code: c, status, .. } if c.trim().is_empty() && status == "running" => {
                let is_mapped = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().iter().any(|(k, v)| k.0 == session_key && *v == ix));
                if !is_mapped { Some(ix) } else { None }
            }
            _ => None,
        }).collect();
        if candidates.len() == 1 { candidates.first().copied() } else { None }
    });
    if let Some(ix) = target_ix {
        if let Block::CodeCell { code: cell_code, persistent_vars, .. } = &mut blocks[ix] {
            if cell_code.trim().is_empty() {
                if persistent_vars.is_empty() { *persistent_vars = resolve_cell_persistent_vars(&[], code); }
                *cell_code = code.to_string();
                let _ = mapped_ix;
                return true;
            }
        }
    }
    false
}

fn harvest_tool_codes_from_event(
    inner_ev: &Value,
    ev_type: &str,
    conv_key: &str,
    app: &PrimeAgentApp,
    _target_idx: Option<usize>,
) -> bool {
    let mut found: Vec<(String, String, String)> = Vec::new();
    let mut collect_tool_call = |c: &Value| {
        if !matches!(c.get("type").and_then(Value::as_str), None | Some("toolCall" | "tool_call")) && c.get("arguments").is_none() && c.get("args").is_none() {
            return;
        }
        let tc_id = c.get("id").and_then(Value::as_str).or_else(|| c.get("toolCallId").and_then(Value::as_str)).unwrap_or("");
        if tc_id.is_empty() { return; }
        let tname = c.get("name").and_then(Value::as_str).or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("ipython");
        let p_args = c.get("arguments").or_else(|| c.get("args"));
        if let Some(code) = tool_args_code(tname, p_args) {
            found.push((tc_id.to_string(), tname.to_string(), code));
        }
    };

    if matches!(ev_type, "message_start" | "message_end") {
        let msg = inner_ev.get("message").unwrap_or(&Value::Null);
        if msg.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for part in arr { collect_tool_call(part); }
            }
        }
    } else if ev_type == "message_update" {
        let ame = inner_ev.get("assistantMessageEvent").unwrap_or(&Value::Null);
        let subtype = ame.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(subtype, "toolcall_start" | "toolcall_delta" | "toolcall_end") {
            if let Some(tc) = ame.get("toolCall") { collect_tool_call(tc); }
            if let Some(cs) = inner_ev.get("contentStart").or_else(|| ame.get("contentStart")) { collect_tool_call(cs); }
            let msg = inner_ev.get("message").unwrap_or(&Value::Null);
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                let ci = ame.get("contentIndex").and_then(Value::as_u64).map(|n| n as usize);
                if let Some(ci) = ci {
                    if let Some(part) = arr.get(ci) { collect_tool_call(part); }
                } else {
                    for part in arr { collect_tool_call(part); }
                }
            }
        }
    } else if matches!(ev_type, "tool_execution_start" | "tool_execution_update" | "tool_execution_end") {
        let tc_id = inner_ev.get("toolCallId").and_then(Value::as_str).unwrap_or("");
        let tname = inner_ev.get("toolName").and_then(Value::as_str).unwrap_or("ipython");
        for k in ["args", "input", "arguments"] {
            if let Some(a) = inner_ev.get(k).filter(|v| !v.is_null()) {
                if let Some(code) = tool_args_code(tname, Some(a)) {
                    found.push((tc_id.to_string(), tname.to_string(), code));
                }
            }
        }
        if let Some(code) = inner_ev.get("code").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            if !tc_id.is_empty() { found.push((tc_id.to_string(), tname.to_string(), code.to_string())); }
        }
    }

    if found.is_empty() { return false; }
    for (tc_id, tname, code) in found {
        remember_global_tool_code_by_id(&tc_id, &code);
        let arg_obj = serde_json::json!({ "code": code });
        remember_session_tool_code(conv_key, &tc_id, &tname, Some(&arg_obj));
        remember_tool_code(app, &tc_id, &tname, Some(&arg_obj));
        HISTORY_LAST_TOOL_CODE.with(|h| {
            let mut hm = h.borrow_mut();
            if hm.len() > 8192 { hm.clear(); }
            hm.insert((conv_key.to_string(), tc_id.clone()), (tname.clone(), code.clone()));
        });
    }
    true
}

fn backfill_existing_cells_from_cache(
    app: &mut PrimeAgentApp,
    idx: usize,
    conv_key: &str,
    only_tool_call_id: Option<&str>,
) -> bool {
    if idx >= app.sessions.len() { return false; }
    let tool_ids: Vec<String> = if let Some(tid) = only_tool_call_id.filter(|s| !s.is_empty()) {
        vec![tid.to_string()]
    } else {
        LIVE_TOOL_CELL_MAP.with(|m| {
            m.borrow().iter().filter(|((k, _), _)| k == conv_key).map(|((_, tid), _)| tid.clone()).collect()
        })
    };
    let mut resolved: Vec<(String, String)> = Vec::new();
    for tid in tool_ids {
        if let Some(code) = lookup_cached_tool_code_by_key(app, conv_key, &tid) {
            resolved.push((tid, code));
        }
    }
    let mut changed = false;
    for (tid, code) in resolved {
        if backfill_code_cells_for_tool_id(&mut app.sessions[idx].blocks, conv_key, &tid, &code) {
            changed = true;
        }
    }
    changed
}

fn apply_session_stream_event_inner(app: &mut PrimeAgentApp, data: &Value, session_id: Option<&str>) -> (bool, Option<String>, String) {
    let mut inner_ev = unwrap_inner_session_event(data);
    if let Some(obj) = inner_ev.as_object_mut() {
        obj.remove("activeSessionId");
        obj.remove("sessionId");
        obj.remove("session_id");
    }
    let cands = event_session_ids(session_id, data);
    let target_idx = resolve_slot_index_for_event(app, data, session_id);
    if let (Some(idx), Some(ctrl)) = (target_idx, app.bridge.as_ref()) {
        if let Some(asid) = active_session_id_for_slot(app, idx) {
            let active_sids = known_active_session_ids(app);
            if let Ok(mut aliases) = ctrl.session_alias_ids.lock() {
                for c in &cands {
                    let belongs_to_other_slot = app.session_id_to_index.get(c.as_str()).is_some_and(|&i| i != idx);
                    if c != &asid && !active_sids.contains(c.as_str()) && !belongs_to_other_slot {
                        aliases.entry(c.clone()).or_insert_with(|| asid.clone());
                    }
                }
            }
        }
    }
    let slot_asid = target_idx.and_then(|i| active_session_id_for_slot(app, i));
    let primary_cand = slot_asid.clone().or_else(|| cands.first().cloned()).or_else(|| session_id.map(|s| s.to_string()));
    let canonical_sid_opt = primary_cand.as_deref().map(|s| canonical_session_id(app, s)).or_else(|| slot_asid.clone());
    let stream_key = canonical_sid_opt.clone().or_else(|| slot_asid.clone());
    let conv_key = stream_key.as_deref().unwrap_or("__default__");
    let ev_type = inner_ev.get("type").and_then(Value::as_str).unwrap_or("").to_string();

    // Check generation-scoped `(generation, sequence)` deduplication against the outer `data`
    // envelope BEFORE unwrapping/converting so non-delta events (`message_end`, `tool_execution_start`,
    // `user_python_*`, etc.) are deduplicated accurately without losing `meta.cursor` / `cursor`.
    if crate::protocol::is_duplicate_event_sequence(conv_key, data) {
        return (false, None, String::new());
    }

    // Learn toolCallId -> code from assistant toolCall parts / toolcall_* events before any early return.
    // This covers missed tool_execution_start (watching mid-turn / reconnect) and supplies code before tools run.
    if matches!(ev_type.as_str(), "message_start" | "message_end" | "message_update" | "tool_execution_start" | "tool_execution_end") {
        let _ = harvest_tool_codes_from_event(&inner_ev, &ev_type, conv_key, app, target_idx.filter(|i| *i < app.sessions.len()));
        if matches!(ev_type.as_str(), "message_end" | "message_update") {
            if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                let _ = backfill_existing_cells_from_cache(app, idx, conv_key, None);
            }
        }
    }

    // Fast path for message_update deltas: avoid Vec<ProtocolUpdate> allocation, full ProtocolUpdate
    // match, and SessionLookup::from_app (which locks 5 mutexes and clones all session metadata per delta).
    if ev_type == "message_update" {
        let ame = inner_ev.get("assistantMessageEvent").unwrap_or(&Value::Null);
        let subtype = ame.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(subtype, "text_delta" | "thinking_delta") {
            if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                let updates = crate::protocol::convert_session_event_for_unchecked(&inner_ev, Some(conv_key));
                apply_delta_updates_only(conv_key, &mut app.sessions[idx].blocks, &updates);
                return (true, Some(conv_key.to_string()), ev_type);
            }
        }
    }

    // Handle custom user python/bash streaming events directly (not converted by protocol::convert_inner).
    match ev_type.as_str() {
        "user_python_start" => {
            if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                let code = inner_ev.get("code").and_then(Value::as_str).unwrap_or("").to_string();
                let run_id = inner_ev.get("runId").and_then(Value::as_str).unwrap_or("").to_string();
                apply_user_python_start(&mut app.sessions[idx].blocks, conv_key, &code, &run_id);
                app.sessions[idx].status = AgentStatus::Running;
                return (true, Some(conv_key.to_string()), ev_type);
            }
        }
        "user_python_output" => {
            let chunk = inner_ev.get("chunk").or_else(|| inner_ev.get("text")).and_then(Value::as_str).unwrap_or("");
            if !chunk.is_empty() {
                if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                    let name = inner_ev.get("name").and_then(Value::as_str).unwrap_or("stdout");
                    let run_id = inner_ev.get("runId").and_then(Value::as_str).unwrap_or("");
                    append_live_cell_output(&mut app.sessions[idx].blocks, conv_key, run_id, name, chunk, true);
                    return (true, Some(conv_key.to_string()), ev_type);
                }
            }
        }
        "user_python_end" => {
            if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
                let result = inner_ev.get("result").unwrap_or(&Value::Null);
                let run_id = inner_ev.get("runId").and_then(Value::as_str).unwrap_or("");
                finalize_user_python_cell(&mut app.sessions[idx].blocks, conv_key, result, run_id);
                return (true, Some(conv_key.to_string()), ev_type);
            }
        }
        _ => {}
    }

    // Stream tool_execution_update stdout directly into the running cell without triggering
    // heavy UpsertTool rescan/push per chunk. Completion (tool_execution_end) overwrites with final stdout.
    if ev_type == "tool_execution_update" {
        let tc_id = inner_ev.get("toolCallId").and_then(Value::as_str).unwrap_or("");
        let tname = inner_ev.get("toolName").and_then(Value::as_str).unwrap_or("tool");
        let is_cell_tool = matches!(tname, "ipython" | "python" | "repl")
            || (!tc_id.is_empty() && LIVE_TOOL_CELL_MAP.with(|m| m.borrow().contains_key(&(conv_key.to_string(), tc_id.to_string()))));
        if !is_cell_tool {
            // Non-CodeCell tools (bash, read, etc.): cache their args.code/command for potential CodeCell use,
            // then fall through to normal protocol UpsertTool card update.
            if target_idx.filter(|i| *i < app.sessions.len()).is_some() {
                remember_tool_code(app, tc_id, tname, inner_ev.get("args"));
                remember_session_tool_code(conv_key, tc_id, tname, inner_ev.get("args"));
            }
        } else if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
            remember_tool_code(app, tc_id, tname, inner_ev.get("args"));
            remember_session_tool_code(conv_key, tc_id, tname, inner_ev.get("args"));
            let _ = harvest_tool_codes_from_event(&inner_ev, &ev_type, conv_key, app, Some(idx));
            // Backfill code on the live Block even if this update only carries stdout (or before returning early).
            let _ = backfill_existing_cells_from_cache(app, idx, conv_key, Some(tc_id));
            let partial = inner_ev.get("partialResult").unwrap_or(&Value::Null);
            let details = partial.get("details").unwrap_or(&Value::Null);
            let st_details = details.get("status").and_then(Value::as_str).unwrap_or("");
            let details_stdout = details.get("stdout").and_then(Value::as_str);
            let is_snapshot = details_stdout.is_some();
            let chunk = if let Some(s) = details_stdout { Some(s.to_string()) } else {
                let ctext = content_text(partial.get("content").unwrap_or(&Value::Null));
                if !ctext.is_empty() {
                    if st_details == "starting" || ctext.contains("Starting Python kernel") {
                        None
                    } else {
                        Some(ctext)
                    }
                } else { None }
            };
            if let Some(ch) = chunk.filter(|s| !s.is_empty()) {
                // Only handle directly when cell is mapped (or found running cell) and not closed; otherwise fall through.
                append_live_tool_output(&mut app.sessions[idx].blocks, conv_key, tc_id, &ch, "stdout", is_snapshot);
                let _ = backfill_existing_cells_from_cache(app, idx, conv_key, Some(tc_id));
                return (true, Some(conv_key.to_string()), ev_type);
            }
            // Empty/startup partial: backfill empty code if needed, then let protocol path handle stats/cell mapping.
            let cached_code = lookup_cached_tool_code_by_key(app, conv_key, tc_id);
            if let Some(cc) = cached_code.filter(|c| !c.trim().is_empty()) {
                if let Some(ix) = LIVE_TOOL_CELL_MAP.with(|m| m.borrow().get(&(conv_key.to_string(), tc_id.to_string())).copied()) {
                    if let Some(Block::CodeCell { code, .. }) = app.sessions[idx].blocks.get_mut(ix) {
                        if code.trim().is_empty() { *code = cc; }
                    }
                }
            }
        }
    }

    // Cache tool args (code / command / script) persistently so completion events can backfill code.
    if ev_type == "tool_execution_start" {
        let tc_id = inner_ev.get("toolCallId").and_then(Value::as_str).unwrap_or("");
        let tname = inner_ev.get("toolName").and_then(Value::as_str).unwrap_or("tool");
        let args = inner_ev.get("args");
        remember_tool_code(app, tc_id, tname, args);
        remember_session_tool_code(conv_key, tc_id, tname, args);
    }

    let mut updates = crate::protocol::convert_session_event_for_unchecked(&inner_ev, Some(conv_key));
    supplement_tool_result_updates_ex(&inner_ev, &mut updates, conv_key, Some(app));
    // Ensure bash & ipython cells carry cached code from persistent cache even if args were consumed earlier.
    backfill_updates_code(&mut updates, conv_key, app);

    let lookup = SessionLookup::from_app(app);
    if let Some(idx) = target_idx.filter(|i| *i < app.sessions.len()) {
        if ev_type == "agent_start" || ev_type == "turn_start" {
            reset_stream_open_block(conv_key);
        }
        apply_protocol_updates(conv_key, &mut app.sessions[idx], updates, &lookup);
        if matches!(ev_type.as_str(), "tool_execution_start" | "tool_execution_end" | "message_end") {
            let only_tid = inner_ev.get("toolCallId").and_then(Value::as_str)
                .or_else(|| inner_ev.get("message").and_then(|m| m.get("toolCallId")).and_then(Value::as_str));
            let _ = backfill_existing_cells_from_cache(app, idx, conv_key, only_tid);
        }
        match ev_type.as_str() {
            "agent_start" | "turn_start" | "auto_retry_start" | "compaction_start" => {
                app.sessions[idx].status = AgentStatus::Running;
            }
            "auto_retry_end" => {
                if inner_ev.get("success").and_then(Value::as_bool) == Some(false) {
                    app.sessions[idx].status = AgentStatus::Idle;
                } else {
                    app.sessions[idx].status = AgentStatus::Running;
                }
            }
            "agent_end" | "agent_settled" => {
                if inner_ev.get("willRetry").and_then(Value::as_bool) == Some(true) {
                    app.sessions[idx].status = AgentStatus::Running;
                } else {
                    app.sessions[idx].status = AgentStatus::Idle;
                }
            }
            _ => {}
        }
        return (true, Some(conv_key.to_string()), ev_type);
    }

    if !updates.is_empty() && cands.is_empty() {
        let fallback_key = app.active_session_id.as_deref().map(|s| canonical_session_id(app, s)).unwrap_or_else(|| "__default__".to_string());
        let primary_idx = app.active_session_id.as_deref().and_then(|sid| session_index_by_sid(app, sid)).unwrap_or(0);
        if let Some(s) = app.sessions.get_mut(primary_idx) {
            apply_protocol_updates(&fallback_key, s, updates, &lookup);
            if ev_type == "agent_start" || ev_type == "turn_start" {
                s.status = AgentStatus::Running;
            }
            return (true, None, ev_type);
        }
    }
    (false, canonical_sid_opt, ev_type)
}

fn lookup_cached_tool_code_by_key(app: &PrimeAgentApp, conv_key: &str, tc_id: &str) -> Option<String> {
    session_cached_tool_code(conv_key, tc_id)
        .map(|(_, code)| code)
        .or_else(|| lookup_cached_tool_code(app, tc_id).map(|(_, code)| code))
        .or_else(|| global_cached_tool_code_by_id(tc_id))
        .or_else(|| crate::protocol::cached_tool_code_for_tool_id(tc_id))
        .filter(|c| !c.trim().is_empty())
}

fn backfill_updates_code(updates: &mut [ProtocolUpdate], conv_key: &str, app: &PrimeAgentApp) {
    for u in updates.iter_mut() {
        if let ProtocolUpdate::UpsertTool { tool_call_id, name, args, code_block, .. } = u {
            if let Some(a) = args.as_ref() {
                remember_session_tool_code(conv_key, tool_call_id, name, Some(a));
            }
            let cached = lookup_cached_tool_code_by_key(app, conv_key, tool_call_id);
            match code_block {
                Some(MessageBlock::CodeCell { code, .. }) if code.is_empty() => {
                    if let Some(c) = &cached { *code = c.clone(); }
                }
                _ => {}
            }
        }
    }
}


/// Append to the open stream block using the canonical session key consistently.
/// `apply_session_stream_event_inner` strips routing keys and calls `convert_session_event_for`
/// with `conv_key` so ProtocolUpdate's delta flag is keyed by conv_key; mirror that here for the
/// fast path by also syncing ASSISTANT_DELTA_SEEN through a tiny helper event only when needed.
fn apply_delta_updates_only(session_key: &str, blocks: &mut Vec<Block>, updates: &[ProtocolUpdate]) {
    for u in updates {
        match u {
            ProtocolUpdate::AppendText { text } => {
                if !is_internal_harness_note_text(text) {
                    append_stream_block(session_key, blocks, text, false, 0);
                }
            }
            ProtocolUpdate::AppendTextWithIndex { text, content_index } => {
                if !is_internal_harness_note_text(text) {
                    append_stream_block(session_key, blocks, text, false, *content_index);
                }
            }
            ProtocolUpdate::AppendThinking { text, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, blocks, text, true, 0);
                }
            }
            ProtocolUpdate::AppendThinkingWithIndex { text, content_index, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, blocks, text, true, *content_index);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
fn supplement_tool_result_updates(inner_ev: &Value, updates: &mut Vec<ProtocolUpdate>) {
    supplement_tool_result_updates_ex(inner_ev, updates, "__default__", None);
}

fn supplement_tool_result_updates_ex(inner_ev: &Value, updates: &mut Vec<ProtocolUpdate>, conv_key: &str, app: Option<&PrimeAgentApp>) {
    let ev_type = inner_ev.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type != "message_end" { return; }
    let msg = inner_ev.get("message").unwrap_or(&Value::Null);
    if msg.get("role").and_then(Value::as_str) != Some("toolResult") { return; }
    let tc_id = msg.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
    if tc_id.is_empty() { return; }
    let already = updates.iter().any(|u| matches!(u, ProtocolUpdate::UpsertTool { tool_call_id, .. } if tool_call_id == &tc_id));
    if already { return; }
    let tname = msg.get("toolName").and_then(Value::as_str).unwrap_or("ipython");
    let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let details = msg.get("details").unwrap_or(&Value::Null);
    let is_ipy = matches!(tname, "ipython" | "python" | "repl") || details.get("status").is_some() || details.get("stdout").is_some();
    let status = if is_error || details.get("status").and_then(Value::as_str) == Some("error") {
        "error".to_string()
    } else {
        details.get("status").and_then(Value::as_str).unwrap_or("ok").to_string()
    };
    let duration_ms = details.get("durationMs").and_then(Value::as_u64)
        .or_else(|| msg.get("durationMs").and_then(Value::as_u64));
    let stdout = details.get("stdout").and_then(Value::as_str).map(|s| s.to_string()).filter(|s| !s.is_empty());
    let stderr = details.get("stderr").and_then(Value::as_str).map(|s| s.to_string()).filter(|s| !s.is_empty());
    // `message.content` is the combined tool text (stdout + stderr + result). Never fall back to it
    // for `result` when `details.result` / `resultRepr` is absent: doing so duplicates `stdout`.
    let result_text = details.get("result").and_then(Value::as_str)
        .or_else(|| details.get("resultRepr").and_then(Value::as_str)).map(|s| s.to_string())
        .or_else(|| {
            if !is_ipy {
                msg.get("content").and_then(|c| {
                    if let Some(s) = c.as_str() { return Some(s.to_string()); }
                    if let Some(arr) = c.as_array() {
                        let parts: Vec<&str> = arr.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect();
                        if !parts.is_empty() { return Some(parts.join("\n")); }
                    }
                    None
                })
            } else { None }
        });
    let stdout_for_dedup = stdout.clone().unwrap_or_default();
    let result_text = crate::protocol::dedup_code_cell_result(result_text, &stdout_for_dedup);
    if is_ipy {
        let cached_code = session_cached_tool_code(conv_key, &tc_id)
            .map(|(_, code)| code)
            .or_else(|| lookup_cached_tool_code_opt(app, &tc_id).map(|(_, code)| code))
            .unwrap_or_default();
        let cell = MessageBlock::CodeCell {
            code: cached_code,
            language: "python".into(),
            status: status.clone(),
            duration_ms,
            result: result_text,
            stdout,
            stderr,
            persistent_vars: extract_persistent_vars_from_value(details),
            images: Vec::new(),
        };
        updates.push(ProtocolUpdate::UpsertTool {
            tool_call_id: tc_id,
            name: tname.to_string(),
            summary: format!("Python cell ({})", status),
            args: None,
            output: None,
            is_error,
            status,
            code_block: Some(cell),
            images: Vec::new(),
        });
    }
}

fn borrow_inner_session_event<'a>(data: &'a Value) -> &'a Value {
    let mut cur: &Value = data;
    for _ in 0..4 {
        let cur_type = cur.get("type").and_then(Value::as_str);
        let next: Option<&Value> = match cur_type {
            Some("session_event") | Some("observed_session_event") => cur.get("event"),
            _ => {
                if cur.get("event").and_then(|e| e.get("type")).is_some() && cur_type == Some("session.event") {
                    cur.get("event")
                } else if cur_type.is_none() {
                    cur.get("event").filter(|e| e.get("type").is_some())
                } else {
                    None
                }
            }
        };
        match next {
            Some(n) => cur = n,
            None => break,
        }
    }
    cur
}

fn unwrap_inner_session_event(data: &Value) -> Value {
    borrow_inner_session_event(data).clone()
}

/// Apply a raw session.event payload through the exact production streaming pipeline.
pub fn apply_session_stream_event(app: &mut PrimeAgentApp, data: &Value, session_id: Option<&str>) -> bool {
    apply_session_stream_event_inner(app, data, session_id).0
}

/// Register a persistent sessionId -> activeSessionId alias for stream routing tests.
pub fn register_session_alias(app: &mut PrimeAgentApp, session_id: &str, active_session_id: &str) {
    let sid = session_id.trim();
    let asid = active_session_id.trim();
    if sid.is_empty() || asid.is_empty() {
        return;
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(mut m) = ctrl.session_alias_ids.lock() {
            m.insert(sid.to_string(), asid.to_string());
        }
    }
    if let Some(&idx) = app.session_id_to_index.get(asid) {
        if idx < app.sessions.len() && !known_active_session_ids(app).contains(sid) {
            app.session_id_to_index.insert(sid.to_string(), idx);
        }
    }
}



#[cfg(all(test, feature = "test-support"))]
mod stream_dedup_tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
    use crate::state::PrimeAgentApp;

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn make_app_with_two_sessions(cx: &mut TestAppContext) -> (gpui_kit::Entity<PrimeAgentApp>, std::sync::Arc<BridgeController>) {
        setup(cx);
        let (entity, vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl = std::sync::Arc::new(BridgeController::new());
        let ctrl_c = ctrl.clone();
        entity.update(vcx, |app, _cx| {
            let mut a = AgentSessionData::new_pending("sessA", "C:/tmp");
            a.role = AgentRole::Root;
            a.status = AgentStatus::Idle;
            let mut b = AgentSessionData::new_pending("sessB", "C:/tmp");
            b.role = AgentRole::Root;
            b.status = AgentStatus::Idle;
            app.sessions = vec![a, b];
            app.session_id_to_index.insert("act-A".into(), 0);
            app.session_id_to_index.insert("act-B".into(), 1);
            app.active_session_id = Some("act-A".into());
            app.bridge = Some(ctrl_c);
        });
        (entity, ctrl)
    }

    fn ev(sid: &str, kind: &str, ci: usize, delta: &str) -> Value {
        json!({
            "activeSessionId": sid,
            "type": "message_update",
            "message": { "role": "assistant", "content": [] },
            "assistantMessageEvent": { "type": kind, "contentIndex": ci, "delta": delta }
        })
    }

    fn start_msg(sid: &str) -> Value {
        json!({ "activeSessionId": sid, "type": "message_start", "message": { "role": "assistant", "content": [] } })
    }

    fn end_msg(sid: &str, text: &str) -> Value {
        json!({
            "activeSessionId": sid,
            "type": "message_end",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] }
        })
    }

    fn th(blocks: &[Block]) -> Vec<String> {
        blocks.iter().filter_map(|b| match b { Block::Thinking { text } => Some(text.clone()), _ => None }).collect()
    }
    fn tx(blocks: &[Block]) -> Vec<String> {
        blocks.iter().filter_map(|b| match b { Block::AssistantText { text } => Some(text.clone()), _ => None }).collect()
    }

    #[gpui_kit::test]
    fn context_usage_syncs_sidebar_popover_guards_focus_switch_out_of_order_and_compaction(
        cx: &mut TestAppContext,
    ) {
        reset_stats_generations_for_test();
        crate::ui_orchestrator::clear_context_stats_cache_for_test();
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, cx| {
            app.focus_agent_idx = 0;
            app.active_session_id = Some("act-A".into());
            app.sessions[0].set_context_percent(Some(27.0));
            app.sessions[1].set_context_percent(Some(27.0));

            // 1. Popover/stats payload for focused act-A updates BOTH sidebar slot AND popover data.
            let g1 = next_stats_request_gen("act-A");
            assert!(apply_session_stats_payload(
                app,
                "act-A",
                &json!({
                    "activeSessionId": "act-A",
                    "contextTokens": 72400,
                    "contextWindow": 512000,
                    "contextPercent": 14.14,
                    "contextUsage": { "tokens": 72400, "contextWindow": 512000, "percent": 14.14 }
                }),
                Some(g1),
            ));
            assert_eq!(app.sessions[0].ctx_percent, Some(14));
            assert_eq!(app.sessions[0].ctx_window, Some(512_000));
            assert_eq!(app.context_window, Some(512_000));
            let card_pct = app.context_card_data.context_percent.expect("context_card_data synced");
            assert!((card_pct - 14.14).abs() < 0.05);

            // 2. Switching focus to act-B while an in-flight request for act-A returns must NOT poison act-B.
            let g2 = next_stats_request_gen("act-A");
            app.focus_agent_idx = 1;
            app.active_session_id = Some("act-B".into());
            app.sessions[1].set_context_percent(None);
            assert!(apply_session_stats_payload(
                app,
                "act-A",
                &json!({
                    "activeSessionId": "act-A",
                    "contextUsage": { "tokens": 138311, "contextWindow": 512000, "percent": 27.01 }
                }),
                Some(g2),
            ));
            assert_eq!(app.sessions[0].ctx_percent, Some(27));
            assert_eq!(app.sessions[1].ctx_percent, None, "act-B must not be poisoned by act-A stats reply");

            // 3. Monotonic generation guard drops stale out-of-order reply.
            let old_gen = next_stats_request_gen("act-A");
            let new_gen = next_stats_request_gen("act-A");
            assert!(apply_session_stats_payload(
                app,
                "act-A",
                &json!({ "contextUsage": { "tokens": 230400, "contextWindow": 512000, "percent": 45.0 } }),
                Some(new_gen),
            ));
            assert_eq!(app.sessions[0].ctx_percent, Some(45));
            assert!(!apply_session_stats_payload(
                app,
                "act-A",
                &json!({ "contextUsage": { "tokens": 138311, "contextWindow": 512000, "percent": 27.0 } }),
                Some(old_gen),
            ));
            assert_eq!(app.sessions[0].ctx_percent, Some(45), "older stats reply must be ignored");

            // 4. sessions.list updates unfocused idle act-B from contextUsage, and clears to None post-compaction.
            app.focus_agent_idx = 0;
            app.active_session_id = Some("act-A".into());
            app.sessions[1].set_context_percent(Some(27.0));
            apply_sessions_list_result(
                app,
                &json!({
                    "sessions": [
                        {
                            "activeSessionId": "act-A",
                            "sessionId": "sess-A",
                            "sessionName": "sessA",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": 230400, "contextWindow": 512000, "percent": 45.0 }
                        },
                        {
                            "activeSessionId": "act-B",
                            "sessionId": "sess-B",
                            "sessionName": "sessB",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": 72400, "contextWindow": 512000, "percent": 14.14 }
                        }
                    ]
                }),
                cx,
            );
            assert_eq!(app.sessions[1].ctx_percent, Some(14));
            assert_eq!(app.sessions[1].ctx_window, Some(512_000));

            // Post-compaction null contextUsage must clear stale 14% instead of carrying prev.ctx_percent forward.
            apply_sessions_list_result(
                app,
                &json!({
                    "sessions": [
                        {
                            "activeSessionId": "act-A",
                            "sessionId": "sess-A",
                            "sessionName": "sessA",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": 230400, "contextWindow": 512000, "percent": 45.0 }
                        },
                        {
                            "activeSessionId": "act-B",
                            "sessionId": "sess-B",
                            "sessionName": "sessB",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": null, "contextWindow": 512000, "percent": null }
                        }
                    ]
                }),
                cx,
            );
            assert_eq!(app.sessions[1].ctx_percent, None);
            assert_eq!(app.sessions[1].ctx_label, "--%");

            // 5. Alias-keyed request generation (persistent sess-A -> canonical act-A) never drops newer replies.
            let g_alias = next_stats_request_gen("sess-A");
            assert!(apply_session_stats_payload(
                app,
                "sess-A",
                &json!({
                    "activeSessionId": "act-A",
                    "contextTokens": 102400,
                    "contextWindow": 512000,
                    "contextPercent": 20.0,
                    "cost": 1.25,
                    "contextUsage": { "tokens": 102400, "contextWindow": 512000, "percent": 20.0 }
                }),
                Some(g_alias),
            ));
            assert_eq!(app.sessions[0].ctx_percent, Some(20));
            assert!((app.context_card_data.context_percent.unwrap_or(-1.0) - 20.0).abs() < 0.05);
            assert_eq!(app.context_card_data.total_cost_usd, Some(1.25));

            // 6. Focused post-compaction null via sessions.list clears popover cache occupancy while keeping cost.
            apply_sessions_list_result(
                app,
                &json!({
                    "sessions": [
                        {
                            "activeSessionId": "act-A",
                            "sessionId": "sess-A",
                            "sessionName": "sessA",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": null, "contextWindow": 512000, "percent": null }
                        },
                        {
                            "activeSessionId": "act-B",
                            "sessionId": "sess-B",
                            "sessionName": "sessB",
                            "cwd": "C:/tmp",
                            "contextUsage": { "tokens": 40000, "contextWindow": 200000, "percent": 20.0 }
                        }
                    ]
                }),
                cx,
            );
            assert_eq!(app.sessions[0].ctx_percent, None);
            assert_eq!(app.context_card_data.context_percent, None, "popover must clear stale occupancy on compaction");
            assert_eq!(app.context_card_data.total_cost_usd, Some(1.25), "cumulative billing cost must survive compaction");

            // 7. Switching focus immediately refreshes context_window and context_card_data without leaking act-A.
            app.focus_agent(1, cx);
            assert_eq!(app.context_window, Some(200_000));
            assert!((app.context_card_data.context_percent.unwrap_or(-1.0) - 20.0).abs() < 0.05);
            assert_eq!(app.context_card_data.total_cost_usd, None, "act-A billing cost must not leak into act-B");
        });
    }

    #[gpui_kit::test]
    fn session_rename_live_event_state_apply_and_error_toast(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _cx| {
            // 1. apply_daemon_state_to_app updates targeted session name.
            apply_daemon_state_to_app(
                app,
                &json!({ "activeSessionId": "act-B", "sessionName": "Renamed From State" }),
            );
            assert_eq!(app.sessions[1].name, "Renamed From State");
            assert_eq!(app.sessions[0].name, "sessA");

            // 2. session_info_changed updates sidebar session name live.
            assert!(apply_session_info_changed(
                app,
                Some(1),
                Some("act-B"),
                &json!({ "type": "session_info_changed", "name": "Live Event Name" }),
            ));
            assert_eq!(app.sessions[1].name, "Live Event Name");

            // 3. Failed session.rename RPC surfaces toast instead of silently swallowing errors.
            let toasts_before = app.gui_toasts.len();
            handle_session_rename_rpc_response(app, false, &json!({}), Some("Session not found"));
            assert!(app.gui_toasts.len() > toasts_before);
            assert!(app
                .gui_toasts
                .last()
                .map(|t| t.message.contains("Session not found"))
                .unwrap_or(false));
        });
    }

    #[gpui_kit::test]
    fn multi_session_interleaved_deltas_no_cross_suppression(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "The"), None);
            apply_session_stream_event(app, &start_msg("act-B"), None);
            apply_session_stream_event(app, &ev("act-B", "thinking_delta", 0, "user asks"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "The user"), None);
            apply_session_stream_event(app, &ev("act-B", "thinking_delta", 0, " after"), None);
            apply_session_stream_event(app, &ev("act-A", "text_delta", 1, "Answer A"), None);
            // B has no text_delta: fallback must fire even though A already set delta flag true
            apply_session_stream_event(app, &end_msg("act-B", "B fallback answer"), None);
            // A already streamed text_delta: message_end reconciles the streamed AssistantText
            // in place with the authoritative text without appending a duplicate block.
            apply_session_stream_event(app, &end_msg("act-A", "Answer A duplicate fallback"), None);

            assert_eq!(th(&app.sessions[0].blocks), vec!["TheThe user".to_string()]);
            assert_eq!(th(&app.sessions[1].blocks), vec!["user asks after".to_string()]);
            assert_eq!(tx(&app.sessions[0].blocks), vec!["Answer A duplicate fallback".to_string()]);
            assert_eq!(tx(&app.sessions[1].blocks), vec!["B fallback answer".to_string()]);
        });
    }

    #[gpui_kit::test]
    fn new_message_start_separates_thinking_from_previous_block(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "Could be referring"), None);
            apply_session_stream_event(app, &end_msg("act-A", ""), None);
            // Next assistant message in same turn or next turn without intervening block
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "What is this?"), None);
            let blocks = th(&app.sessions[0].blocks);
            assert_eq!(blocks, vec!["Could be referring".to_string(), "What is this?".to_string()]);
        });
    }

    #[gpui_kit::test]
    fn history_reload_during_stream_never_glues_new_delta_to_history_block(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "Let's answer briefly"), None);
            // Simulate session.history response replacing blocks with older prefix
            app.sessions[0].blocks = vec![Block::Thinking { text: "Let's answer".into() }];
            // tracker expected_len is 23, history block len is 13 -> must NOT append to history block
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, " and clearly"), None);
            let blocks = th(&app.sessions[0].blocks);
            assert_eq!(blocks.len(), 2, "expected new block after history overwrite, got {:?}", blocks);
            assert_eq!(blocks[1], " and clearly");
        });
    }

    #[gpui_kit::test]
    fn content_index_interleaving_never_cross_concatenates_parts(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "CI0-"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 2, "CI2-"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "a"), None);
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 2, "b"), None);
            let blocks = th(&app.sessions[0].blocks);
            assert!(blocks.iter().all(|t| !t.contains("CI0-CI2-")), "cross-index mix: {:?}", blocks);
            assert!(blocks.contains(&"CI0-".to_string()), "CI0 preserved: {:?}", blocks);
            assert!(blocks.contains(&"CI2-".to_string()), "CI2 preserved: {:?}", blocks);
        });
    }

    #[gpui_kit::test]
    fn persistent_session_id_maps_to_active_slot_via_alias(cx: &mut TestAppContext) {
        let (entity, ctrl) = make_app_with_two_sessions(cx);
        if let Ok(mut m) = ctrl.session_alias_ids.lock() {
            m.insert("pers-A".into(), "act-A".into());
        }
        entity.update(cx, |app, _| {
            apply_session_stream_event(app, &ev("pers-A", "thinking_delta", 0, "mapped"), Some("pers-A"));
            assert_eq!(th(&app.sessions[0].blocks), vec!["mapped".to_string()]);
            assert!(app.sessions[1].blocks.is_empty());
        });
    }
    #[gpui_kit::test]
    fn active_session_id_event_routes_to_child_slot_by_alias_and_envelope(cx: &mut TestAppContext) {
        let (entity, ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            app.sessions[1].role = AgentRole::Child;
            ctrl.register_session_index(1, "0c185-child-active");
            ctrl.register_persistent_session_id(1, "11111111-2222-3333-4444-555555555555");
            app.session_id_to_index.insert("0c185-child-active".into(), 1);
            app.session_id_to_index.insert("11111111-2222-3333-4444-555555555555".into(), 1);
            if let Ok(mut aliases) = ctrl.session_alias_ids.lock() {
                aliases.insert("11111111-2222-3333-4444-555555555555".into(), "0c185-child-active".into());
            }
            // Event only carries sessionId (persistent UUID) in inner event and outer transport session_id,
            // while nested event envelope is `{ type: "session_event", event: { ... } }`.
            let data = json!({
                "type": "session_event",
                "sessionId": "11111111-2222-3333-4444-555555555555",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant", "content": [] },
                    "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "child-reply" }
                }
            });
            assert!(apply_session_stream_event(app, &data, Some("11111111-2222-3333-4444-555555555555")));
            assert_eq!(tx(&app.sessions[1].blocks), vec!["child-reply".to_string()]);
            assert!(app.sessions[0].blocks.is_empty(), "child event must never land on root slot");

            // Now activeSessionId arrives on outer envelope only, same child slot.
            let data2 = json!({
                "activeSessionId": "0c185-child-active",
                "type": "agent_end"
            });
            assert!(apply_session_stream_event(app, &data2, Some("0c185-child-active")));
            assert_eq!(app.sessions[1].status, AgentStatus::Idle);
            assert_eq!(app.sessions[0].status, AgentStatus::Idle);
        });
    }

    #[gpui_kit::test]
    fn upsert_tool_multiple_updates_same_id_produce_single_cell_across_sid_aliases(cx: &mut TestAppContext) {
        let (entity, ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            ctrl.register_session_index(1, "0c185-child-active");
            ctrl.register_persistent_session_id(1, "uuid-child-b");
            app.session_id_to_index.insert("0c185-child-active".into(), 1);
            app.session_id_to_index.insert("uuid-child-b".into(), 1);
            app.sessions[1].role = AgentRole::Child;
            if let Ok(mut aliases) = ctrl.session_alias_ids.lock() {
                aliases.insert("uuid-child-b".into(), "0c185-child-active".into());
            }

            // Start with persistent sessionId in envelope.
            let start = json!({
                "sessionId": "uuid-child-b",
                "type": "tool_execution_start",
                "toolCallId": "tc-b-1",
                "toolName": "ipython",
                "args": { "code": "await agent_message.send('ready', receiver_role='parent')" }
            });
            assert!(apply_session_stream_event(app, &start, Some("uuid-child-b")));

            // Duplicate start / update with activeSessionId in outer transport session_id.
            let update = json!({
                "type": "tool_execution_update",
                "toolCallId": "tc-b-1",
                "toolName": "ipython",
                "args": { "code": "await agent_message.send('ready', receiver_role='parent')" },
                "partialResult": { "content": [{ "type": "text", "text": "running..." }] }
            });
            assert!(apply_session_stream_event(app, &update, Some("0c185-child-active")));

            // End result: details has RichValue dict result (serialized via content text) or missing details.result,
            // tool_call_id is identical -> must update the FIRST card, never append a second card.
            let end = json!({
                "activeSessionId": "0c185-child-active",
                "type": "tool_execution_end",
                "toolCallId": "tc-b-1",
                "toolName": "ipython",
                "isError": false,
                "result": {
                    "content": [{ "type": "text", "text": "{'sent': True, 'delivered': 1}" }],
                    "details": { "status": "ok", "durationMs": 42 }
                }
            });
            assert!(apply_session_stream_event(app, &end, Some("0c185-child-active")));

            let cells: Vec<_> = app.sessions[1].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { status, result, .. } => Some((status.clone(), result.clone())),
                _ => None,
            }).collect();
            assert_eq!(cells.len(), 1, "expected 1 CodeCell, got {} (blocks: {:?})", cells.len(), app.sessions[1].blocks);
            assert_ne!(cells[0].0, "running", "cell must be finished after tool_execution_end");
            assert_eq!(app.sessions[0].blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).count(), 0);
        });
    }

    #[gpui_kit::test]
    fn non_code_tool_upsert_end_updates_running_card_and_tool_result_message_end_closes_cell(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            // Generic tool start + end both carry code_block: None -> update same card rather than duplicate or drop.
            let t_start = json!({
                "activeSessionId": "act-A",
                "type": "tool_execution_start",
                "toolCallId": "tc-bash",
                "toolName": "bash",
                "args": { "command": "ls" }
            });
            apply_session_stream_event(app, &t_start, Some("act-A"));
            let t_end = json!({
                "activeSessionId": "act-A",
                "type": "tool_execution_end",
                "toolCallId": "tc-bash",
                "toolName": "bash",
                "isError": false,
                "result": { "content": [{ "type": "text", "text": "file-a.txt" }] }
            });
            apply_session_stream_event(app, &t_end, Some("act-A"));
            let bash_cards: Vec<_> = app.sessions[0].blocks.iter().filter_map(|b| match b {
                Block::AssistantText { text } if text.contains("bash") || text.contains("file-a.txt") => Some(text.clone()),
                _ => None,
            }).collect();
            assert_eq!(bash_cards.len(), 1, "generic tool start+end should update one card, got {:?}", bash_cards);
            assert!(bash_cards[0].contains("file-a.txt"), "end output must be applied: {:?}", bash_cards[0]);

            // Python cell where only `message_end` toolResult arrives (no tool_execution_end).
            let p_start = json!({
                "activeSessionId": "act-B",
                "type": "tool_execution_start",
                "toolCallId": "tc-py-only-msg",
                "toolName": "ipython",
                "args": { "code": "x = 1" }
            });
            apply_session_stream_event(app, &p_start, Some("act-B"));
            let msg_end = json!({
                "activeSessionId": "act-B",
                "type": "message_end",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "tc-py-only-msg",
                    "toolName": "ipython",
                    "content": [{ "type": "text", "text": "RichValue({'x': 1})" }],
                    "isError": false
                }
            });
            apply_session_stream_event(app, &msg_end, Some("act-B"));
            let py_cells: Vec<_> = app.sessions[1].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { status, .. } => Some(status.clone()),
                _ => None,
            }).collect();
            assert_eq!(py_cells.len(), 1);
            assert_ne!(py_cells[0], "running", "message_end toolResult must close open cell");
            assert_eq!(app.sessions[1].status, AgentStatus::Idle);
        });
    }
    #[gpui_kit::test]
    fn history_arriving_before_session_list_applies_pending_blocks_and_clears_loading(cx: &mut TestAppContext) {
        let (entity, ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, cx| {
            // Set slot 1 loading (simulate child click while blocks empty)
            app.sessions[1].blocks.clear();
            app.sessions[1].status = AgentStatus::Inactive;
            app.begin_session_loading(1, "child-b".into(), Some("0c185-child-active".into()), None);

            // First: history response arrives for a session id NOT yet in app.sessions (e.g. newly spawned child slot).
            // Simulate unknown sid via pump history tag path directly using helper function by temporarily adding unknown slot?
            // Use public behavior: deliver history with persistent id alias matching slot 1 BEFORE app.sessions has child?
            // Instead test pending cache directly with slot unknown:
            let payload = json!({
                "activeSessionId": "0c185-late-child",
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "task for late child" }], "timestamp": 1735000000000u64 },
                    { "role": "assistant", "content": [{ "type": "text", "text": "late child reply" }], "timestamp": 1735000001000u64 }
                ]
            });
            PENDING_HISTORY_BY_SID.with(|m| {
                m.borrow_mut().insert("0c185-late-child".into(), ("0c185-late-child".into(), "0c185-late-child".into(), payload.clone(), Instant::now()));
            });
            drain_pending_histories_for_app(app);
            // Not in sessions yet -> still cached
            assert_eq!(PENDING_HISTORY_BY_SID.with(|m| m.borrow().len()), 1);

            // Now sessions.list brings the new slot in.
            let list_res = json!({
                "activeSessionId": "act-A",
                "sessions": [
                    { "activeSessionId": "act-A", "sessionId": "pers-A", "sessionName": "root", "messageCount": 2 },
                    { "activeSessionId": "0c185-late-child", "sessionId": "pers-late-child", "sessionName": "child-b", "parentActiveSessionId": "act-A", "messageCount": 2 }
                ]
            });
            // make_app_with_two_sessions had no bridge connection; set dummy connected state so session.list path works if needed,
            // apply_sessions_list_result itself works offline:
            apply_sessions_list_result(app, &list_res, cx);
            assert!(app.sessions.len() >= 2);
            let idx = session_index_by_sid(app, "0c185-late-child").or_else(|| session_index_by_sid(app, "pers-late-child")).expect("child slot exists");
            let joined: Vec<String> = app.sessions[idx].blocks.iter().filter_map(|b| match b {
                Block::UserText { text, .. } | Block::AssistantText { text } => Some(text.clone()),
                _ => None,
            }).collect();
            let joined = joined.join("|");
            assert!(joined.contains("task for late child") && joined.contains("late child reply"), "pending history must be applied to late slot: {:?}", joined);
            assert_eq!(app.sessions[idx].status, AgentStatus::Idle);
            assert!(!app.history_loaded_sids.is_empty());
            assert_eq!(PENDING_HISTORY_BY_SID.with(|m| m.borrow().len()), 0, "pending history cache must be cleared once applied");
        });
        let _ = ctrl;
    }

    #[gpui_kit::test]
    fn empty_code_tool_update_never_mispairs_to_other_running_cell(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            let s1 = json!({ "activeSessionId": "act-A", "type": "tool_execution_start", "toolCallId": "tc-first", "toolName": "ipython", "args": { "code": "first()" } });
            apply_session_stream_event(app, &s1, Some("act-A"));
            let s2 = json!({ "activeSessionId": "act-A", "type": "tool_execution_start", "toolCallId": "tc-second", "toolName": "ipython", "args": { "code": "second()" } });
            apply_session_stream_event(app, &s2, Some("act-A"));
            // Partial update with empty code for tc-second -> must match tc-second by tool_call_id, never tc-first.
            let upd = json!({ "activeSessionId": "act-A", "type": "tool_execution_update", "toolCallId": "tc-second", "toolName": "ipython", "args": { "code": "" } });
            apply_session_stream_event(app, &upd, Some("act-A"));
            // End tc-first while another unmapped running cell exists: mapped lookup must win.
            let end1 = json!({ "activeSessionId": "act-A", "type": "tool_execution_end", "toolCallId": "tc-first", "toolName": "ipython", "isError": false, "result": { "content": [{ "type": "text", "text": "done1" }] } });
            apply_session_stream_event(app, &end1, Some("act-A"));
            let cells: Vec<_> = app.sessions[0].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { code, status, .. } => Some((code.as_str(), status.as_str())),
                _ => None,
            }).collect();
            assert_eq!(cells.len(), 2, "must not duplicate cells: {:?}", cells);
            assert_eq!(cells[0], ("first()", "ok"));
            assert_eq!(cells[1].0, "second()");
        });
    }

    #[gpui_kit::test]
    fn reconcile_heals_garbled_stream_and_generation_cursor_dedups_non_delta_events(cx: &mut TestAppContext) {
        let (entity, _ctrl) = make_app_with_two_sessions(cx);
        entity.update(cx, |app, _| {
            crate::protocol::clear_session_protocol_state("act-A");
            reset_stream_open_block("act-A");

            // Turn 1 with a tool call that must remain untouched by Turn 2 reconciliation.
            apply_session_stream_event(app, &start_msg("act-A"), None);
            apply_session_stream_event(app, &ev("act-A", "text_delta", 0, "Turn 1 text"), None);
            apply_session_stream_event(app, &end_msg("act-A", "Turn 1 text"), None);
            apply_session_stream_event(
                app,
                &json!({
                    "activeSessionId": "act-A",
                    "meta": { "cursor": { "generation": "gen-1", "sequence": 1 } },
                    "type": "tool_execution_start",
                    "toolCallId": "tc-gen-1",
                    "toolName": "ipython",
                    "args": { "code": "x = 1" }
                }),
                None,
            );
            // Duplicate (gen-1, seq=1) tool_execution_start must be dropped by outer meta.cursor dedup.
            assert!(!apply_session_stream_event(
                app,
                &json!({
                    "activeSessionId": "act-A",
                    "meta": { "cursor": { "generation": "gen-1", "sequence": 1 } },
                    "type": "tool_execution_start",
                    "toolCallId": "tc-gen-1",
                    "toolName": "ipython",
                    "args": { "code": "x = 1" }
                }),
                None,
            ));

            // Turn 2 under a NEW generation starting back at sequence 1: must NOT be dropped!
            assert!(apply_session_stream_event(
                app,
                &json!({
                    "activeSessionId": "act-A",
                    "meta": { "cursor": { "generation": "gen-2", "sequence": 1 } },
                    "type": "message_start",
                    "message": { "role": "assistant", "content": [] }
                }),
                None,
            ));
            apply_session_stream_event(app, &ev("act-A", "thinking_delta", 0, "garb led th"), None);
            apply_session_stream_event(app, &ev("act-A", "text_delta", 1, "Hel Hel wor"), None);
            let clean_end = json!({
                "activeSessionId": "act-A",
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "timestamp": 1700000099u64,
                    "stopReason": "stop",
                    "content": [
                        { "type": "thinking", "thinking": "Clean thinking" },
                        { "type": "text", "text": "Hello world" }
                    ]
                }
            });
            apply_session_stream_event(app, &clean_end, None);
            // Replaying the same message_end must NOT duplicate AssistantText.
            apply_session_stream_event(app, &clean_end, None);

            assert_eq!(th(&app.sessions[0].blocks), vec!["Clean thinking".to_string()]);
            assert_eq!(
                tx(&app.sessions[0].blocks),
                vec!["Turn 1 text".to_string(), "Hello world".to_string()]
            );
            let cells = app.sessions[0]
                .blocks
                .iter()
                .filter(|b| matches!(b, Block::CodeCell { .. }))
                .count();
            assert_eq!(cells, 1);

            crate::protocol::clear_session_protocol_state("act-A");
            reset_stream_open_block("act-A");
        });
    }
}

/// Apply protocol updates to a standalone block list using the same streaming block
/// boundary tracker used by live sessions. Useful for deterministic stream replay tests.
pub fn apply_stream_updates_to_blocks(
    session_key: &str,
    blocks: &mut Vec<Block>,
    updates: Vec<ProtocolUpdate>,
) {
    for u in updates {
        match u {
            ProtocolUpdate::AssistantMessageStart => {
                reset_stream_open_block(session_key);
                set_stream_turn_start_idx(session_key, blocks.len());
            }
            ProtocolUpdate::ReconcileAssistantMessage { texts, thinkings } => {
                reconcile_assistant_message_blocks(session_key, blocks, &texts, &thinkings);
            }
            ProtocolUpdate::AssistantMessageEnd => {
                reset_stream_open_block(session_key);
            }
            ProtocolUpdate::AppendText { text } => {
                if !is_internal_harness_note_text(&text) {
                    append_stream_block(session_key, blocks, &text, false, 0);
                }
            }
            ProtocolUpdate::AppendTextWithIndex { text, content_index } => {
                if !is_internal_harness_note_text(&text) {
                    append_stream_block(session_key, blocks, &text, false, content_index);
                }
            }
            ProtocolUpdate::AppendThinking { text, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, blocks, &text, true, 0);
                }
            }
            ProtocolUpdate::AppendThinkingWithIndex { text, content_index, .. } => {
                if !text.trim().is_empty() {
                    append_stream_block(session_key, blocks, &text, true, content_index);
                }
            }
            _ => {}
        }
    }
}

/// Reset streaming block tracking for a session key (e.g. on session switch or reset).
pub fn reset_stream_tracking_for_test(session_key: &str) {
    reset_stream_open_block(session_key);
}

/// Entry point called from `PrimeAgentApp::new` (skipped in test-support unit tests unless opted in).
pub fn start_for_app(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    let allow_in_test = std::env::var("PA_GUI_ENABLE_BRIDGE_IN_TEST").as_deref() == Ok("1");
    if cfg!(test) && !allow_in_test {
        app.bridge_state_label = "pending connection".into();
        app.bridge_connected = false;
        return;
    }

    let ctrl = Arc::new(BridgeController::new());
    app.bridge = Some(ctrl.clone());
    app.bridge_state_label = "pending connection".into();
    app.bridge_connected = false;
    app.bridge_status_color = 0x94a3b8;
    ctrl.start_worker();

    let weak = cx.entity().downgrade();
    cx.spawn(async move |_weak_ent, async_cx: &mut gpui_kit::AsyncApp| {
        loop {
            let bg = async_cx.background_executor().clone();
            bg.timer(Duration::from_millis(30)).await;
            let alive_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                weak.update(async_cx, |app, cx| {
                    crate::bridge_state::sync_app_connection(app, cx);
                    let _ = crate::bridge_state::pump_bridge_events(app, cx);
                })
            }));
            // Self-healing: if App is temporarily borrowed (e.g. re-entrant Windows message pump),
            // skip this tick instead of panicking across GPUI's extern "system" callback.
            let alive = match alive_res {
                Ok(v) => v,
                Err(_) => {
                    crate::diagnostics::append_event_log("pump-reentrant-skip", "Skipped bridge tick while App was borrowed");
                    Ok(())
                }
            };
            if alive.is_err() {
                ctrl.stop.store(true, Ordering::Release);
                break;
            }
        }
    })
    .detach();
}


#[cfg(test)]
mod group_a_tests {
    use super::*;

    #[test]
    fn diff_and_duration_and_inspect_truth() {
        assert_eq!(split_diff_line("+  foo"), ('+', "  foo".to_string()));
        assert_eq!(split_diff_line("-bar"), ('-', "bar".to_string()));
        assert_eq!(split_diff_line("    baz"), (' ', "   baz".to_string()));
        assert_eq!(split_diff_line("plain"), (' ', "plain".to_string()));
        assert_eq!(format_duration_ms(None), "--");
        assert_eq!(format_duration_ms(Some(1234)), "1.23s");

        let v = json!({
            "variables": [
                {"name": "a", "type": "int", "reprPreview": "1", "added": true},
                {"name": "b", "type": "list", "reprPreview": "[1]", "modified": true},
                {"name": "c", "type": "dict", "reprPreview": "{}"}
            ]
        });
        let mapped = map_inspect_vars(&v).unwrap();
        assert_eq!(mapped[0].dirty_kind.as_deref(), None);
        assert_eq!(mapped[1].dirty_kind.as_deref(), None);
        assert_eq!(mapped[2].dirty_kind, None);
        assert!(mapped[0].children.is_empty());

        let detail = json!({"name": "b", "value": [1, "two"]});
        let ch = extract_detail_children(&detail);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1].preview, "\"two\"");

        let mut vars = mapped.clone();
        assert!(insert_children_at_path(&mut vars, "b", ch));
        assert_eq!(vars[1].children.len(), 2);
    }

    #[test]
    fn session_lookup_returns_sentinel_for_unknown() {
        let lookup = SessionLookup {
            entries: vec![SessionLookupEntry { active_sid: "act-1".into(), session_id: "sid-1".into(), name: "root".into(), model: "m1".into() }],
            extra_sids: vec![("sid-2".into(), "act-2".into())],
            extra_models: HashMap::new(),
        };
        assert_eq!(lookup.find_index(&["act-1"], "root"), 0);
        assert_eq!(lookup.find_index(&["", ""], "unknown-peer"), usize::MAX);
        assert_eq!(lookup.find_index(&["nonexistent"], "unknown-peer"), usize::MAX);
        assert_eq!(lookup.model_for(usize::MAX, "unknown"), String::new());
    }

    #[test]
    fn inspect_map_and_history_pairing_and_harness_filter() {
        let vars_v = json!({
            "variables": [
                {"name": "r1", "type": "dict", "typeName": "dict", "reprPreview": "{'a': 1}", "shape": null, "kind": "other"},
                {"name": "__pa_tmp", "type": "str"}
            ]
        });
        let mapped = map_inspect_vars(&vars_v).unwrap();
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].name, "r1");
        assert_eq!(mapped[0].size_hint, "");
        assert_eq!(mapped[0].type_name, "dict");

        let hist = json!({
            "messages": [
                {"role": "custom", "customType": "python-skills-unavailable", "content": "[python-skills-unavailable]\nskill failed", "display": true},
                {"role": "custom", "customType": "harness_digest", "content": "digest"},
                {"role": "assistant", "content": [
                    {"type": "toolCall", "id": "t1", "name": "ipython", "arguments": {"code": "p = 1"}},
                    {"type": "toolCall", "id": "t2", "name": "ipython", "arguments": {"code": "r1 = {'x': 2}"}}
                ]},
                {"role": "toolResult", "toolCallId": "t2", "toolName": "ipython", "content": [{"type": "text", "text": "second"}], "details": {"stdout": "second\n", "durationMs": 10}},
                {"role": "toolResult", "toolCallId": "t1", "toolName": "ipython", "content": [{"type": "text", "text": "first"}], "details": {"stdout": "first\n", "durationMs": 20}},
                {"role": "toolResult", "toolCallId": "orphan-empty", "toolName": "ipython", "content": [{"type": "text", "text": ""}], "details": {"stdout": "", "durationMs": 5}}
            ]
        });
        let blocks = convert_history_blocks(&hist);
        let cells: Vec<&Block> = blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).collect();
        assert_eq!(cells.len(), 2, "only 2 real cells expected, got {:?}", cells);
        assert!(matches!(cells[0], Block::CodeCell { code, status, stdout, .. } if code == "p = 1" && status == "ok" && stdout == "first\n"));
        assert!(matches!(cells[1], Block::CodeCell { code, status, stdout, .. } if code == "r1 = {'x': 2}" && status == "ok" && stdout == "second\n"));
        assert!(!blocks.iter().any(|b| matches!(b, Block::UserText { text, .. } if text.contains("python-skills-unavailable") || text.contains("harness-digest"))));
    }


    #[test]
    fn code_cell_merge_keeps_nonempty_stdout_and_dedups_result() {
        // New stdout empty -> preserve existing non-empty stdout.
        let (so, rs) = merge_code_cell_output_fields("hello\n", "", None, Some("hello".to_string()));
        assert_eq!(so, "hello\n");
        assert!(rs.is_empty(), "duplicate result must be removed, got {rs:?}");

        // Pure expression result preserved when stdout empty.
        let (so2, rs2) = merge_code_cell_output_fields("", "", None, Some("42".to_string()));
        assert_eq!(so2, "");
        assert_eq!(rs2, "42");

        // Mixed outputs: distinct stdout and result both kept.
        let (so3, rs3) = merge_code_cell_output_fields("a\n", "", Some("".to_string()), Some("42".to_string()));
        assert_eq!(so3, "a\n");
        assert_eq!(rs3, "42");
    }

    #[test]
    fn code_cell_stream_updates_do_not_duplicate_stdout_and_result() {
        let mut session = AgentSessionData::new_pending("sess-dedup", "C:/tmp");
        let lookup = SessionLookup::default();
        let skey = "sess-dedup-key";

        // 1) start
        let start_updates = convert_session_event_for(&json!({
            "type": "tool_execution_start",
            "toolCallId": "tc-br-dedup-1",
            "toolName": "ipython",
            "args": { "code": "report_path = 'a.md'" }
        }), Some(skey));
        apply_protocol_updates(skey, &mut session, start_updates, &lookup);

        // 2) streaming update with stdout only
        let prog_updates = convert_session_event_for(&json!({
            "type": "tool_execution_update",
            "toolCallId": "tc-br-dedup-1",
            "toolName": "ipython",
            "partialResult": { "details": { "stdout": "Report written: C:/a.md bytes: 20399\n" } }
        }), Some(skey));
        apply_protocol_updates(skey, &mut session, prog_updates, &lookup);

        // 3) end where details.result duplicates stdout and content_text also equals it
        let txt = "Report written: C:/a.md bytes: 20399";
        let end_updates = convert_session_event_for(&json!({
            "type": "tool_execution_end",
            "toolCallId": "tc-br-dedup-1",
            "toolName": "ipython",
            "isError": false,
            "result": {
                "content": [{ "type": "text", "text": txt }],
                "details": { "status": "ok", "stdout": format!("{txt}\n"), "result": txt }
            }
        }), Some(skey));
        apply_protocol_updates(skey, &mut session, end_updates, &lookup);

        // 4) message_end supplement arriving after tool_execution_end (cache consumed -> supplement path).
        let mut supp = Vec::new();
        supplement_tool_result_updates(&json!({
            "type": "message_end",
            "message": {
                "role": "toolResult",
                "toolCallId": "tc-br-dedup-1",
                "toolName": "ipython",
                "isError": false,
                "content": [{ "type": "text", "text": txt }],
                "details": { "status": "ok", "stdout": format!("{txt}\n") }
            }
        }), &mut supp);
        assert_eq!(supp.len(), 1);
        apply_protocol_updates(skey, &mut session, supp, &lookup);

        let cells: Vec<&Block> = session.blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).collect();
        assert_eq!(cells.len(), 1, "expected one merged CodeCell after supplement, got {cells:?}");
        // Also verify a late supplement with a missing cache/tool mapping does not push a blank-code duplicate card.
        let mut supp_late = Vec::new();
        supplement_tool_result_updates(&json!({
            "type": "message_end",
            "message": {
                "role": "toolResult",
                "toolCallId": "tc-br-dedup-late",
                "toolName": "ipython",
                "isError": false,
                "content": [{ "type": "text", "text": txt }],
                "details": { "status": "ok", "stdout": format!("{txt}\n") }
            }
        }), &mut supp_late);
        apply_protocol_updates(skey, &mut session, supp_late, &lookup);
        let cells = session.blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).collect::<Vec<_>>();
        assert_eq!(cells.len(), 1, "late supplement must merge into existing cell, got {cells:?}");
        match cells[0] {
            Block::CodeCell { status, stdout, result, .. } => {
                assert_eq!(status, "ok");
                assert!(stdout.contains(txt), "stdout must remain populated: {stdout:?}");
                assert!(result.trim().is_empty(), "result must not repeat stdout, got {result:?}");
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod inspect_path_tests {
    use super::*;
    fn vn(name: &str, ch: Vec<VarNode>) -> VarNode {
        VarNode { name: name.into(), type_name: "obj".into(), preview: String::new(), children: ch, size_hint: String::new(), dirty_kind: None }
    }
    #[test]
    fn bracket_and_dot_paths_resolve_nested_dict_list_nodes() {
        let mut vars = vec![
            vn("d", vec![vn("'outer'", vec![vn("'inner'", vec![])])]),
            vn("lst", vec![vn("[0]", vec![]), vn("[1]", vec![])]),
        ];
        let inserted = insert_children_at_path(&mut vars, "d['outer']['inner']", vec![vn("'deep'", vec![])]);
        assert!(inserted, "path d['outer']['inner'] must match quoted dict keys");
        assert_eq!(vars[0].children[0].children[0].children[0].name, "'deep'");

        let inserted2 = insert_children_at_path(&mut vars, "lst[1]", vec![vn("k", vec![])]);
        assert!(inserted2, "path lst[1] must match list index child");
        assert_eq!(vars[1].children[1].children[0].name, "k");
    }
}


#[cfg(all(test, feature = "test-support"))]
mod stream_perf_stress_tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use crate::mock::{AgentRole, Block};

    fn setup_gpui(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn make_long_markdown(i: usize) -> String {
        format!(
            "# Section {i}\n\nThis is a long historical markdown paragraph with **bold**, *italic*, `inline_code`, and a [link](https://example.com/{i}) so the parser and layout have realistic work to do.\n\n- item alpha {i}\n- item beta {i}\n\n```python\ndef handler_{i}(x):\n    return x * {i} + {i}\n```\n\n"
        )
    }

    fn make_rich_5000_block_session(sid: &str) -> AgentSessionData {
        let mut s = AgentSessionData::new_pending(sid, "C:/tmp");
        s.role = AgentRole::Root;
        s.status = AgentStatus::Running;
        for i in 0..5000 {
            match i % 5 {
                0 | 3 => s.blocks.push(Block::AssistantText { text: make_long_markdown(i) }),
                1 => s.blocks.push(Block::Thinking { text: format!("Reasoning step {i}: analyze invariants and double-check edge cases across modules.\n") }),
                2 => s.blocks.push(Block::CodeCell {
                    code: format!("value_{i} = compute_{i}(x={i})\nprint(value_{i})"),
                    status: "ok".into(),
                    duration: "0.04s".into(),
                    stdout: format!("{i}\n"),
                    result: String::new(),
                    stderr: String::new(),
                    internal_tools: Vec::new(),
                    persistent_vars: vec![format!("value_{i}")],
                }),
                _ => s.blocks.push(Block::UserText { text: format!("Follow-up question number {i}"), time: "12:00".into() }),
            }
        }
        s
    }

    fn delta_notification(sid: &str, kind: &str, ci: usize, delta: &str) -> BridgeEvent {
        BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some(sid.to_string()),
            data: json!({
                "activeSessionId": sid,
                "type": "session_event",
                "event": {
                    "type": "message_update",
                    "assistantMessageEvent": { "type": kind, "contentIndex": ci, "delta": delta }
                }
            }),
        }
    }

    #[gpui_kit::test]
    fn stress_10k_deltas_5000_blocks_coalesced_vs_baseline(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (entity, _ctrl) = cx.add_window_view(|window, cx| {
            let mut app = PrimeAgentApp::new(window, cx);
            let mut s = make_rich_5000_block_session("act-perf");
            s.blocks.push(Block::AssistantText { text: String::new() });
            app.sessions = vec![s];
            app.session_id_to_index.insert("act-perf".into(), 0);
            app.active_session_id = Some("act-perf".into());
            app
        });

        // Build 10000 text_delta events totaling > 200 KB (average chunk ~28 bytes -> ~280 KB).
        let chunks = [
            "The quick brown fox jumps over ", "the lazy dog near the river bank. ",
            "Streaming tokens must append in O(1) amortized time ", "without rescanning 5000 history blocks. ",
            "Markdown code blocks ```rust let x = 42; ``` ", "and unicode characters like cafe cafe stay intact. ",
        ];
        let mut events: Vec<BridgeEvent> = Vec::with_capacity(10_000);
        for i in 0..10_000 {
            events.push(delta_notification("act-perf", "text_delta", 0, chunks[i % chunks.len()]));
        }
        let expected_total: String = {
            let mut acc = String::new();
            for i in 0..10_000 { acc.push_str(chunks[i % chunks.len()]); }
            acc
        };
        assert!(expected_total.len() > 200_000, "payload must exceed 200KB, got {}", expected_total.len());

        // --- Baseline A: original full per-event pump path (resolve_slot_index_for_event + activity feed + inner apply per delta) ---
        entity.update(cx, |_app, _| {
            reset_stream_open_block("act-perf");
            crate::components::activity_status::clear_all_activities();
        });
        let t_outer_base = Instant::now();
        entity.update(cx, |app, _| {
            for ev in &events {
                let BridgeEvent::Notification { data, session_id, .. } = ev else { continue };
                let raw_inner = unwrap_inner_session_event(data);
                let raw_t = raw_inner.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                let activity_idx = resolve_slot_index_for_event(app, data, session_id.as_deref());
                if let Some(agi) = activity_idx {
                    crate::components::activity_status::on_session_activity_event(agi, "session_event", &raw_inner);
                    let _ = &raw_t;
                }
                let _ = apply_session_stream_event_inner(app, data, session_id.as_deref());
            }
        });
        let outer_baseline_ms = t_outer_base.elapsed().as_secs_f64() * 1000.0;
        entity.update(cx, |app, _| {
            app.sessions[0].blocks.truncate(5001);
            reset_stream_open_block("act-perf");
        });

        // --- Baseline B: original per-delta inner pipeline (SessionLookup::from_app + apply_protocol_updates per delta) ---
        entity.update(cx, |app, _| {
            reset_stream_open_block("act-perf");
            // Target the fresh trailing empty AssistantText block via stream tracker.
            let first = json!({
                "activeSessionId": "act-perf",
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "" }
            });
            let _ = apply_session_stream_event_inner(app, &first, Some("act-perf"));
            // Clear tracker so first baseline delta creates a fresh block after the 5000 historical blocks.
            reset_stream_open_block("act-perf");
        });

        let t_base = Instant::now();
        entity.update(cx, |app, _| {
            for ev in &events {
                let BridgeEvent::Notification { data, session_id, .. } = ev else { continue };
                let _ = apply_session_stream_event_inner(app, data, session_id.as_deref());
            }
        });
        let baseline_ms = t_base.elapsed().as_secs_f64() * 1000.0;
        let baseline_last_len = entity.read_with(cx, |app, _| match app.sessions[0].blocks.last() {
            Some(Block::AssistantText { text }) => text.len(),
            _ => 0,
        });
        assert_eq!(baseline_last_len, expected_total.len(), "baseline must produce identical total bytes");

        // --- Optimized: coalesced delta buffer on identical 5000-block history ---
        entity.update(cx, |app, _| {
            reset_stream_open_block("act-perf");
            // Remove baseline-appended blocks: original length was 5000 + 1 empty = 5001.
            app.sessions[0].blocks.truncate(5001);
            if let Some(Block::AssistantText { text }) = app.sessions[0].blocks.last_mut() {
                text.clear();
            }
        });

        let t_opt = Instant::now();
        entity.update(cx, |app, _| {
            let mut coalescer = DeltaCoalescer::default();
            for ev in &events {
                if let BridgeEvent::Notification { session_id, data, .. } = ev {
                    let idx = fast_slot_index_for_stream(app, data, session_id.as_deref()).unwrap_or(0);
                    let (ci, is_think, txt) = borrow_delta_info(data).expect("pure delta info");
                    let key = resolve_delta_conv_key(app, data, session_id.as_deref(), Some(idx));
                    coalescer.push(idx, key, ci, is_think, txt);
                }
            }
            let applied_groups = coalescer.flush(app);
            assert_eq!(applied_groups, 1, "10000 contiguous deltas for one block must coalesce into 1 write");
        });
        let opt_ms = t_opt.elapsed().as_secs_f64() * 1000.0;

        let final_text = entity.read_with(cx, |app, _| match app.sessions[0].blocks.last() {
            Some(Block::AssistantText { text }) => text.clone(),
            other => panic!("expected trailing AssistantText, got {:?}", other.map(|_| "other")),
        });
        assert_eq!(final_text, expected_total, "coalesced text must match exact concatenation");
        assert!(entity.read_with(cx, |app, _| app.sessions[0].blocks.len()) <= 5002, "must not add spurious blocks");

        println!(
            "STRESS_10K_DELTAS: total_bytes={} outer_baseline_ms={:.3} inner_baseline_ms={:.3} optimized_ms={:.3} speedup_vs_inner={:.1}x",
            expected_total.len(),
            outer_baseline_ms,
            baseline_ms,
            opt_ms,
            if opt_ms > 0.0 { baseline_ms / opt_ms } else { 9999.0 }
        );
        assert!(opt_ms < 200.0, "optimized 10000 delta handling must be < 200ms, got {opt_ms:.3}ms (baseline {baseline_ms:.3}ms)");
    }

    #[gpui_kit::test]
    fn pump_time_budget_and_leftover_deferral(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let ctrl = std::sync::Arc::new(BridgeController::new());
        let (entity, _vcx) = cx.add_window_view(|window, cx| {
            PrimeAgentApp::new(window, cx)
        });
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, _| {
            app.bridge = Some(ctrl_c);
            app.sessions = vec![AgentSessionData::new_pending("s1", "C:/tmp")];
            app.session_id_to_index.insert("s1".into(), 0);
            app.active_session_id = Some("s1".into());
        });
        // Pump with no client works cleanly (never panics, returns stats).
        let (_changed, stats) = entity.update(cx, |app, cx| pump_bridge_events_with_stats(app, cx, true));
        assert_eq!(stats.deferred_remaining, 0);
        assert!(stats.elapsed_micros < 100_000);
    }

    #[gpui_kit::test]
    fn user_python_output_streams_and_end_dedups(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (entity, _ctrl) = cx.add_window_view(|window, cx| {
            let mut app = PrimeAgentApp::new(window, cx);
            app.sessions = vec![AgentSessionData::new_pending("act-py", "C:/tmp")];
            app.session_id_to_index.insert("act-py".into(), 0);
            app.active_session_id = Some("act-py".into());
            app
        });
        entity.update(cx, |app, _| {
            let s1 = json!({ "activeSessionId": "act-py", "type": "user_python_start", "code": "for i in range(3): print(i)", "runId": "r1", "silent": false });
            assert!(apply_session_stream_event(app, &s1, Some("act-py")));

            let o1 = json!({ "activeSessionId": "act-py", "type": "user_python_output", "chunk": "0\n1\n", "name": "stdout", "runId": "r1" });
            let o2 = json!({ "activeSessionId": "act-py", "type": "user_python_output", "chunk": "2\n", "name": "stdout", "runId": "r1" });
            assert!(apply_session_stream_event(app, &o1, Some("act-py")), "user_python_output chunk 1 must report changed=true");
            assert!(apply_session_stream_event(app, &o2, Some("act-py")), "user_python_output chunk 2 must report changed=true");
            match app.sessions[0].blocks.last() {
                Some(Block::CodeCell { stdout, status, code, .. }) => {
                    assert_eq!(code, "for i in range(3): print(i)");
                    assert_eq!(stdout, "0\n1\n2\n");
                    assert_eq!(status, "running");
                }
                other => panic!("expected CodeCell, got {}", if other.is_some() { "other" } else { "none" }),
            }

            // End event carries authoritative full stdout -> overwrite (dedup), never append to streamed text.
            let end = json!({
                "activeSessionId": "act-py",
                "type": "user_python_end",
                "runId": "r1",
                "result": { "stdout": "0\n1\n2\n", "stderr": "", "result": "done", "status": "ok", "durationMs": 42 }
            });
            assert!(apply_session_stream_event(app, &end, Some("act-py")));
            match app.sessions[0].blocks.last() {
                Some(Block::CodeCell { stdout, result, status, .. }) => {
                    assert_eq!(stdout, "0\n1\n2\n", "final stdout must overwrite/dedup, not double append");
                    assert_eq!(result, "done");
                    assert_eq!(status, "ok");
                }
                _ => unreachable!(),
            }
        });
    }

    #[gpui_kit::test]
    fn tool_code_backfilled_from_persistent_cache_for_end_and_tool_result(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (entity, _ctrl) = cx.add_window_view(|window, cx| {
            let mut app = PrimeAgentApp::new(window, cx);
            app.sessions = vec![AgentSessionData::new_pending("act-tc", "C:/tmp")];
            app.session_id_to_index.insert("act-tc".into(), 0);
            app.active_session_id = Some("act-tc".into());
            app
        });
        entity.update(cx, |app, _| {
            // 1) ipython start then end (end has no args -> code must come from cache).
            let start = json!({ "activeSessionId": "act-tc", "type": "tool_execution_start", "toolCallId": "tc-1", "toolName": "ipython", "args": { "code": "answer = 6 * 7\nprint(answer)" } });
            assert!(apply_session_stream_event(app, &start, Some("act-tc")));
            let end = json!({ "activeSessionId": "act-tc", "type": "tool_execution_end", "toolCallId": "tc-1", "toolName": "ipython", "isError": false, "result": { "content": [{ "type": "text", "text": "42\n" }], "details": { "stdout": "42\n" } } });
            assert!(apply_session_stream_event(app, &end, Some("act-tc")));
            let code_after_end = match &app.sessions[0].blocks[0] {
                Block::CodeCell { code, stdout, status, .. } => { assert_eq!(status, "ok"); assert_eq!(stdout, "42\n"); code.clone() },
                _ => panic!("expected CodeCell"),
            };
            assert_eq!(code_after_end, "answer = 6 * 7\nprint(answer)");

            // 2) toolResult message_end without tool_execution_end and without cached TOOL_ARGS_CACHE: supplement backfills code.
            let start2 = json!({ "activeSessionId": "act-tc", "type": "tool_execution_start", "toolCallId": "tc-2", "toolName": "ipython", "args": { "code": "print('via message_end')" } });
            apply_session_stream_event(app, &start2, Some("act-tc"));
            // Simulate another message_end consuming protocol TOOL_ARGS_CACHE early (cache eviction / race):
            let dummy_result = json!({ "activeSessionId": "act-tc", "type": "message", "message": { "role": "toolResult", "toolCallId": "tc-2", "toolName": "ipython", "content": [{ "type": "text", "text": "via message_end\n" }], "details": { "stdout": "via message_end\n" } } });
            let m_end = json!({ "activeSessionId": "act-tc", "type": "message_end", "message": { "role": "toolResult", "toolCallId": "tc-2", "toolName": "ipython", "content": [{ "type": "text", "text": "via message_end\n" }], "details": { "stdout": "via message_end\n" } } });
            apply_session_stream_event(app, &dummy_result, Some("act-tc"));
            apply_session_stream_event(app, &m_end, Some("act-tc"));
            let codes: Vec<&str> = app.sessions[0].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { code, .. } if code.contains("via message_end") => Some(code.as_str()),
                _ => None,
            }).collect();
            assert!(!codes.is_empty(), "supplement toolResult path must backfill non-empty code, blocks: {:?}", app.sessions[0].blocks);

            // 3) Bash history toolResult without toolCall args adjacent -> code backfilled from cached command, non-empty CodeCell.
            let bash_hist = json!({
                "messages": [
                    { "role": "assistant", "content": [{ "type": "toolCall", "id": "tc-bash-h", "name": "bash", "arguments": { "command": "echo hello-from-bash" } }] },
                    { "role": "toolResult", "toolCallId": "tc-bash-h", "toolName": "bash", "content": [{ "type": "text", "text": "hello-from-bash\n" }], "details": {} }
                ]
            });
            let hist_blocks = convert_history_blocks_with_lookup(&bash_hist, None, Some("act-tc"));
            let bash_cell = hist_blocks.iter().find_map(|b| match b {
                Block::CodeCell { code, status, stdout, .. } if code.contains("echo hello-from-bash") => Some((code.clone(), status.clone(), stdout.clone())),
                _ => None,
            });
            let (bcode, bstatus, bso) = bash_cell.expect("bash history CodeCell with non-empty command code expected");
            assert_eq!(bcode, "echo hello-from-bash");
            assert_eq!(bstatus, "ok");
            assert!(bso.contains("hello-from-bash"));

            // 3b) Direct supplement_tool_result_updates_ex with no protocol cached args must backfill code from our cache.
            {
                remember_session_tool_code("act-tc", "tc-supp-direct", "ipython", Some(&json!({ "code": "s = 123" })));
                remember_tool_code(app, "tc-supp-direct", "ipython", Some(&json!({ "code": "s = 123" })));
                let tr_msg = json!({ "type": "message_end", "message": { "role": "toolResult", "toolCallId": "tc-supp-direct", "toolName": "ipython", "content": [{ "type": "text", "text": "123\n" }], "details": { "stdout": "123\n" } } });
                let mut us = Vec::new();
                supplement_tool_result_updates_ex(&tr_msg, &mut us, "act-tc", Some(app));
                let got_code = us.iter().find_map(|u| match u {
                    ProtocolUpdate::UpsertTool { code_block: Some(MessageBlock::CodeCell { code, .. }), .. } => Some(code.clone()),
                    _ => None,
                });
                assert_eq!(got_code.as_deref(), Some("s = 123"), "supplement must backfill cached code even with empty protocol cache");
            }

            // 4) tool_execution_update streams partial output into running cell.
            let s3 = json!({ "activeSessionId": "act-tc", "type": "tool_execution_start", "toolCallId": "tc-3", "toolName": "ipython", "args": { "code": "print('stream')" } });
            apply_session_stream_event(app, &s3, Some("act-tc"));
            let u1 = json!({ "activeSessionId": "act-tc", "type": "tool_execution_update", "toolCallId": "tc-3", "toolName": "ipython", "partialResult": { "content": [{ "type": "text", "text": "chunk-A" }], "details": { "status": "ok" } } });
            assert!(apply_session_stream_event(app, &u1, Some("act-tc")));
            let u2 = json!({ "activeSessionId": "act-tc", "type": "tool_execution_update", "toolCallId": "tc-3", "toolName": "ipython", "partialResult": { "content": [{ "type": "text", "text": "-B" }], "details": { "status": "ok" } } });
            apply_session_stream_event(app, &u2, Some("act-tc"));
            let found_u = app.sessions[0].blocks.iter().any(|b| matches!(b, Block::CodeCell { code, stdout, .. } if code == "print('stream')" && stdout.contains("chunk-A-B")));
            assert!(found_u, "tool_execution_update chunks must stream into running cell stdout");
        });
    }

    #[test]
    fn tool_code_helper_pure_and_merge_dedup() {
        let mut map = HashMap::new();
        remember_tool_code_in_map(&mut map, "id1", "ipython", Some(&json!({ "code": "x = 1" })));
        assert_eq!(map.get("id1").map(|(_, c)| c.as_str()), Some("x = 1"));
        // Empty args must NOT overwrite cached non-empty code.
        remember_tool_code_in_map(&mut map, "id1", "ipython", Some(&json!({})));
        assert_eq!(map.get("id1").map(|(_, c)| c.as_str()), Some("x = 1"));
        remember_tool_code_in_map(&mut map, "id2", "bash", Some(&json!({ "command": "ls -la" })));
        assert_eq!(map.get("id2").map(|(n, _)| n.as_str()), Some("bash"));

        assert_eq!(merge_stream_or_snapshot("hello ", "hello world"), "hello world");
        assert_eq!(merge_stream_or_snapshot("hello ", "world"), "hello world");
        assert_eq!(merge_stream_or_snapshot("hello world", "world"), "hello world");
    }
}


#[cfg(all(test, feature = "test-support"))]
mod priority_lane_stream_tests {
    use super::*;

    #[test]
    fn realtime_events_bypass_backlog_priority() {
        let delta_ev = BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some("act-wake".into()),
            data: serde_json::json!({ "type": "message_update", "assistantMessageEvent": { "type": "text_delta", "delta": "hi" } }),
        };
        assert!(is_realtime_stream_event(&delta_ev));

        let hist_meta = BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some("act-wake".into()),
            data: serde_json::json!({ "type": "custom_history_meta", "payload": 123 }),
        };
        assert!(!is_realtime_stream_event(&hist_meta));

        let msg_start = BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some("act-wake".into()),
            data: serde_json::json!({ "type": "message_start", "message": { "role": "assistant" } }),
        };
        assert!(is_realtime_stream_event(&msg_start));

        let queue_upd = BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some("act-wake".into()),
            data: serde_json::json!({ "type": "session_action_update", "actions": { "queuedCount": 1 } }),
        };
        assert!(is_realtime_stream_event(&queue_upd));

        let kernel_status = BridgeEvent::Notification {
            event: "python.kernel_status".into(),
            session_id: Some("act-wake".into()),
            data: serde_json::json!({ "state": "executing", "busy": true }),
        };
        assert!(is_realtime_stream_event(&kernel_status));
    }
}

#[cfg(test)]
mod image_dedupe_tests {
    use super::*;

    fn image_count(blocks: &[Block]) -> usize {
        blocks.iter().filter(|b| matches!(b, Block::ImageCard { .. })).count()
    }

    #[test]
    fn push_image_values_dedupes_batch_and_adjacent_strip() {
        // Valid minimal PNG base64 (8-byte signature + chunk bytes is enough for hashing/materialize).
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let kernel_att = json!({ "mimeType": "image/png", "data": b64, "path": r"C:\Temp\whd_pw.png" });
        let image_block = json!({ "type": "image", "mimeType": "image/png", "data": b64 });
        let gui_val = json!({ "mimeType": "image/png", "dataBase64": b64 });

        let mut blocks: Vec<Block> = Vec::new();
        // Same image arriving 4 times in one batch via different envelope shapes.
        push_image_values(&mut blocks, &[kernel_att.clone(), image_block.clone(), gui_val.clone(), image_block.clone()], "ipython");
        assert_eq!(image_count(&blocks), 1, "4 duplicate copies in one push must yield 1 ImageCard: {blocks:?}");

        // Consecutive separate pushes with different captions (AppendImage vs UpsertTool).
        push_image_values(&mut blocks, std::slice::from_ref(&image_block), "Attachment");
        push_image_values(&mut blocks, std::slice::from_ref(&kernel_att), "Tool image");
        assert_eq!(image_count(&blocks), 1, "adjacent pushes of same image must collapse: {blocks:?}");

        // A separate execution (new CodeCell block between images) MUST still render its own image.
        blocks.push(Block::CodeCell {
            code: "run #2".into(), status: "ok".into(), duration: "0.1s".into(),
            stdout: String::new(), result: String::new(), stderr: String::new(),
            internal_tools: Vec::new(), persistent_vars: Vec::new(),
        });
        push_image_values(&mut blocks, std::slice::from_ref(&image_block), "Output image");
        assert_eq!(image_count(&blocks), 2, "a separate later cell producing the same image must not be dropped");
    }

    #[test]
    fn live_tool_upsert_and_append_image_do_not_double_push() {
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let mk_im = || crate::protocol::ImageAttachment {
            mime_type: "image/png".into(),
            data_base64: Some(b64.into()),
            path: Some(r"C:\Temp\whd_pw.png".into()),
        };
        let sk = "__test_img_dedup_live";
        let tc = "tc-img-live-1";

        let mut blocks: Vec<Block> = vec![Block::CodeCell {
            code: "await attach_image(...)".into(), status: "ok".into(), duration: "0.1s".into(),
            stdout: String::new(), result: "Loaded".into(), stderr: String::new(),
            internal_tools: Vec::new(), persistent_vars: Vec::new(),
        }];
        // tool_execution_end via UpsertTool
        let u1 = filter_tool_images_not_seen_for_tool(sk, tc, "ok", &[mk_im()]);
        push_dedup_tool_images(&mut blocks, &u1);
        // protocol.rs also emitted AppendImage for the same image in the same batch
        push_image_values(&mut blocks, &[json!({ "mimeType": "image/png", "dataBase64": b64 })], "Attachment");
        // late tool_execution_update / duplicate end for the same tool_call_id
        let u2 = filter_tool_images_not_seen_for_tool(sk, tc, "ok", &[mk_im()]);
        push_dedup_tool_images(&mut blocks, &u2);
        assert_eq!(image_count(&blocks), 1, "live upsert + append + late update must keep 1 image: {blocks:?}");

        // Independent tool call (new tool_call_id, new cell block): same image is allowed.
        blocks.push(Block::CodeCell {
            code: "await attach_image(...) again".into(), status: "ok".into(), duration: "0.1s".into(),
            stdout: String::new(), result: "Loaded".into(), stderr: String::new(),
            internal_tools: Vec::new(), persistent_vars: Vec::new(),
        });
        let u3 = filter_tool_images_not_seen_for_tool(sk, "tc-img-live-2", "ok", &[mk_im()]);
        push_dedup_tool_images(&mut blocks, &u3);
        assert_eq!(image_count(&blocks), 2, "a separate tool_call_id producing same image must render");
    }

    #[test]
    fn history_tool_result_with_details_and_content_images_converts_once() {
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let history = json!({
            "messages": [
                { "role": "assistant", "content": [
                    { "type": "toolCall", "id": "tc-h-img-1", "name": "ipython", "arguments": { "code": "await attach_image('whd_pw.png')" } }
                ]},
                { "role": "toolResult", "toolCallId": "tc-h-img-1", "toolName": "ipython", "isError": false,
                  "content": [
                      { "type": "text", "text": "Loaded 1 image(s)" },
                      { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                  ],
                  "details": {
                      "status": "ok", "stdout": "", "result": "Loaded 1 image(s)",
                      "attachments": [{ "mimeType": "image/jpeg", "data": b64, "path": r"C:\Temp\whd_pw.png" }]
                  }
                }
            ]
        });
        let blocks = convert_history_blocks(&history);
        assert_eq!(image_count(&blocks), 1, "history toolResult must produce 1 image for attach_image, got {blocks:?}");
    }
}

#[cfg(test)]
mod refinement_outcome_tests {
    use super::*;

    #[test]
    fn convert_history_refinement_outcome_produces_card_block() {
        let msg = json!({
            "type": "custom_message",
            "id": "2dfb1ae5",
            "parentId": "2c9a5b0d",
            "timestamp": "2026-10-13T09:19:27.086Z",
            "role": "custom",
            "customType": "refinement_outcome",
            "content": "Refinement complete: Update local wallhaven-daily deployment memory to reflect the completed public release.",
            "display": true,
            "details": {
                "refinementId": "refine_20261013091841214",
                "summary": "Update local wallhaven-daily deployment memory to reflect the completed public release.",
                "scope": "local",
                "edits": [
                    {
                        "action": "update",
                        "kind": "memory",
                        "id": "wallhaven-daily",
                        "title": "wallhaven-daily deployment",
                        "content": "SECRET_LONG_CONTENT_BODY_SHOULD_NOT_LEAK",
                        "outcome": "updated"
                    },
                    {
                        "action": "create",
                        "kind": "skill",
                        "id": "deploy-skill",
                        "title": "Deploy Skill"
                    }
                ]
            }
        });
        let blocks = convert_history_message(&msg);
        assert_eq!(blocks.len(), 1, "expected exactly one card block, got {blocks:?}");
        match &blocks[0] {
            Block::Refinement { summary, scope, edits, time } => {
                assert_eq!(summary, "Update local wallhaven-daily deployment memory to reflect the completed public release.");
                assert_eq!(scope, "local");
                assert_eq!(edits.len(), 2);
                assert_eq!(edits[0], ("update".into(), "memory".into(), "wallhaven-daily deployment".into()));
                assert_eq!(edits[1], ("create".into(), "skill".into(), "Deploy Skill".into()));
                assert!(!format!("{:?}", blocks[0]).contains("SECRET_LONG_CONTENT_BODY_SHOULD_NOT_LEAK"));
                assert_eq!(time, "09:19");
            }
            other => panic!("expected Block::Refinement, got {other:?}"),
        }

        // Raw JSONL custom_message entry without `role` field also becomes a card block.
        let mut raw_entry = msg.clone();
        raw_entry.as_object_mut().unwrap().remove("role");
        let raw_blocks = convert_history_message(&raw_entry);
        assert_eq!(raw_blocks.len(), 1);
        assert!(matches!(raw_blocks[0], Block::Refinement { .. }), "got {raw_blocks:?}");

        // Batch history path (convert_history_blocks) must also produce the card.
        let batch = convert_history_blocks(&json!({ "messages": [msg.clone()] }));
        assert_eq!(batch.len(), 1);
        assert!(matches!(batch[0], Block::Refinement { .. }));
    }

    #[test]
    fn convert_history_refinement_outcome_fallback_without_details() {
        let msg = json!({
            "role": "custom",
            "customType": "refinement_outcome",
            "content": "Refinement complete: abc",
            "display": true
        });
        let blocks = convert_history_message(&msg);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], Block::Refinement { summary, scope, edits, .. }
            if summary == "abc" && scope == "local" && edits.is_empty()));
    }

    #[test]
    fn protocol_live_custom_refinement_emits_refinement_message_block() {
        let ev = json!({
            "type": "message_start",
            "message": {
                "role": "custom",
                "customType": "refinement_outcome",
                "content": "Refinement complete: Tweak prompt",
                "display": true,
                "timestamp": 1700000000000_u64,
                "details": {
                    "refinementId": "refine_live",
                    "summary": "Tweak prompt",
                    "scope": "global",
                    "edits": [{ "action": "update", "kind": "prompt_note", "id": "p1", "title": "Prompt note", "content": "long body" }]
                }
            }
        });
        let updates = crate::protocol::convert_session_event(&ev);
        let found = updates.iter().find_map(|u| match u {
            crate::protocol::ProtocolUpdate::AppendBlock { block: crate::protocol::MessageBlock::Refinement { summary, scope, edits, .. } } => {
                Some((summary.clone(), scope.clone(), edits.clone()))
            }
            _ => None,
        });
        assert_eq!(found, Some(("Tweak prompt".to_string(), "global".to_string(), vec![("update".into(), "prompt_note".into(), "Prompt note".into())])));
    }

    #[test]
    fn format_timestamp_label_utf8_safe_no_panic() {
        assert_eq!(format_timestamp_label(&json!({ "timestamp": "2026-12-29T23:05:11Z" })), "23:05");
        assert_eq!(format_timestamp_label(&json!({ "timestamp": "2026T中文时间测试" })), "中文时间测");
        assert_eq!(format_timestamp_label(&json!({ "timestamp": "2026-12-29 晚间中文时间记录" })), "文时间记录");
        assert_eq!(short_chars("调用-1234567890", 8), "调用-12345");
    }

    #[test]
    fn remember_tool_code_in_map_enforces_upper_bound() {
        let mut map: HashMap<String, (String, String)> = HashMap::new();
        for i in 0..4200usize {
            let args = json!({ "code": format!("x = {i}") });
            remember_tool_code_in_map(&mut map, &format!("tc-{i}"), "ipython", Some(&args));
        }
        assert!(map.len() <= 4096, "tool_code_by_id cache must stay bounded, got {}", map.len());
        assert_eq!(map.get("tc-4199").map(|(_, c)| c.as_str()), Some("x = 4199"));
    }

    #[test]
    fn bridge_controller_session_lookup_has_no_nested_lock_deadlock() {
        let ctrl = Arc::new(BridgeController::new());
        ctrl.register_session_index(0, "pers-0");
        {
            let mut aliases = ctrl.session_alias_ids.lock().unwrap();
            aliases.insert("pers-0".into(), "act-0".into());
            aliases.insert("act-0".into(), "pers-0".into());
        }
        {
            let mut cache = ctrl.session_list_cache.lock().unwrap();
            cache.insert("act-0".into(), json!({ "activeSessionId": "act-0", "sessionId": "pers-0" }));
        }
        let c1 = ctrl.clone();
        let c2 = ctrl.clone();
        let t1 = std::thread::spawn(move || {
            for _ in 0..500 {
                let _ = c1.active_session_id_for_slot(0);
            }
        });
        let t2 = std::thread::spawn(move || {
            for _ in 0..500 {
                let _ = c2.session_index_for_id("act-0");
                let _ = c2.session_index_for_id("pers-0");
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(ctrl.active_session_id_for_slot(0).as_deref(), Some("act-0"));
        assert_eq!(ctrl.session_index_for_id("act-0"), Some(0));
    }
}

#[cfg(all(test, feature = "test-support"))]
mod regression_gpui_tests {
    use super::*;
    use gpui_kit::TestAppContext;

    fn setup_gpui(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    #[gpui_kit::test]
    fn apply_sessions_list_result_skips_invalid_items_without_slot_drift(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            let payload = json!({
                "activeSessionId": "act-parent",
                "sessions": [
                    { "name": "invalid-missing-id" },
                    { "activeSessionId": "", "sessionId": "" },
                    {
                        "activeSessionId": "act-parent",
                        "sessionId": "pers-parent",
                        "sessionFile": "/tmp/parent.jsonl",
                        "name": "Parent",
                        "cwd": "/tmp"
                    },
                    {
                        "activeSessionId": "act-child",
                        "sessionId": "pers-child",
                        "sessionFile": "/tmp/child.jsonl",
                        "parentActiveSessionId": "act-parent",
                        "name": "Child",
                        "cwd": "/tmp"
                    }
                ]
            });
            apply_sessions_list_result(app, &payload, cx);
            assert_eq!(app.sessions.len(), 2, "invalid entries must be skipped cleanly");
            assert_eq!(app.sessions[0].role, AgentRole::Root);
            assert_eq!(app.sessions[0].parent_idx, None);
            assert_eq!(app.sessions[1].role, AgentRole::Child);
            assert_eq!(app.sessions[1].parent_idx, Some(0));
            assert_eq!(app.session_id_to_index.get("act-parent"), Some(&0));
            assert_eq!(app.session_id_to_index.get("act-child"), Some(&1));
        });
        assert_eq!(ctrl.session_id_for(0).as_deref(), Some("act-parent"));
        assert_eq!(ctrl.session_id_for(1).as_deref(), Some("act-child"));
    }

    #[gpui_kit::test]
    fn disconnect_resets_refresh_in_flight_and_roster_throttle_marks_pending(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        ctrl.set_state(BridgeConnectionState::Connected);
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, _| {
            app.bridge = Some(ctrl_c);

            // 1. In-flight refresh + roster.update -> sets trailing pending flag.
            app.session_refresh_in_flight = true;
            if let Ok(mut started) = ctrl.session_refresh_started_at.lock() {
                *started = Some(Instant::now());
            }
            request_sessions_refresh(app, false);
            assert!(ctrl.pending_sessions_refresh.load(Ordering::SeqCst));

            // 2. Disconnect resets BOTH session_refresh_in_flight and pending_sessions_refresh.
            handle_bridge_disconnect(app, Some("test disconnect"));
            assert!(!app.session_refresh_in_flight);
            assert!(!ctrl.pending_sessions_refresh.load(Ordering::SeqCst));
            assert!(ctrl.session_refresh_started_at.lock().unwrap().is_none());

            // 3. Within 2s throttle window after reconnect, non-forced refresh sets pending flag.
            ctrl.set_state(BridgeConnectionState::Connected);
            if let Ok(mut t) = ctrl.last_list_refresh.lock() {
                *t = Instant::now();
            }
            request_sessions_refresh(app, false);
            assert!(
                ctrl.pending_sessions_refresh.load(Ordering::SeqCst),
                "throttled roster.update must set pending_sessions_refresh for trailing flush"
            );

            // 4. Daemon switch resync resets stale flags and marks needs_full_sync.
            app.session_refresh_in_flight = true;
            trigger_daemon_switch_resync(app, Some(&json!({ "activeSessionId": "act-switched" })), false);
            assert!(!app.session_refresh_in_flight);
            assert_eq!(app.active_session_id.as_deref(), Some("act-switched"));
            assert!(*ctrl.needs_full_sync.lock().unwrap());
        });
    }
}

#[cfg(test)]
mod regression_unit_tests {
    use super::*;

    #[test]
    fn macos_augmented_path_preserves_existing_and_adds_homebrew_deduped() {
        let finder_path = build_macos_augmented_path(
            Some("/usr/bin:/bin:/usr/sbin:/sbin"),
            Some(std::path::Path::new("/Users/alice")),
            Some(std::path::Path::new("/opt/homebrew/bin")),
        );
        let parts: Vec<&str> = finder_path.split(':').collect();
        assert_eq!(parts[0], "/usr/bin");
        assert!(parts.contains(&"/opt/homebrew/bin"));
        assert!(parts.contains(&"/opt/homebrew/sbin"));
        assert!(parts.contains(&"/usr/local/bin"));
        assert!(parts.contains(&"/Users/alice/.local/bin"));
        assert!(parts.contains(&"/Users/alice/.cargo/bin"));
        // Deduplicated: `/opt/homebrew/bin` appears exactly once.
        assert_eq!(parts.iter().filter(|&&p| p == "/opt/homebrew/bin").count(), 1);
        assert_eq!(parts.iter().filter(|&&p| p == "/usr/bin").count(), 1);

        // Existing custom PATH entries (e.g. nvm/fnm) remain ahead of fallback dirs.
        let custom = build_macos_augmented_path(
            Some("/Users/alice/.nvm/bin:/opt/homebrew/bin/:/usr/bin"),
            Some(std::path::Path::new("/Users/alice/")),
            None,
        );
        let custom_parts: Vec<&str> = custom.split(':').collect();
        assert_eq!(custom_parts[0], "/Users/alice/.nvm/bin");
        assert_eq!(custom_parts[1], "/opt/homebrew/bin");
        assert_eq!(custom_parts.iter().filter(|&&p| p == "/opt/homebrew/bin").count(), 1);
    }

    #[test]
    fn respawn_backoff_backs_off_caps_and_resets() {
        let mut backoff = RespawnBackoff::new();
        let t0 = Instant::now();
        assert!(backoff.can_attempt_at(t0));

        backoff.record_attempt(t0, true);
        assert!(!backoff.can_attempt_at(t0 + Duration::from_secs(1)));
        assert!(backoff.can_attempt_at(t0 + Duration::from_secs(3)));

        // Repeated failures escalate up to 30s cap.
        for _ in 0..8 {
            backoff.record_attempt(t0, false);
        }
        assert!(!backoff.can_attempt_at(t0 + Duration::from_secs(29)));
        assert!(backoff.can_attempt_at(t0 + Duration::from_secs(30)));

        // Reset restores immediate respawn eligibility after a successful reconnect + later crash.
        backoff.reset();
        assert!(backoff.can_attempt_at(t0));
    }

    #[test]
    fn shutdown_bridge_children_is_safe_and_idempotent() {
        shutdown_bridge_children();
        shutdown_bridge_children();
    }

    #[test]
    fn shutdown_bridge_children_signals_stops_and_drains_registered_child_pools() {
        let stop = Arc::new(AtomicBool::new(false));
        let pool: Arc<Mutex<Vec<Child>>> = Arc::new(Mutex::new(Vec::new()));

        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/C", "exit", "0"]);
            crate::platform::apply_no_window(&mut c);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = std::process::Command::new("true");

        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn trivial child");
        let _ = child.wait();
        pool.lock().unwrap().push(child);

        register_active_bridge(&stop, &pool);

        shutdown_bridge_children();

        assert!(stop.load(Ordering::Acquire), "shutdown must flip registered bridge stop flags");
        assert!(pool.lock().unwrap().is_empty(), "shutdown must drain registered spawned_children pools");
    }

    #[test]
    fn extract_valid_session_items_skips_missing_or_empty_ids() {
        let items = vec![
            json!({ "name": "no-id" }),
            json!({ "activeSessionId": "", "sessionId": "" }),
            json!({ "activeSessionId": "a1", "sessionId": "s1" }),
            json!({ "sessionId": "s2" }),
        ];
        let valid = extract_valid_session_items(&items);
        assert_eq!(valid.len(), 2);
        assert_eq!(valid[0].1, "a1");
        assert_eq!(valid[1].1, "s2");
    }

    #[test]
    fn build_daemon_connect_params_includes_session_path_when_present() {
        let p_none = build_daemon_connect_params("C:/work", None);
        assert_eq!(p_none, json!({ "cwd": "C:/work" }));
        let p_blank = build_daemon_connect_params("C:/work", Some("   "));
        assert_eq!(p_blank, json!({ "cwd": "C:/work" }));
        let p_some = build_daemon_connect_params("C:/work", Some("C:/sessions/s1.jsonl"));
        assert_eq!(p_some, json!({ "cwd": "C:/work", "sessionPath": "C:/sessions/s1.jsonl" }));
    }

    #[test]
    fn is_session_item_recovering_and_python_tool_classification() {
        assert!(is_session_item_recovering(&json!({ "lifecycle": "recovering" })));
        assert!(is_session_item_recovering(&json!({ "workerState": "recovering" })));
        assert!(is_session_item_recovering(&json!({ "statusLabel": "recovering" })));
        assert!(!is_session_item_recovering(&json!({ "lifecycle": "ready", "status": "idle" })));

        assert!(is_python_tool_name("ipython"));
        assert!(is_python_tool_name("python"));
        assert!(is_python_tool_name("repl"));
        assert!(!is_python_tool_name("bash"));
        assert!(!is_python_tool_name("read"));
        assert!(!is_python_tool_name("edit"));
        assert!(!is_python_tool_name(""));
    }

    #[gpui_kit::test]
    fn empty_sessions_list_clears_session_list_cache(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            let ctrl = Arc::new(BridgeController::new());
            ctrl.session_list_cache.lock().unwrap().insert(
                "act-stale-1".into(),
                json!({ "activeSessionId": "act-stale-1", "sessionFile": "C:/sessions/stale.jsonl" }),
            );
            ctrl.persistent_session_ids.lock().unwrap().insert(0, "uuid-stale".into());
            app.bridge = Some(ctrl.clone());

            apply_sessions_list_result(app, &json!({ "sessions": [] }), cx);
            assert!(
                ctrl.session_list_cache.lock().unwrap().is_empty(),
                "empty sessions.list must clear session_list_cache so saved sessions are not hidden"
            );
            assert!(ctrl.persistent_session_ids.lock().unwrap().is_empty());
        });
    }

    #[gpui_kit::test]
    fn disconnect_preserves_focused_session_path_and_clears_stale_cache(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            let ctrl = Arc::new(BridgeController::new());
            app.bridge = Some(ctrl.clone());
            apply_sessions_list_result(
                app,
                &json!({
                    "sessions": [
                        {
                            "activeSessionId": "act-keep-1",
                            "sessionId": "uuid-keep-1",
                            "sessionName": "My Active Session",
                            "sessionFile": "C:/sessions/my-active.jsonl",
                            "cwd": "C:/work",
                            "lifecycle": "recovering"
                        }
                    ]
                }),
                cx,
            );
            assert!(ctrl.is_session_recovering("act-keep-1"));
            assert_eq!(ctrl.get_last_focused_session_path().as_deref(), Some("C:/sessions/my-active.jsonl"));

            handle_bridge_disconnect(app, Some("pipe closed"));
            assert!(
                ctrl.session_list_cache.lock().unwrap().is_empty(),
                "disconnect must clear session_list_cache"
            );
            assert_eq!(
                ctrl.get_last_focused_session_path().as_deref(),
                Some("C:/sessions/my-active.jsonl"),
                "disconnect must preserve last focused sessionPath for reconnect"
            );
        });
    }

    #[gpui_kit::test]
    fn reconnect_focuses_session_matching_preserved_session_path(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            let ctrl = Arc::new(BridgeController::new());
            ctrl.set_last_focused_session_path(Some("C:/sessions/target.jsonl".into()));
            app.bridge = Some(ctrl.clone());
            app.active_session_id = Some("act-old-gone".into());

            // Simulate reconnect where daemon assigned brand-new activeSessionIds and target is at index 1.
            apply_sessions_list_result(
                app,
                &json!({
                    "sessions": [
                        {
                            "activeSessionId": "act-other-new",
                            "sessionFile": "C:/sessions/other.jsonl",
                            "sessionName": "Other"
                        },
                        {
                            "activeSessionId": "act-target-new",
                            "sessionFile": "c:\\sessions\\target.jsonl",
                            "sessionName": "Target"
                        }
                    ]
                }),
                cx,
            );
            assert_eq!(app.focus_agent_idx, 1, "reconnect must restore focus to matching sessionFile");
            assert_eq!(app.active_session_id.as_deref(), Some("act-target-new"));
        });
    }

    #[cfg(feature = "test-support")]
    #[gpui_kit::test]
    fn sidebar_session_open_failure_clears_optimistic_notice_and_surfaces_error(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            app.sessions = vec![AgentSessionData::new_pending("active-0", "C:/work")];
            let saved_path = r"C:\work\savedroken-session.jsonl";
            crate::components::sidebar::test_seed_saved_session_for_test(saved_path, "Broken Saved");
            crate::components::sidebar::open_saved_session_path_for_test(app, saved_path, cx);
            assert!(
                crate::components::sidebar::optimistic_saved_open_notice().is_some(),
                "precondition: optimistic notice published"
            );

            handle_sidebar_session_open_failure(app, "session file corrupted".into());

            assert!(
                crate::components::sidebar::optimistic_saved_open_notice().is_none(),
                "failed open must clear OPTIMISTIC_SAVED_OPEN_NOTICE"
            );
            assert!(
                app.gui_toasts.iter().any(|t| t.level == "error" && t.message.contains("session file corrupted")),
                "failed open must surface error toast"
            );
            let loading = app.session_loading.as_ref().expect("failed open must populate session_loading error state");
            assert_eq!(loading.target_label, "Broken Saved");
            assert_eq!(loading.error.as_deref(), Some("session file corrupted"));
        });
    }

    #[gpui_kit::test]
    fn agent_abort_error_response_surfaces_toast(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, _| {
            assert!(!handle_agent_abort_rpc_response(app, true, &json!({ "aborted": true }), None));
            assert!(app.gui_toasts.is_empty());

            assert!(handle_agent_abort_rpc_response(app, false, &json!({}), Some("worker recovering")));
            assert!(app.gui_toasts.iter().any(|t| t.level == "error" && t.message.contains("worker recovering")));

            app.gui_toasts.clear();
            assert!(handle_agent_abort_rpc_response(app, true, &json!({ "error": "abort rejected" }), None));
            assert!(app.gui_toasts.iter().any(|t| t.level == "error" && t.message.contains("abort rejected")));
        });
    }

    #[test]
    fn reconcile_assistant_message_replaces_garbled_blocks_and_duplicate_end_keeps_one_block() {
        let skey = "sess-reconcile-pure-1";
        crate::protocol::clear_session_protocol_state(skey);
        reset_stream_open_block(skey);

        let mut session = AgentSessionData::new_pending("reconcile-pure", "C:/tmp");
        let lookup = SessionLookup::default();

        // Seed an earlier turn + CodeCell that must never be modified.
        session.blocks.push(Block::UserText {
            text: "Question 1".into(),
            time: "10:00".into(),
        });
        session.blocks.push(Block::AssistantText {
            text: "Earlier clean answer".into(),
        });
        session.blocks.push(Block::CodeCell {
            code: "print(1)".into(),
            status: "ok".into(),
            duration: "0.1s".into(),
            stdout: "1\n".into(),
            result: String::new(),
            stderr: String::new(),
            internal_tools: Vec::new(),
            persistent_vars: Vec::new(),
        });

        // Start a new assistant turn with garbled thinking + split/garbled text blocks.
        let u_start = convert_session_event_for(
            &json!({ "type": "message_start", "message": { "role": "assistant", "content": [] } }),
            Some(skey),
        );
        apply_protocol_updates(skey, &mut session, u_start, &lookup);

        let u_th = convert_session_event_for(
            &json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "garb garb thinking" }
            }),
            Some(skey),
        );
        apply_protocol_updates(skey, &mut session, u_th, &lookup);

        let u_t1 = convert_session_event_for(
            &json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "Hel Hel " }
            }),
            Some(skey),
        );
        apply_protocol_updates(skey, &mut session, u_t1, &lookup);

        // Simulate split AssistantText block inside the same turn (e.g. contentIndex jump).
        let u_t2 = convert_session_event_for(
            &json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 2, "delta": "worl" }
            }),
            Some(skey),
        );
        apply_protocol_updates(skey, &mut session, u_t2, &lookup);

        let end_ev = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "timestamp": 1700000123u64,
                "stopReason": "stop",
                "content": [
                    { "type": "thinking", "thinking": "Clean final thinking" },
                    { "type": "text", "text": "Hello world!" }
                ]
            }
        });
        let u_end = convert_session_event_for(&end_ev, Some(skey));
        apply_protocol_updates(skey, &mut session, u_end, &lookup);

        // Duplicate message_end right after must emit nothing and leave exact 1 clean block for Turn 2.
        let u_end_dup = convert_session_event_for(&end_ev, Some(skey));
        assert!(u_end_dup.is_empty(), "duplicate message_end must return empty vec");
        apply_protocol_updates(skey, &mut session, u_end_dup, &lookup);

        let thinkings: Vec<&str> = session
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Thinking { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let texts: Vec<&str> = session
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::AssistantText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let cells: Vec<&str> = session
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeCell { code, .. } => Some(code.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(thinkings, vec!["Clean final thinking"]);
        assert_eq!(texts, vec!["Earlier clean answer", "Hello world!"]);
        assert_eq!(cells, vec!["print(1)"]);

        crate::protocol::clear_session_protocol_state(skey);
        reset_stream_open_block(skey);
    }

    #[test]
    fn realtime_lane_and_kernel_code_preview_helpers() {
        let queue_ev = BridgeEvent::Notification {
            event: "session.event".into(),
            session_id: Some("act-q".into()),
            data: json!({ "type": "session_action_update", "actions": { "queuedCount": 2 } }),
        };
        assert!(is_realtime_stream_event(&queue_ev));

        let kernel_ev = BridgeEvent::Notification {
            event: "python.kernel_status".into(),
            session_id: Some("act-q".into()),
            data: json!({ "state": "executing", "busy": true }),
        };
        assert!(is_realtime_stream_event(&kernel_ev));

        assert_eq!(
            compact_kernel_code_preview(Some("  x = 1\n\tprint(x)  ")),
            Some("x = 1 print(x)".to_string())
        );
        assert_eq!(compact_kernel_code_preview(Some("   \n\t  ")), None);
        let long_utf8 = "中".repeat(200);
        let preview = compact_kernel_code_preview(Some(&long_utf8)).unwrap();
        assert!(preview.chars().count() <= 160);
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn rename_slash_alias_resolves_to_canonical_name_command() {
        assert_eq!(crate::protocol::resolve_builtin_slash_name("rename"), Some("name"));
        assert_eq!(crate::protocol::resolve_builtin_slash_name("/rename"), Some("name"));
        let action = crate::protocol::map_slash_command("/rename My New Title", "My New Title");
        match action {
            crate::protocol::SlashAction::RpcMethod { method, params } => {
                assert_eq!(method, "daemon.set_session_name");
                assert_eq!(params.get("name").and_then(Value::as_str), Some("My New Title"));
            }
            other => panic!("expected RpcMethod daemon.set_session_name, got {:?}", other),
        }
    }

    fn setup_gpui(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
    }

    #[gpui_kit::test]
    fn forked_session_code_blocks_and_history_never_leak_into_old_session(cx: &mut gpui_kit::TestAppContext) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            let initial_list = json!({
                "activeSessionId": "act-old",
                "sessions": [{
                    "activeSessionId": "act-old",
                    "sessionId": "psid-old",
                    "sessionFile": "C:/sessions/old.jsonl",
                    "name": "Old Session",
                    "cwd": "C:/work",
                    "runtimeKind": "top-level",
                    "rlmDepth": 0,
                    "messageCount": 2
                }]
            });
            apply_sessions_list_result(app, &initial_list, cx);
            apply_history_payload_to_slot(app, 0, &json!({
                "activeSessionId": "act-old",
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "old question" }] },
                    { "role": "assistant", "content": [{ "type": "text", "text": "old answer" }] }
                ]
            }));
            app.sessions[0].set_context_percent(Some(20.0));
            app.history_loaded_sids.insert("act-old".into());

            // An event for an unlisted forked session arriving BEFORE sessions.list must NEVER dump
            // its CodeCell into Slot 0 (the old session).
            let early_fork_tool = json!({
                "activeSessionId": "act-unlisted-fork",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_start",
                    "toolCallId": "tc-unlisted-1",
                    "toolName": "ipython",
                    "args": { "code": "print('must-not-leak')" }
                }
            });
            assert!(!apply_session_stream_event(app, &early_fork_tool, Some("act-unlisted-fork")));
            assert!(
                !app.sessions[0].blocks.iter().any(|b| matches!(b, Block::CodeCell { code, .. } if code.contains("must-not-leak"))),
                "unlisted forked session code cell must never fall back into Slot 0"
            );

            // Now sessions.list reports BOTH the old session and the newly forked top-level session.
            let forked_list = json!({
                "activeSessionId": "act-fork",
                "sessions": [
                    {
                        "activeSessionId": "act-old",
                        "sessionId": "psid-old",
                        "sessionFile": "C:/sessions/old.jsonl",
                        "name": "Old Session",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0,
                        "messageCount": 2
                    },
                    {
                        "activeSessionId": "act-fork",
                        "sessionId": "psid-fork",
                        "sessionFile": "C:/sessions/fork.jsonl",
                        "parentSessionPath": "C:/sessions/old.jsonl",
                        "name": "Forked Session",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0,
                        "messageCount": 2
                    }
                ]
            });
            app.pending_focus_sid = Some("act-fork".into());
            apply_sessions_list_result(app, &forked_list, cx);

            assert_eq!(app.sessions.len(), 2);
            assert_eq!(app.sessions[1].role, AgentRole::Root, "forked top-level session must remain a peer root");
            assert_eq!(app.sessions[1].parent_idx, None);
            assert_eq!(app.focus_agent_idx, 1);

            // Load forked session history and context percent.
            apply_history_payload_to_slot(app, 1, &json!({
                "activeSessionId": "act-fork",
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "old question" }] },
                    { "role": "assistant", "content": [{ "type": "text", "text": "old answer" }] }
                ]
            }));
            app.sessions[1].set_context_percent(Some(22.0));
            assert_eq!(app.sessions[1].blocks.len(), 2);
            assert_eq!(app.sessions[1].ctx_percent, Some(22));

            // Stream ipython CodeCell + user_python CodeCell in the forked session (Slot 1).
            let tool_start = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_start",
                    "toolCallId": "tc-fork-1",
                    "toolName": "ipython",
                    "args": { "code": "ans = 40 + 2
print(ans)" }
                }
            });
            let tool_upd = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_update",
                    "toolCallId": "tc-fork-1",
                    "toolName": "ipython",
                    "partialResult": { "details": { "stdout": "42
" } }
                }
            });
            let tool_end = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_end",
                    "toolCallId": "tc-fork-1",
                    "toolName": "ipython",
                    "isError": false,
                    "result": { "content": [{ "type": "text", "text": "42
" }], "details": { "stdout": "42
", "status": "ok", "durationMs": 12 } }
                }
            });
            let py_start = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": { "type": "user_python_start", "runId": "run-fork-1", "code": "print('direct-py')" }
            });
            let py_out = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": { "type": "user_python_output", "runId": "run-fork-1", "name": "stdout", "chunk": "direct-py
" }
            });
            let py_end = json!({
                "activeSessionId": "act-fork",
                "type": "session_event",
                "event": { "type": "user_python_end", "runId": "run-fork-1", "result": { "stdout": "direct-py
", "status": "ok" } }
            });

            assert!(apply_session_stream_event(app, &tool_start, Some("act-fork")));
            assert!(apply_session_stream_event(app, &tool_upd, Some("act-fork")));
            assert!(apply_session_stream_event(app, &tool_end, Some("act-fork")));
            assert!(apply_session_stream_event(app, &py_start, Some("act-fork")));
            assert!(apply_session_stream_event(app, &py_out, Some("act-fork")));
            assert!(apply_session_stream_event(app, &py_end, Some("act-fork")));

            let fork_cells: Vec<String> = app.sessions[1].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { code, .. } => Some(code.clone()),
                _ => None,
            }).collect();
            let old_cells: Vec<String> = app.sessions[0].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { code, .. } => Some(code.clone()),
                _ => None,
            }).collect();

            assert_eq!(fork_cells, vec!["ans = 40 + 2
print(ans)".to_string(), "print('direct-py')".to_string()]);
            assert!(old_cells.is_empty(), "old session must receive zero code blocks from forked session, got {old_cells:?}");

            // Old session remains independently usable.
            let old_tool = json!({
                "activeSessionId": "act-old",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_start",
                    "toolCallId": "tc-old-new",
                    "toolName": "ipython",
                    "args": { "code": "print('old-only')" }
                }
            });
            assert!(apply_session_stream_event(app, &old_tool, Some("act-old")));
            let old_cells_after: Vec<String> = app.sessions[0].blocks.iter().filter_map(|b| match b {
                Block::CodeCell { code, .. } => Some(code.clone()),
                _ => None,
            }).collect();
            assert_eq!(old_cells_after, vec!["print('old-only')".to_string()]);
            assert_eq!(
                app.sessions[1].blocks.iter().filter(|b| matches!(b, Block::CodeCell { .. })).count(),
                2,
                "old session code cell must never leak into forked session"
            );
        });
    }

    #[gpui_kit::test]
    fn inplace_fork_prunes_stale_aliases_and_isolates_reopened_old_session(cx: &mut gpui_kit::TestAppContext) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);

            // Step 1: Old session active at Slot 0 under act-A / psid-old.
            let before_fork = json!({
                "activeSessionId": "act-A",
                "sessions": [{
                    "activeSessionId": "act-A",
                    "sessionId": "psid-old",
                    "sessionFile": "C:/sessions/old.jsonl",
                    "name": "Original",
                    "cwd": "C:/work",
                    "runtimeKind": "top-level",
                    "rlmDepth": 0
                }]
            });
            apply_sessions_list_result(app, &before_fork, cx);
            app.sessions[0].blocks.push(Block::UserText { text: "old-turn".into(), time: "10:00".into() });
            app.sessions[0].set_context_percent(Some(45.0));
            app.history_loaded_sids.insert("act-A".into());

            // Step 2: In-place fork replaces act-A with psid-fork / fork.jsonl.
            let after_inplace_fork = json!({
                "activeSessionId": "act-A",
                "sessions": [{
                    "activeSessionId": "act-A",
                    "sessionId": "psid-fork",
                    "sessionFile": "C:/sessions/fork.jsonl",
                    "parentSessionPath": "C:/sessions/old.jsonl",
                    "name": "Forked",
                    "cwd": "C:/work",
                    "runtimeKind": "top-level",
                    "rlmDepth": 0
                }]
            });
            apply_sessions_list_result(app, &after_inplace_fork, cx);

            // Old blocks & context must NOT be erroneously carried over across persistent sessionId change,
            // history_loaded_sids must be cleared for reload, and stale alias psid-old -> act-A must be gone.
            assert!(app.sessions[0].blocks.is_empty(), "in-place fork must not carry over old session blocks");
            assert_eq!(app.sessions[0].ctx_percent, None);
            assert!(!app.history_loaded_sids.contains("act-A"));
            {
                let aliases = ctrl.session_alias_ids.lock().unwrap();
                assert!(!aliases.contains_key("psid-old"), "stale psid-old alias must be pruned after in-place fork");
                assert_eq!(aliases.get("psid-fork").map(String::as_str), Some("act-A"));
            }

            // Step 3: User reopens the old session file as act-old-reopened (Slot 0), while forked act-A moves to Slot 1.
            // Even if a stray cross-alias existed before sessions.list, apply_sessions_list_result must purge it.
            ctrl.session_alias_ids.lock().unwrap().insert("act-old-reopened".into(), "act-A".into());
            let both_open = json!({
                "activeSessionId": "act-A",
                "sessions": [
                    {
                        "activeSessionId": "act-old-reopened",
                        "sessionId": "psid-old",
                        "sessionFile": "C:/sessions/old.jsonl",
                        "name": "Original",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0
                    },
                    {
                        "activeSessionId": "act-A",
                        "sessionId": "psid-fork",
                        "sessionFile": "C:/sessions/fork.jsonl",
                        "parentSessionPath": "C:/sessions/old.jsonl",
                        "name": "Forked",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0
                    }
                ]
            });
            apply_sessions_list_result(app, &both_open, cx);

            assert_eq!(session_index_by_sid(app, "act-old-reopened"), Some(0));
            assert_eq!(session_index_by_sid(app, "psid-old"), Some(0));
            assert_eq!(session_index_by_sid(app, "act-A"), Some(1));
            assert_eq!(session_index_by_sid(app, "psid-fork"), Some(1));

            // Code block in forked session (act-A / Slot 1) must land strictly on Slot 1, never Slot 0.
            let fork_cell = json!({
                "activeSessionId": "act-A",
                "type": "session_event",
                "event": {
                    "type": "tool_execution_start",
                    "toolCallId": "tc-after-reopen",
                    "toolName": "ipython",
                    "args": { "code": "print('slot1-only')" }
                }
            });
            assert!(apply_session_stream_event(app, &fork_cell, Some("act-A")));
            assert!(
                app.sessions[1].blocks.iter().any(|b| matches!(b, Block::CodeCell { code, .. } if code == "print('slot1-only')")),
                "forked session code block must render in Slot 1"
            );
            assert!(
                app.sessions[0].blocks.is_empty(),
                "reopened old session (Slot 0) must not receive forked session's code block"
            );
        });
    }

    #[gpui_kit::test]
    fn pending_python_cell_resolves_by_session_id_after_slot_reorder(cx: &mut gpui_kit::TestAppContext) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            let before_reorder = json!({
                "activeSessionId": "act-fork",
                "sessions": [{
                    "activeSessionId": "act-fork",
                    "sessionId": "psid-fork",
                    "sessionFile": "C:/sessions/fork.jsonl",
                    "name": "Fork",
                    "cwd": "C:/work",
                    "runtimeKind": "top-level",
                    "rlmDepth": 0
                }]
            });
            apply_sessions_list_result(app, &before_reorder, cx);
            app.sessions[0].blocks.push(Block::CodeCell {
                code: "print('reordered')".into(),
                status: "running".into(),
                duration: "...".into(),
                stdout: String::new(),
                result: String::new(),
                stderr: String::new(),
                internal_tools: Vec::new(),
                persistent_vars: Vec::new(),
            });
            ctrl.pending_cells.lock().unwrap().insert(
                "req-py-1".into(),
                PendingCell {
                    session_idx: 0,
                    session_id: Some("act-fork".into()),
                    started: Instant::now() - Duration::from_secs(120),
                    timeout: Duration::from_secs(1),
                    code: "print('reordered')".into(),
                },
            );

            // Reorder: act-old takes Slot 0, act-fork moves to Slot 1.
            let after_reorder = json!({
                "activeSessionId": "act-fork",
                "sessions": [
                    {
                        "activeSessionId": "act-old",
                        "sessionId": "psid-old",
                        "sessionFile": "C:/sessions/old.jsonl",
                        "name": "Old",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0
                    },
                    {
                        "activeSessionId": "act-fork",
                        "sessionId": "psid-fork",
                        "sessionFile": "C:/sessions/fork.jsonl",
                        "name": "Fork",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0
                    }
                ]
            });
            apply_sessions_list_result(app, &after_reorder, cx);

            // Pumping expires the pending cell -> must update Slot 1 (act-fork), never Slot 0 (act-old).
            assert!(pump_bridge_events(app, cx));
            assert!(app.sessions[0].blocks.is_empty(), "Slot 0 (old session) must remain untouched");
            assert!(
                app.sessions[1].blocks.iter().any(|b| matches!(b, Block::CodeCell { code, status, .. } if code == "print('reordered')" && status == "error")),
                "Slot 1 (forked session) must receive the pending cell update after reorder"
            );
        });
    }

    #[gpui_kit::test]
    fn pump_fork_response_history_stats_and_interleaved_deltas_and_code_cells_stay_isolated(cx: &mut gpui_kit::TestAppContext) {
        setup_gpui(cx);
        let (tx, rx) = std::sync::mpsc::channel();
        let client = Arc::new(BridgeClient::new_for_channel_test(rx));
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            apply_sessions_list_result(
                app,
                &json!({
                    "activeSessionId": "act-old",
                    "sessions": [{
                        "activeSessionId": "act-old",
                        "sessionId": "psid-old",
                        "sessionFile": "C:/sessions/old.jsonl",
                        "name": "Old Session",
                        "cwd": "C:/work",
                        "runtimeKind": "top-level",
                        "rlmDepth": 0
                    }]
                }),
                cx,
            );
            apply_history_payload_to_slot(
                app,
                0,
                &json!({
                    "activeSessionId": "act-old",
                    "messages": [{ "role": "user", "content": [{ "type": "text", "text": "initial prompt" }] }]
                }),
            );
            app.sessions[0].set_context_percent(Some(15.0));

            // 1. session.fork:0 response arrives with the new forked session's distinct activeSessionId/sessionId.
            ctrl.pending_ops.lock().unwrap().insert("rpc-fork-1".into(), "session.fork:0".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-fork-1".into(),
                ok: true,
                result: json!({
                    "activeSessionId": "act-fork",
                    "sessionId": "psid-fork",
                    "sessionPath": "C:/sessions/fork.jsonl",
                    "forkedFrom": "C:/sessions/old.jsonl"
                }),
                error: None,
            }).unwrap();

            // 2. sessions.list.refresh arrives containing both Old (Slot 0) and Forked (Slot 1).
            ctrl.pending_ops.lock().unwrap().insert("rpc-list-1".into(), "sessions.list.refresh".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-list-1".into(),
                ok: true,
                result: json!({
                    "activeSessionId": "act-fork",
                    "sessions": [
                        {
                            "activeSessionId": "act-old",
                            "sessionId": "psid-old",
                            "sessionFile": "C:/sessions/old.jsonl",
                            "name": "Old Session",
                            "cwd": "C:/work",
                            "runtimeKind": "top-level",
                            "rlmDepth": 0,
                            "messageCount": 1
                        },
                        {
                            "activeSessionId": "act-fork",
                            "sessionId": "psid-fork",
                            "sessionFile": "C:/sessions/fork.jsonl",
                            "parentSessionPath": "C:/sessions/old.jsonl",
                            "name": "Forked Session",
                            "cwd": "C:/work",
                            "runtimeKind": "top-level",
                            "rlmDepth": 0,
                            "messageCount": 2
                        }
                    ]
                }),
                error: None,
            }).unwrap();

            // 3. history:act-fork and stats:act-fork arrive through the real pump pipeline.
            ctrl.pending_ops.lock().unwrap().insert("rpc-hist-1".into(), "history:act-fork".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-hist-1".into(),
                ok: true,
                result: json!({
                    "activeSessionId": "act-fork",
                    "messages": [
                        { "role": "user", "content": [{ "type": "text", "text": "initial prompt" }] },
                        { "role": "assistant", "content": [{ "type": "text", "text": "copied context reply" }] }
                    ]
                }),
                error: None,
            }).unwrap();
            ctrl.pending_ops.lock().unwrap().insert("rpc-stats-1".into(), "stats:act-fork".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-stats-1".into(),
                ok: true,
                result: json!({
                    "activeSessionId": "act-fork",
                    "contextPercent": 28.0,
                    "contextWindow": 128000,
                    "isStreaming": false
                }),
                error: None,
            }).unwrap();

            // 4. Interleaved text delta (fast path) + ipython tool execution (full path) for act-fork.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some("act-fork".into()),
                data: json!({
                    "activeSessionId": "act-fork",
                    "type": "session_event",
                    "event": {
                        "type": "message_start",
                        "message": { "role": "assistant", "content": [] }
                    }
                }),
            }).unwrap();
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some("act-fork".into()),
                data: json!({
                    "activeSessionId": "act-fork",
                    "type": "session_event",
                    "event": {
                        "type": "message_update",
                        "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "Running code in fork." }
                    }
                }),
            }).unwrap();
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some("act-fork".into()),
                data: json!({
                    "activeSessionId": "act-fork",
                    "type": "session_event",
                    "event": {
                        "type": "tool_execution_start",
                        "toolCallId": "tc-pump-fork-1",
                        "toolName": "ipython",
                        "args": { "code": "print('fork-pumped')" }
                    }
                }),
            }).unwrap();
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some("act-fork".into()),
                data: json!({
                    "activeSessionId": "act-fork",
                    "type": "session_event",
                    "event": {
                        "type": "tool_execution_end",
                        "toolCallId": "tc-pump-fork-1",
                        "toolName": "ipython",
                        "isError": false,
                        "result": { "content": [{ "type": "text", "text": "fork-pumped
" }], "details": { "stdout": "fork-pumped
", "status": "ok", "durationMs": 5 } }
                    }
                }),
            }).unwrap();

            assert!(pump_bridge_events(app, cx));

            assert_eq!(app.sessions.len(), 2);
            assert_eq!(app.focus_agent_idx, 1);
            assert_eq!(app.sessions[0].ctx_percent, Some(15));
            assert_eq!(app.sessions[1].ctx_percent, Some(28), "forked session must display its own context percent");
            assert!(
                app.sessions[1].blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text.contains("copied context reply"))),
                "forked session must display its copied history"
            );
            assert!(
                app.sessions[1].blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text.contains("Running code in fork."))),
                "forked session must display its streamed text"
            );
            assert!(
                app.sessions[1].blocks.iter().any(|b| matches!(b, Block::CodeCell { code, stdout, status, .. } if code == "print('fork-pumped')" && stdout.contains("fork-pumped") && status == "ok")),
                "forked session must render its own CodeCell"
            );
            assert!(
                !app.sessions[0].blocks.iter().any(|b| matches!(b, Block::CodeCell { .. })),
                "old session must NEVER receive forked session's CodeCell"
            );
            assert_eq!(app.sessions[0].blocks.len(), 1, "old session history must stay untouched");
        });
    }

    #[test]
    fn desktop_kernel_env_sets_venv_and_clears_python_unless_opted_in() {
        let tmp = std::env::temp_dir().join(format!(
            "pa-desktop-kernel-env-test-{}",
            std::process::id()
        ));
        let kernel_venv = tmp.join("kernel-venv");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(kernel_venv.join("bin")).unwrap();
        std::fs::create_dir_all(kernel_venv.join("Scripts")).unwrap();
        // Simulate an already-bootstrapped venv with python binaries present on disk.
        std::fs::write(kernel_venv.join("bin").join("python"), b"").unwrap();
        std::fs::write(kernel_venv.join("bin").join("python3"), b"").unwrap();
        std::fs::write(kernel_venv.join("Scripts").join("python.exe"), b"").unwrap();

        let env_map = |cmd: &Command| -> HashMap<String, Option<String>> {
            cmd.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|val| val.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };

        // Default: PRIME_AGENT_KERNEL_VENV is exported; PRIME_AGENT_KERNEL_PYTHON is explicitly removed.
        let mut cmd_default = Command::new("node");
        apply_desktop_kernel_env(&mut cmd_default, &kernel_venv, None);
        let envs_default = env_map(&cmd_default);
        assert_eq!(
            envs_default.get("PRIME_AGENT_KERNEL_VENV"),
            Some(&Some(kernel_venv.to_string_lossy().into_owned()))
        );
        assert_eq!(envs_default.get("PRIME_AGENT_KERNEL_PYTHON"), Some(&None));

        // Whitespace-only PA_KERNEL_PYTHON is treated as unset.
        let mut cmd_blank = Command::new("node");
        apply_desktop_kernel_env(&mut cmd_blank, &kernel_venv, Some("   \t "));
        let envs_blank = env_map(&cmd_blank);
        assert_eq!(envs_blank.get("PRIME_AGENT_KERNEL_PYTHON"), Some(&None));

        // Explicit non-empty PA_KERNEL_PYTHON opt-in is trimmed and forwarded.
        let mut cmd_opt_in = Command::new("node");
        apply_desktop_kernel_env(&mut cmd_opt_in, &kernel_venv, Some("  /opt/custom/python3.11  "));
        let envs_opt_in = env_map(&cmd_opt_in);
        assert_eq!(
            envs_opt_in.get("PRIME_AGENT_KERNEL_VENV"),
            Some(&Some(kernel_venv.to_string_lossy().into_owned()))
        );
        assert_eq!(
            envs_opt_in.get("PRIME_AGENT_KERNEL_PYTHON"),
            Some(&Some("/opt/custom/python3.11".to_string()))
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[gpui_kit::test]
    fn session_import_rpc_response_pumped_end_to_end(cx: &mut gpui_kit::TestAppContext) {
        setup_gpui(cx);
        let (tx, rx) = std::sync::mpsc::channel();
        let client = Arc::new(BridgeClient::new_for_channel_test(rx));
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            app.gui_toasts.clear();
            crate::components::sidebar::mark_saved_sessions_cache_fresh_for_test();
            crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);

            // 1. Success response pumped for session.import:<inputPath>
            ctrl.pending_ops
                .lock()
                .unwrap()
                .insert("rpc-import-ok".into(), "session.import:C:/tmp/bundle.prime-session".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-import-ok".into(),
                ok: true,
                result: json!({
                    "ok": true,
                    "sessionId": "sid-imported-99",
                    "sessionPath": "C:/sessions/imported-99.jsonl",
                    "cwd": "C:/work/imported-proj",
                    "sessionName": "Imported Bundle Chat",
                    "subagentCount": 1,
                    "restoredKernelState": false,
                    "warnings": ["Remapped parent cwd"]
                }),
                error: None,
            })
            .unwrap();

            assert!(pump_bridge_events(app, cx), "session.import response must mark events changed");
            assert!(
                crate::components::sidebar::is_saved_sessions_cache_invalidated_for_test(),
                "pumped session.import success must invalidate saved sessions cache"
            );
            assert_eq!(
                crate::components::session_manager_modal::optimistic_sidebar_selected_for_test().as_deref(),
                Some("C:/sessions/imported-99.jsonl")
            );
            let ok_toast = app.gui_toasts.last().expect("import success toast");
            assert_eq!(ok_toast.level, "info");
            assert!(ok_toast.message.contains("Imported Bundle Chat"), "got: {}", ok_toast.message);
            assert!(ok_toast.message.contains("+1 subagent"), "got: {}", ok_toast.message);
            assert!(ok_toast.message.contains("Remapped parent cwd"), "got: {}", ok_toast.message);

            // 2. Error response pumped for session.import:<inputPath>
            ctrl.pending_ops
                .lock()
                .unwrap()
                .insert("rpc-import-err".into(), "session.import:C:/tmp/bad.prime-session".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-import-err".into(),
                ok: false,
                result: json!({}),
                error: Some("invalid manifest version".into()),
            })
            .unwrap();

            assert!(pump_bridge_events(app, cx), "session.import error response must mark events changed");
            let err_toast = app.gui_toasts.last().expect("import error toast");
            assert_eq!(err_toast.level, "error");
            assert!(
                err_toast.message.contains("Session import failed: invalid manifest version"),
                "got: {}",
                err_toast.message
            );
        });
    }

    #[gpui_kit::test]
    fn session_resynced_after_python_tool_preserves_history_and_reconciles_dropped_cell(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let (tx, rx) = std::sync::mpsc::channel();
        let client = Arc::new(BridgeClient::new_for_channel_test(rx));
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            app.bridge = Some(ctrl_c);
            app.sessions = vec![AgentSessionData::new_pending("xdcli-works", "C:/work")];
            app.sessions[0].status = AgentStatus::Running;
            app.sessions[0].ctx_percent = Some(42);
            app.sessions[0].ctx_label = "42%".into();
            app.sessions[0].thinking_level = Some("high".into());
            app.sessions[0].blocks = vec![
                Block::UserText { text: "Historical user question".into(), time: "10:00".into() },
                Block::AssistantText { text: "Historical assistant answer".into() },
                Block::CodeCell {
                    code: "print('hello from python')".into(),
                    status: "ok".into(),
                    duration: "120ms".into(),
                    result: String::new(),
                    stdout: "hello from python\n".into(),
                    stderr: String::new(),
                    persistent_vars: vec![],
                    internal_tools: vec![],
                },
            ];
            app.focus_agent_idx = 0;
            app.active_session_id = Some("act-py".into());
            app.session_id_to_index.insert("act-py".into(), 0);
            app.session_id_to_index.insert("ps-py-1".into(), 0);
            app.history_loaded_sids.insert("act-py".into());
            ctrl.session_ids.lock().unwrap().insert(0, "act-py".into());
            ctrl.persistent_session_ids.lock().unwrap().insert(0, "ps-py-1".into());

            // 1. Mid-turn `session.resynced` right after a Python cell finishes must NEVER clear
            //    historical blocks, status, context percentage, or thinking level.
            tx.send(BridgeEvent::Notification {
                event: "session.resynced".into(),
                session_id: Some("act-py".into()),
                data: json!({
                    "activeSessionId": "act-py",
                    "type": "session_resynced",
                    "isStreaming": true,
                    "state": {
                        "activeSessionId": "act-py",
                        "sessionId": "ps-py-1",
                        "isStreaming": true,
                    }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].blocks.len(), 3, "session.resynced must never wipe history blocks");
            assert_eq!(app.sessions[0].status, AgentStatus::Running, "must stay Running during mid-turn resync");
            assert_eq!(app.sessions[0].ctx_percent, Some(42), "must preserve ctx_percent");
            assert_eq!(app.sessions[0].thinking_level.as_deref(), Some("high"), "must preserve thinking_level");

            // 2. Backward-compat: legacy `session.replaced` wrapping `type == "session_resynced"` for
            //    the SAME persistent sessionId must also preserve all history blocks.
            tx.send(BridgeEvent::Notification {
                event: "session.replaced".into(),
                session_id: Some("act-py".into()),
                data: json!({
                    "activeSessionId": "act-py",
                    "type": "session_resynced",
                    "snapshot": {
                        "state": {
                            "activeSessionId": "act-py",
                            "sessionId": "ps-py-1",
                            "isStreaming": true,
                        }
                    }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].blocks.len(), 3, "legacy session_resynced frame must never wipe history blocks");
            assert_eq!(app.sessions[0].status, AgentStatus::Running);

            // 3. Dropped `tool_execution_end` mid-turn: a second cell is still `running`, and a live
            //    assistant Thinking block has already started streaming at the tail. Receiving the
            //    `resync_history:` response must reconcile the stuck `running` cell in-place WITHOUT
            //    dropping history or clobbering the live streaming tail.
            app.sessions[0].blocks.push(Block::CodeCell {
                code: "x = 2 + 2; print(x)".into(),
                status: "running".into(),
                duration: "...".into(),
                result: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                persistent_vars: vec![],
                internal_tools: vec![],
            });
            app.sessions[0].blocks.push(Block::Thinking {
                text: "Live streaming next reply...".into(),
            });

            ctrl.pending_ops
                .lock()
                .unwrap()
                .insert("rpc-resync-hist".into(), "resync_history:act-py".into());
            tx.send(BridgeEvent::Response {
                id: "rpc-resync-hist".into(),
                ok: true,
                result: json!({
                    "activeSessionId": "act-py",
                    "messages": [
                        { "role": "user", "content": [{ "type": "text", "text": "Historical user question" }] },
                        { "role": "assistant", "content": [{ "type": "text", "text": "Historical assistant answer" }, { "type": "toolCall", "id": "tc-1", "name": "ipython", "arguments": { "code": "print('hello from python')" } }] },
                        { "role": "toolResult", "toolCallId": "tc-1", "toolName": "ipython", "content": [{ "type": "text", "text": "hello from python\n" }], "details": { "durationMs": 120 } },
                        { "role": "assistant", "content": [{ "type": "toolCall", "id": "tc-2", "name": "ipython", "arguments": { "code": "x = 2 + 2; print(x)" } }] },
                        { "role": "toolResult", "toolCallId": "tc-2", "toolName": "ipython", "content": [{ "type": "text", "text": "4\n" }], "details": { "stdout": "4\n", "durationMs": 35 } }
                    ]
                }),
                error: None,
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].blocks.len(), 5, "all history + cells + live tail preserved");
            match &app.sessions[0].blocks[3] {
                Block::CodeCell { status, stdout, result, duration, .. } => {
                    assert_eq!(status, "ok", "stuck running cell must reconcile to ok");
                    assert!(
                        stdout.contains('4') || result.contains('4'),
                        "reconciled cell must contain output, got stdout={stdout:?} result={result:?}"
                    );
                    assert_ne!(duration, "...", "reconciled cell must carry final duration");
                }
                other => panic!("expected reconciled CodeCell at index 3, got {other:?}"),
            }
            match &app.sessions[0].blocks[4] {
                Block::Thinking { text } => assert_eq!(text, "Live streaming next reply..."),
                other => panic!("expected live streaming Thinking tail intact, got {other:?}"),
            }

            // 4. Genuine `session.replaced` with a DIFFERENT persistent sessionId MUST still clear old blocks.
            tx.send(BridgeEvent::Notification {
                event: "session.replaced".into(),
                session_id: Some("act-py".into()),
                data: json!({
                    "activeSessionId": "act-py",
                    "type": "session_replaced",
                    "state": {
                        "activeSessionId": "act-py",
                        "sessionId": "ps-py-new-session",
                        "isStreaming": false,
                    }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert!(app.sessions[0].blocks.is_empty(), "genuine session.replaced must clear old session blocks");
            assert_eq!(app.sessions[0].status, AgentStatus::Idle);
        });
    }

    #[test]
    fn release_bridge_controller_isolates_closed_window_from_reopened_controller() {
        let ctrl1_stop = Arc::new(AtomicBool::new(false));
        let ctrl1_pool = Arc::new(Mutex::new(Vec::<Child>::new()));
        let ctrl2_stop = Arc::new(AtomicBool::new(false));
        let ctrl2_pool = Arc::new(Mutex::new(Vec::<Child>::new()));

        register_active_bridge(&ctrl1_stop, &ctrl1_pool);
        register_active_bridge(&ctrl2_stop, &ctrl2_pool);

        // Window 1's controller releases after Window 2's controller is already active (macOS Dock reopen).
        let global_teardown_allowed = release_bridge_controller(&ctrl1_stop, &ctrl1_pool);
        assert!(
            !global_teardown_allowed,
            "releasing Window 1 controller must NOT trigger global gui-host teardown while Window 2 controller is active"
        );
        assert!(ctrl1_stop.load(Ordering::Acquire), "Window 1 controller stop flag must flip true");
        assert!(
            !ctrl2_stop.load(Ordering::Acquire),
            "Window 2 controller stop flag must remain false when Window 1 closes"
        );

        // Full app quit (`shutdown_bridge_children`) still stops every remaining active controller.
        shutdown_bridge_children();
        assert!(
            ctrl2_stop.load(Ordering::Acquire),
            "full shutdown_bridge_children must stop remaining Window 2 controller"
        );
    }

    #[gpui_kit::test]
    fn daemon_switch_resync_resets_caches_and_deduplicates_double_trigger(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let mut server = crate::ipc::test_server::TestIpcServer::bind_nonblocking("bs-dsw-dedup");
        let endpoint = server.endpoint().to_string();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let rec_t = received.clone();
        let stop_t = stop.clone();
        let join = std::thread::spawn(move || {
            let mut conn_opt = None;
            while !stop_t.load(Ordering::Acquire) {
                if conn_opt.is_none() {
                    if let Ok(Some(c)) = server.try_accept() {
                        conn_opt = Some(c);
                    }
                }
                if let Some(ref mut conn) = conn_opt {
                    let msgs = conn.try_read_json_lines();
                    if !msgs.is_empty() {
                        rec_t.lock().unwrap().extend(msgs);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let mut client_res = BridgeClient::connect(&endpoint);
        for _ in 0..40 {
            if client_res.is_ok() { break; }
            std::thread::sleep(Duration::from_millis(10));
            client_res = BridgeClient::connect(&endpoint);
        }
        let client = client_res.expect("connect test BridgeClient");
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, _cx| {
            app.bridge = Some(ctrl_c.clone());
            app.history_loaded_sids.insert("act-old".into());
            app.last_models_catalog_request = Some(Instant::now());
            ctrl_c.last_history_refresh.lock().unwrap().insert("act-old".into(), Instant::now());
            ctrl_c.persistent_session_ids.lock().unwrap().insert(0, "ps-old".into());
            ctrl_c.session_list_cache.lock().unwrap().insert("act-old".into(), json!({"activeSessionId": "act-old"}));
            ctrl_c.last_live_event_by_sid.lock().unwrap().insert("act-old".into(), Instant::now());
            PENDING_HISTORY_BY_SID.with(|m| {
                m.borrow_mut().insert(
                    "act-old".into(),
                    ("act-old".into(), "act-old".into(), json!({}), Instant::now()),
                );
            });
            crate::components::activity_status::on_session_activity_event(0, "agent_start", &json!({}));

            let switch_payload = json!({
                "socketPath": "/tmp/daemon-b.sock",
                "activeSessionId": "act-b1"
            });
            // 1. `daemon.switched` notification fires full cache reset + single `sessions.list`.
            trigger_daemon_switch_resync(app, Some(&switch_payload), false);
            assert!(app.history_loaded_sids.is_empty(), "history_loaded_sids must reset on daemon switch");
            assert!(app.last_models_catalog_request.is_none(), "last_models_catalog_request must reset");
            assert!(ctrl_c.last_history_refresh.lock().unwrap().is_empty(), "last_history_refresh must reset");
            assert!(ctrl_c.persistent_session_ids.lock().unwrap().is_empty(), "persistent_session_ids must reset");
            assert!(ctrl_c.session_list_cache.lock().unwrap().is_empty(), "session_list_cache must reset");
            assert!(ctrl_c.last_live_event_by_sid.lock().unwrap().is_empty(), "last_live_event_by_sid must reset");
            assert!(PENDING_HISTORY_BY_SID.with(|m| m.borrow().is_empty()), "PENDING_HISTORY_BY_SID must reset");
            assert!(crate::components::activity_status::activity_for_agent(0).is_none(), "activities must clear");

            // Simulate first sessions.list finishing so a duplicate trigger WOULD fire if not deduplicated.
            app.session_refresh_in_flight = false;

            // 2. Immediate `daemons.connect` RPC response for the same target is deduplicated.
            trigger_daemon_switch_resync(app, Some(&switch_payload), true);

            // 3. Standalone `daemons.connect` RPC response for a DIFFERENT daemon socket still triggers.
            let other_payload = json!({
                "socketPath": "/tmp/daemon-c.sock",
                "activeSessionId": "act-c1"
            });
            app.session_refresh_in_flight = false;
            trigger_daemon_switch_resync(app, Some(&other_payload), true);
        });

        // Wait briefly for socket writes to flush to recorder.
        for _ in 0..80 {
            let count = received
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.get("method").and_then(Value::as_str) == Some("sessions.list"))
                .count();
            if count >= 2 { break; }
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Release);
        let _ = join.join();

        let list_calls = received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("method").and_then(Value::as_str) == Some("sessions.list"))
            .count();
        assert_eq!(
            list_calls, 2,
            "expected exactly 2 sessions.list calls (1 for daemon-b + 1 for daemon-c, deduping rapid RPC echo)"
        );
    }

    #[gpui_kit::test]
    fn reconcile_running_cells_handles_user_python_and_dropped_starts_safely(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        entity.update(cx, |app, _cx| {
            let sid = "act-bug5";
            app.sessions = vec![AgentSessionData::new_pending("bug5", "C:/work")];
            app.sessions[0].status = AgentStatus::Running;
            app.session_id_to_index.insert(sid.into(), 0);
            app.history_loaded_sids.insert(sid.into());
            app.active_session_id = Some(sid.into());

            // Case 1: Live slot has a non-persisted `user_python` cell at index 0 BEFORE two agent cells
            // (cell 1 has toolCallId "tc-a" whose end event was dropped; cell 2 "tc-b" is still running).
            apply_user_python_start(&mut app.sessions[0].blocks, sid, "user_x = 1", "run-u1");
            finalize_user_python_cell(
                &mut app.sessions[0].blocks,
                sid,
                &json!({ "stdout": "user-out
", "status": "ok", "durationMs": 5 }),
                "run-u1",
            );
            apply_session_stream_event(
                app,
                &json!({
                    "activeSessionId": sid,
                    "type": "tool_execution_start",
                    "toolCallId": "tc-a",
                    "toolName": "ipython",
                    "args": { "code": "print('agent-a')" }
                }),
                Some(sid),
            );
            apply_session_stream_event(
                app,
                &json!({
                    "activeSessionId": sid,
                    "type": "tool_execution_start",
                    "toolCallId": "tc-b",
                    "toolName": "ipython",
                    "args": { "code": "print('agent-b-still-running')" }
                }),
                Some(sid),
            );
            assert_eq!(app.sessions[0].blocks.len(), 3);

            // History only persists agent cells (tc-a finished, tc-b still has no toolResult).
            let hist_case1 = json!({
                "activeSessionId": sid,
                "messages": [
                    { "role": "assistant", "content": [{ "type": "toolCall", "id": "tc-a", "name": "ipython", "arguments": { "code": "print('agent-a')" } }] },
                    { "role": "toolResult", "toolCallId": "tc-a", "toolName": "ipython", "content": [{ "type": "text", "text": "agent-a
" }], "details": { "stdout": "agent-a
", "durationMs": 22 } },
                    { "role": "assistant", "content": [{ "type": "toolCall", "id": "tc-b", "name": "ipython", "arguments": { "code": "print('agent-b-still-running')" } }] }
                ]
            });
            apply_history_payload_to_slot_inner(app, 0, &hist_case1, true);

            // Block 0 (user_python) must remain untouched; Block 1 (tc-a) reconciled to ok; Block 2 (tc-b) stays running!
            match &app.sessions[0].blocks[0] {
                Block::CodeCell { code, stdout, status, .. } => {
                    assert_eq!(code, "user_x = 1");
                    assert_eq!(status, "ok");
                    assert!(stdout.contains("user-out"));
                }
                other => panic!("expected user_python cell at 0, got {other:?}"),
            }
            match &app.sessions[0].blocks[1] {
                Block::CodeCell { code, stdout, status, .. } => {
                    assert_eq!(code, "print('agent-a')");
                    assert_eq!(status, "ok", "tc-a must reconcile via toolCallId identity despite user_python shift");
                    assert!(stdout.contains("agent-a"));
                }
                other => panic!("expected tc-a at 1, got {other:?}"),
            }
            match &app.sessions[0].blocks[2] {
                Block::CodeCell { code, status, stdout, .. } => {
                    assert_eq!(code, "print('agent-b-still-running')");
                    assert_eq!(status, "running", "still-running tc-b must NOT be corrupted by tc-a");
                    assert!(stdout.is_empty());
                }
                other => panic!("expected tc-b at 2, got {other:?}"),
            }

            // Case 2: Dropped earlier `tool_execution_start`: history has 2 cells (earlier completed cell A,
            // later still-running cell B), live only observed 1 unmapped running cell B with empty code.
            clear_session_live_tracking(sid);
            app.sessions[0].blocks = vec![Block::CodeCell {
                code: String::new(),
                status: "running".into(),
                duration: "...".into(),
                result: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                persistent_vars: vec![],
                internal_tools: vec![],
            }];
            apply_history_payload_to_slot_inner(app, 0, &hist_case1, true);
            match &app.sessions[0].blocks[0] {
                Block::CodeCell { status, stdout, .. } => {
                    assert_eq!(
                        status, "running",
                        "divergent cell counts with unmapped empty running cell must NOT steal earlier completed cell A"
                    );
                    assert!(stdout.is_empty());
                }
                other => panic!("expected still-running cell, got {other:?}"),
            }
        });
    }

    #[gpui_kit::test]
    fn resync_and_agent_end_history_fetches_bypass_900ms_cooldown(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let mut server = crate::ipc::test_server::TestIpcServer::bind_nonblocking("bs-bug6-hist");
        let endpoint = server.endpoint().to_string();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let rec_t = received.clone();
        let stop_t = stop.clone();
        let join = std::thread::spawn(move || {
            let mut conn_opt = None;
            while !stop_t.load(Ordering::Acquire) {
                if conn_opt.is_none() {
                    if let Ok(Some(c)) = server.try_accept() {
                        conn_opt = Some(c);
                    }
                }
                if let Some(ref mut conn) = conn_opt {
                    let msgs = conn.try_read_json_lines();
                    if !msgs.is_empty() {
                        rec_t.lock().unwrap().extend(msgs);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let mut client_res = BridgeClient::connect(&endpoint);
        for _ in 0..40 {
            if client_res.is_ok() { break; }
            std::thread::sleep(Duration::from_millis(10));
            client_res = BridgeClient::connect(&endpoint);
        }
        let client = client_res.expect("connect test BridgeClient");
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, _cx| {
            let sid = "act-bug6";
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![AgentSessionData::new_pending("bug6", "C:/work")];
            app.session_id_to_index.insert(sid.into(), 0);
            app.active_session_id = Some(sid.into());

            // Pre-fill `last_history_refresh` to "just now" (inside the 900ms Standard cooldown).
            ctrl_c.last_history_refresh.lock().unwrap().insert(sid.into(), Instant::now());

            // 1. Standard fetch is throttled, whereas MidstreamResync (`resync_history:`) bypasses cooldown.
            request_history_for_sid(app, sid);
            assert!(
                ctrl_c.pending_ops.lock().unwrap().is_empty(),
                "standard background history fetch respects 900ms throttle"
            );

            request_resync_history_for_sid(app, sid);
            assert!(
                ctrl_c.pending_ops.lock().unwrap().values().any(|t| t == "resync_history:act-bug6"),
                "resync_history must bypass 900ms throttle"
            );

            // Duplicate concurrent resync_history is still deduped while in-flight.
            let ops_len_before = ctrl_c.pending_ops.lock().unwrap().len();
            request_resync_history_for_sid(app, sid);
            assert_eq!(ctrl_c.pending_ops.lock().unwrap().len(), ops_len_before);

            // 2. Authoritative completion fetch (`agent_end` / `session.resynced` idle) also bypasses 900ms cooldown.
            request_history_for_sid_authoritative(app, sid);
            assert!(
                ctrl_c.pending_ops.lock().unwrap().values().any(|t| t == "history:act-bug6"),
                "authoritative post-turn history fetch must never be dropped by 900ms throttle"
            );
        });

        for _ in 0..80 {
            let count = received
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.get("method").and_then(Value::as_str) == Some("session.history"))
                .count();
            if count >= 2 { break; }
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Release);
        let _ = join.join();

        let hist_calls = received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("method").and_then(Value::as_str) == Some("session.history"))
            .count();
        assert_eq!(hist_calls, 2, "expected both resync_history and authoritative history RPCs to send");
    }

    #[gpui_kit::test]
    fn empty_blocks_midturn_resync_hydrates_prior_history_across_live_delta_race(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let (tx, rx) = std::sync::mpsc::channel();
        let client = Arc::new(BridgeClient::new_for_channel_test(rx));
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            let sid = "act-bug7";
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![AgentSessionData::new_pending("bug7", "C:/work")];
            app.sessions[0].blocks.clear();
            app.sessions[0].status = AgentStatus::Running;
            app.session_id_to_index.insert(sid.into(), 0);
            app.active_session_id = Some(sid.into());
            ctrl_c.session_ids.lock().unwrap().insert(0, sid.into());

            // 1. Mid-turn `session.resynced` arrives while blocks are still empty -> marks hydration needed.
            tx.send(BridgeEvent::Notification {
                event: "session.resynced".into(),
                session_id: Some(sid.into()),
                data: json!({
                    "activeSessionId": sid,
                    "type": "session_resynced",
                    "state": { "activeSessionId": sid, "sessionId": "ps-bug7", "isStreaming": true }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));

            // 2. Live streaming delta arrives BEFORE `resync_history:` returns -> occupies block 0.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({
                    "activeSessionId": sid,
                    "type": "message_update",
                    "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "Live partial" }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].blocks.len(), 1);

            // 3. `resync_history:` returns with earlier turn messages -> must prepend prior history AND shift open tracker!
            ctrl_c
                .pending_ops
                .lock()
                .unwrap()
                .insert("rpc-bug7-hist".into(), format!("resync_history:{}", sid));
            tx.send(BridgeEvent::Response {
                id: "rpc-bug7-hist".into(),
                ok: true,
                result: json!({
                    "activeSessionId": sid,
                    "messages": [
                        { "role": "user", "content": [{ "type": "text", "text": "Earlier user prompt" }] },
                        { "role": "assistant", "content": [{ "type": "text", "text": "Earlier assistant reply" }] }
                    ]
                }),
                error: None,
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert!(app.history_loaded_sids.contains(sid), "history_loaded_sids must be marked after hydration");
            assert_eq!(app.sessions[0].blocks.len(), 3, "prior 2 turns + live streaming tail must all exist");

            // 4. Subsequent streaming delta must append cleanly to the shifted live block (index 2)!
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({
                    "activeSessionId": sid,
                    "type": "message_update",
                    "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": " continued" }
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].blocks.len(), 3, "shifted live tracker must coalesce into existing tail block");
            match &app.sessions[0].blocks[0] {
                Block::UserText { text, .. } => assert_eq!(text, "Earlier user prompt"),
                other => panic!("expected prior UserText at 0, got {other:?}"),
            }
            match &app.sessions[0].blocks[1] {
                Block::AssistantText { text } => assert_eq!(text, "Earlier assistant reply"),
                other => panic!("expected prior AssistantText at 1, got {other:?}"),
            }
            match &app.sessions[0].blocks[2] {
                Block::AssistantText { text } => assert_eq!(text, "Live partial continued"),
                other => panic!("expected coalesced live tail at 2, got {other:?}"),
            }
        });
    }

    #[gpui_kit::test]
    fn auto_retry_lifecycle_keeps_running_and_transitions_on_failure(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let (tx, rx) = std::sync::mpsc::channel();
        let client = Arc::new(BridgeClient::new_for_channel_test(rx));
        let ctrl = Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            let sid = "act-retry";
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![AgentSessionData::new_pending("retry", "C:/work")];
            app.session_id_to_index.insert(sid.into(), 0);
            app.active_session_id = Some(sid.into());
            ctrl_c.session_ids.lock().unwrap().insert(0, sid.into());

            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({ "activeSessionId": sid, "type": "agent_start" }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);

            // agent_end with willRetry: true must NOT flip to Idle or drop activity.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({ "activeSessionId": sid, "type": "agent_end", "willRetry": true }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);
            assert!(crate::components::activity_status::activity_for_agent(0).is_some());

            // auto_retry_start sets Retrying phase and keeps Running.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({
                    "activeSessionId": sid,
                    "type": "auto_retry_start",
                    "attempt": 1,
                    "maxAttempts": 3,
                    "errorMessage": "429 rate limit"
                }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);
            assert!(matches!(
                crate::components::activity_status::activity_for_agent(0).map(|a| a.phase),
                Some(crate::components::activity_status::ActivityPhase::Retrying { attempt: 1, max_attempts: 3, .. })
            ));

            // auto_retry_end(success=true) keeps Running.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({ "activeSessionId": sid, "type": "auto_retry_end", "success": true }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].status, AgentStatus::Running);

            // auto_retry_end(success=false) transitions to Idle and clears activity.
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: Some(sid.into()),
                data: json!({ "activeSessionId": sid, "type": "auto_retry_end", "success": false }),
            })
            .unwrap();
            assert!(pump_bridge_events(app, cx));
            assert_eq!(app.sessions[0].status, AgentStatus::Idle);
            assert!(crate::components::activity_status::activity_for_agent(0).is_none());
        });
    }

    #[gpui_kit::test]
    fn sessions_list_stale_poll_preserves_running_and_fresh_authoritative_idle_settles(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        setup_gpui(cx);
        let ctrl = Arc::new(BridgeController::new());
        ctrl.set_state(BridgeConnectionState::Connected);
        let (entity, _vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, cx| {
            let sid = "act-fresh";
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![AgentSessionData::new_pending("fresh", "C:/work")];
            app.sessions[0].status = AgentStatus::Running;
            app.session_id_to_index.insert(sid.into(), 0);
            app.active_session_id = Some(sid.into());
            ctrl_c.session_ids.lock().unwrap().insert(0, sid.into());

            let live_t = Instant::now();
            ctrl_c.last_live_event_by_sid.lock().unwrap().insert(sid.into(), live_t);
            crate::components::activity_status::on_session_activity_event(0, "agent_start", &json!({}));

            // 1. Stale in-flight poll fetched BEFORE live_t saying isStreaming=false must NOT flip to Idle.
            apply_sessions_list_result_at(
                app,
                &json!({
                    "activeSessionId": sid,
                    "sessions": [{
                        "activeSessionId": sid,
                        "sessionId": "ps-fresh",
                        "sessionName": "fresh",
                        "cwd": "C:/work",
                        "isStreaming": false,
                        "isRunningTools": false,
                        "isSessionActive": false
                    }]
                }),
                live_t - Duration::from_secs(2),
                cx,
            );
            assert_eq!(app.sessions[0].status, AgentStatus::Running, "stale poll must preserve Running");

            // 2. Fresh poll with activity="working" keeps Running even when isStreaming=false.
            apply_sessions_list_result_at(
                app,
                &json!({
                    "activeSessionId": sid,
                    "sessions": [{
                        "activeSessionId": sid,
                        "sessionId": "ps-fresh",
                        "sessionName": "fresh",
                        "cwd": "C:/work",
                        "isStreaming": false,
                        "activity": "working"
                    }]
                }),
                live_t + Duration::from_secs(10),
                cx,
            );
            assert_eq!(app.sessions[0].status, AgentStatus::Running, "activity=working must stay Running");

            // 3. Fresh poll fetched >= 4s AFTER live_t explicitly reporting inactive settles Running -> Idle.
            apply_sessions_list_result_at(
                app,
                &json!({
                    "activeSessionId": sid,
                    "sessions": [{
                        "activeSessionId": sid,
                        "sessionId": "ps-fresh",
                        "sessionName": "fresh",
                        "cwd": "C:/work",
                        "isStreaming": false,
                        "isRunningTools": false,
                        "isSessionActive": false,
                        "activity": "idle"
                    }]
                }),
                live_t + Duration::from_secs(10),
                cx,
            );
            assert_eq!(app.sessions[0].status, AgentStatus::Idle, "authoritative fresh inactive poll settles Idle");
            assert!(crate::components::activity_status::activity_for_agent(0).is_none());
        });
    }
}


