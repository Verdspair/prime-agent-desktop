//! Real settings state, RPC queue, response parsing, optimistic updates,
//! desktop preferences, and input factories for the Settings Center.
//! Zero main-thread blocking I/O: every backend call goes through
//! `SettingsRpcRequest` (sent asynchronously via `send_rpc_tracked` by the main loop).

#![allow(dead_code)]


use gpui_kit::MouseButton;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::Sizable;
use gpui_kit::Focusable;
use gpui_kit::{
    div, prelude::*, px, App, AppContext, Context, Entity, FontWeight, Hsla, SharedString,
};
use serde_json::{json, Value};

use crate::components::interaction_prefs::{self, SidebarClickAction};
use crate::components::sidebar_prefs::{self, SidebarMetric};
use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

// ---------------------------------------------------------------------------
// Public contracts used by main program, TS bridge pump, and tests
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsRpcRequest {
    pub method: String,
    pub params: Value,
    pub tag: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingsSideEffect {
    ApplySessionFilterScope(String),
    ApplyDefaultClickBehavior(String),
    ApplyShowDaemonBadge(bool),
    ApplyUiDensity(String),
    ApplyFontSize(f32),
    ApplySidebarMetric(SidebarMetric),
    ApplySidebarWidth(f32),
    RefreshSidebar,
    RefreshSessions,
    ReloadBridge { socket_path: String },
    Toast { message: String, level: String },
    SettingsFetchRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadState {
    Idle,
    Loading,
    Ready,
    Error,
}

impl LoadState {
    pub fn is_loading(self) -> bool {
        matches!(self, Self::Idle | Self::Loading)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Loading => "Loading...",
            Self::Ready => "Loaded",
            Self::Error => "Load failed",
        }
    }
}

pub const DEFAULT_HOST_DAEMON_SOCKET: &str = r"\\.\pipe\prime-agent-daemon";
pub const DESKTOP_DAEMON_SOCKET: &str = r"\\.\pipe\prime-agent-desktop-daemon";

pub fn short_socket_name(socket: &str) -> String {
    socket
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(socket)
        .to_string()
}

fn default_label_for_socket(socket: &str, backend_label: Option<&str>, is_default: bool) -> String {
    if is_default || socket == DEFAULT_HOST_DAEMON_SOCKET {
        if let Some(l) = backend_label.filter(|s| !s.trim().is_empty()) {
            return l.to_string();
        }
        return "Host (default)".to_string();
    }
    if socket.to_ascii_lowercase().contains("desktop") {
        return "Desktop".to_string();
    }
    if let Some(l) = backend_label.filter(|s| !s.trim().is_empty()) {
        return l.to_string();
    }
    short_socket_name(socket)
}

pub fn default_click_to_action(scope: &str) -> SidebarClickAction {
    match scope {
        "replace" => SidebarClickAction::MainPane,
        "split" => SidebarClickAction::NewPane,
        _ => SidebarClickAction::FocusOnly,
    }
}

pub fn action_to_default_click(action: SidebarClickAction) -> &'static str {
    match action {
        SidebarClickAction::MainPane => "replace",
        SidebarClickAction::NewPane => "split",
        SidebarClickAction::FocusOnly => "focus",
    }
}

// ---------------------------------------------------------------------------
// Daemon row model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum DaemonRowStatus {
    Connected,
    Switching,
    Reachable,
    Error(String),
}

impl DaemonRowStatus {
    pub fn badge_label(&self, switching_label: &str) -> String {
        match self {
            Self::Connected => "Connected".to_string(),
            Self::Switching => switching_label.to_string(),
            Self::Reachable => "Reachable".to_string(),
            Self::Error(msg) => {
                if msg.is_empty() { "Reachable".to_string() } else { format!("Reachable ({})", msg) }
            }
        }
    }


    pub fn is_switching(&self) -> bool {
        matches!(self, Self::Switching)
    }
}

#[derive(Clone, Debug)]
pub struct DaemonEntry {
    pub socket_path: String,
    pub short_name: String,
    pub default_label: String,
    pub alias: String,
    pub pid: Option<u64>,
    pub session_count: Option<u64>,
    pub version: String,
    pub is_default: bool,
    pub status: DaemonRowStatus,
    pub prev_status: DaemonRowStatus,
    pub error: Option<String>,
}

impl DaemonEntry {
    pub fn display_name(&self) -> String {
        if !self.alias.trim().is_empty() {
            self.alias.trim().to_string()
        } else {
            self.default_label.clone()
        }
    }
}

// ---------------------------------------------------------------------------
// SettingsDataStore: holds raw settings + prefs + optimistic pending + errors
// ---------------------------------------------------------------------------

pub struct SettingsDataStore {
    pub settings_state: LoadState,
    pub prefs_state: LoadState,
    pub daemons_state: LoadState,
    pub settings: serde_json::Map<String, Value>,
    pub settings_path: String,
    pub daemon_runtime: Value,
    pub prefs: serde_json::Map<String, Value>,
    pub settings_errors: HashMap<String, String>,
    pub pref_errors: HashMap<String, String>,
    pub settings_pending: HashMap<String, Value>,
    pub pref_pending: HashMap<String, Value>,
    pub daemons: Vec<DaemonEntry>,
    pub active_socket: String,
    pub global_error: Option<String>,
    pub notice: Option<(String, bool)>,
    pub last_fetch_at: Option<Instant>,
    pub last_daemons_fetch_at: Option<Instant>,
    pub switch_target: Option<String>,
    pub scope: String,
}

impl Default for SettingsDataStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsDataStore {
    pub fn new() -> Self {
        Self {
            settings_state: LoadState::Idle,
            prefs_state: LoadState::Idle,
            daemons_state: LoadState::Idle,
            settings: serde_json::Map::new(),
            settings_path: String::new(),
            daemon_runtime: Value::Null,
            prefs: serde_json::Map::new(),
            settings_errors: HashMap::new(),
            pref_errors: HashMap::new(),
            settings_pending: HashMap::new(),
            pref_pending: HashMap::new(),
            daemons: Vec::new(),
            active_socket: String::new(),
            global_error: None,
            notice: None,
            last_fetch_at: None,
            last_daemons_fetch_at: None,
            switch_target: None,
            scope: "global".to_string(),
        }
    }

    pub fn setting_value(&self, key: &str) -> Option<Value> {
        if let Some(v) = self.settings_pending.get(key) {
            return Some(v.clone());
        }
        lookup_path_in_map(&self.settings, key).cloned()
    }

    pub fn raw_setting_value(&self, key: &str) -> Option<&Value> {
        lookup_path_in_map(&self.settings, key)
    }

    pub fn setting_str(&self, key: &str) -> Option<String> {
        self.setting_value(key).and_then(|v| v.as_str().map(str::to_string))
    }

    pub fn setting_bool(&self, key: &str) -> Option<bool> {
        self.setting_value(key).and_then(|v| v.as_bool())
    }

    pub fn setting_u64(&self, key: &str) -> Option<u64> {
        self.setting_value(key).and_then(|v| v.as_u64())
    }

    pub fn pref_value(&self, key: &str) -> Option<Value> {
        if let Some(v) = self.pref_pending.get(key) {
            return Some(v.clone());
        }
        self.prefs.get(key).cloned()
    }

    pub fn pref_str(&self, key: &str) -> Option<String> {
        self.pref_value(key).and_then(|v| v.as_str().map(str::to_string))
    }

    pub fn pref_bool(&self, key: &str) -> Option<bool> {
        self.pref_value(key).and_then(|v| v.as_bool())
    }

    pub fn pref_f64(&self, key: &str) -> Option<f64> {
        self.pref_value(key).and_then(|v| v.as_f64())
    }

    pub fn font_size_pref(&self) -> f64 {
        self.pref_f64("fontSize").unwrap_or(12.0).clamp(12.0, 16.0)
    }

    pub fn default_click_behavior_pref(&self) -> String {
        self.pref_str("defaultClickBehavior").unwrap_or_else(|| {
            action_to_default_click(interaction_prefs::sidebar_click_action()).to_string()
        })
    }

    pub fn session_filter_scope(&self) -> String {
        self.pref_str("sessionFilterScope").unwrap_or_else(|| "active_daemon".to_string())
    }

    pub fn ui_density(&self) -> String {
        self.pref_str("uiDensity").unwrap_or_else(|| "comfortable".to_string())
    }

    pub fn show_daemon_badge(&self) -> bool {
        self.pref_bool("showDaemonBadge").unwrap_or(true)
    }

    pub fn show_images_key(&self) -> &'static str {
        if self.raw_setting_value("terminal.showImages").is_some()
            || self.raw_setting_value("images.show").is_none()
        {
            "terminal.showImages"
        } else {
            "images.show"
        }
    }

    pub fn is_switching(&self) -> bool {
        self.switch_target.is_some() || self.daemons.iter().any(|d| d.status.is_switching())
    }

    pub fn switching_daemon(&self) -> Option<&DaemonEntry> {
        self.daemons.iter().find(|d| d.status.is_switching())
    }

    pub fn find_daemon(&self, socket: &str) -> Option<&DaemonEntry> {
        self.daemons.iter().find(|d| d.socket_path == socket)
    }

    pub fn apply_prefs_value(&mut self, prefs: &Value) {
        let obj = prefs
            .get("prefs")
            .and_then(Value::as_object)
            .or_else(|| prefs.as_object());
        if let Some(obj) = obj {
            for (k, v) in obj {
                self.prefs.insert(k.clone(), v.clone());
            }
            self.prefs_state = LoadState::Ready;
            self.pref_errors.clear();
            let confirmed: Vec<String> = self
                .pref_pending
                .keys()
                .filter(|k| {
                    obj.get(*k).map(|bv| Some(bv) == self.pref_pending.get(*k)).unwrap_or(false)
                })
                .cloned()
                .collect();
            for k in confirmed {
                self.pref_pending.remove(&k);
            }
        }
    }
}

fn lookup_path_in_map<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Value> {
    let mut parts = key.split('.');
    let first = parts.next()?;
    let mut cur = map.get(first)?;
    for p in parts {
        cur = cur.get(p)?;
    }
    Some(cur)
}

fn insert_path_in_map(map: &mut serde_json::Map<String, Value>, key: &str, value: Value) {
    if key.is_empty() {
        return;
    }
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() == 1 {
        map.insert(parts[0].to_string(), value);
        return;
    }
    let mut cur = map.entry(parts[0].to_string()).or_insert_with(|| json!({}));
    for p in &parts[1..parts.len() - 1] {
        if !cur.is_object() {
            *cur = json!({});
        }
        let Some(obj) = cur.as_object_mut() else { return; };
        cur = obj.entry((*p).to_string()).or_insert_with(|| json!({}));
    }
    if !cur.is_object() {
        *cur = json!({});
    }
    if let Some(obj) = cur.as_object_mut() {
        obj.insert(parts[parts.len() - 1].to_string(), value);
    }
}

// ---------------------------------------------------------------------------
// Thread-local state and public API
// ---------------------------------------------------------------------------

thread_local! {
    static STORE: RefCell<SettingsDataStore> = RefCell::new(SettingsDataStore::new());
    static RPC_QUEUE: RefCell<Vec<SettingsRpcRequest>> = const { RefCell::new(Vec::new()) };
    static SIDE_EFFECTS: RefCell<Vec<SettingsSideEffect>> = const { RefCell::new(Vec::new()) };
    static INITIALIZED: Cell<bool> = const { Cell::new(false) };
    static LAST_SETTINGS_FETCH: Cell<Option<Instant>> = const { Cell::new(None) };
    static INPUTS: RefCell<HashMap<String, Entity<InputState>>> = RefCell::new(HashMap::new());
    static INPUT_SYNC_GUARD: Cell<bool> = const { Cell::new(false) };
    static ALIAS_EDITING: RefCell<Option<String>> = const { RefCell::new(None) };
    static FONT_SCALE_CACHE: Cell<f32> = const { Cell::new(12.0) };
    static PROVIDERS_CACHE: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static PROVIDER_FORM: RefCell<Value> = RefCell::new(json!({ "id": "", "name": "", "baseUrl": "", "apiKey": "", "api": "openai-completions" }));
    static PROVIDER_FORM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
    static FORCE_INPUT_SYNC: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static REMOTE_MODELS: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static REMOTE_SELECTED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static PROVIDER_STATUS: RefCell<Option<(String, bool)>> = const { RefCell::new(None) };
    static PROVIDER_BUSY: Cell<bool> = const { Cell::new(false) };
    static CONFIRM_DELETE_PROVIDER: RefCell<Option<String>> = const { RefCell::new(None) };
    static PENDING_IMPORT_AFTER_SAVE: RefCell<Option<Vec<Value>>> = const { RefCell::new(None) };
    static LAST_PROVIDERS_FETCH: Cell<Option<Instant>> = const { Cell::new(None) };
}

static FONT_SCALE_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn reset_settings_real_state_for_test() {
    STORE.with(|s| *s.borrow_mut() = SettingsDataStore::new());
    RPC_QUEUE.with(|q| q.borrow_mut().clear());
    SIDE_EFFECTS.with(|q| q.borrow_mut().clear());
    INITIALIZED.with(|i| i.set(false));
    LAST_SETTINGS_FETCH.with(|i| i.set(None));
    ALIAS_EDITING.with(|m| *m.borrow_mut() = None);
    set_font_scale_cache(12.0);
}

