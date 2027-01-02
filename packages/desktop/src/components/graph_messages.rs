//! Inter-agent message edge extraction, caching, classification, and Bezier hit-testing
//! for the Agent Topology Canvas (`agent_graph_canvas`).
//!
//! Data sources (merged & deduplicated):
//! 1. Live in-memory `AgentSessionData.blocks` (`Block::AgentMessage` & `Block::Spawn`) — zero latency.
//! 2. Background cached JSONL session transcript scanner — discovers all `sentAgentMessages` (outbound)
//!    and `custom_message` (`customType == "agent_message"`, inbound) across saved & active sessions in
//!    the current Graph scope, keyed by `(canonical_path, len, mtime)` so unchanged files cost ~0 ms.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::mock::{AgentSessionData, Block};

/// Visual semantic direction of a message edge on the Graph canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeDirectionRole {
    /// Outbound / Send message edge (from focused/selected node, or parent -> child / initiator -> peer).
    Send,
    /// Inbound / Receive message edge (into focused/selected node, or child -> parent / reply -> initiator).
    Receive,
}

/// Active or hovered edge selection on the Graph canvas.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EdgeSelection {
    Spawn {
        key: String,
        parent_key: String,
        child_key: String,
    },
    Message {
        key: String,
        from_key: String,
        to_key: String,
    },
}

impl EdgeSelection {
    pub fn key(&self) -> &str {
        match self {
            EdgeSelection::Spawn { key, .. } => key,
            EdgeSelection::Message { key, .. } => key,
        }
    }
}

/// Lightweight identity descriptor for a node in the current Graph view.
#[derive(Clone, Debug)]
pub struct GraphNodeRef<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub active_id: &'a str,
    pub session_id: &'a str,
    pub session_path: &'a str,
    pub slot_idx: Option<usize>,
}

/// One deduplicated inter-agent message recorded on a directed edge `from -> to`.
#[derive(Clone, Debug)]
pub struct GraphMessageItem {
    pub id: String,
    pub role: String,
    pub body: String,
    pub delivery: String,
    pub timestamp_raw: String,
    pub time_short: String,
    pub observed_sent: bool,
    pub observed_received: bool,
}

/// Aggregated directed message edge `from_idx -> to_idx` between two Graph nodes.
#[derive(Clone, Debug)]
pub struct GraphMessageEdge {
    pub key: String,
    pub from_idx: usize,
    pub to_idx: usize,
    pub from_key: String,
    pub to_key: String,
    pub from_name: String,
    pub to_name: String,
    pub role_summary: String,
    pub messages: Vec<GraphMessageItem>,
    pub total_count: usize,
    pub delivered_count: usize,
    pub queued_count: usize,
    pub visual_kind: EdgeDirectionRole,
    pub has_reverse: bool,
}

/// Raw message record extracted from a single session's `.jsonl` file.
#[derive(Clone, Debug)]
pub struct RawFileMessageRecord {
    pub is_sent: bool,
    pub id: String,
    pub peer_active_id: String,
    pub peer_session_id: String,
    pub peer_name: String,
    pub peer_role: String,
    pub body: String,
    pub delivery: String,
    pub timestamp_raw: String,
    pub time_short: String,
}

#[derive(Clone, Debug, Default)]
pub struct ScannedSessionMessages {
    pub records: Vec<RawFileMessageRecord>,
    pub spawn_task: Option<String>,
}

struct CachedFileScan {
    len: u64,
    mtime_nanos: u128,
    data: Arc<ScannedSessionMessages>,
}

static FILE_SCAN_CACHE: OnceLock<Mutex<HashMap<String, CachedFileScan>>> = OnceLock::new();
static MSG_SCAN_RUNNING: AtomicBool = AtomicBool::new(false);
static MSG_SCAN_EPOCH: AtomicU64 = AtomicU64::new(0);

const MAX_CACHED_FILES: usize = 1024;
const MAX_SCAN_BATCH_FILES: usize = 160;
const MAX_STORED_MESSAGES_PER_EDGE: usize = 100;
const MAX_BODY_CHARS: usize = 4000;

fn scan_cache() -> &'static Mutex<HashMap<String, CachedFileScan>> {
    FILE_SCAN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn message_scan_epoch() -> u64 {
    MSG_SCAN_EPOCH.load(Ordering::Relaxed)
}

fn canonical_path_key(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let norm = trimmed.replace('\\', "/");
    let norm = norm.trim_end_matches('/');
    #[cfg(windows)]
    {
        norm.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm.to_string()
    }
}

fn file_sig(path: &str) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime_nanos))
}

fn extract_short_time(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    // ISO-8601 e.g. "2026-12-26T15:47:20.659Z" -> "15:47:20"
    if let Some(t_pos) = s.find('T') {
        let rest = &s[t_pos + 1..];
        if rest.len() >= 8 && rest.as_bytes()[2] == b':' && rest.as_bytes()[5] == b':' {
            return rest[..8].to_string();
        }
        if rest.len() >= 5 && rest.as_bytes()[2] == b':' {
            return rest[..5].to_string();
        }
    }
    // Already HH:MM or HH:MM:SS
    if s.len() >= 5 && s.as_bytes().get(2) == Some(&b':') {
        return s.chars().take(8).collect();
    }
    s.chars().take(16).collect()
}

fn truncate_body(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= MAX_BODY_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(MAX_BODY_CHARS).collect();
        out.push_str("…");
        out
    }
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    String::new()
}

fn normalize_role(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "parent" => "parent".to_string(),
        "child" | "subagent" => "child".to_string(),
        "sibling" | "peer" => "sibling".to_string(),
        _ => String::new(),
    }
}

