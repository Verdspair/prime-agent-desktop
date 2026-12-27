//! Live backend bridge: spawns/attaches `gui-host` over Named Pipe and pumps real events.

use std::collections::HashMap;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bridge_client::{materialize_base64_image, BridgeClient, BridgeEvent};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block, VarNode};
use crate::protocol::{convert_session_event, MessageBlock, ProtocolUpdate};
use crate::state::PrimeAgentApp;

pub const DESKTOP_PIPE_NAME: &str = r"\\.\pipe\prime-agent-gui-desktop";
const DESKTOP_DAEMON_SOCKET: &str = r"\\.\pipe\prime-agent-desktop-daemon";
const DESKTOP_KERNEL_PYTHON: &str =
    r"C:\Users\nkanf\.local\share\prime-agent-desktop\kernel-venv\Scripts\python.exe";
const DESKTOP_KERNEL_VENV: &str =
    r"C:\Users\nkanf\.local\share\prime-agent-desktop\kernel-venv";
const DEFAULT_CLI_ENTRY: &str =
    r"C:\Users\nkanf\dev\prime-agent\packages\coding-agent\dist\cli.js";
const DEFAULT_GUI_HOST_SCRIPT: &str =
    r"C:\Users\nkanf\dev\prime-agent\packages\gui-host\dist\gui-host.mjs";
const FALLBACK_GUI_HOST_SCRIPT: &str =
    r"C:\Users\nkanf\dev\prime-agent\packages\gui-host\dist-test\gui-host.mjs";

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
    pub last_inspect: Arc<Mutex<Instant>>,
    pub stop: Arc<AtomicBool>,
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
    pub last_stats_refresh: Arc<Mutex<Instant>>,
    pub last_history_refresh: Arc<Mutex<HashMap<String, Instant>>>,
}

impl BridgeController {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BridgeConnectionState::OfflineMock)),
            client: Arc::new(Mutex::new(None)),
            session_ids: Arc::new(Mutex::new(HashMap::new())),
            active_session_id: Arc::new(Mutex::new(None)),
            pending_cells: Arc::new(Mutex::new(HashMap::new())),
            last_inspect: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(10))),
            stop: Arc::new(AtomicBool::new(false)),
            worker_started: AtomicBool::new(false),
            pending_ops: Arc::new(Mutex::new(HashMap::new())),
            session_list_cache: Arc::new(Mutex::new(HashMap::new())),
            last_full_sync: Arc::new(Mutex::new(None)),
            initial_state_cache: Arc::new(Mutex::new(None)),
            needs_full_sync: Arc::new(Mutex::new(false)),
            last_list_refresh: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(60))),
            list_refresh_in_flight: Arc::new(Mutex::new(false)),
            last_stats_refresh: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(60))),
            last_history_refresh: Arc::new(Mutex::new(HashMap::new())),
        }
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

    pub fn session_id_for(&self, idx: usize) -> Option<String> {
        if let Ok(map) = self.session_ids.lock() {
            if let Some(s) = map.get(&idx) { return Some(s.clone()); }
        }
        None
    }

    pub fn session_index_for_id(&self, sid: &str) -> Option<usize> {
        if let Ok(map) = self.session_ids.lock() {
            for (&idx, v) in map.iter() {
                if v == sid { return Some(idx); }
            }
        }
        None
    }

    pub fn register_session_index(&self, idx: usize, sid: &str) {
        if let Ok(mut map) = self.session_ids.lock() {
            map.insert(idx, sid.to_string());
        }
    }

    pub fn unwatch_all_except(&self, keep_sids: &[String]) {
        if let Some(c) = self.get_client() {
            let mut keep: Vec<String> = keep_sids.to_vec();
            if let Ok(map) = self.session_ids.lock() {
                for sid in map.values() {
                    if !keep.contains(sid) {
                        let _ = c.send_request("session.unwatch", json!({ "sessionId": sid }));
                    }
                }
            }
            keep.sort();
            keep.dedup();
        }
    }

    pub fn submit_prompt(&self, idx: usize, text: &str) -> bool {
        self.submit_prompt_with_images(idx, text, &[])
    }

    pub fn submit_prompt_with_images(&self, idx: usize, text: &str, images: &[Value]) -> bool {
        let Some(client) = self.get_client() else { return false; };
        if !self.current_state().is_connected() { return false; }
        let sid = self.session_id_for(idx);
        let mut params = json!({ "text": text });
        if let Some(s) = &sid { params["sessionId"] = json!(s); }
        if !images.is_empty() { params["images"] = Value::Array(images.to_vec()); }
        client.send_request("prompt.send", params).is_ok()
    }

    pub fn submit_python(&self, idx: usize, code: &str, timeout_ms: u64) -> Option<String> {
        let client = self.get_client()?;
        if !self.current_state().is_connected() { return None; }
        let params = match self.session_id_for(idx) {
            Some(s) => json!({ "code": code, "sessionId": s, "timeoutMs": timeout_ms }),
            None => json!({ "code": code, "timeoutMs": timeout_ms }),
        };
        match client.send_request("python.exec", params) {
            Ok(req_id) => {
                let dur = Duration::from_millis(timeout_ms.saturating_add(5_000));
                if let Ok(mut map) = self.pending_cells.lock() {
                    map.insert(req_id.clone(), PendingCell { session_idx: idx, started: Instant::now(), timeout: dur, code: code.to_string() });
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
            self.send_rpc_tracked("inspect.list", json!({ "sessionId": sid }), Some(format!("inspect.list:{}", sid)));
        } else {
            self.send_rpc_tracked("inspect.list", json!({}), Some(format!("inspect.list.idx:{}", agent_idx)));
        }
        if let Ok(mut t) = self.last_inspect.lock() { *t = Instant::now(); }
    }

    /// Request `inspect.list` for a specific session id (tracked by `pending_ops`).
    pub fn request_inspect_refresh_for(&self, sid: &str) {
        self.send_inspect_list_tracked(0, Some(sid.to_string()));
    }

    pub fn request_inspect_refresh(&self) {
        if !self.current_state().is_connected() { return; }
        if let Some(sid) = self.active_session_id.lock().ok().and_then(|g| g.clone()) {
            self.request_inspect_refresh_for(&sid);
        }
    }

    pub fn assign_var_for(&self, session_idx: usize, _name: &str, code: &str) {
        let mut params = json!({ "code": code });
        if let Some(s) = self.session_id_for(session_idx) { params["sessionId"] = json!(s); }
        self.send_rpc("inspect.assign", params);
        if let Some(s) = self.session_id_for(session_idx) {
            self.request_inspect_refresh_for(&s);
        }
    }

    pub fn delete_var_for(&self, session_idx: usize, name: &str) {
        let mut params = json!({ "name": name });
        if let Some(s) = self.session_id_for(session_idx) { params["sessionId"] = json!(s); }
        self.send_rpc("inspect.delete", params);
        if let Some(s) = self.session_id_for(session_idx) {
            self.request_inspect_refresh_for(&s);
        }
    }

    pub fn start_worker(self: &Arc<Self>) {
        if self.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.set_state(BridgeConnectionState::Connecting);
        let ctrl = Arc::clone(self);
        let spawned_children: Arc<Mutex<Vec<Child>>> = Arc::new(Mutex::new(Vec::new()));
        let child_handle = spawned_children.clone();
        let ctrl_for_thread = ctrl.clone();
        std::thread::Builder::new()
            .name("pa-bridge-connector".into())
            .spawn(move || {
                run_connection_loop(&ctrl_for_thread, &child_handle);
            })
            .ok();
        // Keep child handles in a background reaper thread so they are killed only when this controller stops.
        std::thread::Builder::new()
            .name("pa-bridge-child-guard".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let stopped = ctrl.stop.load(Ordering::Relaxed);
                    let mut has_running = false;
                    if let Ok(mut children) = spawned_children.lock() {
                        let mut i = 0;
                        while i < children.len() {
                            match children[i].try_wait() {
                                Ok(Some(_)) => { children.remove(i); }
                                _ => { has_running = true; i += 1; }
                            }
                        }
                        if stopped || !has_running && ctrl.stop.load(Ordering::Relaxed) {
                            for mut c in children.drain(..) {
                                let _ = c.kill();
                                let _ = c.wait();
                            }
                            break;
                        }
                    }
                    if stopped {
                        if let Ok(mut children) = spawned_children.lock() {
                            for mut c in children.drain(..) {
                                let _ = c.kill();
                                let _ = c.wait();
                            }
                        }
                        break;
                    }
                }
            })
            .ok();
    }
}