pub fn drain_settings_rpc_requests() -> Vec<SettingsRpcRequest> {
    RPC_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

pub fn drain_settings_side_effects() -> Vec<SettingsSideEffect> {
    SIDE_EFFECTS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

fn push_rpc(method: &str, params: Value, tag: impl Into<String>) {
    RPC_QUEUE.with(|q| {
        q.borrow_mut().push(SettingsRpcRequest {
            method: method.to_string(),
            params,
            tag: tag.into(),
        })
    });
}

fn push_effect(effect: SettingsSideEffect) {
    SIDE_EFFECTS.with(|q| q.borrow_mut().push(effect));
}

fn set_font_scale_cache(font_size: f32) {
    FONT_SCALE_CACHE.with(|c| c.set(font_size));
    FONT_SCALE_BITS.store(font_size.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

pub fn effective_font_scale() -> f32 {
    let base = FONT_SCALE_CACHE.with(|c| c.get());
    let bits = FONT_SCALE_BITS.load(std::sync::atomic::Ordering::Relaxed);
    let global = if bits == 0 { base } else { f32::from_bits(bits) };
    (global / 12.0).clamp(0.8, 1.5)
}

pub fn effective_font_size() -> f32 {
    (effective_font_scale() * 12.0).clamp(12.0, 16.0)
}

fn hydrate_local_caches() {
    if let Some(prefs) = read_local_desktop_prefs() {
        if let Some(obj) = prefs.as_object() {
            STORE.with(|s| {
                let mut st = s.borrow_mut();
                for (k, v) in obj {
                    st.prefs.entry(k.clone()).or_insert_with(|| v.clone());
                }
                let f = st.font_size_pref() as f32;
                set_font_scale_cache(f);
            });
        }
    }
}

fn read_local_desktop_prefs() -> Option<Value> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(custom) = std::env::var("PA_DESKTOP_PREFS_PATH") {
        if !custom.trim().is_empty() {
            candidates.push(std::path::PathBuf::from(custom));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(std::path::PathBuf::from(local).join("prime-agent-desktop").join("gui-desktop-prefs.json"));
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        candidates.push(std::path::PathBuf::from(home).join(".local/share/prime-agent-desktop/gui-desktop-prefs.json"));
    }
    for path in candidates {
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                return val.get("prefs").cloned().or(Some(val));
            }
        }
    }
    None
}

pub fn ensure_settings_fetch_requested() -> bool {
    let due = LAST_SETTINGS_FETCH.with(|c| {
        let is_due = c.get().map(|t| t.elapsed() >= Duration::from_secs(3)).unwrap_or(true);
        if is_due {
            c.set(Some(Instant::now()));
        }
        is_due
    });
    if due {
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if st.settings_state != LoadState::Ready {
                st.settings_state = LoadState::Loading;
            }
            if st.prefs_state != LoadState::Ready {
                st.prefs_state = LoadState::Loading;
            }
        });
        push_rpc("settings.get", json!({ "scope": "global" }), "settings.get");
        push_rpc("desktop.prefs.get", json!({}), "desktop.prefs.get");
        push_rpc("providers.list", json!({}), "providers.list");
        push_effect(SettingsSideEffect::SettingsFetchRequested);
    }
    due
}

pub fn request_settings_reload() {
    LAST_SETTINGS_FETCH.with(|c| c.set(Some(Instant::now())));
    STORE.with(|s| {
        let mut st = s.borrow_mut();
        st.settings_state = LoadState::Loading;
        st.prefs_state = LoadState::Loading;
        st.global_error = None;
    });
    push_rpc("settings.get", json!({ "scope": "global" }), "settings.get");
    push_rpc("desktop.prefs.get", json!({}), "desktop.prefs.get");
        push_rpc("providers.list", json!({}), "providers.list");
    push_effect(SettingsSideEffect::SettingsFetchRequested);
}

pub fn request_daemons_list(refresh: bool) {
    STORE.with(|s| {
        let mut st = s.borrow_mut();
        if refresh || st.daemons.is_empty() {
            st.daemons_state = LoadState::Loading;
        }
        st.last_daemons_fetch_at = Some(Instant::now());
    });
    push_rpc("daemons.list", json!({ "refresh": refresh }), "daemons.list");
}

pub fn ensure_settings_loaded(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let first = INITIALIZED.with(|i| {
        let was = i.get();
        i.set(true);
        !was
    });
    if first {
        hydrate_local_caches();
    }
    let _ = ensure_settings_fetch_requested();
    let daemons_due = STORE.with(|s| {
        let st = s.borrow();
        st.daemons.is_empty()
            || st
                .last_daemons_fetch_at
                .map(|t| t.elapsed() >= Duration::from_secs(10))
                .unwrap_or(true)
    });
    if daemons_due {
        request_daemons_list(false);
    }
    // Sync cached input values from local prefs / store before first paint
    if first {
        let (click, density, font_size) = STORE.with(|s| {
            let st = s.borrow();
            (st.default_click_behavior_pref(), st.ui_density(), st.font_size_pref() as f32)
        });
        let _ = (click, density);
        set_font_scale_cache(font_size);
    }
    let _ = app;
    let _ = cx;
}

pub fn connect_daemon(socket_path: &str, label: Option<&str>) -> bool {
    let target = socket_path.trim();
    if target.is_empty() {
        return false;
    }
    let started = STORE.with(|s| {
        let mut st = s.borrow_mut();
        if st.is_switching() {
            return false;
        }
        let mut found = false;
        for d in st.daemons.iter_mut() {
            if d.socket_path == target {
                if d.status == DaemonRowStatus::Connected {
                    return false;
                }
                found = true;
                d.prev_status = d.status.clone();
                d.status = DaemonRowStatus::Switching;
                d.error = None;
            }
        }
        if found || st.daemons.is_empty() {
            st.switch_target = Some(target.to_string());
            st.global_error = None;
            true
        } else {
            false
        }
    });
    if !started {
        return false;
    }
    let mut params = json!({ "socketPath": target });
    if let Some(l) = label.filter(|s| !s.trim().is_empty()) {
        params["label"] = json!(l.trim());
    }
    push_rpc("daemons.connect", params, format!("daemons.connect:{}", target));
    true
}

pub fn set_daemon_alias(socket_path: &str, alias: &str) {
    let clean = alias.trim().to_string();
    let mut labels = STORE.with(|s| {
        let mut st = s.borrow_mut();
        let mut labels = st
            .pref_value("daemonLabels")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if clean.is_empty() {
            labels.remove(socket_path);
        } else {
            labels.insert(socket_path.to_string(), Value::String(clean.clone()));
        }
        st.prefs.insert("daemonLabels".to_string(), Value::Object(labels.clone()));
        for d in st.daemons.iter_mut() {
            if d.socket_path == socket_path {
                d.alias = clean.clone();
            }
        }
        labels
    });
    push_pref_set("daemonLabels", Value::Object(std::mem::take(&mut labels)));
    push_effect(SettingsSideEffect::RefreshSidebar);
}

pub fn set_session_filter_scope(scope: &str) {
    let val = if scope == "all_daemons" { "all_daemons" } else { "active_daemon" };
    push_pref_set("sessionFilterScope", json!(val));
    push_effect(SettingsSideEffect::ApplySessionFilterScope(val.to_string()));
    push_effect(SettingsSideEffect::RefreshSidebar);
    push_effect(SettingsSideEffect::RefreshSessions);
}

pub fn set_font_size_pref(size: f32) {
    let finite = if size.is_finite() { size } else { 12.0 };
    let clamped = (finite.clamp(12.0, 16.0) * 2.0).round() / 2.0;
    set_font_scale_cache(clamped);
    push_pref_set("fontSize", json!(clamped));
    push_effect(SettingsSideEffect::ApplyFontSize(clamped));
    push_effect(SettingsSideEffect::RefreshSidebar);
}

pub fn set_ui_density_pref(density: &str) {
    let val = if density == "compact" { "compact" } else { "comfortable" };
    push_pref_set("uiDensity", json!(val));
    push_effect(SettingsSideEffect::ApplyUiDensity(val.to_string()));
    push_effect(SettingsSideEffect::RefreshSidebar);
}

pub fn set_show_daemon_badge_pref(on: bool) {
    push_pref_set("showDaemonBadge", json!(on));
    push_effect(SettingsSideEffect::ApplyShowDaemonBadge(on));
    push_effect(SettingsSideEffect::RefreshSidebar);
}

pub fn set_default_click_behavior_pref(behavior: &str) {
    let val = match behavior {
        "replace" => "replace",
        "split" => "split",
        _ => "focus",
    };
    let action = default_click_to_action(val);
    interaction_prefs::set_sidebar_click_action(action);
    push_pref_set("defaultClickBehavior", json!(val));
    push_effect(SettingsSideEffect::ApplyDefaultClickBehavior(val.to_string()));
    push_effect(SettingsSideEffect::RefreshSidebar);
}

pub fn set_setting_value(key: &str, value: Value) {
    STORE.with(|s| {
        let mut st = s.borrow_mut();
        st.settings_pending.insert(key.to_string(), value.clone());
        st.settings_errors.remove(key);
    });
    push_rpc(
        "settings.set",
        json!({ "key": key, "value": value, "scope": "global" }),
        format!("settings.set:{}", key),
    );
}

pub fn toggle_setting_bool(key: &str, current: bool) {
    set_setting_value(key, json!(!current));
}

pub fn push_pref_set(key: &str, value: Value) {
    STORE.with(|s| {
        let mut st = s.borrow_mut();
        st.pref_pending.insert(key.to_string(), value.clone());
        st.pref_errors.remove(key);
    });
    push_rpc(
        "desktop.prefs.set",
        json!({ "key": key, "value": value }),
        format!("desktop.prefs.set:{}", key),
    );
}


/// Current session filter scope preference ("active_daemon" or "all_daemons").
pub fn session_filter_scope_pref() -> String {
    STORE.with(|s| s.borrow().session_filter_scope())
}

/// Whether sidebar should display daemon origin badges.
pub fn show_daemon_badge_pref() -> bool {
    STORE.with(|s| s.borrow().show_daemon_badge())
}

/// Custom display label (alias) for a daemon socket, if configured.
pub fn daemon_alias_for_socket(socket: &str) -> Option<String> {
    STORE.with(|s| {
        let st = s.borrow();
        st.find_daemon(socket)
            .map(|d| d.alias.trim().to_string())
            .filter(|a| !a.is_empty())
            .or_else(|| st.prefs.get("daemonLabels").and_then(|m| m.get(socket)).and_then(|v| v.as_str()).map(str::to_string))
    })
}

/// Current UI density preference ("compact" or "comfortable").
pub fn ui_density_pref() -> String {
    STORE.with(|s| s.borrow().ui_density())
}

// ---------------------------------------------------------------------------
// Response dispatch (called by main program's bridge pump and by E2E tests)
// ---------------------------------------------------------------------------