/// Parse all `agent_message` (inbound) and `sentAgentMessages` (outbound) records from a `.jsonl` reader.
pub fn parse_session_jsonl_messages<R: BufRead>(mut reader: R) -> ScannedSessionMessages {
    let mut out = ScannedSessionMessages::default();
    let mut line = String::with_capacity(4096);

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        // Fast substring pre-filter avoids JSON parsing on >99% of transcript lines.
        let has_in = line.contains("\"agent_message\"");
        let has_out = line.contains("\"sentAgentMessages\"");
        if !has_in && !has_out {
            continue;
        }
        // Skip pathological multi-megabyte image lines that only happen to mention the word in a huge blob.
        if line.len() > 8 * 1024 * 1024 {
            continue;
        }

        let Ok(obj) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let entry_ts = str_field(&obj, &["timestamp"]);

        // 1. Inbound: custom_message with customType == "agent_message" (either top-level or inside `message`).
        if has_in {
            let ct_top = obj.get("customType").and_then(Value::as_str).unwrap_or("");
            let msg_obj = obj.get("message");
            let ct_msg = msg_obj.and_then(|m| m.get("customType")).and_then(Value::as_str).unwrap_or("");
            let container = if ct_top == "agent_message" {
                Some(&obj)
            } else if ct_msg == "agent_message" {
                msg_obj
            } else {
                None
            };
            if let Some(c) = container {
                let details = c.get("details").unwrap_or(&Value::Null);
                let msg_id = str_field(details, &["id"]);
                let body_raw = details
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| c.get("content").and_then(Value::as_str))
                    .unwrap_or("");
                let body = truncate_body(body_raw);
                if !body.is_empty() {
                    if msg_id.starts_with("spawn:") {
                        if out.spawn_task.is_none() {
                            out.spawn_task = Some(body);
                        }
                    } else {
                        let from = details.get("from").or_else(|| details.get("sender")).unwrap_or(&Value::Null);
                        let peer_active_id = str_field(from, &["activeSessionId", "active_session_id"]);
                        let peer_session_id = str_field(from, &["sessionId", "session_id"]);
                        let peer_name = str_field(from, &["sessionName", "session_name", "name"]);
                        let peer_role = normalize_role(&str_field(details, &["fromRelationship", "peerRole"]));
                        let ts_raw = if !entry_ts.is_empty() {
                            entry_ts.clone()
                        } else {
                            str_field(c, &["timestamp"])
                        };
                        let time_short = extract_short_time(&ts_raw);
                        out.records.push(RawFileMessageRecord {
                            is_sent: false,
                            id: msg_id,
                            peer_active_id,
                            peer_session_id,
                            peer_name,
                            peer_role,
                            body,
                            delivery: "delivered".to_string(),
                            timestamp_raw: ts_raw,
                            time_short,
                        });
                    }
                }
            }
        }

        // 2. Outbound: toolResult.details.sentAgentMessages (inside `message.details` or top-level `details`).
        if has_out {
            let sent_arr = obj
                .get("message")
                .and_then(|m| m.get("details"))
                .and_then(|d| d.get("sentAgentMessages"))
                .and_then(Value::as_array)
                .or_else(|| {
                    obj.get("details")
                        .and_then(|d| d.get("sentAgentMessages"))
                        .and_then(Value::as_array)
                });
            if let Some(arr) = sent_arr {
                for sm in arr {
                    let body = truncate_body(&str_field(sm, &["message", "body"]));
                    if body.is_empty() {
                        continue;
                    }
                    let msg_id = str_field(sm, &["id"]);
                    let target = sm.get("target").unwrap_or(&Value::Null);
                    let peer_active_id = str_field(target, &["activeSessionId", "active_session_id"]);
                    let peer_session_id = str_field(target, &["sessionId", "session_id"]);
                    let peer_name = {
                        let t = str_field(target, &["sessionName", "session_name", "name"]);
                        if !t.is_empty() { t } else { str_field(sm, &["peerName"]) }
                    };
                    let peer_role = normalize_role(&str_field(sm, &["receiverRole", "peerRole"]));
                    let delivery = {
                        let d = str_field(sm, &["deliveryStatus", "delivery"]);
                        if d.is_empty() { "sent".to_string() } else { d }
                    };
                    let ts_raw = {
                        let specific = str_field(sm, &["deliveredAt", "queuedAt", "timestamp"]);
                        if !specific.is_empty() { specific } else { entry_ts.clone() }
                    };
                    let time_short = extract_short_time(&ts_raw);
                    out.records.push(RawFileMessageRecord {
                        is_sent: true,
                        id: msg_id,
                        peer_active_id,
                        peer_session_id,
                        peer_name,
                        peer_role,
                        body,
                        delivery,
                        timestamp_raw: ts_raw,
                        time_short,
                    });
                }
            }
        }
    }

    out
}

/// Scan one session `.jsonl` file, returning cached results immediately if `(len, mtime)` matches.
pub fn scan_session_file_cached(path: &str) -> Arc<ScannedSessionMessages> {
    let key = canonical_path_key(path);
    if key.is_empty() {
        return Arc::new(ScannedSessionMessages::default());
    }
    let Some((len, mtime_nanos)) = file_sig(path) else {
        return Arc::new(ScannedSessionMessages::default());
    };
    if let Ok(g) = scan_cache().lock() {
        if let Some(hit) = g.get(&key) {
            if hit.len == len && hit.mtime_nanos == mtime_nanos {
                return Arc::clone(&hit.data);
            }
        }
    }
    let parsed = match File::open(path) {
        Ok(f) => Arc::new(parse_session_jsonl_messages(BufReader::with_capacity(64 * 1024, f))),
        Err(_) => Arc::new(ScannedSessionMessages::default()),
    };
    if let Ok(mut g) = scan_cache().lock() {
        if g.len() >= MAX_CACHED_FILES && !g.contains_key(&key) {
            // Simple bounded eviction when cache grows very large.
            let drop_keys: Vec<String> = g.keys().take(MAX_CACHED_FILES / 4).cloned().collect();
            for dk in drop_keys {
                g.remove(&dk);
            }
        }
        g.insert(
            key,
            CachedFileScan {
                len,
                mtime_nanos,
                data: Arc::clone(&parsed),
            },
        );
    }
    parsed
}

/// Non-blocking cache read for the UI render path (never touches disk).
pub fn get_cached_session_messages(path: &str) -> Option<Arc<ScannedSessionMessages>> {
    let key = canonical_path_key(path);
    if key.is_empty() {
        return None;
    }
    scan_cache()
        .lock()
        .ok()
        .and_then(|g| g.get(&key).map(|e| Arc::clone(&e.data)))
}