fn resolve_script_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("PA_GUI_HOST_SCRIPT") {
        let pb = std::path::PathBuf::from(p);
        if pb.exists() { return Some(pb); }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("prime-agent-gui-host.mjs");
            if sibling.exists() { return Some(sibling); }
        }
    }
    let primary = std::path::PathBuf::from(DEFAULT_GUI_HOST_SCRIPT);
    if primary.exists() { return Some(primary); }
    let fallback = std::path::PathBuf::from(FALLBACK_GUI_HOST_SCRIPT);
    if fallback.exists() { return Some(fallback); }
    None
}

fn spawn_gui_host_child(children: &Arc<Mutex<Vec<Child>>>) -> Result<(), String> {
    // Avoid spawning duplicates if a gui-host pipe is already listening.
    if BridgeClient::connect(DESKTOP_PIPE_NAME).is_ok() {
        return Ok(());
    }
    let script = resolve_script_path().ok_or_else(|| "gui-host script not found".to_string())?;
    let mut cmd = Command::new("node");
    cmd.arg(&script);
    cmd.env("PA_GUI_PIPE", DESKTOP_PIPE_NAME)
        .env("PA_DAEMON_SOCKET", DESKTOP_DAEMON_SOCKET)
        .env("PRIME_AGENT_KERNEL_PYTHON", DESKTOP_KERNEL_PYTHON)
        .env("PRIME_AGENT_KERNEL_VENV", DESKTOP_KERNEL_VENV)
        .env("PA_CLI_ENTRY", std::env::var("PA_CLI_ENTRY").unwrap_or_else(|_| DEFAULT_CLI_ENTRY.into()))
        .env("PYTHONUTF8", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let child = cmd.spawn().map_err(|e| format!("failed to spawn node gui-host: {}", e))?;
    log_bridge(&format!("spawned gui-host child pid={} script={}", child.id(), script.display()));
    if let Ok(mut guard) = children.lock() {
        guard.push(child);
    }
    Ok(())
}

fn run_connection_loop(ctrl: &Arc<BridgeController>, children: &Arc<Mutex<Vec<Child>>>) {
    let mut attempts: u32 = 0;
    let mut spawned_once = false;
    while !ctrl.stop.load(Ordering::Relaxed) {
        if let Some(client) = ctrl.get_client() {
            if ctrl.current_state().is_connected() {
                std::thread::sleep(Duration::from_millis(1000));
                let _ = &client;
                continue;
            }
        }

        if attempts % 5 == 0 && !spawned_once {
            let _ = spawn_gui_host_child(children);
            spawned_once = true;
        }
        attempts += 1;
        ctrl.set_state(BridgeConnectionState::Connecting);
        match BridgeClient::connect(DESKTOP_PIPE_NAME) {
            Ok(client) => {
                log_bridge("connected to gui-host pipe");
                let cwd = std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "C:\\Users\\nkanf".into());
                match client.call_blocking("daemon.connect", json!({ "cwd": cwd }), Duration::from_secs(90)) {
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
                        if let Ok(list) = client.call_blocking("sessions.list", json!({}), Duration::from_secs(20)) {
                            if let Some(arr) = list.get("sessions").and_then(Value::as_array) {
                                if let Ok(mut cache) = ctrl.session_list_cache.lock() {
                                    for item in arr {
                                        if let Some(sid) = item.get("activeSessionId").and_then(Value::as_str) {
                                            cache.insert(sid.to_string(), item.clone());
                                        }
                                    }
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
                            if ctrl.stop.load(Ordering::Relaxed) { return; }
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
                ctrl.set_state(BridgeConnectionState::OfflineMock);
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
        if let Some(ms) = ts.as_f64() {
            let secs = (ms / 1000.0) as u64;
            let hm = (secs % 86400) / 60;
            return format!("{:02}:{:02}", hm / 60, hm % 60);
        }
        if let Some(s) = ts.as_str() {
            // ISO8601: take HH:MM portion if present
            if let Some(tpos) = s.find('T') {
                let rest = &s[tpos + 1..];
                if rest.len() >= 5 { return rest[..5].to_string(); }
            }
            if s.len() >= 16 { return s[s.len().saturating_sub(5)..].to_string(); }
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

fn push_image_values(blocks: &mut Vec<Block>, images: &[Value], caption_prefix: &str) {
    for img in images {
        if let Some(p) = img.get("path").and_then(Value::as_str) {
            let has_data = img.get("dataBase64").and_then(Value::as_str).or_else(|| img.get("data").and_then(Value::as_str)).is_some();
            if has_data || std::path::Path::new(p).exists() {
                if !has_data {
                    let caption = img.get("caption").and_then(Value::as_str).unwrap_or(caption_prefix).to_string();
                    blocks.push(Block::ImageCard { path: p.to_string(), caption: if caption.is_empty() { "Image output".into() } else { caption }, dimensions: img.get("mimeType").and_then(Value::as_str).unwrap_or("").to_string() });
                    continue;
                }
            }
        }
        let b64 = img.get("dataBase64").and_then(Value::as_str).or_else(|| img.get("data").and_then(Value::as_str));
        let mime = img.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
        if let Some(data) = b64 {
            if let Some(path) = materialize_base64_image(mime, data) {
                let caption = img.get("caption").and_then(Value::as_str).unwrap_or(caption_prefix).to_string();
                blocks.push(Block::ImageCard {
                    path: path.to_string_lossy().to_string(),
                    caption: if caption.is_empty() { "Image output".into() } else { caption },
                    dimensions: mime.to_string(),
                });
            }
        }
    }
}

/// Convert one raw AgentMessage from `session.history` / `session.getMessages` into display Blocks.
pub fn convert_history_message(msg: &Value) -> Vec<Block> {
    convert_history_message_with_lookup(msg, None)
}

fn convert_history_message_with_lookup(msg: &Value, lookup: Option<&SessionLookup>) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    convert_history_message_into(msg, &mut out, lookup);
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

fn convert_history_message_into(msg: &Value, out: &mut Vec<Block>, lookup: Option<&SessionLookup>) {
    // Unwrap `{ message: {...} }` envelope if present (raw session entries vs AgentMessage).
    let m = if msg.get("role").is_some() { msg } else if let Some(inner) = msg.get("message") { inner } else { msg };
    let role = m.get("role").and_then(Value::as_str).unwrap_or("");
    let custom_type = m.get("customType").and_then(Value::as_str).unwrap_or("");
    let time = format_timestamp_label(m);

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
            if !text.trim().is_empty() || !imgs.is_empty() {
                out.push(Block::UserText { text, time: time.clone() });
                push_image_values(out, &imgs, "Attached image");
            }
        }
        "assistant" => {
            if let Some(arr) = m.get("content").and_then(Value::as_array) {
                for c in arr {
                    let ct = c.get("type").and_then(Value::as_str).unwrap_or("");
                    match ct {
                        "text" => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                            if !t.trim().is_empty() {
                                out.push(Block::AssistantText { text: t });
                            }
                        }
                        "thinking" => {
                            let t = c.get("thinking").and_then(Value::as_str)
                                .or_else(|| c.get("text").and_then(Value::as_str)).unwrap_or("").to_string();
                            if !t.trim().is_empty() {
                                let summary: String = t.lines().next().unwrap_or("").chars().take(120).collect();
                                out.push(Block::AssistantText { text: format!("[thinking] {}", if summary.is_empty() { t.chars().take(120).collect() } else { summary }) });
                            }
                        }
                        "image" => {
                            push_image_values(out, std::slice::from_ref(c), "Image output");
                        }
                        "toolCall" | "tool_call" => {
                            let tname = c.get("name").and_then(Value::as_str)
                                .or_else(|| c.get("toolName").and_then(Value::as_str)).unwrap_or("tool");
                            let args = c.get("arguments").cloned().or_else(|| c.get("args").cloned()).unwrap_or(Value::Null);
                            if tname == "ipython" || tname == "bash" {
                                let code = args.get("code").and_then(Value::as_str)
                                    .or_else(|| args.get("command").and_then(Value::as_str))
                                    .map(|s| s.to_string())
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
                                        out.push(Block::CodeCell {
                                            code: String::new(), status: "running".into(), duration: "--".into(),
                                            stdout: String::new(), result: String::new(), stderr: String::new(),
                                            internal_tools: vec![(tname.to_string(), summary)],
                                            persistent_vars: Vec::new(),
                                        });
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
            if out.is_empty() {
                if let Some(err) = m.get("errorMessage").and_then(Value::as_str) {
                    if !err.is_empty() { out.push(Block::AssistantText { text: format!("[model error] {}", err) }); }
                }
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
            let result_text = details.get("result").and_then(Value::as_str).map(|s| s.to_string())
                .or_else(|| details.get("resultRepr").and_then(Value::as_str).map(|s| s.to_string()))
                .unwrap_or_else(|| {
                    if tname == "ipython" { content_text(&content) } else { String::new() }
                });
            let duration_ms = details.get("durationMs").and_then(Value::as_f64).map(|d| d as u64);
            let dur_label = format_duration_ms(duration_ms);
            let status = if is_error || details.get("status").and_then(Value::as_str) == Some("error") { "error" } else { "ok" }.to_string();

            // Find the matching open tool cell (most recent running CodeCell) to merge output into.
            let open_idx = out.iter().rposition(|b| matches!(b, Block::CodeCell { status, .. } if status == "running"));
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
            } else if tname == "ipython" || tname == "bash" || is_error {
                out.push(Block::CodeCell {
                    code: String::new(), status, duration: dur_label,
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
    convert_history_blocks_with_lookup(result, None)
}

fn convert_history_blocks_with_lookup(result: &Value, lookup: Option<&SessionLookup>) -> Vec<Block> {
    let msgs: Vec<&Value> = if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else if let Some(arr) = result.get("messages").and_then(Value::as_array) {
        arr.iter().collect()
    } else {
        Vec::new()
    };
    let mut all_blocks: Vec<Block> = Vec::new();
    for m in msgs {
        // Unwrap session jsonl wrapper `{type:"message", message:{...}}` or custom_message if needed
        let inner: &Value = if m.get("role").is_some() { m } else if m.get("message").and_then(|x| x.get("role")).is_some() { &m["message"] } else { m };
        let role = inner.get("role").and_then(Value::as_str).unwrap_or("");
        let custom_type = inner.get("customType").and_then(Value::as_str).unwrap_or("");
        // Skip non-display custom messages (e.g. harness_digest) and toolResults that belong to non-cell tools unless they emit images/diffs/messages.
        if role == "custom" && custom_type != "agent_message" && inner.get("display").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        convert_history_message_into(inner, &mut all_blocks, lookup);
    }
    all_blocks
}

fn apply_message_block(blocks: &mut Vec<Block>, b: MessageBlock, lookup: &SessionLookup) {
    match b {
        MessageBlock::UserText { text, .. } => {
            let already = matches!(blocks.last(), Some(Block::UserText { text: t, .. }) if t == &text);
            if !already && !text.trim().is_empty() {
                blocks.push(Block::UserText { text, time: now_time_label() });
            }
        }
        MessageBlock::AssistantText { text } => {
            if !text.is_empty() { blocks.push(Block::AssistantText { text }); }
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
            blocks.push(Block::Spawn { child_name, child_agent_idx: child_idx, task, model });
        }
        MessageBlock::CodeCell { code, status, duration_ms, result, stdout, stderr, persistent_vars, .. } => {
            let dur = format_duration_ms(duration_ms);
            let pv = resolve_cell_persistent_vars(&persistent_vars, &code);
            blocks.push(Block::CodeCell {
                code, status, duration: dur,
                stdout: stdout.unwrap_or_default(), result: result.unwrap_or_default(),
                stderr: stderr.unwrap_or_default(), internal_tools: Vec::new(),
                persistent_vars: pv,
            });
        }
        MessageBlock::ImageCard { path: Some(p), caption, width, height, .. } => {
            let dims = match (width, height) { (Some(w), Some(h)) => format!("{}x{}", w, h), _ => String::new() };
            blocks.push(Block::ImageCard { path: p, caption, dimensions: dims });
        }
        MessageBlock::ImageCard { data_base64: Some(d), mime_type, caption, .. } => {
            if let Some(p) = materialize_base64_image(&mime_type, &d) {
                blocks.push(Block::ImageCard { path: p.to_string_lossy().to_string(), caption, dimensions: mime_type });
            }
        }
        MessageBlock::DiffCard { file, adds, dels, lines } => {
            let dl = lines.into_iter().map(|l| split_diff_line(&l)).collect();
            blocks.push(Block::DiffCard { file, adds: adds as usize, dels: dels as usize, lines: dl });
        }
        _ => {}
    }
}

fn apply_protocol_updates(session: &mut AgentSessionData, updates: Vec<ProtocolUpdate>, lookup: &SessionLookup) {
    let mut last_tool_idx: Option<usize> = None;
    for u in updates {
        match u {
            ProtocolUpdate::AppendText { text } => {
                if let Some(Block::AssistantText { text: t }) = session.blocks.last_mut() {
                    t.push_str(&text);
                } else {
                    session.blocks.push(Block::AssistantText { text });
                }
            }
            ProtocolUpdate::AppendThinking { text, .. } => {
                if !text.trim().is_empty() {
                    let summary: String = text.chars().take(120).collect();
                    if let Some(Block::AssistantText { text: t }) = session.blocks.last_mut() {
                        if t.starts_with("[thinking] ") {
                            t.push_str(&text);
                            continue;
                        }
                    }
                    let _ = summary;
                    // Thinking deltas stream live into the assistant flow subtly, replaced by final history on turn end.
                    session.blocks.push(Block::AssistantText { text: format!("[thinking] {}", text) });
                }
            }
            ProtocolUpdate::AppendBlock { block } => apply_message_block(&mut session.blocks, block, lookup),
            ProtocolUpdate::AgentMessage { block } => apply_message_block(&mut session.blocks, block, lookup),
            ProtocolUpdate::AppendImage { image } => {
                let v = serde_json::to_value(&image).unwrap_or(Value::Null);
                push_image_values(&mut session.blocks, &[v], "Attachment");
            }
            ProtocolUpdate::UpsertTool { code_block, status, images, .. } => {
                if let Some(cb) = code_block {
                    match cb {
                        MessageBlock::CodeCell { code, status: cs, duration_ms, result, stdout, stderr, persistent_vars, .. } => {
                            let existing = session.blocks.iter().rposition(|b| matches!(b, Block::CodeCell { code: c, status: st, .. } if st == "running" && (code.is_empty() || c.as_str() == code.as_str())));
                            let prev_dur = existing.map(|ix| match &session.blocks[ix] { Block::CodeCell { duration, .. } => duration.clone(), _ => String::new() }).unwrap_or_default();
                            let dur = if duration_ms.is_some() { format_duration_ms(duration_ms) }
                                else if cs == "running" && !prev_dur.is_empty() { prev_dur }
                                else { format_duration_ms(None) };
                            let pv = resolve_cell_persistent_vars(&persistent_vars, &code);
                            let cell = Block::CodeCell {
                                code, status: cs, duration: dur,
                                stdout: stdout.unwrap_or_default(), result: result.unwrap_or_default(),
                                stderr: stderr.unwrap_or_default(), internal_tools: Vec::new(),
                                persistent_vars: pv,
                            };
                            if let Some(ix) = existing { session.blocks[ix] = cell; } else { session.blocks.push(cell); }
                            last_tool_idx = Some(session.blocks.len() - 1);
                            if !images.is_empty() {
                                let vals: Vec<Value> = images.iter().filter_map(|im| serde_json::to_value(im).ok()).collect();
                                push_image_values(&mut session.blocks, &vals, "Tool image");
                            }
                        }
                        other => {
                            if last_tool_idx.is_none() { apply_message_block(&mut session.blocks, other, lookup); }
                        }
                    }
                } else {
                    let _ = status;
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
            }
            ProtocolUpdate::SessionInfo { info } => {
                if !info.model.is_empty() { session.model = info.model; }
                if let Some(cp) = info.context_percent {
                    session.set_context_percent(Some(cp as f64));
                }
                session.status = if info.is_streaming { AgentStatus::Running } else { AgentStatus::Idle };
            }
            ProtocolUpdate::StatusNotice { message, .. } => {
                if !message.is_empty() {
                    session.blocks.push(Block::AssistantText { text: message });
                }
            }
            ProtocolUpdate::SpawnChild { child_session_id, child_name, task, .. } => {
                let child_idx = lookup.find_index(&[&child_session_id], &child_name);
                let task_s = task.unwrap_or_default();
                let model = lookup.model_for(child_idx, &child_session_id);
                let dup = session.blocks.last().map(|b| matches!(b, Block::Spawn { child_name: cn, child_agent_idx: ci, .. } if cn == &child_name && (ci == &child_idx || child_idx == usize::MAX))).unwrap_or(false);
                if dup {
                    if let Some(Block::Spawn { child_agent_idx: ca, model: cm, .. }) = session.blocks.last_mut() {
                        if *ca == usize::MAX { *ca = child_idx; }
                        if !model.is_empty() { *cm = model; }
                    }
                } else {
                    session.blocks.push(Block::Spawn { child_name, child_agent_idx: child_idx, task: task_s, model });
                }
            }
            _ => {}
        }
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
            let active_sid = session_id_of_slot(app, i).unwrap_or_default();
            entries.push(SessionLookupEntry {
                active_sid,
                session_id: String::new(),
                name: s.name.clone(),
                model: s.model.clone(),
            });
        }
        let mut extra_sids = Vec::new();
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
                if e.active_sid == id || e.session_id == id { return i; }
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
        .or_else(|| value.as_array())?;
    let mut out = Vec::new();
    for v in arr {
        let name = v.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() { continue; }
        let ty = v.get("type").and_then(Value::as_str).or_else(|| v.get("type_name").and_then(Value::as_str)).unwrap_or("object").to_string();
        let preview = v.get("reprPreview").and_then(Value::as_str)
            .or_else(|| v.get("repr").and_then(Value::as_str))
            .or_else(|| v.get("preview").and_then(Value::as_str)).unwrap_or("").to_string();
        let shape = v.get("shape").and_then(Value::as_str).unwrap_or("");
        let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
        let size_hint = if !shape.is_empty() { shape.to_string() } else { kind.to_string() };
        let dirty_kind = if v.get("added").and_then(Value::as_bool).unwrap_or(false) {
            Some("added".to_string())
        } else if v.get("modified").and_then(Value::as_bool).unwrap_or(false) {
            Some("modified".to_string())
        } else {
            None
        };
        let children = extract_detail_children(v);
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
    // First try exact name at this level.
    if let Some(node) = vars.iter_mut().find(|v| v.name == path) {
        node.children = children;
        return true;
    }
    // Walk by root prefix or dot-separated segments.
    let mut best_root: Option<(usize, usize)> = None;
    for (i, v) in vars.iter().enumerate() {
        if let Some(rest) = path.strip_prefix(&format!("{}.", v.name)) {
            best_root = Some((i, rest.len()));
            break;
        }
    }
    if let Some((i, rest_off)) = best_root {
        let root_len = vars[i].name.len();
        let sub = &path[root_len + 1..root_len + 1 + rest_off];
        return insert_child_segment(&mut vars[i].children, sub, children);
    }
    false
}

fn insert_child_segment(nodes: &mut Vec<VarNode>, subpath: &str, children: Vec<VarNode>) -> bool {
    for seg in [subpath, subpath.trim_matches('\'').trim_matches('"')].iter() {
        if let Some(n) = nodes.iter_mut().find(|v| &v.name == seg) {
            n.children = children;
            return true;
        }
    }
    // Format `['key']` -> child key label `'key'`
    let bracket_key = subpath.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
    if let Some(k) = bracket_key {
        if let Some(n) = nodes.iter_mut().find(|v| v.name == k || v.name.trim_matches('\'').trim_matches('"') == k.trim_matches('\'').trim_matches('"')) {
            n.children = children;
            return true;
        }
    }
    if let Some((first, rest)) = subpath.split_once('.') {
        if let Some(n) = nodes.iter_mut().find(|v| v.name == first || v.name.trim_matches('\'') == first.trim_matches('\'')) {
            return insert_child_segment(&mut n.children, rest, children);
        }
    }
    false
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
    let obj = result.as_object_mut().unwrap();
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

/// Session-id resolution from event envelope.
fn event_session_id(session_id: Option<&str>, data: &Value) -> Option<String> {
    if let Some(s) = session_id.filter(|s| !s.is_empty()) { return Some(s.to_string()); }
    for key in ["activeSessionId", "sessionId"] {
        if let Some(s) = data.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) { return Some(s.to_string()); }
    }
    None
}

fn session_index_by_sid(app: &PrimeAgentApp, sid: &str) -> Option<usize> {
    if let Some(i) = app.session_id_to_index.get(sid) {
        if *i < app.sessions.len() { return Some(*i); }
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Some(i) = ctrl.session_index_for_id(sid) {
            if i < app.sessions.len() { return Some(i); }
        }
    }
    (0..app.sessions.len()).find(|&i| session_id_of_slot(app, i).as_deref() == Some(sid))
}

fn session_id_of_slot(app: &PrimeAgentApp, idx: usize) -> Option<String> {
    app.session_id_for_agent(idx).or_else(|| {
        app.bridge.as_ref().and_then(|b| b.session_id_for(idx))
    })
}

fn request_history_for_sid(app: &PrimeAgentApp, sid: &str) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    let now = Instant::now();
    if let Ok(mut map) = ctrl.last_history_refresh.lock() {
        if let Some(prev) = map.get(sid) {
            if now.duration_since(*prev) < Duration::from_millis(900) { return; }
        }
        map.insert(sid.to_string(), now);
    }
    ctrl.send_rpc_tracked("session.history", json!({ "sessionId": sid }), Some(format!("history:{}", sid)));
}

fn request_stats_for_sid(app: &PrimeAgentApp, sid: &str) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    ctrl.send_rpc_tracked("session.stats", json!({ "sessionId": sid }), Some(format!("stats:{}", sid)));
}

/// Non-blocking event pump called from `PrimeAgentApp::render` and from the timer in `start_for_app`.
pub fn pump_bridge_events(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    let events = {
        let Some(ctrl) = app.bridge.as_ref() else { return; };
        let Some(client) = ctrl.get_client() else { return; };
        client.poll_events()
    };

    // Expire stale pending python cells so UI never gets stuck on running.
    let mut changed = false;
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(mut pending) = ctrl.pending_cells.lock() {
            let expired: Vec<(String, usize, String)> = pending.iter()
                .filter(|(_, p)| p.started.elapsed() > p.timeout)
                .map(|(k, p)| (k.clone(), p.session_idx, p.code.clone()))
                .collect();
            for (k, idx, code) in expired {
                pending.remove(&k);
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
        }
    }

    for ev in events {
        match ev {
            BridgeEvent::Disconnected(msg) => {
                if let Some(ctrl) = app.bridge.as_ref() {
                    if let Ok(mut slot) = ctrl.client.lock() { *slot = None; }
                    ctrl.set_state(BridgeConnectionState::OfflineMock);
                }
                log_bridge(&format!("bridge disconnected: {}", msg));
                app.bridge_connected = false;
                app.bridge_state_label = "pending connection".into();
                app.bridge_status_color = 0x94a3b8;
                changed = true;
            }
            BridgeEvent::Response { id, ok, result, error } => {
                // 1) Python.exec cells tracked in pending_cells
                let pending_hit = app.bridge.as_ref().and_then(|ctrl| {
                    ctrl.pending_cells.lock().ok().and_then(|mut m| m.remove(&id))
                });
                if let Some(p) = pending_hit {
                    if let Some(session) = app.sessions.get_mut(p.session_idx) {
                        let duration_s = p.started.elapsed().as_secs_f32();
                        let ix_opt = session.blocks.iter().enumerate().rev().find_map(|(i, b)| {
                            match b {
                                Block::CodeCell { code, status, .. } if status == "running" && code == &p.code => Some(i),
                                _ => None,
                            }
                        }).or_else(|| find_pending_cell_index(&session.blocks, p.session_idx));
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
                        let cell = Block::CodeCell {
                            code: code_s,
                            status: st_s,
                            duration: format!("{:.2}s", dur_ms),
                            stdout: result.get("stdout").and_then(Value::as_str).unwrap_or("").to_string(),
                            result: result.get("result").and_then(Value::as_str).or_else(|| result.get("resultRepr").and_then(Value::as_str)).unwrap_or("").to_string(),
                            stderr: stderr_s,
                            internal_tools: Vec::new(),
                            persistent_vars: pv,
                        };
                        if let Some(ix) = ix_opt { session.blocks[ix] = cell; } else { session.blocks.push(cell); }
                        if let Some(imgs) = result.get("images").and_then(Value::as_array) {
                            push_image_values(&mut session.blocks, imgs, "Output image");
                        }
                        session.status = AgentStatus::Idle;
                        if let Some(sid) = session_id_of_slot(app, p.session_idx) {
                            app.vars_dirty_sids.insert(sid.clone());
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.send_inspect_list_tracked(p.session_idx, Some(sid));
                            }
                        }
                        changed = true;
                    }
                    continue;
                }

                // 2) Tracked async RPC operations in pending_ops
                let op_tag = app.bridge.as_ref().and_then(|ctrl| {
                    ctrl.pending_ops.lock().ok().and_then(|mut m| m.remove(&id))
                });
                if let Some(tag) = op_tag {
                    if tag.starts_with("inspect.detail.sid:") || tag.starts_with("inspect.detail:") {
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
                        } else {
                            app.inspect_detail = Some(json!({ "error": error.unwrap_or_else(|| "inspect.detail failed".into()) }));
                        }
                        changed = true;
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
                        changed = true;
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
                        changed = true;
                    } else if tag.starts_with("inspect.list:") || tag.starts_with("inspect.list.idx:") {
                        if let Some(idx_str) = tag.strip_prefix("inspect.list.idx:") {
                            if ok {
                                let sid_opt = result.get("sessionId").or_else(|| result.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string())
                                    .or_else(|| idx_str.parse::<usize>().ok().and_then(|i| session_id_of_slot(app, i)));
                                if let Some(sid) = sid_opt {
                                    if let Some(vars) = map_inspect_vars(&result) {
                                        app.vars_by_session.insert(sid.clone(), vars.clone());
                                        if let Some(idx) = session_index_by_sid(app, &sid) {
                                            app.sessions[idx].vars = vars;
                                        }
                                        app.vars_dirty_sids.remove(&sid);
                                        changed = true;
                                    }
                                }
                            }
                        } else {
                            let mut sid = tag["inspect.list:".len()..].to_string();
                            if ok {
                                if session_index_by_sid(app, &sid).is_none() {
                                    if let Some(rs) = result.get("sessionId").or_else(|| result.get("activeSessionId")).and_then(Value::as_str) {
                                        if !rs.is_empty() { sid = rs.to_string(); }
                                    }
                                }
                                if let Some(vars) = map_inspect_vars(&result) {
                                    app.vars_by_session.insert(sid.clone(), vars.clone());
                                    if let Some(idx) = session_index_by_sid(app, &sid) {
                                        app.sessions[idx].vars = vars;
                                    }
                                    app.vars_dirty_sids.remove(&sid);
                                    changed = true;
                                }
                            } else if error.as_deref().unwrap_or("").contains("method_not_found") {
                                app.vars_by_session.entry(sid).or_default();
                            }
                        }
                    } else if tag.starts_with("slash.exec:") {
                        let cmd_method = tag["slash.exec:".len()..].to_string();
                        if ok {
                            request_sessions_refresh(app, true);
                            request_initial_state_refresh(app);
                            if let Some(m) = crate::mock::extract_model_label(result.get("model")) {
                                app.model_name = m.clone();
                                if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) { s.model = m; }
                            }
                            if let Some(tl) = result.get("thinkingLevel").or_else(|| result.get("level")).and_then(Value::as_str) {
                                app.thinking_level = tl.to_string();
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
                            } else if cmd_method == "daemon.new_session" || cmd_method == "daemon.fork" || cmd_method == "daemon.import_jsonl" {
                                app.history_loaded_sids.clear();
                            }
                            changed = true;
                        } else {
                            let err = error.unwrap_or_else(|| "command failed".into());
                            if let Some(s) = app.sessions.get_mut(app.focus_agent_idx) {
                                s.blocks.push(Block::AssistantText { text: format!("[slash] {}", err) });
                            }
                            changed = true;
                        }
                    } else if tag.starts_with("history:") {
                        let sid = tag["history:".len()..].to_string();
                        if ok {
                            let blocks = convert_history_blocks_with_lookup(&result, Some(&SessionLookup::from_app(app)));
                            if let Some(idx) = session_index_by_sid(app, &sid) {
                                let was_streaming = app.sessions[idx].status == AgentStatus::Running;
                                app.sessions[idx].blocks = blocks;
                                if !was_streaming { app.sessions[idx].status = AgentStatus::Idle; }
                            } else if app.active_session_id.as_deref() == Some(sid.as_str()) || app.sessions.len() == 1 {
                                // Active session fallback only when session list has not arrived yet.
                                let sid_known = session_id_of_slot(app, 0);
                                if sid_known.as_deref() == Some(sid.as_str()) || sid_known.is_none() {
                                    app.sessions[0].blocks = blocks;
                                }
                            }
                            app.history_loaded_sids.insert(sid);
                            changed = true;
                        }
                    } else if tag.starts_with("stats:") {
                        let sid = tag["stats:".len()..].to_string();
                        if ok {
                            let pct = extract_context_percent(&result);
                            if let Some(idx) = session_index_by_sid(app, &sid) {
                                app.sessions[idx].set_context_percent(pct);
                                if let Some(st) = result.get("isStreaming").and_then(Value::as_bool) {
                                    app.sessions[idx].status = if st { AgentStatus::Running } else { AgentStatus::Idle };
                                }
                                if let Some(m) = crate::mock::extract_model_label(result.get("model")) {
                                    app.sessions[idx].model = m.clone();
                                    if idx == app.focus_agent_idx { app.model_name = m; }
                                }
                                if let Some(tl) = result.get("thinkingLevel").and_then(Value::as_str) {
                                    if idx == app.focus_agent_idx { app.thinking_level = tl.to_string(); }
                                }
                                changed = true;
                            }
                            if app.active_session_id.as_deref() == Some(sid.as_str()) {
                                if let Some(w) = result.pointer("/contextWindow").and_then(Value::as_f64) {
                                    app.context_window = Some(w as u64);
                                }
                            }
                        } else if error.as_deref().unwrap_or("").contains("method_not_found") {
                            // Fallback to daemon.get_session_stats / daemon.get_state via daemon.raw
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.send_rpc_tracked("daemon.raw", json!({ "type": "get_session_stats", "activeSessionId": sid }), Some(format!("stats_fallback:{}", sid)));
                            }
                        }
                    } else if tag.starts_with("stats_fallback:") {
                        if ok {
                            let sid = tag["stats_fallback:".len()..].to_string();
                            let data = result.get("data").cloned().unwrap_or_else(|| result.clone());
                            if let Some(idx) = session_index_by_sid(app, &sid) {
                                app.sessions[idx].set_context_percent(extract_context_percent(&data));
                                changed = true;
                            }
                        }
                    } else if tag == "sessions.list.refresh" {
                        if ok {
                            app.session_refresh_in_flight = false;
                            if let Some(ctrl) = app.bridge.as_ref() {
                                if let Ok(mut t) = ctrl.last_list_refresh.lock() { *t = Instant::now(); }
                            }
                            apply_sessions_list_result(app, &result, cx);
                            changed = true;
                        } else {
                            app.session_refresh_in_flight = false;
                        }
                    } else if tag == "models.list" {
                        if ok {
                            let list = extract_model_id_list(&result);
                            if !list.is_empty() {
                                // Prioritize models from the currently active provider so the dropdown is immediately useful.
                                let cur_provider = app.model_name.split('/').next().unwrap_or("").to_string();
                                let mut reordered = list;
                                if !cur_provider.is_empty() {
                                    reordered.sort_by_key(|m| if m.starts_with(&format!("{}/", cur_provider)) { 0 } else { 1 });
                                }
                                app.available_models = reordered;
                                changed = true;
                            }
                        }
                    } else if tag.starts_with("session.new:") {
                        if ok {
                            request_sessions_refresh(app, true);
                            if let Some(res_sid) = result.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string())
                                .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string())) {
                                app.pending_focus_sid = Some(res_sid);
                            }
                        } else {
                            log_bridge(&format!("session.new failed: {:?}", error));
                        }
                        changed = true;
                    } else if tag.starts_with("session.fork:") {
                        if ok {
                            request_sessions_refresh(app, true);
                            if let Some(res_sid) = result.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string())
                                .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(|s| s.to_string())) {
                                app.pending_focus_sid = Some(res_sid);
                            }
                        } else {
                            log_bridge(&format!("session.fork failed: {:?}", error));
                        }
                        changed = true;
                    } else if tag.starts_with("session.rename:") || tag.starts_with("model.set:") || tag.starts_with("thinking.set:") || tag.starts_with("inspect.assign:") || tag.starts_with("inspect.delete:") {
                        request_sessions_refresh(app, true);
                        if tag.starts_with("inspect.assign:") || tag.starts_with("inspect.delete:") {
                            if let Some(sid) = session_id_of_slot(app, app.inspect_state.target_agent_idx.unwrap_or(app.focus_agent_idx)) {
                                app.vars_dirty_sids.insert(sid);
                            }
                        }
                        if tag.starts_with("model.set:") || tag.starts_with("thinking.set:") {
                            // Refresh authoritative model/thinking state after set
                            request_initial_state_refresh(app);
                        }
                        changed = true;
                    } else if tag == "state.refresh" {
                        if ok {
                            apply_daemon_state_to_app(app, &result.get("state").cloned().unwrap_or(result.clone()));
                            changed = true;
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
                            changed = true;
                        }
                    }
                }
            }
            BridgeEvent::Notification { event, session_id, data } => {
                if event == "session.event" || event == "extension_ui_request" {
                    let sid_opt = event_session_id(session_id.as_deref(), &data);
                    let inner_ev = if data.get("event").and_then(|e| e.get("type")).is_some() {
                        data.get("event").cloned().unwrap_or(data.clone())
                    } else {
                        data.clone()
                    };
                    let updates = convert_session_event(&inner_ev);
                    let ev_type = inner_ev.get("type").and_then(Value::as_str).unwrap_or("");
                    let finished_turn = matches!(ev_type, "agent_end" | "turn_end" | "agent_settled");
                    if let Some(sid) = &sid_opt {
                        let known_idx = session_index_by_sid(app, sid);
                        if !updates.is_empty() {
                            if let Some(idx) = known_idx {
                                let lookup = SessionLookup::from_app(app);
                                apply_protocol_updates(&mut app.sessions[idx], updates, &lookup);
                            }
                            changed = true;
                        }
                        // On turn completion refresh history, inspect.list and stats for that exact session only.
                        if finished_turn {
                            if let Some(idx) = known_idx {
                                if let Some(s) = app.sessions.get_mut(idx) { s.status = AgentStatus::Idle; }
                            }
                            request_history_for_sid(app, sid);
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.request_inspect_refresh_for(sid);
                            }
                            request_stats_for_sid(app, sid);
                            changed = true;
                        } else if ev_type == "tool_execution_end" || ev_type == "message_end" {
                            if let Some(ctrl) = app.bridge.as_ref() {
                                ctrl.request_inspect_refresh_for(sid);
                            }
                            request_stats_for_sid(app, sid);
                        }
                    } else if !updates.is_empty() {
                        // No session id at all: apply to primary active session (never random focused other session).
                        let primary_idx = app.active_session_id.as_deref().and_then(|sid| session_index_by_sid(app, sid)).unwrap_or(0);
                        let lookup = SessionLookup::from_app(app);
                        if let Some(s) = app.sessions.get_mut(primary_idx) {
                            apply_protocol_updates(s, updates, &lookup);
                            changed = true;
                        }
                    }
                } else if event == "daemon.disconnected" {
                    if let Some(ctrl) = app.bridge.as_ref() {
                        if let Ok(mut slot) = ctrl.client.lock() { *slot = None; }
                        ctrl.set_state(BridgeConnectionState::OfflineMock);
                    }
                    app.bridge_connected = false;
                    app.bridge_state_label = "pending connection".into();
                    changed = true;
                } else if event == "daemon.ready" {
                    if let Some(sid) = data.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string()) {
                        app.active_session_id = Some(sid.clone());
                        if let Some(ctrl) = app.bridge.as_ref() {
                            if let Ok(mut g) = ctrl.active_session_id.lock() { *g = Some(sid); }
                            ctrl.set_state(BridgeConnectionState::Connected);
                            if let Ok(mut ns) = ctrl.needs_full_sync.lock() { *ns = true; }
                        }
                    }
                    changed = true;
                } else if event == "roster.update" {
                    request_sessions_refresh(app, false);
                    changed = true;
                }
            }
            BridgeEvent::Connected => {}
        }
    }

    if changed {
        cx.notify();
    }
}

fn request_sessions_refresh(app: &mut PrimeAgentApp, force: bool) {
    let Some(ctrl) = app.bridge.as_ref() else { return; };
    if !ctrl.current_state().is_connected() { return; }
    if app.session_refresh_in_flight { return; }
    if !force {
        if let Ok(t) = ctrl.last_list_refresh.lock() {
            if t.elapsed() < Duration::from_secs(2) { return; }
        }
    }
    app.session_refresh_in_flight = true;
    if ctrl.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into())).is_none() {
        app.session_refresh_in_flight = false;
    }
}

fn request_initial_state_refresh(app: &mut PrimeAgentApp) {
    if let Some(ctrl) = app.bridge.as_ref() {
        ctrl.send_rpc_tracked("daemon.raw", json!({ "type": "get_connection_state" }), Some("state.refresh".into()));
    }
}

fn apply_daemon_state_to_app(app: &mut PrimeAgentApp, state: &Value) {
    let state = if state.get("data").and_then(Value::as_object).is_some() && state.get("model").is_none() {
        state.get("data").unwrap()
    } else { state };
    if let Some(asid) = state.get("activeSessionId").and_then(Value::as_str).map(|s| s.to_string()) {
        app.active_session_id = Some(asid.clone());
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(mut g) = ctrl.active_session_id.lock() { *g = Some(asid); }
        }
    }
    if let Some(m) = crate::mock::extract_model_label(state.get("model")) {
        app.model_name = m.clone();
        if let Some(idx) = app.active_session_id.as_deref().and_then(|sid| session_index_by_sid(app, sid)) {
            app.sessions[idx].model = m;
        } else if let Some(s) = app.sessions.get_mut(0) {
            s.model = m;
        }
    }
    if let Some(tl) = state.get("thinkingLevel").and_then(Value::as_str) {
        app.thinking_level = tl.to_string();
    }
    if let Some(cwd) = state.get("cwd").and_then(Value::as_str) {
        if let Some(s) = app.sessions.get_mut(0) {
            if s.cwd.is_empty() { s.cwd = cwd.to_string(); }
        }
    }
    if let Some(pct) = extract_context_percent(state) {
        let idx = app.active_session_id.as_deref().and_then(|sid| session_index_by_sid(app, sid)).unwrap_or(0);
        if let Some(s) = app.sessions.get_mut(idx) { s.set_context_percent(Some(pct)); }
    } else if state.get("contextUsage").is_some() {
        let idx = app.active_session_id.as_deref().and_then(|sid| session_index_by_sid(app, sid)).unwrap_or(0);
        if let Some(s) = app.sessions.get_mut(idx) { s.set_context_percent(None); }
    }
}

/// Map `sessions.list` result into `app.sessions`, preserving blocks/vars already fetched by activeSessionId.
pub fn apply_sessions_list_result(app: &mut PrimeAgentApp, result: &Value, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    let Some(arr) = result.get("sessions").and_then(Value::as_array) else { return; };
    let fallback_model = app.model_name.clone();
    if let Some(asid) = result.get("activeSessionId").and_then(Value::as_str) {
        app.active_session_id = Some(asid.to_string());
    }

    let mut old_by_sid: HashMap<String, AgentSessionData> = HashMap::new();
    for (i, s) in app.sessions.iter().enumerate() {
        if let Some(sid) = app.session_id_for_agent(i) {
            old_by_sid.insert(sid, s.clone());
        }
    }
    let new_vars_by_sid: HashMap<String, Vec<VarNode>> = HashMap::new();
    let mut new_sessions: Vec<AgentSessionData> = Vec::with_capacity(arr.len());
    let mut new_ids: HashMap<usize, String> = HashMap::new();
    let mut sid_to_idx: HashMap<String, usize> = HashMap::new();

    for (idx, item) in arr.iter().enumerate() {
        let Some(sid) = item.get("activeSessionId").and_then(Value::as_str)
            .or_else(|| item.get("sessionId").and_then(Value::as_str)).map(|s| s.to_string()) else { continue; };
        let mut s = crate::mock::AgentSessionData::from_session_summary(item, &fallback_model);
        if let Some(prev) = old_by_sid.get(&sid) {
            if !prev.blocks.is_empty() { s.blocks = prev.blocks.clone(); }
            if prev.ctx_percent.is_some() {
                s.ctx_percent = prev.ctx_percent;
                s.ctx_label = prev.ctx_label.clone();
            }
            if s.vars.is_empty() { s.vars = prev.vars.clone(); }
            if prev.status == AgentStatus::Running || prev.status == AgentStatus::Idle {
                if s.status != AgentStatus::Running { s.status = prev.status.clone(); }
            }
        }
        if let Some(vs) = app.vars_by_session.get(&sid) { s.vars = vs.clone(); }
        sid_to_idx.insert(sid.clone(), idx);
        new_ids.insert(idx, sid);
        new_sessions.push(s);
    }

    // Resolve parent_idx by parentActiveSessionId / parentSessionId (check item metadata).
    for (idx, item) in arr.iter().enumerate() {
        if idx >= new_sessions.len() { break; }
        let psid = item.get("parentActiveSessionId").and_then(Value::as_str)
            .or_else(|| item.get("parentSessionId").and_then(Value::as_str));
        if let Some(ps) = psid {
            if let Some(&pi) = sid_to_idx.get(ps) {
                new_sessions[idx].parent_idx = Some(pi);
                new_sessions[idx].role = AgentRole::Child;
            } else {
                // Match by sessionId of another item (in case parentActiveSessionId missing)
                let parent_idx = arr.iter().position(|other| other.get("sessionId").and_then(Value::as_str) == Some(ps));
                if let Some(pi) = parent_idx.filter(|&p| p < new_sessions.len()) {
                    new_sessions[idx].parent_idx = Some(pi);
                    new_sessions[idx].role = AgentRole::Child;
                }
            }
        } else {
            new_sessions[idx].parent_idx = None;
            new_sessions[idx].role = AgentRole::Root;
        }
    }

    // Choose focus: pending_focus_sid > current active_session_id > primary activeSessionId > 0.
    let target_sid = app.pending_focus_sid.take()
        .or_else(|| app.active_session_id.clone().filter(|sid| sid_to_idx.contains_key(sid)))
        .or_else(|| result.get("activeSessionId").and_then(Value::as_str).filter(|sid| sid_to_idx.contains_key(*sid)).map(|s| s.to_string()))
        .or_else(|| new_ids.get(&0).cloned());
    if new_sessions.is_empty() {
        // Keep one explicit connecting shell (empty blocks, no mock content) when daemon has zero sessions.
        let mut pending = AgentSessionData::new_pending("Connecting...", "");
        if app.model_name != "..." { pending.model = app.model_name.clone(); }
        app.sessions = vec![pending];
        app.session_id_to_index.clear();
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(mut m) = ctrl.session_ids.lock() { m.clear(); }
        }
        app.focus_agent_idx = 0;
        app.history_loaded_sids.clear();
        cx.notify();
        return;
    }
    let focus_idx = target_sid.as_deref().and_then(|sid| sid_to_idx.get(sid)).copied().unwrap_or(0);
    if let Some(fsid) = new_ids.get(&focus_idx).cloned() {
        app.active_session_id = Some(fsid);
    }

    // Snapshot old bindings and old index->sid map BEFORE overwriting app.sessions.
    let old_bindings_snapshot = app.bindings.clone();
    let old_idx_to_sid_map: HashMap<usize, String> = (0..app.sessions.len())
        .filter_map(|i| session_id_of_slot(app, i).map(|sid| (i, sid)))
        .collect();

    // Track removed sids to drop stale vars, keep others.
    let valid_sids: std::collections::HashSet<String> = new_ids.values().cloned().collect();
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
        if let Ok(mut cache) = ctrl.session_list_cache.lock() {
            cache.clear();
            for item in arr {
                if let Some(sid) = item.get("activeSessionId").and_then(Value::as_str) {
                    cache.insert(sid.to_string(), item.clone());
                }
            }
        }
        if let Some(client) = ctrl.get_client() {
            for sid in new_ids.values() {
                let _ = client.send_request("session.watch", json!({ "sessionId": sid }));
            }
        }
    }

    app.sessions = new_sessions;
    app.focus_agent_idx = focus_idx;
    if let Some(s) = app.sessions.get(focus_idx) {
        if s.model != "..." { app.model_name = s.model.clone(); }
    }

    // Remap bindings by real session id so panes stay on the same session across reorders.
    app.bindings.clear();
    for (leaf, old_i) in old_bindings_snapshot {
        if let Some(sid) = old_idx_to_sid_map.get(&old_i) {
            if let Some(&new_i) = sid_to_idx.get(sid) {
                app.bindings.insert(leaf, new_i);
            }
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
    // Also prefetch other sessions with messageCount > 0 so switching agent is instant.
    for (i, item) in arr.iter().enumerate() {
        if i == focus_idx { continue; }
        let count = item.get("messageCount").and_then(Value::as_u64).unwrap_or(0);
        if count > 0 {
            if let Some(sid) = new_ids.get(&i) {
                if !app.history_loaded_sids.contains(sid) { to_load.push(sid.clone()); }
            }
        }
    }
    for sid in to_load {
        request_history_for_sid(app, &sid);
        request_stats_for_sid(app, &sid);
    }
    // Request inspect.list for focused session when its vars are not loaded yet.
    if let Some(fsid) = new_ids.get(&focus_idx).cloned() {
        let need_vars = !app.vars_by_session.contains_key(&fsid) || app.vars_dirty_sids.contains(&fsid);
        if need_vars {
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
    if app.bindings.is_empty() {
        fn first_conv_leaf(t: &crate::state::TileNode) -> Option<String> {
            match t {
                crate::state::TileNode::Leaf { id, pane_type, .. } if *pane_type == crate::state::PaneType::Conversation => Some(id.clone()),
                crate::state::TileNode::Leaf { .. } => None,
                crate::state::TileNode::Split { first, second, .. } => first_conv_leaf(first).or_else(|| first_conv_leaf(second)),
            }
        }
        if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
            if let Some(leaf_id) = first_conv_leaf(tree) {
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
                apply_daemon_state_to_app(app, &initial);
            }
            request_sessions_refresh(app, true);
            request_initial_state_refresh(app);
            app.request_models_catalog(cx);
            if let Some(sid) = app.active_session_id.clone() {
                request_history_for_sid(app, &sid);
                request_stats_for_sid(app, &sid);
            }
            ctrl.request_inspect_refresh();
            cx.notify();
        }

        // Periodic lightweight sync: refresh sessions list every ~10s, stats & inspect every ~8s, retry missing history.
        let should_list = ctrl.last_list_refresh.lock().map(|t| t.elapsed() >= Duration::from_secs(10)).unwrap_or(false);
        if should_list {
            request_sessions_refresh(app, false);
        }
        let inspect_due = ctrl.last_inspect.lock().map(|t| t.elapsed() >= Duration::from_secs(8)).unwrap_or(false);
        if inspect_due {
            if let Some(sid) = session_id_of_slot(app, app.inspect_state.target_agent_idx.unwrap_or(app.focus_agent_idx)) {
                ctrl.request_inspect_refresh_for(&sid);
            }
        }
        let stats_due = ctrl.last_stats_refresh.lock().map(|t| t.elapsed() >= Duration::from_secs(5)).unwrap_or(false);
        if stats_due {
            if let Ok(mut t) = ctrl.last_stats_refresh.lock() { *t = Instant::now(); }
            // Refresh stats for active session and any streaming session.
            let mut sids: Vec<String> = Vec::new();
            if let Some(s) = session_id_of_slot(app, app.focus_agent_idx) { sids.push(s); }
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
            bg.timer(Duration::from_millis(400)).await;
            let alive = weak.update(async_cx, |app, cx| {
                crate::bridge_state::sync_app_connection(app, cx);
                crate::bridge_state::pump_bridge_events(app, cx);
            });
            if alive.is_err() {
                ctrl.stop.store(true, Ordering::Relaxed);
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
        assert_eq!(mapped[0].dirty_kind.as_deref(), Some("added"));
        assert_eq!(mapped[1].dirty_kind.as_deref(), Some("modified"));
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
}