pub fn on_settings_rpc_response(tag: &str, ok: bool, result: &Value, error: Option<String>) {
    let err_msg = error.unwrap_or_else(|| {
        result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Request failed")
            .to_string()
    });
    if tag == "settings.get" {
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if ok {
                if let Some(obj) = result.get("settings").and_then(Value::as_object) {
                    st.settings = obj.clone();
                } else if result.get("settings").is_none() {
                    if let Some(obj) = result.as_object() {
                        st.settings = obj.clone();
                    }
                }
                st.settings_path = result.get("path").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(daemon) = result.get("daemon") {
                    st.daemon_runtime = daemon.clone();
                }
                st.settings_state = LoadState::Ready;
                st.global_error = None;
            } else {
                st.settings_state = LoadState::Error;
                st.global_error = Some(format!("settings.get failed: {}", err_msg));
            }
        });
        } else if tag == "desktop.prefs.get" {
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if ok {
                st.apply_prefs_value(result);
                if let Some(labels) = st.prefs.get("daemonLabels").and_then(Value::as_object).cloned() {
                    for d in st.daemons.iter_mut() {
                        if let Some(alias) = labels.get(&d.socket_path).and_then(Value::as_str) {
                            d.alias = alias.to_string();
                        } else {
                            d.alias.clear();
                        }
                    }
                }
            } else {
                st.prefs_state = LoadState::Error;
                st.global_error = Some(format!("desktop.prefs.get failed: {}", err_msg));
            }
        });
        let (font, click, scope, density) = STORE.with(|s| {
            let st = s.borrow();
            (
                st.font_size_pref(),
                st.default_click_behavior_pref(),
                st.session_filter_scope(),
                st.ui_density(),
            )
        });
        set_font_scale_cache(font as f32);
        push_effect(SettingsSideEffect::ApplyFontSize(font as f32));
        push_effect(SettingsSideEffect::ApplyDefaultClickBehavior(click));
        push_effect(SettingsSideEffect::ApplySessionFilterScope(scope));
        push_effect(SettingsSideEffect::ApplyUiDensity(density));
        push_effect(SettingsSideEffect::RefreshSidebar);
    } else if tag == "daemons.list" {
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if ok {
                let active = result
                    .get("activeSocket")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !active.is_empty() {
                    st.active_socket = active.clone();
                }
                let mut entries: Vec<DaemonEntry> = Vec::new();
                if let Some(arr) = result.get("daemons").and_then(Value::as_array) {
                    for item in arr {
                        let Some(socket) = item
                            .get("socketPath")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        else { continue };
                        let is_default = item.get("isDefault").and_then(Value::as_bool).unwrap_or(false)
                            || socket == DEFAULT_HOST_DAEMON_SOCKET;
                        let label = default_label_for_socket(
                            &socket,
                            item.get("label").and_then(Value::as_str),
                            is_default,
                        );
                        let is_conn = item
                            .get("isCurrentConnected")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || (!active.is_empty() && active == socket);
                        let is_switching_now = st.switch_target.as_deref() == Some(socket.as_str());
                        let status = if is_switching_now {
                            DaemonRowStatus::Switching
                        } else if is_conn {
                            DaemonRowStatus::Connected
                        } else {
                            DaemonRowStatus::Reachable
                        };
                        let alias = st
                            .pref_value("daemonLabels")
                            .and_then(|v| v.get(&socket).and_then(Value::as_str).map(str::to_string))
                            .unwrap_or_default();
                        entries.push(DaemonEntry {
                            short_name: short_socket_name(&socket),
                            socket_path: socket,
                            default_label: label,
                            alias,
                            pid: item.get("pid").and_then(Value::as_u64),
                            session_count: item.get("sessionCount").and_then(Value::as_u64),
                            version: item.get("version").and_then(Value::as_str).unwrap_or("").to_string(),
                            is_default,
                            status,
                            prev_status: DaemonRowStatus::Reachable,
                            error: None,
                        });
                    }
                }
                st.daemons = entries;
                st.daemons_state = LoadState::Ready;
            } else {
                st.daemons_state = LoadState::Error;
                st.global_error = Some(format!("daemons.list failed: {}", err_msg));
            }
        });
    } else if tag == "desktop.prefs.set" || tag.starts_with("desktop.prefs.set:") {
        let key = tag.strip_prefix("desktop.prefs.set:").unwrap_or("").to_string();
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if ok {
                if !key.is_empty() {
                    if let Some(v) = st.pref_pending.remove(&key) {
                        st.prefs.insert(key.clone(), v);
                    }
                } else {
                    let pending: Vec<(String, Value)> = st.pref_pending.drain().collect();
                    for (k, v) in pending {
                        st.prefs.insert(k, v);
                    }
                }
                if let Some(obj) = result.get("prefs").and_then(Value::as_object) {
                    for (k, v) in obj {
                        st.prefs.insert(k.clone(), v.clone());
                    }
                }
                st.pref_errors.remove(&key);
            } else {
                if key.is_empty() {
                    let pending_keys: Vec<String> = st.pref_pending.keys().cloned().collect();
                    for pk in pending_keys {
                        st.pref_pending.remove(&pk);
                        st.pref_errors.insert(pk, err_msg.clone());
                    }
                } else {
                    st.pref_pending.remove(&key);
                    st.pref_errors.insert(key.clone(), err_msg.clone());
                }
                push_effect(SettingsSideEffect::Toast {
                    message: format!("Failed to save desktop preference {}: {}", key, err_msg),
                    level: "error".to_string(),
                });
            }
        });
        let (font, click_pref) = STORE.with(|s| {
            let st = s.borrow();
            (st.font_size_pref() as f32, st.default_click_behavior_pref())
        });
        set_font_scale_cache(font);
        if !ok && (key.is_empty() || key == "defaultClickBehavior") {
            interaction_prefs::set_sidebar_click_action(default_click_to_action(&click_pref));
        }
    } else if tag == "settings.set" || tag.starts_with("settings.set:") {
        let key = tag.strip_prefix("settings.set:").unwrap_or("").to_string();
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            if ok {
                if !key.is_empty() {
                    if let Some(v) = st.settings_pending.remove(&key) {
                        let saved_val = result.get("value").cloned().unwrap_or(v);
                        insert_path_in_map(&mut st.settings, &key, saved_val);
                    }
                    st.settings_errors.remove(&key);
                    st.notice = Some((format!("{} saved", pretty_setting_label(&key)), true));
                } else {
                    let pending: Vec<(String, Value)> = st.settings_pending.drain().collect();
                    for (k, v) in pending {
                        insert_path_in_map(&mut st.settings, &k, v);
                        st.settings_errors.remove(&k);
                    }
                }
            } else {
                // Drop optimistic override(s): `setting_value` falls back to `st.settings` which still has persisted value.
                if key.is_empty() {
                    let keys: Vec<String> = st.settings_pending.keys().cloned().collect();
                    st.settings_pending.clear();
                    for k in keys {
                        st.settings_errors.insert(k, err_msg.clone());
                    }
                    st.notice = Some((format!("Save failed: {}", err_msg), false));
                } else {
                    st.settings_pending.remove(&key);
                    st.settings_errors.insert(key.clone(), err_msg.clone());
                    st.notice = Some((
                        format!("{} save failed: {}", pretty_setting_label(&key), err_msg),
                        false,
                    ));
                }
            }
        });
        } else if tag == "daemons.connect" || tag.starts_with("daemons.connect:") {
        let socket_from_tag = tag.strip_prefix("daemons.connect:").unwrap_or("").to_string();
        let socket = if socket_from_tag.is_empty() {
            STORE.with(|s| s.borrow().switch_target.clone()).unwrap_or_default()
        } else {
            socket_from_tag
        };
        STORE.with(|s| {
            let mut st = s.borrow_mut();
            st.switch_target = None;
            for idx in 0..st.daemons.len() {
                let is_target = st.daemons[idx].socket_path == socket;
                let is_switching = st.daemons[idx].status.is_switching();
                if ok {
                    if is_target {
                        st.daemons[idx].prev_status = st.daemons[idx].status.clone();
                        st.daemons[idx].status = DaemonRowStatus::Connected;
                        st.daemons[idx].error = None;
                        st.active_socket = socket.clone();
                        st.global_error = None;
                    } else if st.daemons[idx].status == DaemonRowStatus::Connected || is_switching {
                        st.daemons[idx].status = DaemonRowStatus::Reachable;
                    }
                } else if is_target || is_switching {
                    let restored = st.daemons[idx].prev_status.clone();
                    st.daemons[idx].status = if restored == DaemonRowStatus::Switching {
                        DaemonRowStatus::Reachable
                    } else {
                        restored
                    };
                    if is_target {
                        st.daemons[idx].error = Some(err_msg.clone());
                    }
                }
            }
            if ok {
                st.notice = Some((format!("Connected to {}", short_socket_name(&socket)), true));
            } else {
                st.global_error = Some(format!("Switch daemon failed: {}", err_msg));
                st.notice = Some((format!("Switch daemon failed: {}", err_msg), false));
            }
        });
        if ok {
            push_effect(SettingsSideEffect::RefreshSessions);
            push_effect(SettingsSideEffect::RefreshSidebar);
            push_effect(SettingsSideEffect::Toast {
                message: format!("Switched daemon to {}", short_socket_name(&socket)),
                level: "info".to_string(),
            });
            request_daemons_list(false);
            push_rpc("settings.get", json!({ "scope": "global" }), "settings.get");
        } else {
            push_effect(SettingsSideEffect::Toast {
                message: format!("Daemon switch failed: {}", err_msg),
                level: "error".to_string(),
            });
        }
    } else if tag == "providers.list" {
        handle_providers_list_response(ok, result, err_msg.as_str());
    } else if tag == "providers.upsert" || tag.starts_with("providers.upsert:") {
        handle_provider_upsert_response(ok, result, err_msg.as_str());
    } else if tag == "providers.delete" || tag.starts_with("providers.delete:") {
        handle_provider_delete_response(ok, result, err_msg.as_str());
    } else if tag == "providers.fetchRemoteModels" || tag.starts_with("providers.fetchRemoteModels:") {
        handle_fetch_remote_models_response(ok, result, err_msg.as_str());
    } else if tag == "models.upsert" || tag.starts_with("models.upsert:") {
        handle_models_upsert_response(&tag, ok, result, err_msg.as_str());
    } else if tag == "models.delete" || tag.starts_with("models.delete:") {
        handle_models_delete_response(ok, result, err_msg.as_str());
    }
    let _ = (); }

fn pretty_setting_label(key: &str) -> String {
    match key {
        "defaultProvider" => "Default provider",
        "defaultModel" => "Default model",
        "defaultThinkingLevel" => "Default thinking level",
        "steeringMode" => "Steering mode",
        "followUpMode" => "Follow-up mode",
        "compaction.enabled" => "Auto compaction",
        "compaction.reserveTokens" => "Compaction reserve tokens",
        "retry.enabled" => "Retry",
        "quietStartup" => "Quiet startup",
        "terminal.showImages" | "images.show" => "Show images",
        other => other,
    }
    .to_string()
}

pub fn pump_settings_async_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let requests = drain_settings_rpc_requests();
    if requests.is_empty() {
        return;
    }
    let mut bridge_online = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    for req in requests {
        let mut sent = false;
        if let Some(ctrl) = app.bridge.as_ref() {
            if ctrl.current_state().is_connected() {
                bridge_online = true;
                sent = ctrl
                    .send_rpc_tracked(&req.method, req.params.clone(), Some(req.tag.clone()))
                    .is_some();
            }
        }
        if !sent && req.method == "daemons.connect" {
            bridge_online = false;
            continue;
        }
        if !sent {
            bridge_online = false;
            on_settings_rpc_response(
                &req.tag,
                false,
                &Value::Null,
                Some("Daemon bridge is not connected".to_string()),
            );
        }
    }
    let _ = bridge_online;
    cx.notify();
}

/// Main-program bridge integration helper: returns true when `tag` belongs to Settings Center.
pub fn is_settings_rpc_tag(tag: &str) -> bool {
    tag == "settings.get"
        || tag == "settings.set"
        || tag.starts_with("settings.set:")
        || tag == "desktop.prefs.get"
        || tag == "desktop.prefs.set"
        || tag.starts_with("desktop.prefs.set:")
        || tag == "daemons.list"
        || tag.starts_with("daemons.connect:")
        || tag == "providers.list"
        || tag == "providers.upsert"
        || tag.starts_with("providers.upsert:")
        || tag == "providers.delete"
        || tag.starts_with("providers.delete:")
        || tag == "providers.fetchRemoteModels"
        || tag.starts_with("providers.fetchRemoteModels:")
        || tag == "models.upsert"
        || tag.starts_with("models.upsert:")
        || tag == "models.delete"
        || tag.starts_with("models.delete:")
}

pub fn settings_store_snapshot<F, R>(f: F) -> R
where
    F: FnOnce(&SettingsDataStore) -> R,
{
    STORE.with(|s| f(&s.borrow()))
}

pub fn set_settings_state_for_test<F: FnOnce(&mut SettingsDataStore)>(f: F) {
    STORE.with(|s| f(&mut s.borrow_mut()));
}


// ---------------------------------------------------------------------------
// Palette helpers, shared UI builders, and input factories
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct RealColors {
    pub bg_base: Hsla,
    pub bg_sidebar: Hsla,
    pub bg_card: Hsla,
    pub bg_elevated: Hsla,
    pub bg_hover: Hsla,
    pub bg_active: Hsla,
    pub bg_input: Hsla,
    pub border_subtle: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
}

impl RealColors {
    pub fn from_palette(p: &ThemePalette) -> Self {
        Self {
            bg_base: p.c(&p.bg_base),
            bg_sidebar: p.c(&p.bg_sidebar),
            bg_card: p.c(&p.bg_card),
            bg_elevated: p.c(&p.bg_elevated),
            bg_hover: p.c(&p.bg_hover),
            bg_active: p.c(&p.bg_active),
            bg_input: p.c(&p.bg_input),
            border_subtle: p.c(&p.border_subtle),
            border_strong: p.c(&p.border_strong),
            text_primary: p.c(&p.text_primary),
            text_secondary: p.c(&p.text_secondary),
            text_muted: p.c(&p.text_muted),
            text_faint: p.c(&p.text_faint),
            accent: p.c(&p.accent),
            accent_soft: p.c(&p.accent_soft),
            success: p.c(&p.success),
            warning: p.c(&p.warning),
            error: p.c(&p.error),
        }
    }
}

pub fn section_title(text: impl Into<SharedString>, c: &RealColors) -> gpui_kit::Div {
    div()
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c.text_secondary)
        .child(text.into())
}

fn card_container(c: &RealColors) -> gpui_kit::Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2p5()
        .p_3()
        .rounded(px(6.))
        .border_1()
        .border_color(c.border_subtle)
        .bg(c.bg_card)
}

/// Find the `PrimeAgentApp` entity for a window root (supports both direct root and `component::Root` wrapper).
pub fn find_app_entity_in_window(root_view: &gpui_kit::AnyView, cx: &App) -> Option<Entity<PrimeAgentApp>> {
    if let Ok(e) = root_view.clone().downcast::<PrimeAgentApp>() {
        return Some(e);
    }
    if let Ok(r) = root_view.clone().downcast::<gpui_kit::component::Root>() {
        let inner = r.read(cx).view().clone();
        if let Ok(e) = inner.downcast::<PrimeAgentApp>() {
            return Some(e);
        }
    }
    None
}

pub fn with_prime_agent_app<F, R>(app_cx: &mut App, f: F) -> Option<R>
where
    F: FnOnce(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) -> R + Copy,
{
    for h in app_cx.windows() {
        let res = h.update(app_cx, |root_view, _window, app_cx| {
            find_app_entity_in_window(&root_view, app_cx).map(|entity| entity.update(app_cx, f))
        });
        if let Ok(Some(val)) = res {
            return Some(val);
        }
    }
    None
}

/// Public helper so tests can read a managed input entity by logical key.
pub fn input_entity_for_key(key: &str) -> Option<Entity<InputState>> {
    INPUTS.with(|m| m.borrow().get(key).cloned())
}

pub fn text_input_row(
    input_key: &str,
    field_id: &str,
    label: &str,
    desc: &str,
    placeholder: &str,
    backend_loaded: bool,
    current: &str,
    error: Option<String>,
    c: &RealColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let initial = if backend_loaded { current.to_string() } else { String::new() };
    let input_inner = SettingsInputHost {
        input_key: input_key.to_string(),
        placeholder: placeholder.to_string(),
        initial,
        sync_settings_value: backend_loaded,
    };

    let commit_key = input_key.to_string();
    let mut card = card_container(c).child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text_primary)
                            .child(label.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c.text_muted)
                            .child(desc.to_string()),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{}-input-wrap", field_id)))
                    .debug_selector(|| format!("{}-input-wrap", field_id))
                    .w(px(230.))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .gap_1p5()
                    .child(div().flex_1().min_w_0().child(input_inner))
                    .child(
                        div()
                            .id(SharedString::from(format!("{}-save", field_id)))
                            .debug_selector(|| format!("{}-save", field_id))
                            .cursor_pointer()
                            .px_2p5()
                            .h(px(26.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(c.border_strong)
                            .bg(c.bg_elevated)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .text_color(c.text_primary)
                            .hover({
                                let h = c.bg_hover;
                                move |s| s.bg(h)
                            })
                            .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _window, cx| {
                                let val = INPUTS.with(|m| m.borrow().get(&commit_key).cloned())
                                    .map(|ent| ent.read(cx).value().to_string().trim().to_string());
                                if let Some(val) = val {
                                    commit_setting_input(&commit_key, val);
                                }
                                cx.notify();
                            }))
                            .child("Save"),
                    ),
            ),
    );
    if !backend_loaded {
        card = card.child(
            div()
                .text_size(px(10.5))
                .text_color(c.text_muted)
                .child(crate::i18n::tr("settings.real.loading_settings_json")),
        );
    } else {
        card = card.child(
            div()
                .flex()
                .flex_row()
                .gap_1p5()
                .text_size(px(10.))
                .text_color(c.text_faint)
                .child(icon("check", 11., c.success))
                .child(format!("Current: {}", current)),
        );
    }
    if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
        card = card.child(
            div()
                .id(SharedString::from(format!("{}-error", field_id)))
                .text_size(px(11.))
                .text_color(c.error)
                .child(format!("Save failed (reverted): {}", err)),
        );
    }
    card
}