/// Trigger a bounded asynchronous background scan for any session `.jsonl` files that are missing
/// from or newer than `FILE_SCAN_CACHE`. Returns `true` if a background scan was launched.
pub fn request_background_message_scan(paths: Vec<String>) -> bool {
    if paths.is_empty() {
        return false;
    }
    // Deduplicate paths cleanly before taking the single-flight lock.
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in paths {
        let k = canonical_path_key(&p);
        if !k.is_empty() && seen.insert(k) {
            unique.push(p);
            if unique.len() >= MAX_SCAN_BATCH_FILES {
                break;
            }
        }
    }
    if unique.is_empty() {
        return false;
    }
    // Quick check without spawning a thread if every path is already cached (staleness checked inside worker
    // only on periodic refresh or if at least one path is uncached).
    let needs_work = if let Ok(g) = scan_cache().lock() {
        unique.iter().any(|p| {
            let k = canonical_path_key(p);
            match g.get(&k) {
                None => true,
                Some(entry) => file_sig(p)
                    .map(|(l, m)| l != entry.len || m != entry.mtime_nanos)
                    .unwrap_or(false),
            }
        })
    } else {
        false
    };
    if !needs_work {
        return false;
    }
    if MSG_SCAN_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("pa-graph-msg-scan".into())
        .spawn(move || {
            let mut changed = false;
            for p in unique {
                let k = canonical_path_key(&p);
                let prev_sig = scan_cache()
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&k).map(|e| (e.len, e.mtime_nanos)));
                let cur_sig = file_sig(&p);
                if cur_sig.is_some() && cur_sig != prev_sig {
                    let _ = scan_session_file_cached(&p);
                    changed = true;
                }
            }
            if changed {
                MSG_SCAN_EPOCH.fetch_add(1, Ordering::Release);
            }
            MSG_SCAN_RUNNING.store(false, Ordering::Release);
        })
        .is_ok();
    if !spawned {
        MSG_SCAN_RUNNING.store(false, Ordering::Release);
    }
    spawned
}

fn body_fingerprint(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for ch in s.trim().chars().take(120) {
        if ch.is_whitespace() {
            continue;
        }
        h = (h ^ (ch as u64)).wrapping_mul(0x100000001b3);
    }
    h
}

fn compute_depths(parents: &[Option<usize>]) -> Vec<usize> {
    let n = parents.len();
    let mut depths = vec![0usize; n];
    for i in 0..n {
        let mut d = 0usize;
        let mut cur = parents[i];
        let mut guard = 0usize;
        while let Some(p) = cur {
            if p >= n || guard > n {
                break;
            }
            d += 1;
            cur = parents[p];
            guard += 1;
        }
        depths[i] = d;
    }
    depths
}

fn describe_pair_role(
    from_idx: usize,
    to_idx: usize,
    parents: &[Option<usize>],
    fallback_role: &str,
) -> String {
    if parents.get(to_idx).copied().flatten() == Some(from_idx) {
        "Parent → Child".to_string()
    } else if parents.get(from_idx).copied().flatten() == Some(to_idx) {
        "Child → Parent".to_string()
    } else if parents.get(from_idx).copied().flatten().is_some()
        && parents.get(from_idx) == parents.get(to_idx)
    {
        "Sibling → Sibling".to_string()
    } else if !fallback_role.is_empty() {
        match fallback_role {
            "child" => "To Child".to_string(),
            "parent" => "To Parent".to_string(),
            "sibling" => "Sibling".to_string(),
            other => other.to_string(),
        }
    } else {
        "Agent → Agent".to_string()
    }
}

/// Output of building all message edges and spawn task prompts for the active Graph scope.
pub struct GraphEdgeMetadata {
    pub message_edges: Vec<GraphMessageEdge>,
    pub spawn_tasks: HashMap<(usize, usize), String>,
}