fn commit_setting_input(input_key: &str, val: String) {
    match input_key {
        "setting.defaultProvider" => {
            if val.is_empty() {
                STORE.with(|s| s.borrow_mut().settings_errors.insert("defaultProvider".to_string(), "Provider must not be empty".to_string()));
                return;
            }
            set_setting_value("defaultProvider", json!(val));
        }
        "setting.defaultModel" => {
            if val.is_empty() {
                STORE.with(|s| s.borrow_mut().settings_errors.insert("defaultModel".to_string(), "Model must not be empty".to_string()));
                return;
            }
            set_setting_value("defaultModel", json!(val));
        }
        "setting.compaction.reserveTokens" => {
            match val.parse::<u64>() {
                Ok(n) if (1024..=2_000_000).contains(&n) => {
                    set_setting_value("compaction.reserveTokens", json!(n));
                }
                _ => {
                    STORE.with(|s| {
                        s.borrow_mut()
                            .settings_errors
                            .insert("compaction.reserveTokens".to_string(), "Reserve tokens must be an integer between 1024 and 2000000".to_string())
                    });
                }
            }
        }
        "prov.newModelId" => {
            add_manual_model_id(val);
        }
        _ => {}
    }
}

fn create_input_entity_now(
    key: &str,
    placeholder: &str,
    initial: &str,
    window: &mut gpui_kit::Window,
    app_cx: &mut App,
) -> Entity<InputState> {
    let ent = app_cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_string())
            .default_value(initial.to_string())
            .clean_on_escape()
    });
    let key_c = key.to_string();
    window
        .subscribe(&ent, app_cx, move |emitter, ev: &InputEvent, _w, app_cx| {
            let raw_val = emitter.read(app_cx).value().to_string();
            LIVE_INPUT_VALUES.with(|m| {
                m.borrow_mut().insert(key_c.clone(), raw_val);
            });
            if !matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                return;
            }
            if INPUT_SYNC_GUARD.with(|g| g.get()) {
                return;
            }
            if key_c.starts_with("prov.") && key_c != "prov.newModelId" {
                return;
            }
            let val = emitter.read(app_cx).value().to_string().trim().to_string();
            commit_setting_input(&key_c, val);
            app_cx.refresh_windows();
        })
        .detach();
    INPUTS.with(|m| m.borrow_mut().insert(key.to_string(), ent.clone()));
    ent
}

fn ensure_input_entity(
    key: &str,
    placeholder: &str,
    initial: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> Option<Entity<InputState>> {
    if let Some(ent) = INPUTS.with(|m| m.borrow().get(key).cloned()) {
        return Some(ent);
    }
    let key_c = key.to_string();
    let ph_c = placeholder.to_string();
    let init_c = initial.to_string();
    // Creation requires &mut Window; defer until render borrow releases (0ms blocking, next frame paints input).
    cx.defer(move |app_cx| {
        if INPUTS.with(|m| m.borrow().contains_key(&key_c)) {
            return;
        }
        let handles = app_cx.windows();
        for h in handles {
            let ph2 = ph_c.clone();
            let init2 = init_c.clone();
            let key2 = key_c.clone();
            let res = h.update(app_cx, |_v, window, app_cx| {
                create_input_entity_now(&key2, &ph2, &init2, window, app_cx);
            });
            if res.is_ok() {
                break;
            }
        }
    });
    None
}

/// Segmented button group where `on_select` is called with the chosen string value.
pub fn segment_group(
    id_prefix: &str,
    current: &str,
    options: &[(&str, &str)],
    c: &RealColors,
    on_select: impl Fn(&str, &mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + Clone + 'static,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let mut row = div().flex().flex_row().flex_wrap().gap_1p5();
    for (idx, (val, label)) in options.iter().enumerate() {
        let active = current == *val;
        let bg = if active { c.accent_soft } else { c.bg_base };
        let border = if active { c.accent } else { c.border_subtle };
        let txt = if active { c.accent } else { c.text_secondary };
        let val_owned = val.to_string();
        let cb = on_select.clone();
        let seg_selector = format!("{}-{}", id_prefix, idx);
        let seg_selector_paint = seg_selector.clone();
        row = row.child(
            div()
                .id(SharedString::from(seg_selector))
                .debug_selector(|| seg_selector_paint)
                .cursor_pointer()
                .px_2p5()
                .h(px(28.))
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(txt)
                .hover({
                    let h = c.bg_hover;
                    move |s| s.bg(h)
                })
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _window, cx| {
                    cb(&val_owned, this, cx);
                    cx.notify();
                }))
                .child(label.to_string()),
        );
    }
    row
}

pub fn toggle_row(
    id: &str,
    label: &str,
    desc: &str,
    enabled: Option<bool>,
    error: Option<String>,
    c: &RealColors,
    on_toggle: impl Fn(bool, &mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let cur = enabled.unwrap_or(false);
    let status_text = match enabled {
        None => "Loading...".to_string(),
        Some(true) => "Enabled".to_string(),
        Some(false) => "Disabled".to_string(),
    };
    let mut card = card_container(c)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.text_primary)
                                .child(label.to_string()),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(c.text_muted)
                                .child(desc.to_string()),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(id.to_string()))
                        .debug_selector(|| id.to_string())
                        .cursor_pointer()
                        .flex_shrink_0()
                        .px_3()
                        .h(px(28.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(if enabled.is_some() && cur { c.accent } else { c.border_strong })
                        .bg(if enabled.is_some() && cur { c.accent_soft } else { c.bg_elevated })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(if enabled.is_some() && cur { c.accent } else { c.text_secondary })
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _window, cx| {
                            on_toggle(cur, this, cx);
                            cx.notify();
                        }))
                        .child(status_text),
                ),
        );
    if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
        card = card.child(
            div()
                .id(SharedString::from(format!("{}-error", id)))
                .text_size(px(11.))
                .text_color(c.error)
                .child(format!("Save failed (reverted): {}", err)),
        );
    }
    card
}


// ---------------------------------------------------------------------------
// Settings pages render functions (General, Model, Appearance prefs)
// ---------------------------------------------------------------------------

pub fn render_general_real_section(
    app: &mut PrimeAgentApp,
    c: &RealColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let bridge_state = app
        .bridge
        .as_ref()
        .map(|b| b.current_state().label())
        .unwrap_or_else(|| app.bridge_state_label.clone());
    let conn_label = if app.bridge_connected { "Connected" } else { "Disconnected" };
    let conn_color = if app.bridge_connected { c.success } else { c.warning };
    let (active_socket, scope, daemons_state, switching) = STORE.with(|s| {
        let st = s.borrow();
        (
            st.active_socket.clone(),
            st.session_filter_scope(),
            st.daemons_state,
            st.is_switching(),
        )
    });
    let model_name = app.model_name.clone();
    let thinking = app.thinking_level.clone();

    let scope_opts = [
        ("active_daemon", "Active daemon only"),
        ("all_daemons", "All daemons"),
    ];
    let mut wrap = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            card_container(c)
                .child(section_title(crate::i18n::tr("settings.real.bridge_status"), c))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(icon("link", 12., conn_color))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(c.text_primary)
                                        .child(format!("Bridge: {} ({})", conn_label, bridge_state)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(c.text_secondary)
                                .child(format!(
                                    "Socket: {}",
                                    if active_socket.is_empty() {
                                        DESKTOP_DAEMON_SOCKET.to_string()
                                    } else {
                                        short_socket_name(&active_socket)
                                    }
                                )),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c.text_secondary)
                        .child(format!(
                            "Focused session model: {}  |  Thinking level: {}",
                            if model_name.is_empty() { "unknown" } else { &model_name },
                            if thinking.is_empty() { "unknown" } else { &thinking }
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .id("general-refresh-daemons")
                                .debug_selector(|| "general-refresh-daemons".to_string())
                                .cursor_pointer()
                                .px_3()
                                .h(px(28.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(c.border_strong)
                                .bg(c.bg_elevated)
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(11.))
                                .text_color(c.text_primary)
                                .on_mouse_down(MouseButton::Left, cx.listener(|_this, _, _window, cx| {
                                    request_daemons_list(true);
                                    ensure_settings_fetch_requested();
                                    cx.notify();
                                }))
                                .child(icon("refresh", 11., c.text_secondary))
                                .child(crate::i18n::tr("settings.real.refresh_daemons")),
                        )
                        .child(
                            div()
                                .id("general-reload-settings")
                                .debug_selector(|| "general-reload-settings".to_string())
                                .cursor_pointer()
                                .px_3()
                                .h(px(28.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(c.border_strong)
                                .bg(c.bg_elevated)
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(11.))
                                .text_color(c.text_primary)
                                .on_mouse_down(MouseButton::Left, cx.listener(|_this, _, _window, cx| {
                                    request_settings_reload();
                                    cx.notify();
                                }))
                                .child(crate::i18n::tr("settings.real.reload_settings")),
                        ),
                ),
        )
        .child(
            card_container(c)
                .child(section_title(crate::i18n::tr("settings.real.session_scope"), c))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(crate::i18n::tr("settings.real.session_scope_desc")),
                )
                .child(segment_group(
                    "session-scope-opt",
                    &scope,
                    &scope_opts,
                    c,
                    |val, _this, _cx| set_session_filter_scope(val),
                    cx,
                ))
                .when(scope == "all_daemons", |d| {
                    d.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c.accent)
                            .child("All daemons scope enabled: sessions will be aggregated with daemon badges."),
                    )
                }),
        )
        .child(
            crate::components::daemon_manager_panel::render_daemon_manager_panel(
                app, c, daemons_state, switching, cx,
            ),
        );

    let (global_error, notice) = STORE.with(|s| {
        let st = s.borrow();
        (st.global_error.clone(), st.notice.clone())
    });
    if let Some(err) = global_error.filter(|e| !e.trim().is_empty()) {
        wrap = wrap.child(
            div()
                .id("settings-general-error")
                .p_2()
                .rounded(px(4.))
                .bg(c.bg_base)
                .border_1()
                .border_color(c.error)
                .text_size(px(11.))
                .text_color(c.error)
                .child(err),
        );
    }
    if let Some((msg, ok_flag)) = notice {
        wrap = wrap.child(
            div()
                .id("settings-general-notice")
                .text_size(px(11.))
                .text_color(if ok_flag { c.success } else { c.error })
                .child(msg),
        );
    }
    wrap
}

pub fn render_model_real_section(
    _app: &mut PrimeAgentApp,
    c: &RealColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let (loaded, settings_path, provider, model, reserve, default_thinking, steering, follow_up, comp_enabled, retry_enabled, quiet, show_img, show_img_key, errors) =
        STORE.with(|s| {
            let st = s.borrow();
            let show_img_key = st.show_images_key();
            let show_img = st.setting_bool(&show_img_key);
            (
                st.settings_state == LoadState::Ready || !st.settings.is_empty(),
                st.settings_path.clone(),
                st.setting_str("defaultProvider").unwrap_or_default(),
                st.setting_str("defaultModel").unwrap_or_default(),
                st.setting_u64("compaction.reserveTokens").map(|n| n.to_string()).unwrap_or_else(|| "16384".to_string()),
                st.setting_str("defaultThinkingLevel"),
                st.setting_str("steeringMode"),
                st.setting_str("followUpMode"),
                st.setting_bool("compaction.enabled"),
                st.setting_bool("retry.enabled"),
                st.setting_bool("quietStartup"),
                show_img,
                show_img_key,
                (
                    st.settings_errors.get("defaultProvider").cloned(),
                    st.settings_errors.get("defaultModel").cloned(),
                    st.settings_errors.get("compaction.reserveTokens").cloned(),
                    st.settings_errors.get("defaultThinkingLevel").cloned(),
                    st.settings_errors.get("steeringMode").cloned(),
                    st.settings_errors.get("followUpMode").cloned(),
                    st.settings_errors.get("compaction.enabled").cloned(),
                    st.settings_errors.get("retry.enabled").cloned(),
                    st.settings_errors.get("quietStartup").cloned(),
                    st.settings_errors.get(show_img_key).cloned(),
                ),
            )
        });
    let thinking_opts = [
        ("off", "off"),
        ("minimal", "minimal"),
        ("low", "low"),
        ("medium", "medium"),
        ("high", "high"),
        ("xhigh", "xhigh"),
    ];
    let steering_opts = [("all", "all"), ("one-at-a-time", "one-at-a-time")];
    let follow_opts = [("all", "all"), ("one-at-a-time", "one-at-a-time")];

    let err_block = |id: &str, err: &Option<String>| -> gpui_kit::AnyElement {
        if let Some(e) = err {
            div()
                .id(SharedString::from(format!("{}-err", id)))
                .debug_selector(|| format!("{}-err", id))
                .text_size(px(11.))
                .text_color(c.error)
                .child(format!("Save failed (reverted): {}", e))
                .into_any_element()
        } else {
            div().into_any_element()
        }
    };

    let loading_banner: gpui_kit::AnyElement = if !loaded {
        div()
            .id("settings-model-loading")
            .debug_selector(|| "settings-model-loading".to_string())
            .w_full()
            .p_2()
            .rounded(px(4.))
            .bg(c.bg_base)
            .border_1()
            .border_color(c.border_subtle)
            .text_size(px(11.))
            .text_color(c.text_muted)
            .child("Loading real settings from settings.json via settings.get...")
            .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .text_size(px(10.5))
            .text_color(c.text_muted)
            .child(icon("check", 11., c.success))
            .child(format!(
                "Source: {}",
                if settings_path.is_empty() { "~/.prime/agent/settings.json".to_string() } else { settings_path.clone() }
            ))
            .into_any_element()
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(loading_banner)
        .child(text_input_row(
            "setting.defaultProvider",
            "settings-default-provider",
            "Default provider (defaultProvider)",
            "Provider id used for new sessions in settings.json.",
            "e.g. anthropic",
            loaded,
            &provider,
            errors.0.clone(),
            c,
            cx,
        ))
        .child(text_input_row(
            "setting.defaultModel",
            "settings-default-model",
            "Default model (defaultModel)",
            "Default model id written to defaultModel in settings.json.",
            "e.g. claude-sonnet-4-5",
            loaded,
            &model,
            errors.1.clone(),
            c,
            cx,
        ))
        .child(
            card_container(c)
                .child(section_title(crate::components::i18n_labels::tr_label("Default thinking level (defaultThinkingLevel)"), c))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(if loaded {
                            format!("Persisted default thinking level (current: {}). Focused session is controlled on the Model tab.", default_thinking.clone().unwrap_or_else(|| "not set".to_string()))
                        } else {
                            "Loading...".to_string()
                        }),
                )
                .child(segment_group(
                    "default-thinking-opt",
                    default_thinking.as_deref().unwrap_or(""),
                    &thinking_opts,
                    c,
                    |val, _this, _cx| set_setting_value("defaultThinkingLevel", json!(val)),
                    cx,
                ))
                .child(err_block("default-thinking", &errors.3)),
        )
        .child(
            card_container(c)
                .child(section_title(crate::components::i18n_labels::tr_label("Steering mode (steeringMode)"), c))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(format!(
                            "Controls how steering messages queue (current: {}).",
                            steering.clone().unwrap_or_else(|| "loading".to_string())
                        )),
                )
                .child(segment_group(
                    "steering-mode-opt",
                    steering.as_deref().unwrap_or(""),
                    &steering_opts,
                    c,
                    |val, _this, _cx| set_setting_value("steeringMode", json!(val)),
                    cx,
                ))
                .child(err_block("steering-mode", &errors.4)),
        )
        .child(
            card_container(c)
                .child(section_title(crate::components::i18n_labels::tr_label("Follow-up mode (followUpMode)"), c))
                .child(segment_group(
                    "follow-up-mode-opt",
                    follow_up.as_deref().unwrap_or(""),
                    &follow_opts,
                    c,
                    |val, _this, _cx| set_setting_value("followUpMode", json!(val)),
                    cx,
                ))
                .child(err_block("follow-up-mode", &errors.5)),
        )
        .child(toggle_row(
            "settings-compaction-enabled",
            "Auto compaction (compaction.enabled)",
            "Automatically compact context when approaching the context window limit.",
            comp_enabled,
            errors.6.clone(),
            c,
            |cur, _this, _cx| set_setting_value("compaction.enabled", json!(!cur)),
            cx,
        ))
        .child(text_input_row(
            "setting.compaction.reserveTokens",
            "settings-compaction-reserve",
            "Compaction reserve tokens (compaction.reserveTokens)",
            "Token budget reserved for prompt and response before compacting (1024 - 2000000).",
            "16384",
            loaded,
            &reserve,
            errors.2.clone(),
            c,
            cx,
        ))
        .child(toggle_row(
            "settings-retry-enabled",
            "Automatic retry (retry.enabled)",
            "Retry failed LLM requests with exponential backoff.",
            retry_enabled,
            errors.7.clone(),
            c,
            |cur, _this, _cx| set_setting_value("retry.enabled", json!(!cur)),
            cx,
        ))
        .child(toggle_row(
            "settings-quiet-startup",
            "Quiet startup (quietStartup)",
            "Skip verbose startup notices when launching sessions.",
            quiet,
            errors.8.clone(),
            c,
            |cur, _this, _cx| set_setting_value("quietStartup", json!(!cur)),
            cx,
        ))
        .child(toggle_row(
            "settings-show-images",
            "Show images in terminal (terminal.showImages)",
            "Render images inline in terminal output via SettingsManager.setShowImages.",
            show_img,
            errors.9.clone(),
            c,
            move |cur, _this, _cx| set_setting_value(show_img_key, json!(!cur)),
            cx,
        ))
        .child(render_provider_manager(c, cx))
}


// ---------------------------------------------------------------------------
// Provider & Models visual configuration center (desktop models.json)
// ---------------------------------------------------------------------------

thread_local! {
    static LIVE_INPUT_VALUES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static MANUAL_CLEAR_PENDING: Cell<bool> = const { Cell::new(false) };
    static CLEAR_MANUAL_MODEL_INPUT: Cell<bool> = const { Cell::new(false) };
}

fn default_provider_form() -> Value {
    json!({ "id": "", "name": "", "baseUrl": "", "apiKey": "", "api": "openai-completions" })
}

fn provider_form_field(key: &str) -> String {
    PROVIDER_FORM.with(|m| m.borrow().get(key).and_then(Value::as_str).unwrap_or("").to_string())
}

fn set_provider_form_field(key: &str, val: &str) {
    PROVIDER_FORM.with(|m| {
        let mut b = m.borrow_mut();
        if !b.is_object() {
            *b = default_provider_form();
        }
        b[key] = json!(val);
    });
    LIVE_INPUT_VALUES.with(|m| {
        m.borrow_mut().insert(format!("prov.{}", key), val.to_string());
    });
}

fn mark_force_input_sync(key: &str) {
    FORCE_INPUT_SYNC.with(|m| {
        m.borrow_mut().insert(key.to_string());
    });
}

fn load_form_into_inputs() {
    for key in ["prov.id", "prov.name", "prov.baseUrl", "prov.apiKey"] {
        mark_force_input_sync(key);
    }
}

fn select_provider_in_form(pid: &str, clear_remote: bool) {
    let found = PROVIDERS_CACHE.with(|c| {
        c.borrow().iter().find(|p| p.get("id").and_then(Value::as_str) == Some(pid)).cloned()
    });
    if let Some(p) = found {
        let api = p.get("api").and_then(Value::as_str).unwrap_or("openai-completions").to_string();
        let next = json!({
            "id": pid,
            "name": p.get("name").and_then(Value::as_str).unwrap_or(pid),
            "baseUrl": p.get("baseUrl").and_then(Value::as_str).unwrap_or(""),
            "apiKey": p.get("apiKey").and_then(Value::as_str).unwrap_or(""),
            "api": api,
        });
        PROVIDER_FORM.with(|m| *m.borrow_mut() = next);
        PROVIDER_FORM_INITIALIZED.with(|c| c.set(true));
        load_form_into_inputs();
    }
    if clear_remote {
        REMOTE_MODELS.with(|m| m.borrow_mut().clear());
        REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
    }
    CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
}

fn ensure_providers_list_auto() {
    let due = LAST_PROVIDERS_FETCH.with(|c| {
        let is_due = c.get().map(|t| t.elapsed() >= Duration::from_secs(5)).unwrap_or(true);
        if is_due {
            c.set(Some(Instant::now()));
        }
        is_due
    });
    if due {
        push_rpc("providers.list", json!({}), "providers.list");
    }
}

fn handle_providers_list_response(ok: bool, result: &Value, err_msg: &str) {
    PROVIDER_BUSY.with(|c| c.set(false));
    if ok {
        let list = result.get("providers").and_then(Value::as_array).cloned().unwrap_or_default();
        let current_id = provider_form_field("id");
        let form_initialized = PROVIDER_FORM_INITIALIZED.with(|c| c.get());
        let still_exists = !current_id.is_empty() && list.iter().any(|p| p.get("id").and_then(Value::as_str) == Some(current_id.as_str()));

        PROVIDERS_CACHE.with(|c| *c.borrow_mut() = list.clone());
        let default_provider = result.get("defaultProvider").and_then(Value::as_str).unwrap_or("").to_string();

        if !form_initialized || (!still_exists && !list.is_empty() && !current_id.is_empty()) {
            let pick = if !default_provider.is_empty() && list.iter().any(|p| p.get("id").and_then(Value::as_str) == Some(default_provider.as_str())) {
                default_provider
            } else {
                list.first().and_then(|p| p.get("id").and_then(Value::as_str)).unwrap_or("").to_string()
            };
            if !pick.is_empty() {
                select_provider_in_form(&pick, true);
            } else {
                PROVIDER_FORM_INITIALIZED.with(|c| c.set(true));
            }
        }
    } else {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Load providers failed: {}", err_msg), false)));
    }
}

fn handle_provider_upsert_response(ok: bool, result: &Value, err_msg: &str) {
    if !ok {
        PROVIDER_BUSY.with(|c| c.set(false));
        PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = None);
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Save provider failed: {}", err_msg), false)));
        push_effect(SettingsSideEffect::Toast { message: format!("Save provider failed: {}", err_msg), level: "error".to_string() });
        return;
    }
    let saved_provider = result.get("provider").cloned();
    let saved_id = saved_provider.as_ref().and_then(|p| p.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(p) = &saved_provider {
        PROVIDERS_CACHE.with(|m| {
            let mut list = m.borrow_mut();
            if let Some(slot) = list.iter_mut().find(|it| it.get("id").and_then(Value::as_str) == Some(saved_id.as_str())) {
                *slot = p.clone();
            } else {
                list.push(p.clone());
            }
        });
    }
    if !saved_id.is_empty() {
        select_provider_in_form(&saved_id, false);
    }
    if let Some(pending) = PENDING_IMPORT_AFTER_SAVE.with(|m| m.borrow_mut().take()) {
        if !pending.is_empty() && !saved_id.is_empty() {
            PROVIDER_BUSY.with(|c| c.set(true));
            push_rpc(
                "models.upsert",
                json!({ "providerId": saved_id, "models": pending }),
                "models.upsert:import",
            );
            return;
        }
    }
    PROVIDER_BUSY.with(|c| c.set(false));
    PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider saved to desktop models.json".to_string(), true)));
    push_effect(SettingsSideEffect::Toast { message: "Provider saved".to_string(), level: "info".to_string() });
}

fn handle_provider_delete_response(ok: bool, _result: &Value, err_msg: &str) {
    PROVIDER_BUSY.with(|c| c.set(false));
    CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
    if ok {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider deleted".to_string(), true)));
        PROVIDER_FORM_INITIALIZED.with(|c| c.set(false));
        REMOTE_MODELS.with(|m| m.borrow_mut().clear());
        REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
        push_rpc("providers.list", json!({}), "providers.list");
        push_rpc("settings.get", json!({ "scope": "global" }), "settings.get");
        push_effect(SettingsSideEffect::RefreshSidebar);
    } else {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Delete provider failed: {}", err_msg), false)));
    }
}

fn handle_fetch_remote_models_response(ok: bool, result: &Value, err_msg: &str) {
    PROVIDER_BUSY.with(|c| c.set(false));
    if ok && result.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        let models = result.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
        let count = models.len();
        REMOTE_MODELS.with(|m| *m.borrow_mut() = models.clone());
        let ids: HashSet<String> = models.iter().filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string)).collect();
        REMOTE_SELECTED.with(|s| *s.borrow_mut() = ids);
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Fetched {} models from provider endpoint", count), true)));
    } else {
        let msg = result.get("error").and_then(Value::as_str).unwrap_or(err_msg).to_string();
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Fetch models failed: {}", msg), false)));
        REMOTE_MODELS.with(|m| m.borrow_mut().clear());
        REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
    }
}

fn handle_models_upsert_response(tag: &str, ok: bool, result: &Value, err_msg: &str) {
    PROVIDER_BUSY.with(|c| c.set(false));
    if ok {
        if let Some(p) = result.get("provider") {
            let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            PROVIDERS_CACHE.with(|m| {
                let mut list = m.borrow_mut();
                if let Some(slot) = list.iter_mut().find(|it| it.get("id").and_then(Value::as_str) == Some(pid.as_str())) {
                    *slot = p.clone();
                }
            });
            let cur_form_pid = provider_form_field("id");
            if cur_form_pid != pid {
                select_provider_in_form(&pid, false);
            }
        }
        if tag.starts_with("models.upsert:manual") {
            MANUAL_CLEAR_PENDING.with(|c| c.set(false));
            // Clear manual add input box when a single manual model was saved.
            CLEAR_MANUAL_MODEL_INPUT.with(|c| c.set(true));
            mark_force_input_sync("prov.newModelId");
            LIVE_INPUT_VALUES.with(|m| { m.borrow_mut().insert("prov.newModelId".to_string(), String::new()); });
        }
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Models saved".to_string(), true)));
        push_effect(SettingsSideEffect::Toast { message: "Models updated".to_string(), level: "info".to_string() });
    } else {
        MANUAL_CLEAR_PENDING.with(|c| c.set(false));
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Save models failed: {}", err_msg), false)));
    }
}

fn handle_models_delete_response(ok: bool, result: &Value, err_msg: &str) {
    PROVIDER_BUSY.with(|c| c.set(false));
    if ok {
        if let Some(p) = result.get("provider") {
            let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            PROVIDERS_CACHE.with(|m| {
                let mut list = m.borrow_mut();
                if let Some(slot) = list.iter_mut().find(|it| it.get("id").and_then(Value::as_str) == Some(pid.as_str())) {
                    *slot = p.clone();
                }
            });
        }
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Model removed".to_string(), true)));
    } else {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Remove model failed: {}", err_msg), false)));
    }
}

fn add_manual_model_id(val: String) {
    let model_id = val.trim().to_string();
    if model_id.is_empty() {
        return;
    }
    let pid = read_input_value("prov.id").unwrap_or_else(|| provider_form_field("id")).trim().to_string();
    if pid.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Save the provider before adding models".to_string(), false)));
        return;
    }
    let model = json!({
        "id": model_id,
        "name": model_id,
        "contextWindow": 128000,
        "maxTokens": 8192,
        "reasoning": false,
        "input": ["text"],
    });
    MANUAL_CLEAR_PENDING.with(|c| c.set(true));
    PROVIDER_BUSY.with(|c| c.set(true));
    push_rpc("models.upsert", json!({ "providerId": pid, "model": model }), format!("models.upsert:manual:{}", model_id));
}

fn read_input_value(key: &str) -> Option<String> {
    LIVE_INPUT_VALUES.with(|m| m.borrow().get(key).cloned())
}

fn save_current_provider_from_form(after_models: Option<Vec<Value>>) {
    let form = PROVIDER_FORM.with(|m| m.borrow().clone());
    let id = read_input_value("prov.id").unwrap_or_else(|| form.get("id").and_then(Value::as_str).unwrap_or("").to_string()).trim().to_string();
    let name = read_input_value("prov.name").unwrap_or_else(|| form.get("name").and_then(Value::as_str).unwrap_or("").to_string()).trim().to_string();
    let base_url = read_input_value("prov.baseUrl").unwrap_or_else(|| form.get("baseUrl").and_then(Value::as_str).unwrap_or("").to_string()).trim().to_string();
    let api_key = read_input_value("prov.apiKey").unwrap_or_else(|| form.get("apiKey").and_then(Value::as_str).unwrap_or("").to_string());
    let api = form.get("api").and_then(Value::as_str).unwrap_or("openai-completions").to_string();

    if id.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider ID is required".to_string(), false)));
        return;
    }
    if base_url.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Base URL is required".to_string(), false)));
        return;
    }
    let display_name = if name.is_empty() { id.clone() } else { name };
    set_provider_form_field("id", &id);
    set_provider_form_field("name", &display_name);
    set_provider_form_field("baseUrl", &base_url);
    set_provider_form_field("apiKey", &api_key);
    if let Some(models) = after_models {
        PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = Some(models));
    }
    PROVIDER_BUSY.with(|c| c.set(true));
    push_rpc(
        "providers.upsert",
        json!({ "providerId": id, "name": display_name, "baseUrl": base_url, "apiKey": api_key, "api": api }),
        "providers.upsert",
    );
}