/// Merge live in-memory `Block::AgentMessage` / `Block::Spawn` with cached `.jsonl` scans to build
/// deduplicated directed message edges (`from -> to`), classify each as `Send` vs `Receive`, and
/// collect spawn task prompts for Spawn edge detail popovers.
pub fn build_graph_edge_metadata(
    nodes: &[GraphNodeRef<'_>],
    parents: &[Option<usize>],
    live_sessions: &[AgentSessionData],
    selected_node_idx: Option<usize>,
    focus_node_idx: usize,
) -> GraphEdgeMetadata {
    let n = nodes.len();
    if n == 0 {
        return GraphEdgeMetadata {
            message_edges: Vec::new(),
            spawn_tasks: HashMap::new(),
        };
    }

    // Build O(1) resolution indices across the displayed graph nodes.
    let mut by_active_id: HashMap<&str, usize> = HashMap::with_capacity(n);
    let mut by_session_id: HashMap<&str, usize> = HashMap::with_capacity(n);
    let mut by_slot: HashMap<usize, usize> = HashMap::with_capacity(n);
    let mut by_name_list: HashMap<String, Vec<usize>> = HashMap::with_capacity(n);

    for (i, node) in nodes.iter().enumerate() {
        if !node.active_id.is_empty() {
            by_active_id.entry(node.active_id).or_insert(i);
        }
        if !node.session_id.is_empty() {
            by_session_id.entry(node.session_id).or_insert(i);
        }
        if let Some(slot) = node.slot_idx {
            by_slot.entry(slot).or_insert(i);
        }
        let nm = node.name.trim().to_ascii_lowercase();
        if !nm.is_empty() && nm != "unnamed session" && nm != "session" {
            by_name_list.entry(nm).or_default().push(i);
        }
    }

    // Resolve a peer reference relative to `self_idx`, preferring exact IDs, then slot, then family-aware name match.
    let resolve_peer = |self_idx: usize,
                        active_id: &str,
                        session_id: &str,
                        slot_opt: Option<usize>,
                        peer_name: &str,
                        peer_role: &str|
     -> Option<usize> {
        if !active_id.is_empty() {
            if let Some(&i) = by_active_id.get(active_id) {
                if i != self_idx {
                    return Some(i);
                }
            }
        }
        if !session_id.is_empty() {
            if let Some(&i) = by_session_id.get(session_id) {
                if i != self_idx {
                    return Some(i);
                }
            }
        }
        if let Some(slot) = slot_opt {
            if let Some(&i) = by_slot.get(&slot) {
                if i != self_idx {
                    return Some(i);
                }
            }
        }
        let nm = peer_name.trim().to_ascii_lowercase();
        if !nm.is_empty() {
            if let Some(cands) = by_name_list.get(&nm) {
                let filtered: Vec<usize> = cands.iter().copied().filter(|&i| i != self_idx).collect();
                if filtered.len() == 1 {
                    return Some(filtered[0]);
                }
                if filtered.len() > 1 {
                    // Disambiguate by tree relationship if multiple nodes share the same display name.
                    for &c in &filtered {
                        let matches_rel = match peer_role {
                            "parent" => parents.get(self_idx).copied().flatten() == Some(c),
                            "child" => parents.get(c).copied().flatten() == Some(self_idx),
                            "sibling" => {
                                parents.get(self_idx) == parents.get(c)
                            }
                            _ => false,
                        };
                        if matches_rel {
                            return Some(c);
                        }
                    }
                    return Some(filtered[0]);
                }
            }
        }
        // Last resort for explicit parent role when parent is known in tree.
        if peer_role == "parent" {
            if let Some(p) = parents.get(self_idx).copied().flatten() {
                if p < n && p != self_idx {
                    return Some(p);
                }
            }
        }
        None
    };

    // Per directed pair `(from_idx, to_idx)`, collect deduplicated messages.
    struct EdgeAcc {
        items: Vec<GraphMessageItem>,
        id_to_pos: HashMap<String, usize>,
        fallback_to_pos: HashMap<(u64, String), usize>,
        first_role: String,
    }

    let mut acc_map: HashMap<(usize, usize), EdgeAcc> = HashMap::new();
    let mut spawn_tasks: HashMap<(usize, usize), String> = HashMap::new();

    let mut push_msg = |from_idx: usize,
                        to_idx: usize,
                        id: String,
                        role: String,
                        body: String,
                        delivery: String,
                        ts_raw: String,
                        time_short: String,
                        is_sent: bool| {
        if from_idx >= n || to_idx >= n || from_idx == to_idx || body.trim().is_empty() {
            return;
        }
        let entry = acc_map.entry((from_idx, to_idx)).or_insert_with(|| EdgeAcc {
            items: Vec::new(),
            id_to_pos: HashMap::new(),
            fallback_to_pos: HashMap::new(),
            first_role: role.clone(),
        });
        if entry.first_role.is_empty() && !role.is_empty() {
            entry.first_role = role.clone();
        }

        // Deduplicate by exact `agentmsg_*` id first, or by `(body_fingerprint, HH:MM)` fallback.
        let hhmm: String = time_short.chars().take(5).collect();
        let bfp = body_fingerprint(&body);
        let existing_pos = if !id.is_empty() {
            entry.id_to_pos.get(&id).copied()
        } else {
            None
        }
        .or_else(|| entry.fallback_to_pos.get(&(bfp, hhmm.clone())).copied())
        .or_else(|| {
            // Also match when one record has empty time_short and identical body fingerprint.
            if !hhmm.is_empty() {
                entry.fallback_to_pos.get(&(bfp, String::new())).copied()
            } else {
                entry
                    .items
                    .iter()
                    .position(|it| body_fingerprint(&it.body) == bfp)
            }
        });

        if let Some(pos) = existing_pos {
            let item = &mut entry.items[pos];
            if is_sent {
                item.observed_sent = true;
            } else {
                item.observed_received = true;
            }
            if item.id.is_empty() && !id.is_empty() {
                item.id = id.clone();
                entry.id_to_pos.insert(id, pos);
            }
            if item.observed_received {
                item.delivery = "delivered".to_string();
            } else if item.delivery.is_empty() && !delivery.is_empty() {
                item.delivery = delivery;
            }
            if item.timestamp_raw.is_empty() && !ts_raw.is_empty() {
                item.timestamp_raw = ts_raw;
            }
            if item.time_short.is_empty() && !time_short.is_empty() {
                item.time_short = time_short;
            }
            if body.len() > item.body.len() {
                item.body = body;
            }
            return;
        }

        let pos = entry.items.len();
        if !id.is_empty() {
            entry.id_to_pos.insert(id.clone(), pos);
        }
        entry.fallback_to_pos.insert((bfp, hhmm), pos);
        entry.items.push(GraphMessageItem {
            id,
            role,
            body,
            delivery: if !is_sent {
                "delivered".to_string()
            } else if delivery.is_empty() {
                "sent".to_string()
            } else {
                delivery
            },
            timestamp_raw: ts_raw,
            time_short,
            observed_sent: is_sent,
            observed_received: !is_sent,
        });
    };

    // Pass 1: cached JSONL scans (full IDs, timestamps, and saved/background session coverage).
    for (ni, node) in nodes.iter().enumerate() {
        if node.session_path.is_empty() {
            continue;
        }
        let Some(scanned) = get_cached_session_messages(node.session_path) else {
            continue;
        };
        if let Some(ref task) = scanned.spawn_task {
            if let Some(p) = parents.get(ni).copied().flatten() {
                if p < n && p != ni {
                    spawn_tasks.entry((p, ni)).or_insert_with(|| task.clone());
                }
            }
        }
        for rec in &scanned.records {
            let peer_opt = resolve_peer(
                ni,
                &rec.peer_active_id,
                &rec.peer_session_id,
                None,
                &rec.peer_name,
                &rec.peer_role,
            );
            let Some(peer_idx) = peer_opt else {
                continue;
            };
            let (from_idx, to_idx) = if rec.is_sent {
                (ni, peer_idx)
            } else {
                (peer_idx, ni)
            };
            push_msg(
                from_idx,
                to_idx,
                rec.id.clone(),
                rec.peer_role.clone(),
                rec.body.clone(),
                rec.delivery.clone(),
                rec.timestamp_raw.clone(),
                rec.time_short.clone(),
                rec.is_sent,
            );
        }
    }

    // Pass 2: live in-memory `AgentSessionData.blocks` (immediate real-time updates before disk flush).
    for (ni, node) in nodes.iter().enumerate() {
        let Some(slot_idx) = node.slot_idx else {
            continue;
        };
        let Some(sess) = live_sessions.get(slot_idx) else {
            continue;
        };
        for blk in &sess.blocks {
            match blk {
                Block::Spawn {
                    child_name,
                    child_agent_idx,
                    task,
                    ..
                } => {
                    if !task.trim().is_empty() {
                        let slot_opt = (*child_agent_idx < live_sessions.len()).then_some(*child_agent_idx);
                        if let Some(ch_idx) = resolve_peer(ni, "", "", slot_opt, child_name, "child") {
                            spawn_tasks.entry((ni, ch_idx)).or_insert_with(|| truncate_body(task));
                        }
                    }
                }
                Block::AgentMessage {
                    direction,
                    peer_name,
                    peer_role,
                    peer_agent_idx,
                    label,
                    body,
                    delivery,
                    time,
                } => {
                    // Skip synthetic spawn task prompt blocks (handled on Spawn edge details).
                    if label == "Task from parent" && direction == "in" && peer_role == "parent" {
                        if let Some(p) = parents.get(ni).copied().flatten() {
                            if p < n && p != ni {
                                spawn_tasks.entry((p, ni)).or_insert_with(|| truncate_body(body));
                            }
                        }
                        continue;
                    }
                    let is_sent = direction == "out";
                    let slot_opt = (*peer_agent_idx < live_sessions.len()).then_some(*peer_agent_idx);
                    let Some(peer_idx) = resolve_peer(ni, "", "", slot_opt, peer_name, peer_role) else {
                        continue;
                    };
                    let (from_idx, to_idx) = if is_sent {
                        (ni, peer_idx)
                    } else {
                        (peer_idx, ni)
                    };
                    push_msg(
                        from_idx,
                        to_idx,
                        String::new(),
                        peer_role.clone(),
                        truncate_body(body),
                        delivery.clone(),
                        String::new(),
                        extract_short_time(time),
                        is_sent,
                    );
                }
                _ => {}
            }
        }
    }

    // Build sorted final edge list & classify Send vs Receive visual roles.
    let depths = compute_depths(parents);
    let pair_keys: HashSet<(usize, usize)> = acc_map.keys().copied().collect();
    let mut pairs: Vec<(usize, usize)> = acc_map.keys().copied().collect();
    pairs.sort_unstable();

    // Precompute earliest timestamp string per directed edge for deterministic peer initiator tie-breaking.
    let earliest_ts: HashMap<(usize, usize), String> = acc_map
        .iter()
        .map(|(&k, v)| {
            let min_ts = v
                .items
                .iter()
                .map(|m| m.timestamp_raw.as_str())
                .filter(|s| !s.is_empty())
                .min()
                .unwrap_or("")
                .to_string();
            (k, min_ts)
        })
        .collect();

    let mut message_edges: Vec<GraphMessageEdge> = Vec::with_capacity(pairs.len());
    for (from_idx, to_idx) in pairs {
        let Some(mut acc) = acc_map.remove(&(from_idx, to_idx)) else {
            continue;
        };
        if acc.items.is_empty() {
            continue;
        }
        // Sort chronologically when timestamps are available; otherwise preserve insertion order.
        if acc.items.iter().any(|m| !m.timestamp_raw.is_empty()) {
            acc.items.sort_by(|a, b| a.timestamp_raw.cmp(&b.timestamp_raw));
        }

        let total_count = acc.items.len();
        let delivered_count = acc
            .items
            .iter()
            .filter(|m| m.observed_received || m.delivery.eq_ignore_ascii_case("delivered"))
            .count();
        let queued_count = acc
            .items
            .iter()
            .filter(|m| !m.observed_received && m.delivery.eq_ignore_ascii_case("queued"))
            .count();

        // Keep most recent `MAX_STORED_MESSAGES_PER_EDGE` messages for smooth popover rendering.
        let messages = if acc.items.len() > MAX_STORED_MESSAGES_PER_EDGE {
            acc.items.split_off(acc.items.len() - MAX_STORED_MESSAGES_PER_EDGE)
        } else {
            acc.items
        };

        let has_reverse = pair_keys.contains(&(to_idx, from_idx));
        let visual_kind = classify_edge_direction_role(
            from_idx,
            to_idx,
            parents,
            &depths,
            selected_node_idx,
            focus_node_idx,
            has_reverse,
            earliest_ts.get(&(from_idx, to_idx)).map(String::as_str).unwrap_or(""),
            earliest_ts.get(&(to_idx, from_idx)).map(String::as_str).unwrap_or(""),
            &messages,
        );

        let from_key = nodes[from_idx].key.to_string();
        let to_key = nodes[to_idx].key.to_string();
        let key = format!("msg:{}->{}", from_key, to_key);
        let role_summary = describe_pair_role(from_idx, to_idx, parents, &acc.first_role);

        message_edges.push(GraphMessageEdge {
            key,
            from_idx,
            to_idx,
            from_key,
            to_key,
            from_name: nodes[from_idx].name.to_string(),
            to_name: nodes[to_idx].name.to_string(),
            role_summary,
            messages,
            total_count,
            delivered_count,
            queued_count,
            visual_kind,
            has_reverse,
        });
    }

    GraphEdgeMetadata {
        message_edges,
        spawn_tasks,
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_edge_direction_role(
    from_idx: usize,
    to_idx: usize,
    parents: &[Option<usize>],
    depths: &[usize],
    selected_node_idx: Option<usize>,
    focus_node_idx: usize,
    has_reverse: bool,
    ts_fwd: &str,
    ts_rev: &str,
    messages: &[GraphMessageItem],
) -> EdgeDirectionRole {
    // 1. Selected node perspective takes highest priority so clicking any node highlights
    //    all outgoing traffic as Send and all incoming traffic as Receive.
    if let Some(sel) = selected_node_idx {
        if from_idx == sel {
            return EdgeDirectionRole::Send;
        }
        if to_idx == sel {
            return EdgeDirectionRole::Receive;
        }
    }
    // 2. Tree hierarchy perspective: Parent -> Child (downward dispatch) is Send;
    //    Child -> Parent (upward reply) is Receive.
    if parents.get(to_idx).copied().flatten() == Some(from_idx) {
        return EdgeDirectionRole::Send;
    }
    if parents.get(from_idx).copied().flatten() == Some(to_idx) {
        return EdgeDirectionRole::Receive;
    }
    if depths[from_idx] < depths[to_idx] {
        return EdgeDirectionRole::Send;
    }
    if depths[from_idx] > depths[to_idx] {
        return EdgeDirectionRole::Receive;
    }
    // 3. Same-depth / sibling peers: focused node perspective if attached.
    if from_idx == focus_node_idx {
        return EdgeDirectionRole::Send;
    }
    if to_idx == focus_node_idx {
        return EdgeDirectionRole::Receive;
    }
    // 4. Bidirectional peers: initiator (earlier timestamp, tie-break lower index) is Send, reply is Receive.
    if has_reverse {
        if !ts_fwd.is_empty() && !ts_rev.is_empty() && ts_fwd != ts_rev {
            return if ts_fwd < ts_rev {
                EdgeDirectionRole::Send
            } else {
                EdgeDirectionRole::Receive
            };
        }
        return if from_idx < to_idx {
            EdgeDirectionRole::Send
        } else {
            EdgeDirectionRole::Receive
        };
    }
    // 5. One-way peer message: respect whether it was observed as sent vs received-only.
    if messages.iter().any(|m| m.observed_sent) {
        EdgeDirectionRole::Send
    } else {
        EdgeDirectionRole::Receive
    }
}

// ---------------------------------------------------------------------------
// Dynamic card-border cubic Bezier routing & exact curve hit-testing.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct CubicBezier {
    pub p0: (f32, f32),
    pub p1: (f32, f32),
    pub p2: (f32, f32),
    pub p3: (f32, f32),
}

impl CubicBezier {
    #[inline]
    pub fn eval(&self, t: f32) -> (f32, f32) {
        let u = 1.0 - t;
        let uu = u * u;
        let uuu = uu * u;
        let tt = t * t;
        let ttt = tt * t;
        let x = uuu * self.p0.0 + 3.0 * uu * t * self.p1.0 + 3.0 * u * tt * self.p2.0 + ttt * self.p3.0;
        let y = uuu * self.p0.1 + 3.0 * uu * t * self.p1.1 + 3.0 * u * tt * self.p2.1 + ttt * self.p3.1;
        (x, y)
    }

    #[inline]
    pub fn midpoint(&self) -> (f32, f32) {
        self.eval(0.5)
    }

    /// Unit tangent vector at the end (`t = 1.0`) for accurately orienting arrowheads at any angle.
    pub fn end_tangent(&self) -> (f32, f32) {
        let mut dx = self.p3.0 - self.p2.0;
        let mut dy = self.p3.1 - self.p2.1;
        let mut len = (dx * dx + dy * dy).sqrt();
        if len < 1e-3 {
            dx = self.p3.0 - self.p1.0;
            dy = self.p3.1 - self.p1.1;
            len = (dx * dx + dy * dy).sqrt();
        }
        if len < 1e-3 {
            dx = self.p3.0 - self.p0.0;
            dy = self.p3.1 - self.p0.1;
            len = (dx * dx + dy * dy).sqrt();
        }
        if len < 1e-3 || !len.is_finite() {
            (1.0, 0.0)
        } else {
            (dx / len, dy / len)
        }
    }

    /// Minimum Euclidean distance from point `(px, py)` to the cubic Bezier curve (20-segment polyline).
    pub fn distance_to_point(&self, px: f32, py: f32) -> f32 {
        if !px.is_finite() || !py.is_finite() {
            return f32::INFINITY;
        }
        const STEPS: usize = 20;
        let mut best_sq = f32::INFINITY;
        let mut prev = self.p0;
        for s in 1..=STEPS {
            let cur = self.eval(s as f32 / STEPS as f32);
            let d_sq = point_to_segment_dist_sq(px, py, prev.0, prev.1, cur.0, cur.1);
            if d_sq < best_sq {
                best_sq = d_sq;
            }
            prev = cur;
        }
        best_sq.sqrt()
    }

    /// Compute `(tip, left_wing, right_wing)` for a crisp arrowhead at `p3` pointing along `end_tangent`.
    pub fn arrowhead_points(&self, size: f32) -> ((f32, f32), (f32, f32), (f32, f32)) {
        let (tx, ty) = self.end_tangent();
        let (nx, ny) = (-ty, tx);
        let tip = self.p3;
        let back_x = tip.0 - tx * size;
        let back_y = tip.1 - ty * size;
        let wing = size * 0.56;
        (
            tip,
            (back_x + nx * wing, back_y + ny * wing),
            (back_x - nx * wing, back_y - ny * wing),
        )
    }

    /// Map this Bezier from world coordinates to screen coordinates via `screen(wx, wy)`.
    pub fn map_points(&self, f: impl Fn(f32, f32) -> (f32, f32)) -> Self {
        Self {
            p0: f(self.p0.0, self.p0.1),
            p1: f(self.p1.0, self.p1.1),
            p2: f(self.p2.0, self.p2.1),
            p3: f(self.p3.0, self.p3.1),
        }
    }
}

#[inline]
fn point_to_segment_dist_sq(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= 1e-6 {
        let dx = px - ax;
        let dy = py - ay;
        return dx * dx + dy * dy;
    }
    let t = (((px - ax) * abx + (py - ay) * aby) / len_sq).clamp(0.0, 1.0);
    let cx = ax + t * abx;
    let cy = ay + t * aby;
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy
}

/// Ray-box intersection from the center of card `(x, y, w, h)` in direction `(dx, dy)`,
/// returning the exact boundary point on the card edge.
fn card_border_point(card_pos: (f32, f32), node_w: f32, node_h: f32, dx: f32, dy: f32) -> (f32, f32) {
    let cx = card_pos.0 + node_w * 0.5;
    let cy = card_pos.1 + node_h * 0.5;
    let hw = (node_w * 0.5).max(1.0);
    let hh = (node_h * 0.5).max(1.0);
    if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
        return (cx + hw, cy);
    }
    let tx = if dx.abs() > 1e-4 { hw / dx.abs() } else { f32::INFINITY };
    let ty = if dy.abs() > 1e-4 { hh / dy.abs() } else { f32::INFINITY };
    let t = tx.min(ty);
    (cx + dx * t, cy + dy * t)
}

/// Dynamic Spawn (hierarchy) edge Bezier router:
/// Preserves the classic horizontal right-to-left S-curve for standard left-to-right trees,
/// and adapts gracefully when the user drags a child to the left, above, or below its parent.
pub fn route_spawn_bezier(
    src_pos: (f32, f32),
    dst_pos: (f32, f32),
    node_w: f32,
    node_h: f32,
) -> CubicBezier {
    let src_cx = src_pos.0 + node_w * 0.5;
    let src_cy = src_pos.1 + node_h * 0.5;
    let dst_cx = dst_pos.0 + node_w * 0.5;
    let dst_cy = dst_pos.1 + node_h * 0.5;
    let dx = dst_cx - src_cx;
    let dy = dst_cy - src_cy;

    if dx >= node_w * 0.35 {
        // Classic left-to-right S-curve.
        let p0 = (src_pos.0 + node_w, src_cy);
        let p3 = (dst_pos.0, dst_cy);
        let mx = (p0.0 + p3.0) * 0.5;
        CubicBezier {
            p0,
            p1: (mx, p0.1),
            p2: (mx, p3.1),
            p3,
        }
    } else if dx <= -node_w * 0.35 {
        // Dragged to the left: exit left port -> enter right port.
        let p0 = (src_pos.0, src_cy);
        let p3 = (dst_pos.0 + node_w, dst_cy);
        let mx = (p0.0 + p3.0) * 0.5;
        CubicBezier {
            p0,
            p1: (mx, p0.1),
            p2: (mx, p3.1),
            p3,
        }
    } else {
        // Stacked vertically: exit bottom/top port -> enter top/bottom port.
        let (p0, p3) = if dy >= 0.0 {
            ((src_cx, src_pos.1 + node_h), (dst_cx, dst_pos.1))
        } else {
            ((src_cx, src_pos.1), (dst_cx, dst_pos.1 + node_h))
        };
        let my = (p0.1 + p3.1) * 0.5;
        CubicBezier {
            p0,
            p1: (p0.0, my),
            p2: (p3.0, my),
            p3,
        }
    }
}

/// Dynamic curved Bezier router for Message (`Send` / `Receive`) edges.
///
/// Curves cleanly away from both the central Spawn edge and the reverse message arc (`to -> from`)
/// so `Send` (upper arc) and `Receive` (lower arc) are always visually separated and effortless to click.
pub fn route_message_bezier(
    src_pos: (f32, f32),
    dst_pos: (f32, f32),
    node_w: f32,
    node_h: f32,
    visual_kind: EdgeDirectionRole,
    has_reverse: bool,
    has_spawn_between: bool,
) -> CubicBezier {
    let src_cx = src_pos.0 + node_w * 0.5;
    let src_cy = src_pos.1 + node_h * 0.5;
    let dst_cx = dst_pos.0 + node_w * 0.5;
    let dst_cy = dst_pos.1 + node_h * 0.5;
    let dx = dst_cx - src_cx;
    let dy = dst_cy - src_cy;
    let dist = (dx * dx + dy * dy).sqrt().max(1.0);

    // Canonical axis from the geometrically left/top endpoint to right/bottom so Send arches
    // cleanly on one side ("above" / negative-y) and Receive arches cleanly on the opposite side ("below").
    let (canon_dx, canon_dy) = if dx > 1e-3 || (dx.abs() <= 1e-3 && dy >= 0.0) {
        (dx / dist, dy / dist)
    } else {
        (-dx / dist, -dy / dist)
    };
    // Left-hand normal of canonical axis: for left->right (1, 0), normal is (0, -1) (upward on screen!).
    let (nx, ny) = (canon_dy, -canon_dx);
    let side_sign: f32 = match visual_kind {
        EdgeDirectionRole::Send => 1.0,    // arches upward (screen -y)
        EdgeDirectionRole::Receive => -1.0, // arches downward (screen +y)
    };

    // Bulge magnitude scales smoothly with distance and increases slightly when avoiding a spawn curve.
    let base_bulge = (dist * 0.22).clamp(36.0, 96.0);
    let bulge = if has_spawn_between || has_reverse {
        base_bulge.max(46.0)
    } else {
        (dist * 0.16).clamp(28.0, 72.0)
    };

    // Offset attachment angle slightly toward the arc normal so start/end points don't stack on top of Spawn ports.
    let port_shift = if has_spawn_between || has_reverse { 0.34 } else { 0.20 };
    let out_dx = dx + nx * side_sign * dist * port_shift;
    let out_dy = dy + ny * side_sign * dist * port_shift;
    let in_dx = -dx + nx * side_sign * dist * port_shift;
    let in_dy = -dy + ny * side_sign * dist * port_shift;

    let p0 = card_border_point(src_pos, node_w, node_h, out_dx, out_dy);
    let p3 = card_border_point(dst_pos, node_w, node_h, in_dx, in_dy);

    let p1 = (
        p0.0 + (p3.0 - p0.0) * 0.32 + nx * side_sign * bulge,
        p0.1 + (p3.1 - p0.1) * 0.32 + ny * side_sign * bulge,
    );
    let p2 = (
        p0.0 + (p3.0 - p0.0) * 0.68 + nx * side_sign * bulge,
        p0.1 + (p3.1 - p0.1) * 0.68 + ny * side_sign * bulge,
    );
    CubicBezier { p0, p1, p2, p3 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_sent_received_and_spawn_from_jsonl() {
        let sample = concat!(
            r#"{"type":"session","id":"sess-root","name":"root"}"#, "\n",
            r#"{"type":"custom_message","customType":"agent_message","timestamp":"2026-12-26T16:40:26.996Z","content":"[agent-message]","details":{"id":"spawn:c1","message":"Investigate graph layout","from":{"activeSessionId":"a-root","sessionId":"sess-root","sessionName":"root"},"fromRelationship":"parent"}}"#, "\n",
            r#"{"type":"custom_message","customType":"agent_message","timestamp":"2026-12-26T16:42:10.000Z","content":"reply text","details":{"id":"agentmsg_111","message":"Done investigating!","from":{"activeSessionId":"a-child","sessionId":"sess-child","sessionName":"worker-a"},"fromRelationship":"child"}}"#, "\n",
            r#"{"type":"message","timestamp":"2026-12-26T16:41:05.123Z","message":{"role":"toolResult","toolName":"ipython","details":{"sentAgentMessages":[{"id":"agentmsg_222","message":"Please check overlap","deliveryStatus":"queued","receiverRole":"child","target":{"activeSessionId":"a-child","sessionId":"sess-child","sessionName":"worker-a"}}]}}}"#, "\n"
        );
        let parsed = parse_session_jsonl_messages(Cursor::new(sample));
        assert_eq!(parsed.spawn_task.as_deref(), Some("Investigate graph layout"));
        assert_eq!(parsed.records.len(), 2);

        let rec_in = &parsed.records[0];
        assert!(!rec_in.is_sent);
        assert_eq!(rec_in.id, "agentmsg_111");
        assert_eq!(rec_in.peer_session_id, "sess-child");
        assert_eq!(rec_in.time_short, "16:42:10");
        assert_eq!(rec_in.body, "Done investigating!");

        let rec_out = &parsed.records[1];
        assert!(rec_out.is_sent);
        assert_eq!(rec_out.id, "agentmsg_222");
        assert_eq!(rec_out.delivery, "queued");
        assert_eq!(rec_out.peer_name, "worker-a");
        assert_eq!(rec_out.time_short, "16:41:05");
    }

    #[test]
    fn builds_and_deduplicates_bidirectional_send_and_receive_edges() {
        let mut s_root = AgentSessionData::new_pending("root", "/repo");
        s_root.blocks.push(Block::AgentMessage {
            direction: "out".into(),
            peer_name: "worker-a".into(),
            peer_role: "child".into(),
            peer_agent_idx: 1,
            label: "Sent agent message".into(),
            body: "Run benchmark".into(),
            delivery: "delivered".into(),
            time: "14:01".into(),
        });
        s_root.blocks.push(Block::AgentMessage {
            direction: "in".into(),
            peer_name: "worker-a".into(),
            peer_role: "child".into(),
            peer_agent_idx: 1,
            label: "Agent message".into(),
            body: "Benchmark complete: 0.4ms".into(),
            delivery: "delivered".into(),
            time: "14:02".into(),
        });

        let mut s_child = AgentSessionData::new_pending("worker-a", "/repo");
        s_child.parent_idx = Some(0);
        // Same message observed on receiver side -> must deduplicate with root's outbound record!
        s_child.blocks.push(Block::AgentMessage {
            direction: "in".into(),
            peer_name: "root".into(),
            peer_role: "parent".into(),
            peer_agent_idx: 0,
            label: "Agent message".into(),
            body: "Run benchmark".into(),
            delivery: "delivered".into(),
            time: "14:01".into(),
        });
        s_child.blocks.push(Block::AgentMessage {
            direction: "out".into(),
            peer_name: "root".into(),
            peer_role: "parent".into(),
            peer_agent_idx: 0,
            label: "Sent agent message".into(),
            body: "Benchmark complete: 0.4ms".into(),
            delivery: "delivered".into(),
            time: "14:02".into(),
        });

        let live = vec![s_root, s_child];
        let nodes = vec![
            GraphNodeRef {
                key: "slot:0:root",
                name: "root",
                active_id: "a-root",
                session_id: "s-root",
                session_path: "",
                slot_idx: Some(0),
            },
            GraphNodeRef {
                key: "slot:1:child",
                name: "worker-a",
                active_id: "a-child",
                session_id: "s-child",
                session_path: "",
                slot_idx: Some(1),
            },
        ];
        let parents = vec![None, Some(0)];

        // Default overview: Parent -> Child is Send, Child -> Parent is Receive.
        let meta = build_graph_edge_metadata(&nodes, &parents, &live, None, 0);
        assert_eq!(meta.message_edges.len(), 2);
        let e_fwd = meta.message_edges.iter().find(|e| e.from_idx == 0 && e.to_idx == 1).unwrap();
        let e_rev = meta.message_edges.iter().find(|e| e.from_idx == 1 && e.to_idx == 0).unwrap();
        assert_eq!(e_fwd.total_count, 1, "sender+receiver copy must deduplicate to 1");
        assert_eq!(e_rev.total_count, 1, "sender+receiver copy must deduplicate to 1");
        assert_eq!(e_fwd.visual_kind, EdgeDirectionRole::Send);
        assert_eq!(e_rev.visual_kind, EdgeDirectionRole::Receive);
        assert!(e_fwd.has_reverse && e_rev.has_reverse);
        assert!(e_fwd.messages[0].observed_sent && e_fwd.messages[0].observed_received);

        // Selecting child (idx 1) flips perspective: child -> parent is Send, parent -> child is Receive!
        let meta_child_sel = build_graph_edge_metadata(&nodes, &parents, &live, Some(1), 0);
        let e_c_out = meta_child_sel.message_edges.iter().find(|e| e.from_idx == 1 && e.to_idx == 0).unwrap();
        let e_c_in = meta_child_sel.message_edges.iter().find(|e| e.from_idx == 0 && e.to_idx == 1).unwrap();
        assert_eq!(e_c_out.visual_kind, EdgeDirectionRole::Send);
        assert_eq!(e_c_in.visual_kind, EdgeDirectionRole::Receive);
    }

    #[test]
    fn bezier_routing_separates_send_and_receive_and_hits_accurately() {
        let src = (0.0, 100.0);
        let dst = (300.0, 100.0);
        let send_bz = route_message_bezier(src, dst, 216.0, 78.0, EdgeDirectionRole::Send, true, true);
        let recv_bz = route_message_bezier(dst, src, 216.0, 78.0, EdgeDirectionRole::Receive, true, true);
        let mid_send = send_bz.midpoint();
        let mid_recv = recv_bz.midpoint();
        // Send arches ABOVE center line (smaller y), Receive arches BELOW (larger y).
        assert!(mid_send.1 < 139.0 - 20.0, "send midpoint should arch above: {:?}", mid_send);
        assert!(mid_recv.1 > 139.0 + 20.0, "recv midpoint should arch below: {:?}", mid_recv);
        assert!(send_bz.distance_to_point(mid_send.0, mid_send.1) < 1.0);
        assert!(send_bz.distance_to_point(mid_recv.0, mid_recv.1) > 40.0);

        // Dynamic spawn curve adapts when dragged left or vertically.
        let sp_left = route_spawn_bezier((300.0, 100.0), (0.0, 100.0), 216.0, 78.0);
        assert!((sp_left.p0.0 - 300.0).abs() < 1e-3);
        assert!((sp_left.p3.0 - 216.0).abs() < 1e-3);
        let sp_down = route_spawn_bezier((100.0, 0.0), (100.0, 200.0), 216.0, 78.0);
        assert!((sp_down.p0.1 - 78.0).abs() < 1e-3);
        assert!((sp_down.p3.1 - 200.0).abs() < 1e-3);
    }
}