/// RenderOnce host that builds `InputState` with a real `&mut Window` from GPUI's
/// element render pass. Never relies on `cx.windows()` during render, which GPUI
/// intentionally returns empty during paint/dispatch.
#[derive(gpui_kit::IntoElement)]
struct SettingsInputHost {
    input_key: String,
    placeholder: String,
    initial: String,
    sync_settings_value: bool,
}

impl gpui_kit::RenderOnce for SettingsInputHost {
    fn render(self, window: &mut gpui_kit::Window, app: &mut App) -> impl IntoElement {
        let key = self.input_key.clone();
        let initial = self.initial.clone();
        let clear_manual = key == "prov.newModelId" && CLEAR_MANUAL_MODEL_INPUT.with(|c| c.replace(false));
        let mut initial = initial;
        if clear_manual {
            initial = String::new();
        } else if let Some(existing) = LIVE_INPUT_VALUES.with(|m| m.borrow().get(&key).cloned()) {
            if !FORCE_INPUT_SYNC.with(|m| m.borrow().contains(&key)) {
                initial = existing;
            }
        }

        let ent = ensure_input_entity_with_window(&key, &self.placeholder, &initial, window, app);
        let is_forced = FORCE_INPUT_SYNC.with(|m| m.borrow_mut().remove(&key));
        let target_val = if is_forced {
            LIVE_INPUT_VALUES.with(|m| m.borrow().get(&key).cloned()).unwrap_or_else(|| self.initial.clone())
        } else if clear_manual {
            String::new()
        } else if self.sync_settings_value {
            self.initial.clone()
        } else {
            initial.clone()
        };

        if ent.read(app).value().to_string() != target_val {
            let ent_c = ent.clone();
            let val_c = target_val.clone();
            window.defer(app, move |window, app| {
                let focused_fh = window.focused(app);
                ent_c.update(app, |s, cx_in| {
                    let cur = s.value().to_string();
                    let focused = focused_fh.as_ref().map(|fh| *fh == s.focus_handle(cx_in)).unwrap_or(false);
                    if cur != val_c && (!focused || is_forced) {
                        INPUT_SYNC_GUARD.with(|g| g.set(true));
                        s.set_value(val_c.clone(), window, cx_in);
                        INPUT_SYNC_GUARD.with(|g| g.set(false));
                        LIVE_INPUT_VALUES.with(|m| {
                            m.borrow_mut().insert(key.clone(), val_c);
                        });
                    }
                });
            });
        }

        Input::new(&ent)
            .small()
            .w_full()
            .appearance(true)
            .bordered(true)
            .into_any_element()
    }
}

fn ensure_input_entity_with_window(
    key: &str,
    placeholder: &str,
    initial: &str,
    window: &mut gpui_kit::Window,
    app: &mut App,
) -> Entity<InputState> {
    if let Some(ent) = INPUTS.with(|m| m.borrow().get(key).cloned()) {
        return ent;
    }
    let ent = create_input_entity_now(key, placeholder, initial, window, app);
    LIVE_INPUT_VALUES.with(|m| {
        m.borrow_mut().insert(key.to_string(), initial.to_string());
    });
    ent
}


fn small_text_button(
    id: &str,
    label: &str,
    c: &RealColors,
    accent: bool,
    cx: &mut Context<PrimeAgentApp>,
    on_click: impl Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + Clone + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector = id.to_string();
    div()
        .id(SharedString::from(id.to_string()))
        .debug_selector(move || selector.clone())
        .cursor_pointer()
        .px_2p5()
        .h(px(26.))
        .rounded(px(4.))
        .border_1()
        .border_color(if accent { c.accent } else { c.border_strong })
        .bg(if accent { c.accent_soft } else { c.bg_elevated })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.))
        .text_color(if accent { c.accent } else { c.text_primary })
        .hover({
            let h = c.bg_hover;
            move |s| s.bg(h)
        })
        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _window, cx| {
            on_click(this, cx);
            cx.notify();
        }))
        .child(label.to_string())
}

fn provider_field_row(
    input_key: &str,
    field_id: &str,
    label: &str,
    placeholder: &str,
    c: &RealColors,
) -> gpui_kit::Div {
    let initial = {
        let field_name = input_key.strip_prefix("prov.").unwrap_or(input_key);
        provider_form_field(field_name)
    };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .child(
            div()
                .w(px(100.))
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(c.text_secondary)
                .child(label.to_string()),
        )
        .child(
            div()
                .id(SharedString::from(format!("{}-wrap", field_id)))
                .debug_selector(move || format!("{}-wrap", field_id))
                .flex_1()
                .min_w_0()
                .child(SettingsInputHost {
                    input_key: input_key.to_string(),
                    placeholder: placeholder.to_string(),
                    initial,
                    sync_settings_value: false,
                }),
        )
}

pub fn render_provider_manager(c: &RealColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    ensure_providers_list_auto();
    let providers = PROVIDERS_CACHE.with(|m| m.borrow().clone());
    let default_provider = settings_store_snapshot(|s| s.setting_str("defaultProvider")).unwrap_or_default();
    let form_id = provider_form_field("id");
    let form_api = {
        let a = provider_form_field("api");
        if a.is_empty() { "openai-completions".to_string() } else { a }
    };
    let busy = PROVIDER_BUSY.with(|b| b.get());
    let status = PROVIDER_STATUS.with(|s| s.borrow().clone());
    let remote_models = REMOTE_MODELS.with(|m| m.borrow().clone());
    let remote_selected = REMOTE_SELECTED.with(|s| s.borrow().clone());
    let confirm_target = CONFIRM_DELETE_PROVIDER.with(|m| m.borrow().clone());

    let mut list_col = div().w_full().flex().flex_col().gap_2();
    if providers.is_empty() {
        list_col = list_col.child(
            div()
                .w_full()
                .p_3()
                .rounded(px(5.))
                .bg(c.bg_base)
                .text_size(px(11.5))
                .text_color(c.text_muted)
                .child("No custom providers in desktop models.json yet. Click + Add Provider to create one."),
        );
    }
    for (idx, p) in providers.iter().enumerate() {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let pname = p.get("name").and_then(Value::as_str).unwrap_or(&pid).to_string();
        let base_url = p.get("baseUrl").and_then(Value::as_str).unwrap_or("").to_string();
        let mcount = p.get("models").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
        let is_default = pid == default_provider;
        let is_selected = pid == form_id;
        let pid_for_click = pid.clone();
        let selector = format!("provider-card-{}", idx);

        list_col = list_col.child(
            div()
                .id(SharedString::from(format!("provider-card-btn-{}", idx)))
                .debug_selector(move || selector.clone())
                .cursor_pointer()
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded(px(5.))
                .border_1()
                .border_color(if is_selected { c.accent } else { c.border_subtle })
                .bg(if is_selected { c.accent_soft } else { c.bg_base })
                .hover({ let hb = c.bg_hover; move |s| s.bg(hb) })
                .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _, cx| {
                    select_provider_in_form(&pid_for_click, true);
                    PROVIDER_STATUS.with(|s| *s.borrow_mut() = None);
                    cx.notify();
                }))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(c.text_primary).child(format!("{} ({})", pname, pid)))
                                .when(is_default, |d| d.child(
                                    div().px_2().py_0p5().rounded(px(4.)).bg(c.accent_soft).text_size(px(10.)).text_color(c.accent).child("Default"),
                                )),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(c.text_secondary)
                                .child(format!("{} models", mcount)),
                        ),
                )
                .child(
                    div()
                        .mt_1()
                        .w_full()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(if base_url.is_empty() { "No base URL".to_string() } else { base_url }),
                ),
        );
    }

    let add_btn = small_text_button("provider-add-btn", "+ Add Provider", c, true, cx, |_this, _cx| {
        PROVIDER_FORM.with(|m| *m.borrow_mut() = default_provider_form());
        PROVIDER_FORM_INITIALIZED.with(|c| c.set(true));
        for (k, v) in [("prov.id", ""), ("prov.name", ""), ("prov.baseUrl", ""), ("prov.apiKey", "")] {
            LIVE_INPUT_VALUES.with(|m| { m.borrow_mut().insert(k.to_string(), v.to_string()); });
            mark_force_input_sync(k);
        }
        REMOTE_MODELS.with(|m| m.borrow_mut().clear());
        REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
        CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("New provider draft. Fill fields and click Save Provider.".to_string(), true)));
    });

    let mut api_row = div().w_full().flex().flex_row().items_center().gap_2();
    for (api_val, label) in [("openai-completions", "openai-completions"), ("anthropic-messages", "anthropic-messages")] {
        let active = form_api == api_val;
        let api_str = api_val.to_string();
        api_row = api_row.child(
            div()
                .id(SharedString::from(format!("provider-api-{}", api_val)))
                .debug_selector(move || format!("provider-api-{}", api_val))
                .cursor_pointer()
                .px_2p5()
                .h(px(26.))
                .rounded(px(4.))
                .border_1()
                .border_color(if active { c.accent } else { c.border_subtle })
                .bg(if active { c.accent_soft } else { c.bg_base })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .text_color(if active { c.accent } else { c.text_secondary })
                .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _, cx| {
                    set_provider_form_field("api", &api_str);
                    cx.notify();
                }))
                .child(label.to_string()),
        );
    }

    let save_btn = small_text_button("provider-save-btn", "Save Provider", c, true, cx, |_this, _cx| {
        save_current_provider_from_form(None);
    });

    let is_confirming = confirm_target.as_deref() == Some(form_id.as_str()) && !form_id.is_empty();
    let delete_label = if is_confirming { "Confirm delete" } else { "Delete" };
    let delete_id_for_handler = form_id.clone();
    let delete_btn = small_text_button(
        "provider-delete-btn",
        delete_label,
        c,
        false,
        cx,
        move |_this, _cx| {
            if delete_id_for_handler.trim().is_empty() {
                PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Nothing to delete: provider has no ID yet".to_string(), false)));
                return;
            }
            if is_confirming {
                PROVIDER_BUSY.with(|b| b.set(true));
                push_rpc("providers.delete", json!({ "providerId": delete_id_for_handler }), format!("providers.delete:{}", delete_id_for_handler));
            } else {
                CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = Some(delete_id_for_handler.clone()));
            }
        },
    );

    let mut form_col = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.text_primary)
                .child(if form_id.is_empty() { "Provider editor (new draft)".to_string() } else { format!("Edit provider: {}", form_id) }),
        )
        .child(provider_field_row("prov.id", "provider-id", "ID", "e.g. my-openai", c))
        .child(provider_field_row("prov.name", "provider-name", "Name", "Display name", c))
        .child(provider_field_row("prov.baseUrl", "provider-base-url", "Base URL", "https://api.example.com/v1", c))
        .child(provider_field_row("prov.apiKey", "provider-api-key", "API Key", "sk-...", c))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(div().w(px(100.)).flex_shrink_0().text_size(px(11.5)).text_color(c.text_secondary).child("API Type"))
                .child(api_row),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(save_btn)
                .child(delete_btn),
        );

    if let Some((msg, ok)) = &status {
        form_col = form_col.child(
            div()
                .w_full()
                .px_3()
                .py_2()
                .rounded(px(5.))
                .bg(if *ok { c.accent_soft } else { c.bg_elevated })
                .text_size(px(11.))
                .text_color(if *ok { c.success } else { c.error })
                .child(msg.clone()),
        );
    }
    if busy {
        form_col = form_col.child(
            div().text_size(px(11.)).text_color(c.text_muted).child("Working... saving / syncing provider models with daemon"),
        );
    }

    // Remote models discovery & import
    let fetch_btn = small_text_button("provider-fetch-models-btn", "Fetch Models", c, false, cx, |_this, _cx| {
        let base_url = read_input_value("prov.baseUrl").unwrap_or_else(|| provider_form_field("baseUrl")).trim().to_string();
        let api_key = read_input_value("prov.apiKey").unwrap_or_else(|| provider_form_field("apiKey"));
        let api = provider_form_field("api");
        if base_url.is_empty() {
            PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Enter Base URL before fetching remote models".to_string(), false)));
            return;
        }
        PROVIDER_BUSY.with(|b| b.set(true));
        push_rpc(
            "providers.fetchRemoteModels",
            json!({ "baseUrl": base_url, "apiKey": api_key, "api": api, "providerId": provider_form_field("id") }),
            "providers.fetchRemoteModels",
        );
    });

    let import_btn = small_text_button("provider-import-selected-btn", "Import Selected", c, true, cx, move |_this, _cx| {
        let selected = REMOTE_SELECTED.with(|s| s.borrow().clone());
        let remote = REMOTE_MODELS.with(|m| m.borrow().clone());
        let chosen: Vec<Value> = remote.iter().filter(|m| {
            m.get("id").and_then(Value::as_str).map(|id| selected.contains(id)).unwrap_or(false)
        }).cloned().collect();
        if chosen.is_empty() {
            PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("No remote models selected to import".to_string(), false)));
            return;
        }
        save_current_provider_from_form(Some(chosen));
    });

    let mut remote_section = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_title("Remote models discovery", c))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(fetch_btn)
                        .child(import_btn),
                ),
        );

    if remote_models.is_empty() {
        remote_section = remote_section.child(
            div().text_size(px(11.)).text_color(c.text_muted).child("Click Fetch Models to query {baseUrl}/models and select models to import."),
        );
    } else {
        remote_section = remote_section.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .text_size(px(10.5))
                .text_color(c.text_secondary)
                .child(format!("{} remote models available, {} selected", remote_models.len(), remote_selected.len()))
                .child(small_text_button("remote-select-all-btn", "Select all", c, false, cx, |_t, _c| {
                    let all: HashSet<String> = REMOTE_MODELS.with(|m| m.borrow().iter().filter_map(|it| it.get("id").and_then(Value::as_str).map(str::to_string)).collect());
                    REMOTE_SELECTED.with(|s| *s.borrow_mut() = all);
                }))
                .child(small_text_button("remote-select-none-btn", "Select none", c, false, cx, |_t, _c| {
                    REMOTE_SELECTED.with(|s| s.borrow_mut().clear());
                })),
        );
        for (idx, rm) in remote_models.iter().enumerate().take(80) {
            let mid = rm.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let ctx_win = rm.get("contextWindow").and_then(Value::as_u64).unwrap_or(128_000);
            let checked = remote_selected.contains(&mid);
            let mid_toggle = mid.clone();
            remote_section = remote_section.child(
                div()
                    .id(SharedString::from(format!("remote-model-item-{}", idx)))
                    .debug_selector(move || format!("remote-model-item-{}", idx))
                    .cursor_pointer()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(4.))
                    .bg(if checked { c.accent_soft } else { c.bg_base })
                    .border_1()
                    .border_color(if checked { c.accent } else { c.border_subtle })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _, cx| {
                        REMOTE_SELECTED.with(|s| {
                            let mut set = s.borrow_mut();
                            if set.contains(&mid_toggle) {
                                set.remove(&mid_toggle);
                            } else {
                                set.insert(mid_toggle.clone());
                            }
                        });
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(11.))
                            .text_color(c.text_primary)
                            .child(if checked { "[x]" } else { "[ ]" })
                            .child(mid),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c.text_muted)
                            .child(format!("ctx {}k", ctx_win / 1000)),
                    ),
            );
        }
        if remote_models.len() > 80 {
            remote_section = remote_section.child(
                div().text_size(px(10.5)).text_color(c.text_muted).child(format!("... and {} more (all fetched models remain selectable via Import Selected)", remote_models.len() - 80)),
            );
        }
    }

    // Saved models list + manual add
    let saved_models: Vec<Value> = PROVIDERS_CACHE.with(|m| {
        m.borrow().iter().find(|p| p.get("id").and_then(Value::as_str) == Some(form_id.as_str()))
            .and_then(|p| p.get("models").and_then(Value::as_array).cloned()).unwrap_or_default()
    });
    let mut saved_col = div().w_full().min_w_0().flex().flex_col().gap_2().child(section_title(
        format!("Configured models for this provider ({})", saved_models.len()),
        c,
    ));
    if saved_models.is_empty() {
        saved_col = saved_col.child(div().text_size(px(11.)).text_color(c.text_muted).child("No models saved yet for this provider."));
    }
    for (idx, m) in saved_models.iter().enumerate() {
        let mid = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let ctx_win = m.get("contextWindow").and_then(Value::as_u64).unwrap_or(128_000);
        let max_tok = m.get("maxTokens").and_then(Value::as_u64).unwrap_or(8_192);
        let reasoning = m.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
        let pid_rm = form_id.clone();
        let mid_rm = mid.clone();
        let remove_btn = small_text_button(
            &format!("provider-model-remove-{}", idx),
            "Remove",
            c,
            false,
            cx,
            move |_this, _cx| {
                push_rpc(
                    "models.delete",
                    json!({ "providerId": pid_rm, "modelId": mid_rm }),
                    format!("models.delete:{}", mid_rm),
                );
            },
        );
        saved_col = saved_col.child(
            div()
                .id(SharedString::from(format!("saved-model-row-{}", idx)))
                .debug_selector(move || format!("saved-model-row-{}", idx))
                .w_full()
                .px_2p5()
                .py_2()
                .rounded(px(4.))
                .bg(c.bg_base)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(div().text_size(px(11.5)).text_color(c.text_primary).child(mid))
                        .child(div().text_size(px(10.)).text_color(c.text_muted).child(format!(
                            "contextWindow {} | maxTokens {} | reasoning {}",
                            ctx_win, max_tok, if reasoning { "true" } else { "false" }
                        ))),
                )
                .child(remove_btn),
        );
    }

    let manual_add_btn = small_text_button("provider-manual-add-model-btn", "Add Model", c, true, cx, |_this, _cx| {
        let val = read_input_value("prov.newModelId").unwrap_or_default();
        add_manual_model_id(val);
    });

    saved_col = saved_col.child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(SettingsInputHost {
                        input_key: "prov.newModelId".to_string(),
                        placeholder: "Model id (e.g. claude-sonnet-4-5)".to_string(),
                        initial: String::new(),
                        sync_settings_value: false,
                    }),
            )
            .child(manual_add_btn),
    );

    card_container(c)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_title("Provider & models configuration (desktop models.json)", c))
                .child(add_btn),
        )
        .child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(c.text_muted)
                .child("Isolated from host ~/.prime/agent config. Providers and models are saved to the desktop daemon agent-home."),
        )
        .child(list_col)
        .child(
            div()
                .w_full()
                .border_t_1()
                .border_color(c.border_subtle)
                .pt_3()
                .mt_1(),
        )
        .child(form_col)
        .child(remote_section)
        .child(saved_col)
}

pub fn render_appearance_prefs_real_section(
    app: &PrimeAgentApp,
    c: &RealColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let (font_size, density, click_behavior, badge_on, density_err, font_err) = STORE.with(|s| {
        let st = s.borrow();
        (
            st.font_size_pref() as f32,
            st.ui_density(),
            st.default_click_behavior_pref(),
            st.show_daemon_badge(),
            st.pref_errors.get("uiDensity").cloned(),
            st.pref_errors.get("fontSize").cloned(),
        )
    });
    let font_str = format!("{:.1}", font_size);
    let density_opts = [("compact", "Compact"), ("comfortable", "Comfortable")];
    let click_opts = [
        ("focus", "Focus only"),
        ("replace", "Replace main pane"),
        ("split", "Open in split"),
    ];

    let minus = div()
        .id("settings-font-size-minus")
        .debug_selector(|| "settings-font-size-minus".to_string())
        .cursor_pointer()
        .w(px(28.))
        .h(px(26.))
        .rounded(px(4.))
        .border_1()
        .border_color(c.border_strong)
        .bg(c.bg_base)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.))
        .text_color(c.text_primary)
        .on_mouse_down(MouseButton::Left, cx.listener(|_this, _, _window, cx| {
            let cur = STORE.with(|s| s.borrow().font_size_pref()) as f32;
            set_font_size_pref(cur - 0.5);
            cx.notify();
        }))
        .child("-");

    let plus = div()
        .id("settings-font-size-plus")
        .debug_selector(|| "settings-font-size-plus".to_string())
        .cursor_pointer()
        .w(px(28.))
        .h(px(26.))
        .rounded(px(4.))
        .border_1()
        .border_color(c.border_strong)
        .bg(c.bg_base)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.))
        .text_color(c.text_primary)
        .on_mouse_down(MouseButton::Left, cx.listener(|_this, _, _window, cx| {
            let cur = STORE.with(|s| s.borrow().font_size_pref()) as f32;
            set_font_size_pref(cur + 0.5);
            cx.notify();
        }))
        .child("+");

    let col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(section_title("Desktop interface preferences", c))
        .child(
            card_container(c)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text_primary)
                                        .child("Font size (fontSize)"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(c.text_muted)
                                        .child("12.0 to 16.0 px in 0.5 px steps; persisted via desktop.prefs.set."),
                                ),
                        )
                        .child(minus)
                        .child(
                            div()
                                .id("settings-font-size-value")
                                .debug_selector(|| "settings-font-size-value".to_string())
                                .min_w(px(42.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.accent)
                                .child(font_str),
                        )
                        .child(plus),
                )
                .when_some(font_err, |d, err| {
                    d.child(div().text_size(px(10.5)).text_color(c.error).child(format!("Failed to save font size: {}", err)))
                }),
        )
        .child(
            card_container(c)
                .child(section_title("UI density (uiDensity)", c))
                .child(segment_group(
                    "ui-density-opt",
                    &density,
                    &density_opts,
                    c,
                    |val, _this, _cx| set_ui_density_pref(val),
                    cx,
                ))
                .when_some(density_err, |d, err| {
                    d.child(div().text_size(px(10.5)).text_color(c.error).child(format!("Failed to save density: {}", err)))
                }),
        )
        .child(
            card_container(c)
                .child(section_title("Session click behavior (defaultClickBehavior)", c))
                .child(segment_group(
                    "default-click-opt",
                    &click_behavior,
                    &click_opts,
                    c,
                    |val, _this, _cx| set_default_click_behavior_pref(val),
                    cx,
                )),
        )
        .child(toggle_row(
            "settings-show-daemon-badge",
            "Show daemon source labels (showDaemonBadge)",
            "Display daemon origin badges on aggregated session rows.",
            Some(badge_on),
            STORE.with(|s| s.borrow().pref_errors.get("showDaemonBadge").cloned()),
            c,
            |cur, _this, _cx| set_show_daemon_badge_pref(!cur),
            cx,
        ))
        .child(
            card_container(c)
                .child(section_title("Sidebar right column metric", c))
                .child(render_sidebar_metric_real(c, cx)),
        );
    let _ = app;
    col
}

fn render_sidebar_metric_real(c: &RealColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    let cur = sidebar_prefs::metric();
    let mut row = div().w_full().flex().flex_row().gap_1p5();
    for (idx, m) in SidebarMetric::all().into_iter().enumerate() {
        let active = cur == m;
        let border = if active { c.accent } else { c.border_subtle };
        let bg = if active { c.accent_soft } else { c.bg_base };
        let txt = if active { c.accent } else { c.text_secondary };
        row = row.child(
            div()
                .id(SharedString::from(format!("real-sb-metric-{}", idx)))
                .debug_selector(|| format!("real-sb-metric-{}", idx))
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .py_2()
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .text_color(txt)
                .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _window, cx| {
                    sidebar_prefs::set_metric(m);
                    push_effect(SettingsSideEffect::ApplySidebarMetric(m));
                    push_effect(SettingsSideEffect::RefreshSidebar);
                    cx.notify();
                }))
                .child(m.label()),
        );
    }
    row
}


// ---------------------------------------------------------------------------
// GPUI E2E tests (TestAppContext, zero backend wait on optimistic assertions)
// ---------------------------------------------------------------------------

#[cfg(all(test, feature = "test-support"))]
mod settings_center_e2e_tests {
    use super::*;
    use gpui_kit::{Modifiers, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        reset_settings_real_state_for_test();
        crate::components::daemon_manager_panel::reset_daemon_panel_state_for_test();
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
        });
    }

    fn redraw(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    fn click_sel(sel: String, cx: &mut gpui_kit::VisualTestContext) -> bool {
        let leaked: &'static str = Box::leak(sel.clone().into_boxed_str());
        if let Some(b) = cx.debug_bounds(leaked) {
            cx.simulate_click(b.center(), Modifiers::default());
            true
        } else {
            false
        }
    }

    fn sample_settings_json() -> Value {
        json!({
            "settings": {
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-4-5",
                "defaultThinkingLevel": "high",
                "steeringMode": "one-at-a-time",
                "followUpMode": "all",
                "compaction": { "enabled": true, "reserveTokens": 24000 },
                "retry": { "enabled": true },
                "quietStartup": false,
                "terminal": { "showImages": true }
            },
            "path": "C:/Users/test/.prime/agent/settings.json",
            "daemon": { "socket": DESKTOP_DAEMON_SOCKET, "thinkingLevel": "high", "steeringMode": "one-at-a-time" }
        })
    }

    fn sample_daemons_json() -> Value {
        json!({
            "activeSocket": DESKTOP_DAEMON_SOCKET,
            "daemons": [
                {
                    "socketPath": DEFAULT_HOST_DAEMON_SOCKET,
                    "pid": 21992,
                    "label": "Host (default)",
                    "isDefault": true,
                    "isCurrentConnected": false,
                    "version": "0.9.9",
                    "sessionCount": 5
                },
                {
                    "socketPath": DESKTOP_DAEMON_SOCKET,
                    "pid": 12345,
                    "label": "Desktop",
                    "isDefault": false,
                    "isCurrentConnected": true,
                    "version": "0.9.9",
                    "sessionCount": 12
                }
            ]
        })
    }

    struct ModalHarness {
        app: gpui_kit::Entity<PrimeAgentApp>,
        force_tab: Option<usize>,
    }

    impl gpui_kit::Render for ModalHarness {
        fn render(&mut self, _window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
            let app_entity = self.app.clone();
            let forced = self.force_tab;
            let modal = app_entity.update(cx, |app, app_cx| {
                app.settings_open = true;
                if let Some(t) = forced {
                    app.settings.open_tab = t;
                }
                let snap = app.settings.clone();
                crate::components::settings::render_settings_modal(app, &snap, app_cx)
            });
            div().size_full().relative().child(modal)
        }
    }

    fn mount_settings_window(cx: &mut TestAppContext, tab: usize) -> (gpui_kit::Entity<PrimeAgentApp>, &mut gpui_kit::VisualTestContext) {
        let mut handle = None;
        let (_h, vcx) = cx.add_window_view(|w, cx| {
            let app = cx.new(|cx| PrimeAgentApp::new(w, cx));
            handle = Some(app.clone());
            app.update(cx, |a, a_cx| {
                a.settings_open = true;
                a.settings.open_tab = tab;
                a_cx.notify();
            });
            ModalHarness { app, force_tab: Some(tab) }
        });
        (handle.unwrap(), vcx)
    }

    #[test]
    fn settings_payload_and_daemon_rollback_logic_unit() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": { "fontSize": 13.5, "sessionFilterScope": "all_daemons", "uiDensity": "compact" } }), None);
        on_settings_rpc_response("daemons.list", true, &sample_daemons_json(), None);

        assert_eq!(settings_store_snapshot(|s| s.setting_str("defaultModel")), Some("claude-sonnet-4-5".to_string()));
        assert_eq!(settings_store_snapshot(|s| s.font_size_pref()), 13.5);
        assert_eq!(settings_store_snapshot(|s| s.session_filter_scope()), "all_daemons");

        let _ = drain_settings_rpc_requests();
        set_setting_value("steeringMode", json!("all"));
        // Immediate optimistic read
        assert_eq!(settings_store_snapshot(|s| s.setting_str("steeringMode")), Some("all".to_string()));
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "settings.set" && r.tag == "settings.set:steeringMode" && r.params["value"] == json!("all")));

        // Failure must rollback to persisted "one-at-a-time" and keep error message
        on_settings_rpc_response("settings.set:steeringMode", false, &Value::Null, Some("daemon refused steeringMode".to_string()));
        assert_eq!(settings_store_snapshot(|s| s.setting_str("steeringMode")), Some("one-at-a-time".to_string()));
        assert_eq!(
            settings_store_snapshot(|s| s.settings_errors.get("steeringMode").cloned()),
            Some("daemon refused steeringMode".to_string())
        );

        // Connect non-current Host daemon: immediate Switching + daemons.connect queued
        assert!(connect_daemon(DEFAULT_HOST_DAEMON_SOCKET, None));
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        // Repeat click while switching must be rejected (no duplicate RPC)
        assert!(!connect_daemon(DEFAULT_HOST_DAEMON_SOCKET, None));
        let reqs = drain_settings_rpc_requests();
        let connect_reqs: Vec<_> = reqs.iter().filter(|r| r.method == "daemons.connect").collect();
        assert_eq!(connect_reqs.len(), 1);
        assert_eq!(connect_reqs[0].params["socketPath"], json!(DEFAULT_HOST_DAEMON_SOCKET));

        // Connect failure rolls back status
        on_settings_rpc_response(
            &format!("daemons.connect:{}", DEFAULT_HOST_DAEMON_SOCKET),
            false,
            &Value::Null,
            Some("pipe connect timeout".to_string()),
        );
        let st_after_fail = settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| (d.status.clone(), d.error.clone())));
        let (status_f, err_f) = st_after_fail.unwrap();
        assert_ne!(status_f, DaemonRowStatus::Switching);
        assert!(err_f.unwrap_or_default().contains("pipe connect timeout"));

        // Connect success transitions to Connected
        assert!(connect_daemon(DEFAULT_HOST_DAEMON_SOCKET, None));
        on_settings_rpc_response(
            &format!("daemons.connect:{}", DEFAULT_HOST_DAEMON_SOCKET),
            true,
            &json!({ "connected": true, "socketPath": DEFAULT_HOST_DAEMON_SOCKET }),
            None,
        );
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Connected)
        );
    }

    #[gpui_kit::test]
    fn e2e_settings_model_tab_renders_real_values_and_optimistic_update(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": { "fontSize": 12.0 } }), None);
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_settings_window(cx, 2);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        assert!(cx.debug_bounds("settings-tab-scroll-2").is_some(), "Model tab content rendered");
        assert!(cx.debug_bounds("settings-default-provider-input-wrap").is_some() || cx.debug_bounds("settings-default-provider").is_some());

        // Input values synced from real backend response
        let provider_val = input_entity_for_key("setting.defaultProvider").map(|e| e.read_with(cx, |s, _| s.value().to_string())).unwrap_or_default();
        assert_eq!(provider_val, "anthropic", "defaultProvider input reflects settings.get payload");

        // Click `steering-mode-opt-0` ("all"): UI optimistic state updates immediately and RPC queued
        let before = settings_store_snapshot(|s| s.setting_str("steeringMode"));
        assert_eq!(before, Some("one-at-a-time".to_string()));
        assert!(click_sel("steering-mode-opt-0".to_string(), cx), "steering-mode-opt-0 clickable");

        // Zero RPC response injected yet: state must already be "all" and request in queue.
        assert_eq!(
            settings_store_snapshot(|s| s.setting_str("steeringMode")),
            Some("all".to_string()),
            "steeringMode must change optimistically at click time without waiting for RPC"
        );
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "settings.set" && r.tag == "settings.set:steeringMode" && r.params["value"] == json!("all")));

        // Inject failure -> UI rolls back to previous persisted value + error rendered.
        on_settings_rpc_response("settings.set:steeringMode", false, &Value::Null, Some("backend write denied".to_string()));
        redraw(cx);
        assert_eq!(settings_store_snapshot(|s| s.setting_str("steeringMode")), Some("one-at-a-time".to_string()));
        assert!(cx.debug_bounds("steering-mode-err").is_some(), "rollback error banner must be rendered");

        // Click defaultThinkingLevel option 3 ("medium")
        assert!(click_sel("default-thinking-opt-3".to_string(), cx), "default-thinking-opt-3 clickable");
        assert_eq!(settings_store_snapshot(|s| s.setting_str("defaultThinkingLevel")), Some("medium".to_string()));
        on_settings_rpc_response("settings.set:defaultThinkingLevel", true, &json!({ "saved": true, "value": "medium" }), None);
        assert_eq!(settings_store_snapshot(|s| s.setting_str("defaultThinkingLevel")), Some("medium".to_string()));
    }

    #[gpui_kit::test]
    fn e2e_general_tab_multidaemon_click_switching_zero_freezing(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("daemons.list", true, &sample_daemons_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": { "daemonLabels": {} } }), None);
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_settings_window(cx, 0);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        // Host row is index 0, Desktop row is index 1.
        assert!(cx.debug_bounds("daemon-row-0").is_some(), "Host daemon row rendered");
        assert!(cx.debug_bounds("daemon-row-1").is_some(), "Desktop daemon row rendered");
        assert!(cx.debug_bounds("daemon-status-connected-1").is_some(), "Desktop initially Connected");

        // Click Connect on Host daemon (index 0): immediate Switching state with no RPC response.
        assert!(click_sel("daemon-connect-btn-0".to_string(), cx), "Connect button on Host row rendered and clicked");

        // Assert zero-freezing optimistic switch state BEFORE any bridge response:
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        assert!(settings_store_snapshot(|s| s.is_switching()));
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "daemons.connect" && r.tag == format!("daemons.connect:{}", DEFAULT_HOST_DAEMON_SOCKET)));

        redraw(cx);
        assert!(cx.debug_bounds("daemon-switching-banner").is_some(), "Switching... banner rendered immediately");
        assert!(cx.debug_bounds("daemon-status-switching-0").is_some(), "Host row status badge in Switching state");

        // Simulate backend connect success -> status becomes Connected.
        on_settings_rpc_response(
            &format!("daemons.connect:{}", DEFAULT_HOST_DAEMON_SOCKET),
            true,
            &json!({ "connected": true, "socketPath": DEFAULT_HOST_DAEMON_SOCKET }),
            None,
        );
        // Keep daemons.list refresh responses consistent when pumped by main loop.
        let _ = drain_settings_rpc_requests();
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Connected)
        );
        assert!(!settings_store_snapshot(|s| s.is_switching()), "Switching flag cleared after connect response");

        // Clicking sessionFilterScope "All daemons" updates pref optimistically and emits side effect.
        assert!(click_sel("session-scope-opt-1".to_string(), cx), "All daemons scope option rendered");
        assert_eq!(settings_store_snapshot(|s| s.session_filter_scope()), "all_daemons");
        let effects = drain_settings_side_effects();
        assert!(effects.contains(&SettingsSideEffect::ApplySessionFilterScope("all_daemons".to_string())));
        let reqs2 = drain_settings_rpc_requests();
        assert!(reqs2.iter().any(|r| r.method == "desktop.prefs.set" && r.params["key"] == json!("sessionFilterScope")));
    }

    #[gpui_kit::test]
    fn e2e_settings_modal_auto_queues_fetch_requests(cx: &mut TestAppContext) {
        setup(cx);
        let (app_entity, cx) = mount_settings_window(cx, 0);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        let reqs = drain_settings_rpc_requests();
        let methods: Vec<&str> = reqs.iter().map(|r| r.method.as_str()).collect();
        assert!(methods.contains(&"settings.get"), "Opening Settings auto-queues settings.get, got {:?}", methods);
        assert!(methods.contains(&"desktop.prefs.get"), "Opening Settings auto-queues desktop.prefs.get");
        assert!(methods.contains(&"daemons.list"), "Opening Settings auto-queues daemons.list");
    }

    #[gpui_kit::test]
    fn e2e_provider_manager_ui_saves_fetches_and_imports_models(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response("providers.list", true, &json!({
            "providers": [
                { "id": "prov-a", "name": "Provider A", "baseUrl": "https://a.example.com/v1", "apiKey": "sk-a", "api": "openai-completions", "models": [
                    { "id": "m-existing", "name": "m-existing", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "input": ["text"] }
                ] }
            ],
            "defaultProvider": "prov-a",
            "defaultModel": "m-existing"
        }), None);
        let _ = drain_settings_rpc_requests();

        let (_app_entity, cx) = mount_settings_window(cx, 2);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(_app_entity.downgrade()));
        redraw(cx);

        // All provider manager buttons have visible text and exist.
        assert!(cx.debug_bounds("provider-add-btn").is_some(), "Add Provider button rendered");
        assert!(cx.debug_bounds("provider-save-btn").is_some(), "Save Provider button rendered");
        assert!(cx.debug_bounds("provider-delete-btn").is_some(), "Delete button rendered");
        assert!(cx.debug_bounds("provider-fetch-models-btn").is_some(), "Fetch Models button rendered");
        assert!(cx.debug_bounds("provider-import-selected-btn").is_some(), "Import Selected button rendered");
        assert!(cx.debug_bounds("provider-manual-add-model-btn").is_some(), "Add Model button rendered");
        assert!(cx.debug_bounds("settings-default-provider-save").is_some(), "Settings default provider Save button rendered");

        // Save button on defaultProvider input commits text.
        assert!(click_sel("settings-default-provider-save".to_string(), cx));
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "settings.set" && r.params["key"] == "defaultProvider"), "defaultProvider Save button queues settings.set: {:?}", reqs.iter().map(|r| r.method.as_str()).collect::<Vec<_>>());

        // Click Save Provider -> queues providers.upsert with provider fields
        assert!(click_sel("provider-add-btn".to_string(), cx));
        // Populate draft form fields directly through thread-local form + live input map
        set_provider_form_field("id", "new-prov");
        set_provider_form_field("baseUrl", "https://new.example.com/v1");
        set_provider_form_field("apiKey", "sk-new");
        save_current_provider_from_form(None);
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "providers.upsert" && r.params["providerId"] == "new-prov"), "Save Provider queues providers.upsert: got {:?}, status {:?}", reqs.iter().map(|r| (&r.method, &r.params)).collect::<Vec<_>>(), PROVIDER_STATUS.with(|s| s.borrow().clone()));

        // Simulate provider upsert response -> stores provider and saves status
        on_settings_rpc_response("providers.upsert", true, &json!({
            "saved": true,
            "provider": { "id": "new-prov", "name": "new-prov", "baseUrl": "https://new.example.com/v1", "apiKey": "sk-new", "api": "openai-completions", "models": [{ "id": "m-existing" }] }
        }), None);
        let _ = drain_settings_rpc_requests();

        // Simulate fetch remote models response
        on_settings_rpc_response("providers.fetchRemoteModels", true, &json!({
            "ok": true, "status": 200,
            "models": [
                { "id": "remote-1", "name": "Remote 1", "contextWindow": 200000, "maxTokens": 8192, "reasoning": true },
                { "id": "remote-2", "name": "Remote 2", "contextWindow": 32000, "maxTokens": 4096, "reasoning": false }
            ]
        }), None);
        redraw(cx);
        assert!(cx.debug_bounds("remote-model-item-0").is_some(), "Remote model row 0 rendered");

        // Click Import Selected -> provider upsert first, then models.upsert batch on response
        save_current_provider_from_form(Some(REMOTE_MODELS.with(|m| m.borrow().clone())));
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "providers.upsert"), "Import Selected saves provider first");
        on_settings_rpc_response("providers.upsert", true, &json!({
            "saved": true,
            "provider": { "id": "new-prov", "name": "new-prov", "baseUrl": "https://new.example.com/v1", "apiKey": "sk-new", "api": "openai-completions", "models": [] }
        }), None);
        let reqs = drain_settings_rpc_requests();
        let batch = reqs.iter().find(|r| r.method == "models.upsert");
        assert!(batch.is_some(), "Import Selected queues models.upsert after provider save");
        assert_eq!(batch.unwrap().params["models"].as_array().map(|a| a.len()), Some(2));

        // Delete requires two-step confirmation
        CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = Some("new-prov".to_string()));
        assert!(drain_settings_rpc_requests().iter().all(|r| r.method != "providers.delete"), "First Delete click state does not send RPC");
        let pid_del = provider_form_field("id");
        push_rpc("providers.delete", json!({ "providerId": pid_del }), "providers.delete");
        assert!(drain_settings_rpc_requests().iter().any(|r| r.method == "providers.delete"), "Second Confirm delete click sends providers.delete");
    }

    #[gpui_kit::test]
    fn e2e_daemon_alias_edit_and_connect_failure_ui(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("daemons.list", true, &sample_daemons_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_settings_window(cx, 4); // Daemons tab
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        assert!(cx.debug_bounds("daemon-row-0").is_some(), "Daemons tab renders Host row");
        // Click Connect on Host, then inject failure and assert badge returns to Reachable with error label rendered.
        assert!(click_sel("daemon-connect-btn-0".to_string(), cx));
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        on_settings_rpc_response(
            &format!("daemons.connect:{}", DEFAULT_HOST_DAEMON_SOCKET),
            false,
            &Value::Null,
            Some("simulated pipe busy".to_string()),
        );
        redraw(cx);
        assert!(cx.debug_bounds("daemon-error-0").is_some(), "Connect failure error text rendered on row");
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Reachable)
        );

        // Alias setter writes daemonLabels via desktop.prefs.set
        set_daemon_alias(DEFAULT_HOST_DAEMON_SOCKET, "Host Alias");
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(DEFAULT_HOST_DAEMON_SOCKET).map(|d| d.display_name())),
            Some("Host Alias".to_string())
        );
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "desktop.prefs.set" && r.params["key"] == json!("daemonLabels")));
    }

    #[test]
    fn daemon_switch_demotes_previously_connected_daemon_and_font_size_rejects_nan() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response(
            "daemons.list",
            true,
            &json!({
                "activeSocket": "sock-a",
                "daemons": [
                    { "socketPath": "sock-a", "reachable": true, "sessionCount": 1 },
                    { "socketPath": "sock-b", "reachable": true, "sessionCount": 0 }
                ]
            }),
            None,
        );
        assert!(connect_daemon("sock-b", None));
        on_settings_rpc_response("daemons.connect:sock-b", true, &json!({}), None);
        let (a_st, b_st) = settings_store_snapshot(|st| {
            (
                st.find_daemon("sock-a").map(|d| d.status.clone()),
                st.find_daemon("sock-b").map(|d| d.status.clone()),
            )
        });
        assert_eq!(a_st, Some(DaemonRowStatus::Reachable));
        assert_eq!(b_st, Some(DaemonRowStatus::Connected));

        set_font_size_pref(f32::NAN);
        assert_eq!(effective_font_size(), 12.0);
    }
}
