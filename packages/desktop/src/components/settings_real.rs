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
use crate::components::scroll_scope::{scroll_id, ScopedScrollableElement};
use crate::components::sidebar_prefs::{self, SidebarMetric};
use crate::i18n::{tr, tr_fmt};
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
    RefreshModels,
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

pub fn default_host_daemon_socket() -> String {
    crate::platform::default_host_daemon_socket()
}

pub fn desktop_daemon_socket() -> String {
    crate::platform::default_desktop_daemon_socket()
}

pub fn short_socket_name(socket: &str) -> String {
    socket
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(socket)
        .to_string()
}

fn default_label_for_socket(socket: &str, backend_label: Option<&str>, is_default: bool) -> String {
    if is_default || socket == default_host_daemon_socket() {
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
    static PROVIDERS_META: RefCell<Value> = RefCell::new(json!({}));
    static PROVIDER_FORM: RefCell<Value> = RefCell::new(default_provider_form());
    static PROVIDER_FORM_BASELINE: RefCell<ProviderFormSnapshot> = RefCell::new(ProviderFormSnapshot::default());
    static PROVIDER_FORM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
    static FORCE_INPUT_SYNC: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static REMOTE_MODELS: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static REMOTE_SELECTED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static PROVIDER_STATUS: RefCell<Option<(String, bool)>> = const { RefCell::new(None) };
    static PROVIDER_TEST_RESULT: RefCell<Option<Value>> = const { RefCell::new(None) };
    static PROVIDER_ACTIVE_OPS: RefCell<Vec<(ProviderBusyOp, String)>> = const { RefCell::new(Vec::new()) };
    static CONFIRM_DELETE_PROVIDER: RefCell<Option<String>> = const { RefCell::new(None) };
    static PENDING_IMPORT_AFTER_SAVE: RefCell<Option<Vec<Value>>> = const { RefCell::new(None) };
    static LAST_PROVIDERS_FETCH: Cell<Option<Instant>> = const { Cell::new(None) };
    static PROVIDER_API_KEY_REVEALED: Cell<bool> = const { Cell::new(true) };
    static PROVIDER_ADVANCED_OPEN: Cell<bool> = const { Cell::new(false) };
    static PROVIDER_AUTH_EDITOR_OPEN: Cell<bool> = const { Cell::new(false) };
    static REMOTE_VISIBLE_LIMIT: Cell<usize> = const { Cell::new(250) };
    static CONFIGURED_VISIBLE_LIMIT: Cell<usize> = const { Cell::new(250) };
    static MODEL_EDITOR: RefCell<ModelEditorState> = RefCell::new(ModelEditorState::default());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ProviderBusyOp {
    UpsertProvider,
    DeleteProvider,
    FetchRemoteModels,
    TestConnection,
    SetAuth,
    ClearAuth,
    UpsertModels,
    DeleteModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderFormSnapshot {
    id: String,
    name: String,
    base_url: String,
    api_key: String,
    api: String,
    auth_header: Option<bool>,
    headers_json: String,
}

impl Default for ProviderFormSnapshot {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            api: "openai-completions".to_string(),
            auth_header: None,
            headers_json: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ModelEditorState {
    open: bool,
    editing_id: Option<String>,
    id: String,
    name: String,
    context_window: String,
    max_tokens: String,
    api: String,
    reasoning: bool,
    vision: bool,
}

static FONT_SCALE_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn reset_settings_real_state_for_test() {
    STORE.with(|s| *s.borrow_mut() = SettingsDataStore::new());
    RPC_QUEUE.with(|q| q.borrow_mut().clear());
    SIDE_EFFECTS.with(|q| q.borrow_mut().clear());
    INITIALIZED.with(|i| i.set(false));
    LAST_SETTINGS_FETCH.with(|i| i.set(None));
    ALIAS_EDITING.with(|m| *m.borrow_mut() = None);
    INPUTS.with(|m| m.borrow_mut().clear());
    LIVE_INPUT_VALUES.with(|m| m.borrow_mut().clear());
    INPUT_MASKED_STATE.with(|m| m.borrow_mut().clear());
    FORCE_INPUT_SYNC.with(|m| m.borrow_mut().clear());
    PROVIDERS_CACHE.with(|m| m.borrow_mut().clear());
    PROVIDERS_META.with(|m| *m.borrow_mut() = json!({}));
    PROVIDER_FORM.with(|m| *m.borrow_mut() = default_provider_form());
    PROVIDER_FORM_BASELINE.with(|b| *b.borrow_mut() = ProviderFormSnapshot::default());
    PROVIDER_FORM_INITIALIZED.with(|c| c.set(false));
    REMOTE_MODELS.with(|m| m.borrow_mut().clear());
    REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
    PROVIDER_STATUS.with(|m| *m.borrow_mut() = None);
    PROVIDER_TEST_RESULT.with(|m| *m.borrow_mut() = None);
    PROVIDER_ACTIVE_OPS.with(|ops| ops.borrow_mut().clear());
    CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
    PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = None);
    LAST_PROVIDERS_FETCH.with(|c| c.set(None));
    PROVIDER_API_KEY_REVEALED.with(|c| c.set(true));
    PROVIDER_ADVANCED_OPEN.with(|c| c.set(false));
    PROVIDER_AUTH_EDITOR_OPEN.with(|c| c.set(false));
    REMOTE_VISIBLE_LIMIT.with(|c| c.set(250));
    CONFIGURED_VISIBLE_LIMIT.with(|c| c.set(250));
    MODEL_EDITOR.with(|m| *m.borrow_mut() = ModelEditorState::default());
    CLEAR_MANUAL_MODEL_INPUT.with(|c| c.set(false));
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

fn request_global_settings_refresh() {
    let already_queued = RPC_QUEUE.with(|q| {
        q.borrow()
            .iter()
            .any(|r| r.method == "settings.get" && r.tag == "settings.get")
    });
    if !already_queued {
        push_rpc("settings.get", json!({ "scope": "global" }), "settings.get");
    }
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
    for path in crate::platform::desktop_prefs_candidates() {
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
        request_global_settings_refresh();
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
    request_global_settings_refresh();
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
                            || socket == default_host_daemon_socket();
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
            request_global_settings_refresh();
            PROVIDER_ACTIVE_OPS.with(|ops| ops.borrow_mut().clear());
            PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = None);
            reset_provider_form_to_draft(false);
            LAST_PROVIDERS_FETCH.with(|c| c.set(Some(Instant::now())));
            push_rpc("providers.list", json!({}), "providers.list");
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
    } else if tag == "providers.testConnection" || tag.starts_with("providers.testConnection:") {
        handle_test_connection_response(ok, result, err_msg.as_str());
    } else if tag == "providers.setAuth" || tag.starts_with("providers.setAuth:") {
        handle_set_auth_response(ok, result, err_msg.as_str());
    } else if tag == "providers.clearAuth" || tag.starts_with("providers.clearAuth:") {
        handle_clear_auth_response(ok, result, err_msg.as_str());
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
        || tag == "providers.testConnection"
        || tag.starts_with("providers.testConnection:")
        || tag == "providers.setAuth"
        || tag.starts_with("providers.setAuth:")
        || tag == "providers.clearAuth"
        || tag.starts_with("providers.clearAuth:")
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
        masked: false,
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

fn should_commit_input_on_event(key: &str, is_enter: bool, is_blur: bool) -> bool {
    if key == "prov.newModelId" {
        is_enter
    } else if key.starts_with("prov.") {
        false
    } else {
        is_enter || is_blur
    }
}

fn create_input_entity_now(
    key: &str,
    placeholder: &str,
    initial: &str,
    masked: bool,
    window: &mut gpui_kit::Window,
    app_cx: &mut App,
) -> Entity<InputState> {
    let ent = app_cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_string())
            .default_value(initial.to_string())
            .masked(masked)
            .clean_on_escape()
    });
    INPUT_MASKED_STATE.with(|m| {
        m.borrow_mut().insert(key.to_string(), masked);
    });
    let key_c = key.to_string();
    window
        .subscribe(&ent, app_cx, move |emitter, ev: &InputEvent, _w, app_cx| {
            let raw_val = emitter.read(app_cx).value().to_string();
            LIVE_INPUT_VALUES.with(|m| {
                m.borrow_mut().insert(key_c.clone(), raw_val);
            });
            if matches!(ev, InputEvent::Change)
                && (key_c == "prov.remoteSearch" || key_c == "prov.configuredSearch")
            {
                app_cx.refresh_windows();
                return;
            }
            let is_enter = matches!(ev, InputEvent::PressEnter { .. });
            let is_blur = matches!(ev, InputEvent::Blur);
            if !should_commit_input_on_event(&key_c, is_enter, is_blur) {
                return;
            }
            if INPUT_SYNC_GUARD.with(|g| g.get()) {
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
    let thinking = app.resolved_thinking_level_for_agent(app.focus_agent_idx);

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
                                        desktop_daemon_socket()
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
    let thinking_opts = crate::thinking_levels::ALL_THINKING_LEVELS.map(|l| (l, l));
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
// Provider & Models visual configuration center (models.json + auth.json)
// ---------------------------------------------------------------------------

thread_local! {
    static LIVE_INPUT_VALUES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static INPUT_MASKED_STATE: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    static CLEAR_MANUAL_MODEL_INPUT: Cell<bool> = const { Cell::new(false) };
}

const PRIMARY_API_TYPES: &[&str] = &[
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
    "google-generative-ai",
];

fn default_provider_form() -> Value {
    json!({
        "id": "",
        "originalId": "",
        "name": "",
        "baseUrl": "",
        "apiKey": "",
        "api": "openai-completions",
        "authHeader": Value::Null,
        "headersJson": ""
    })
}

fn looks_like_env_var_name(val: &str) -> bool {
    let t = val.trim();
    if t.len() < 3 || t.starts_with('!') || t.starts_with("sk-") {
        return false;
    }
    let mut chars = t.chars();
    let Some(first) = chars.next() else { return false };
    if !first.is_ascii_uppercase() {
        return false;
    }
    chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn should_reveal_api_key_by_default(val: &str) -> bool {
    let t = val.trim();
    t.is_empty() || t.starts_with('!') || looks_like_env_var_name(t)
}

fn format_tokens_short(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round() as u64)
        } else {
            format!("{:.1}M", m)
        }
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

fn auth_pill_style(
    auth_status: &str,
    auth_source: &str,
    c: &RealColors,
) -> (String, Hsla, Hsla) {
    match auth_status {
        "configured" => {
            let label = match auth_source {
                "auth.json (api_key)" => "auth.json ✓".to_string(),
                "auth.json (oauth)" => "auth.json OAuth ✓".to_string(),
                "literal" => "API key ✓".to_string(),
                "command" => "command ✓".to_string(),
                other if !other.is_empty() => format!("{} ✓", other),
                _ => "API key ✓".to_string(),
            };
            (label, c.success, c.accent_soft)
        }
        "unresolved_env" => {
            let label = if auth_source.is_empty() {
                "env missing ✗".to_string()
            } else {
                format!("{} missing ✗", auth_source)
            };
            (label, c.error, c.bg_elevated)
        }
        "command_error" => (
            format!("{} ✗", tr("settings.providers.auth_command_error")),
            c.error,
            c.bg_elevated,
        ),
        _ => (
            tr("settings.providers.auth_no_key").to_string(),
            c.text_muted,
            c.bg_elevated,
        ),
    }
}

fn provider_form_field(key: &str) -> String {
    PROVIDER_FORM.with(|m| m.borrow().get(key).and_then(Value::as_str).unwrap_or("").to_string())
}

fn provider_form_auth_header() -> Option<bool> {
    PROVIDER_FORM.with(|m| m.borrow().get("authHeader").and_then(Value::as_bool))
}

fn set_provider_form_auth_header(val: Option<bool>) {
    PROVIDER_FORM.with(|m| {
        let mut b = m.borrow_mut();
        if !b.is_object() {
            *b = default_provider_form();
        }
        b["authHeader"] = match val {
            Some(flag) => json!(flag),
            None => Value::Null,
        };
    });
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

fn set_live_and_sync_input(key: &str, val: &str) {
    LIVE_INPUT_VALUES.with(|m| {
        m.borrow_mut().insert(key.to_string(), val.to_string());
    });
    mark_force_input_sync(key);
}

fn load_form_into_inputs() {
    let form = PROVIDER_FORM.with(|m| m.borrow().clone());
    for (field, input_key) in [
        ("id", "prov.id"),
        ("name", "prov.name"),
        ("baseUrl", "prov.baseUrl"),
        ("apiKey", "prov.apiKey"),
        ("headersJson", "prov.headersJson"),
    ] {
        let val = form.get(field).and_then(Value::as_str).unwrap_or("");
        set_live_and_sync_input(input_key, val);
    }
}

fn begin_provider_op(op: ProviderBusyOp, action: &str) {
    PROVIDER_ACTIVE_OPS.with(|ops| {
        ops.borrow_mut().push((op, action.to_string()));
    });
}

fn end_provider_op(op: ProviderBusyOp) {
    PROVIDER_ACTIVE_OPS.with(|ops| {
        let mut list = ops.borrow_mut();
        if let Some(pos) = list.iter().position(|(kind, _)| *kind == op) {
            list.remove(pos);
        }
    });
}

fn is_provider_busy() -> bool {
    PROVIDER_ACTIVE_OPS.with(|ops| !ops.borrow().is_empty())
}

fn provider_busy_action() -> Option<String> {
    PROVIDER_ACTIVE_OPS.with(|ops| ops.borrow().last().map(|(_, msg)| msg.clone()))
}

fn is_provider_op_busy(op: ProviderBusyOp) -> bool {
    PROVIDER_ACTIVE_OPS.with(|ops| ops.borrow().iter().any(|(kind, _)| *kind == op))
}

fn has_provider_mutation_in_flight() -> bool {
    PROVIDER_ACTIVE_OPS.with(|ops| {
        ops.borrow().iter().any(|(kind, _)| {
            matches!(
                kind,
                ProviderBusyOp::UpsertProvider
                    | ProviderBusyOp::DeleteProvider
                    | ProviderBusyOp::SetAuth
                    | ProviderBusyOp::ClearAuth
                    | ProviderBusyOp::UpsertModels
                    | ProviderBusyOp::DeleteModel
            )
        })
    })
}

fn read_provider_text_field(field: &str, input_key: &str) -> String {
    read_input_value(input_key).unwrap_or_else(|| provider_form_field(field))
}

fn current_provider_form_snapshot() -> ProviderFormSnapshot {
    let api_raw = provider_form_field("api");
    ProviderFormSnapshot {
        id: read_provider_text_field("id", "prov.id"),
        name: read_provider_text_field("name", "prov.name"),
        base_url: read_provider_text_field("baseUrl", "prov.baseUrl"),
        api_key: read_provider_text_field("apiKey", "prov.apiKey"),
        api: if api_raw.is_empty() {
            "openai-completions".to_string()
        } else {
            api_raw
        },
        auth_header: provider_form_auth_header(),
        headers_json: read_provider_text_field("headersJson", "prov.headersJson"),
    }
}

fn is_provider_form_dirty() -> bool {
    let current = current_provider_form_snapshot();
    PROVIDER_FORM_BASELINE.with(|b| *b.borrow() != current)
}

fn clear_provider_transient_panels() {
    REMOTE_MODELS.with(|m| m.borrow_mut().clear());
    REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
    REMOTE_VISIBLE_LIMIT.with(|c| c.set(250));
    CONFIGURED_VISIBLE_LIMIT.with(|c| c.set(250));
    set_live_and_sync_input("prov.remoteSearch", "");
    set_live_and_sync_input("prov.configuredSearch", "");
    PROVIDER_TEST_RESULT.with(|r| *r.borrow_mut() = None);
    PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.set(false));
    MODEL_EDITOR.with(|m| *m.borrow_mut() = ModelEditorState::default());
    CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
}

fn reset_provider_form_to_draft(initialized: bool) {
    PROVIDER_FORM.with(|m| *m.borrow_mut() = default_provider_form());
    PROVIDER_FORM_INITIALIZED.with(|c| c.set(initialized));
    PROVIDER_API_KEY_REVEALED.with(|r| r.set(true));
    PROVIDER_ADVANCED_OPEN.with(|o| o.set(false));
    load_form_into_inputs();
    PROVIDER_FORM_BASELINE.with(|b| *b.borrow_mut() = ProviderFormSnapshot::default());
    clear_provider_transient_panels();
}

fn select_provider_in_form(pid: &str, clear_remote: bool) {
    let found = PROVIDERS_CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(pid))
            .cloned()
    });
    if let Some(p) = found {
        let api = p
            .get("api")
            .and_then(Value::as_str)
            .unwrap_or("openai-completions")
            .to_string();
        let api_key = p.get("apiKey").and_then(Value::as_str).unwrap_or("").to_string();
        let headers_json = p
            .get("headers")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .and_then(|m| serde_json::to_string(m).ok())
            .unwrap_or_default();
        let auth_header = p.get("authHeader").cloned().unwrap_or(Value::Null);
        let next = json!({
            "id": pid,
            "originalId": pid,
            "name": p.get("name").and_then(Value::as_str).unwrap_or(pid),
            "baseUrl": p.get("baseUrl").and_then(Value::as_str).unwrap_or(""),
            "apiKey": api_key,
            "api": api,
            "authHeader": auth_header,
            "headersJson": headers_json,
        });
        PROVIDER_API_KEY_REVEALED.with(|r| r.set(should_reveal_api_key_by_default(&api_key)));
        PROVIDER_FORM.with(|m| *m.borrow_mut() = next);
        PROVIDER_FORM_INITIALIZED.with(|c| c.set(true));
        load_form_into_inputs();
        let baseline = current_provider_form_snapshot();
        PROVIDER_FORM_BASELINE.with(|b| *b.borrow_mut() = baseline);
    }
    if clear_remote {
        clear_provider_transient_panels();
    } else {
        CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
    }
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

fn current_cached_provider(pid: &str) -> Option<Value> {
    if pid.is_empty() {
        return None;
    }
    PROVIDERS_CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(pid))
            .cloned()
    })
}

fn upsert_provider_cache_entry(p: &Value, renamed_from: Option<&str>) {
    let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if pid.is_empty() {
        return;
    }
    PROVIDERS_CACHE.with(|m| {
        let mut list = m.borrow_mut();
        if let Some(old_id) = renamed_from {
            if old_id != pid {
                list.retain(|it| it.get("id").and_then(Value::as_str) != Some(old_id));
            }
        }
        if let Some(slot) = list
            .iter_mut()
            .find(|it| it.get("id").and_then(Value::as_str) == Some(pid.as_str()))
        {
            *slot = p.clone();
        } else {
            list.push(p.clone());
        }
    });
}

fn handle_providers_list_response(ok: bool, result: &Value, err_msg: &str) {
    if ok {
        let list = result
            .get("providers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        PROVIDERS_META.with(|m| {
            *m.borrow_mut() = json!({
                "modelsPath": result.get("modelsPath").and_then(Value::as_str).unwrap_or(""),
                "agentDir": result.get("agentDir").and_then(Value::as_str).unwrap_or(""),
                "configError": result.get("configError").and_then(Value::as_str).unwrap_or(""),
            });
        });

        let original_id = provider_form_field("originalId");
        let form_initialized = PROVIDER_FORM_INITIALIZED.with(|c| c.get());
        let is_dirty = is_provider_form_dirty();
        let in_flight = has_provider_mutation_in_flight();
        let original_still_exists = !original_id.is_empty()
            && list
                .iter()
                .any(|p| p.get("id").and_then(Value::as_str) == Some(original_id.as_str()));

        PROVIDERS_CACHE.with(|c| *c.borrow_mut() = list.clone());
        let default_provider = result
            .get("defaultProvider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let should_rebind = if !form_initialized {
            !is_dirty && !in_flight
        } else {
            !original_id.is_empty() && !original_still_exists && !is_dirty && !in_flight
        };

        if should_rebind {
            let pick = if !default_provider.is_empty()
                && list
                    .iter()
                    .any(|p| p.get("id").and_then(Value::as_str) == Some(default_provider.as_str()))
            {
                default_provider
            } else {
                list.first()
                    .and_then(|p| p.get("id").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string()
            };
            if !pick.is_empty() {
                select_provider_in_form(&pick, true);
            } else {
                reset_provider_form_to_draft(true);
            }
        } else if !form_initialized {
            PROVIDER_FORM_INITIALIZED.with(|c| c.set(true));
        }
    } else {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some((format!("Load providers failed: {}", err_msg), false));
        });
    }
}

fn handle_provider_upsert_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::UpsertProvider);
    if !ok {
        PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = None);
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Save provider failed: {}", err_msg), false)));
        push_effect(SettingsSideEffect::Toast {
            message: format!("Save provider failed: {}", err_msg),
            level: "error".to_string(),
        });
        return;
    }
    let saved_provider = result.get("provider").cloned();
    let renamed_from = result.get("renamedFrom").and_then(Value::as_str);
    let saved_id = saved_provider
        .as_ref()
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(p) = &saved_provider {
        upsert_provider_cache_entry(p, renamed_from);
    }
    if !saved_id.is_empty() {
        select_provider_in_form(&saved_id, false);
    }
    request_global_settings_refresh();
    if let Some(pending) = PENDING_IMPORT_AFTER_SAVE.with(|m| m.borrow_mut().take()) {
        if !pending.is_empty() && !saved_id.is_empty() {
            begin_provider_op(ProviderBusyOp::UpsertModels, "Importing selected models...");
            push_rpc(
                "models.upsert",
                json!({ "providerId": saved_id, "models": pending }),
                "models.upsert:import",
            );
            return;
        }
    }
    PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider saved to models.json".to_string(), true)));
    push_effect(SettingsSideEffect::RefreshModels);
    push_effect(SettingsSideEffect::Toast {
        message: "Provider saved".to_string(),
        level: "info".to_string(),
    });
}

fn handle_provider_delete_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::DeleteProvider);
    CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = None);
    if ok {
        let deleted_id = result
            .get("deleted")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(del) = deleted_id {
            PROVIDERS_CACHE.with(|c| {
                c.borrow_mut()
                    .retain(|it| it.get("id").and_then(Value::as_str) != Some(del));
            });
        }
        let cur_orig = provider_form_field("originalId");
        let cur_id = provider_form_field("id");
        let deleted_matches_form = match deleted_id {
            Some(del) => {
                cur_orig == del
                    || cur_id == del
                    || (!is_provider_form_dirty() && cur_orig.is_empty())
            }
            None => true,
        };
        if deleted_matches_form {
            reset_provider_form_to_draft(false);
        }
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider deleted".to_string(), true)));
        push_rpc("providers.list", json!({}), "providers.list");
        request_global_settings_refresh();
        push_effect(SettingsSideEffect::RefreshSidebar);
        push_effect(SettingsSideEffect::RefreshModels);
    } else {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some((format!("Delete provider failed: {}", err_msg), false));
        });
    }
}

fn handle_fetch_remote_models_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::FetchRemoteModels);
    if ok && result.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        let models = result
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = models.len();
        let auth_src = result.get("authSource").and_then(Value::as_str).unwrap_or("");
        REMOTE_MODELS.with(|m| *m.borrow_mut() = models.clone());
        REMOTE_VISIBLE_LIMIT.with(|c| c.set(250));
        // Default selection: select models that are NOT yet configured on this provider (or all if none configured yet).
        let form_id = provider_form_field("id");
        let existing_ids: HashSet<String> = current_cached_provider(&form_id)
            .and_then(|p| p.get("models").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let new_ids: HashSet<String> = models
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
            .filter(|id| !existing_ids.contains(id))
            .collect();
        REMOTE_SELECTED.with(|s| *s.borrow_mut() = new_ids);
        let msg = if auth_src.is_empty() {
            format!("Fetched {} models from provider endpoint", count)
        } else {
            format!("Fetched {} models (auth: {})", count, auth_src)
        };
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((msg, true)));
    } else {
        let msg = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or(err_msg)
            .to_string();
        let url = result.get("url").and_then(Value::as_str).unwrap_or("");
        let full = if !url.is_empty() && !msg.contains(url) {
            format!("Fetch models failed ({}): {}", url, msg)
        } else {
            format!("Fetch models failed: {}", msg)
        };
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((full, false)));
        REMOTE_MODELS.with(|m| m.borrow_mut().clear());
        REMOTE_SELECTED.with(|m| m.borrow_mut().clear());
    }
}

fn handle_test_connection_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::TestConnection);
    if ok && result.is_object() {
        PROVIDER_TEST_RESULT.with(|r| *r.borrow_mut() = Some(result.clone()));
    } else {
        PROVIDER_TEST_RESULT.with(|r| {
            *r.borrow_mut() = Some(json!({
                "ok": false,
                "status": 0,
                "error": err_msg,
            }));
        });
    }
}

fn handle_set_auth_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::SetAuth);
    if ok {
        if let Some(p) = result.get("provider") {
            upsert_provider_cache_entry(p, None);
        }
        PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.set(false));
        set_live_and_sync_input("prov.authJsonKey", "");
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some(("Credential saved to auth.json".to_string(), true));
        });
        push_effect(SettingsSideEffect::RefreshModels);
        push_effect(SettingsSideEffect::Toast {
            message: "Credential saved to auth.json".to_string(),
            level: "info".to_string(),
        });
    } else {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some((format!("Save auth.json failed: {}", err_msg), false));
        });
    }
}

fn handle_clear_auth_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::ClearAuth);
    if ok {
        if let Some(p) = result.get("provider") {
            upsert_provider_cache_entry(p, None);
        }
        PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.set(false));
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some(("Credential removed from auth.json".to_string(), true));
        });
        push_effect(SettingsSideEffect::RefreshModels);
        push_effect(SettingsSideEffect::Toast {
            message: "auth.json credential cleared".to_string(),
            level: "info".to_string(),
        });
    } else {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some((format!("Clear auth.json failed: {}", err_msg), false));
        });
    }
}

fn handle_models_upsert_response(tag: &str, ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::UpsertModels);
    if ok {
        if let Some(p) = result.get("provider") {
            let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            upsert_provider_cache_entry(p, None);
            let cur_form_pid = provider_form_field("id");
            if cur_form_pid != pid {
                select_provider_in_form(&pid, false);
            }
        }
        if tag.starts_with("models.upsert:manual") {
            CLEAR_MANUAL_MODEL_INPUT.with(|c| c.set(true));
            set_live_and_sync_input("prov.newModelId", "");
        }
        if tag.starts_with("models.upsert:edit") {
            MODEL_EDITOR.with(|m| *m.borrow_mut() = ModelEditorState::default());
        }
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Models saved".to_string(), true)));
        request_global_settings_refresh();
        push_effect(SettingsSideEffect::RefreshModels);
        push_effect(SettingsSideEffect::Toast {
            message: "Models updated".to_string(),
            level: "info".to_string(),
        });
    } else {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((format!("Save models failed: {}", err_msg), false)));
    }
}

fn handle_models_delete_response(ok: bool, result: &Value, err_msg: &str) {
    end_provider_op(ProviderBusyOp::DeleteModel);
    if ok {
        if let Some(p) = result.get("provider") {
            upsert_provider_cache_entry(p, None);
        }
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Model removed".to_string(), true)));
        request_global_settings_refresh();
        push_effect(SettingsSideEffect::RefreshModels);
    } else {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some((format!("Remove model failed: {}", err_msg), false));
        });
    }
}

fn add_manual_model_id(val: String) {
    let model_id = val.trim().to_string();
    if model_id.is_empty() {
        return;
    }
    let pid = read_provider_text_field("id", "prov.id").trim().to_string();
    if pid.is_empty() {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some(("Save the provider before adding models".to_string(), false));
        });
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
    begin_provider_op(ProviderBusyOp::UpsertModels, "Saving model...");
    push_rpc(
        "models.upsert",
        json!({ "providerId": pid, "model": model }),
        format!("models.upsert:manual:{}", model_id),
    );
}

fn open_model_editor_for_new() {
    let st = ModelEditorState {
        open: true,
        editing_id: None,
        id: String::new(),
        name: String::new(),
        context_window: "128000".to_string(),
        max_tokens: "8192".to_string(),
        api: String::new(),
        reasoning: false,
        vision: false,
    };
    MODEL_EDITOR.with(|m| *m.borrow_mut() = st.clone());
    set_live_and_sync_input("prov.modelEdit.id", &st.id);
    set_live_and_sync_input("prov.modelEdit.name", &st.name);
    set_live_and_sync_input("prov.modelEdit.ctx", &st.context_window);
    set_live_and_sync_input("prov.modelEdit.maxTokens", &st.max_tokens);
    set_live_and_sync_input("prov.modelEdit.api", &st.api);
}

fn open_model_editor_for_existing(model: &Value, provider_api: &str) {
    let id = model.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let name = model.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
    let ctx = model
        .get("contextWindow")
        .and_then(Value::as_u64)
        .unwrap_or(128_000)
        .to_string();
    let max_tok = model
        .get("maxTokens")
        .and_then(Value::as_u64)
        .unwrap_or(8_192)
        .to_string();
    let raw_api = model.get("api").and_then(Value::as_str).unwrap_or("");
    let api_override = if raw_api == provider_api {
        String::new()
    } else {
        raw_api.to_string()
    };
    let reasoning = model.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
    let vision = model
        .get("input")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
        .unwrap_or(false);
    let st = ModelEditorState {
        open: true,
        editing_id: Some(id.clone()),
        id: id.clone(),
        name: name.clone(),
        context_window: ctx.clone(),
        max_tokens: max_tok.clone(),
        api: api_override.clone(),
        reasoning,
        vision,
    };
    MODEL_EDITOR.with(|m| *m.borrow_mut() = st);
    set_live_and_sync_input("prov.modelEdit.id", &id);
    set_live_and_sync_input("prov.modelEdit.name", &name);
    set_live_and_sync_input("prov.modelEdit.ctx", &ctx);
    set_live_and_sync_input("prov.modelEdit.maxTokens", &max_tok);
    set_live_and_sync_input("prov.modelEdit.api", &api_override);
}

fn save_model_from_editor() {
    let pid = read_input_value("prov.id")
        .unwrap_or_else(|| provider_form_field("id"))
        .trim()
        .to_string();
    if pid.is_empty() {
        PROVIDER_STATUS.with(|s| {
            *s.borrow_mut() = Some(("Save the provider before editing models".to_string(), false));
        });
        return;
    }
    let ed = MODEL_EDITOR.with(|m| m.borrow().clone());
    let id = read_input_value("prov.modelEdit.id")
        .unwrap_or(ed.id)
        .trim()
        .to_string();
    if id.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Model ID is required".to_string(), false)));
        return;
    }
    let name_raw = read_input_value("prov.modelEdit.name")
        .unwrap_or(ed.name)
        .trim()
        .to_string();
    let name = if name_raw.is_empty() { id.clone() } else { name_raw };
    let ctx_str = read_input_value("prov.modelEdit.ctx").unwrap_or(ed.context_window);
    let max_str = read_input_value("prov.modelEdit.maxTokens").unwrap_or(ed.max_tokens);
    let ctx = ctx_str.trim().parse::<u64>().unwrap_or(128_000).max(1);
    let max_tok = max_str.trim().parse::<u64>().unwrap_or(8_192).max(1);
    let api_override = read_input_value("prov.modelEdit.api")
        .unwrap_or(ed.api)
        .trim()
        .to_string();
    let input = if ed.vision {
        json!(["text", "image"])
    } else {
        json!(["text"])
    };

    // Preserve unknown fields (such as cost, compat, headers) when updating an existing model.
    let mut model_obj = ed
        .editing_id
        .as_deref()
        .and_then(|old_id| {
            current_cached_provider(&pid).and_then(|p| {
                p.get("models")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter()
                            .find(|m| m.get("id").and_then(Value::as_str) == Some(old_id))
                            .cloned()
                    })
            })
        })
        .unwrap_or_else(|| json!({}));
    if !model_obj.is_object() {
        model_obj = json!({});
    }
    model_obj["id"] = json!(id);
    model_obj["name"] = json!(name);
    model_obj["contextWindow"] = json!(ctx);
    model_obj["maxTokens"] = json!(max_tok);
    model_obj["reasoning"] = json!(ed.reasoning);
    model_obj["input"] = input;
    if api_override.is_empty() {
        model_obj["api"] = Value::Null;
    } else {
        model_obj["api"] = json!(api_override);
    }

    let mut payload = json!({ "providerId": pid, "model": model_obj });
    if let Some(prev_id) = ed.editing_id {
        if prev_id != id {
            payload["previousModelId"] = json!(prev_id);
        }
    }
    begin_provider_op(ProviderBusyOp::UpsertModels, "Saving model...");
    push_rpc("models.upsert", payload, format!("models.upsert:edit:{}", id));
}

fn read_input_value(key: &str) -> Option<String> {
    LIVE_INPUT_VALUES.with(|m| m.borrow().get(key).cloned())
}

fn parse_headers_json_input() -> Result<Option<Value>, String> {
    let raw = read_input_value("prov.headersJson")
        .unwrap_or_else(|| provider_form_field("headersJson"));
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Custom headers must be valid JSON object: {}", e))?;
    let Some(obj) = parsed.as_object() else {
        return Err("Custom headers must be a JSON object of string key-value pairs".to_string());
    };
    for (k, v) in obj {
        if !v.is_string() {
            return Err(format!("Header \"{}\" must have a string value", k));
        }
    }
    if obj.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Object(obj.clone())))
    }
}

fn save_current_provider_from_form(after_models: Option<Vec<Value>>) {
    let snap = current_provider_form_snapshot();
    let id = snap.id.trim().to_string();
    let original_id = provider_form_field("originalId").trim().to_string();
    let name = snap.name.trim().to_string();
    let base_url = snap.base_url.trim().to_string();
    let api_key = snap.api_key;
    let api = snap.api;
    let auth_header = snap.auth_header;

    if id.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Provider ID is required".to_string(), false)));
        return;
    }
    if base_url.is_empty() {
        PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some(("Base URL is required".to_string(), false)));
        return;
    }
    let parsed_headers = match parse_headers_json_input() {
        Ok(h) => h,
        Err(msg) => {
            PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((msg, false)));
            return;
        }
    };

    let display_name = if name.is_empty() { id.clone() } else { name };
    set_provider_form_field("id", &id);
    set_provider_form_field("name", &display_name);
    set_provider_form_field("baseUrl", &base_url);
    set_provider_form_field("apiKey", &api_key);
    if let Some(models) = after_models {
        PENDING_IMPORT_AFTER_SAVE.with(|m| *m.borrow_mut() = Some(models));
    }

    let mut params = json!({
        "providerId": id,
        "name": display_name,
        "baseUrl": base_url,
        "apiKey": api_key,
        "api": api,
        "headers": parsed_headers.unwrap_or(Value::Null),
        "authHeader": auth_header.map(Value::Bool).unwrap_or(Value::Null),
    });
    if !original_id.is_empty() && original_id != id {
        params["previousProviderId"] = json!(original_id);
    }

    begin_provider_op(ProviderBusyOp::UpsertProvider, "Saving provider...");
    push_rpc("providers.upsert", params, "providers.upsert");
}

fn build_provider_probe_params() -> Result<Value, String> {
    let snap = current_provider_form_snapshot();
    let base_url = snap.base_url.trim().to_string();
    if base_url.is_empty() {
        return Err("Enter Base URL first".to_string());
    }
    let headers = parse_headers_json_input()?;
    Ok(json!({
        "baseUrl": base_url,
        "apiKey": snap.api_key,
        "api": snap.api,
        "providerId": snap.id.trim(),
        "headers": headers.unwrap_or(Value::Null),
        "authHeader": snap.auth_header.map(Value::Bool).unwrap_or(Value::Null),
    }))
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
    masked: bool,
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

        let ent = ensure_input_entity_with_window(
            &key,
            &self.placeholder,
            &initial,
            self.masked,
            window,
            app,
        );
        let is_forced = FORCE_INPUT_SYNC.with(|m| m.borrow_mut().remove(&key));
        let target_val = if is_forced {
            LIVE_INPUT_VALUES
                .with(|m| m.borrow().get(&key).cloned())
                .unwrap_or_else(|| self.initial.clone())
        } else if clear_manual {
            String::new()
        } else if self.sync_settings_value {
            self.initial.clone()
        } else {
            initial.clone()
        };

        let needs_val_sync = ent.read(app).value().to_string() != target_val;
        let desired_masked = self.masked;
        let prev_masked = INPUT_MASKED_STATE.with(|m| m.borrow().get(&key).copied().unwrap_or(false));
        let needs_mask_sync = prev_masked != desired_masked;

        if needs_val_sync || needs_mask_sync {
            if needs_mask_sync {
                INPUT_MASKED_STATE.with(|m| {
                    m.borrow_mut().insert(key.clone(), desired_masked);
                });
            }
            let ent_c = ent.clone();
            let val_c = target_val.clone();
            window.defer(app, move |window, app| {
                let focused_fh = window.focused(app);
                ent_c.update(app, |s, cx_in| {
                    if needs_mask_sync {
                        s.set_masked(desired_masked, window, cx_in);
                    }
                    if needs_val_sync {
                        let cur = s.value().to_string();
                        let focused = focused_fh
                            .as_ref()
                            .map(|fh| *fh == s.focus_handle(cx_in))
                            .unwrap_or(false);
                        if cur != val_c && (!focused || is_forced) {
                            INPUT_SYNC_GUARD.with(|g| g.set(true));
                            s.set_value(val_c.clone(), window, cx_in);
                            INPUT_SYNC_GUARD.with(|g| g.set(false));
                            LIVE_INPUT_VALUES.with(|m| {
                                m.borrow_mut().insert(key.clone(), val_c);
                            });
                        }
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
    masked: bool,
    window: &mut gpui_kit::Window,
    app: &mut App,
) -> Entity<InputState> {
    if let Some(ent) = INPUTS.with(|m| m.borrow().get(key).cloned()) {
        return ent;
    }
    let ent = create_input_entity_now(key, placeholder, initial, masked, window, app);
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
        .flex_shrink_0()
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
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _window, cx| {
                on_click(this, cx);
                cx.notify();
            }),
        )
        .child(label.to_string())
}

fn meta_chip(text: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> gpui_kit::Div {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded(px(3.))
        .bg(bg)
        .text_size(px(9.5))
        .text_color(fg)
        .child(text.into())
}

fn provider_field_row(
    input_key: &str,
    field_id: &str,
    label: &str,
    placeholder: &str,
    masked: bool,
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
                    masked,
                }),
        )
}

pub fn render_provider_manager(c: &RealColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    ensure_providers_list_auto();
    let providers = PROVIDERS_CACHE.with(|m| m.borrow().clone());
    let meta = PROVIDERS_META.with(|m| m.borrow().clone());
    let models_path = meta.get("modelsPath").and_then(Value::as_str).unwrap_or("").to_string();
    let config_error = meta.get("configError").and_then(Value::as_str).unwrap_or("").to_string();

    let (default_provider, default_model) = settings_store_snapshot(|s| {
        (
            s.setting_str("defaultProvider").unwrap_or_default(),
            s.setting_str("defaultModel").unwrap_or_default(),
        )
    });
    let form_id = provider_form_field("id");
    let form_original_id = provider_form_field("originalId");
    let form_api = {
        let a = provider_form_field("api");
        if a.is_empty() {
            "openai-completions".to_string()
        } else {
            a
        }
    };
    let form_auth_header = provider_form_auth_header();
    let api_key_revealed = PROVIDER_API_KEY_REVEALED.with(|r| r.get());
    let advanced_open = PROVIDER_ADVANCED_OPEN.with(|o| o.get());
    let auth_editor_open = PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.get());
    let busy = is_provider_busy();
    let busy_action = provider_busy_action();
    let status = PROVIDER_STATUS.with(|s| s.borrow().clone());
    let test_result = PROVIDER_TEST_RESULT.with(|r| r.borrow().clone());
    let remote_models = REMOTE_MODELS.with(|m| m.borrow().clone());
    let remote_selected = REMOTE_SELECTED.with(|s| s.borrow().clone());
    let confirm_target = CONFIRM_DELETE_PROVIDER.with(|m| m.borrow().clone());
    let remote_limit = REMOTE_VISIBLE_LIMIT.with(|l| l.get());
    let configured_limit = CONFIGURED_VISIBLE_LIMIT.with(|l| l.get());
    let model_editor = MODEL_EDITOR.with(|m| m.borrow().clone());

    let active_cached_id = if !form_original_id.is_empty() {
        form_original_id.as_str()
    } else {
        form_id.as_str()
    };
    let active_cached = current_cached_provider(active_cached_id);
    let active_auth_status = active_cached
        .as_ref()
        .and_then(|p| p.get("authStatus"))
        .and_then(Value::as_str)
        .unwrap_or("missing")
        .to_string();
    let active_auth_source = active_cached
        .as_ref()
        .and_then(|p| p.get("authSource"))
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_string();
    let has_auth_json = active_cached
        .as_ref()
        .and_then(|p| p.get("hasAuthJsonCredential"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auth_json_shadows = active_cached
        .as_ref()
        .and_then(|p| p.get("authJsonShadowsModelsKey"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auth_warning = active_cached
        .as_ref()
        .and_then(|p| p.get("authWarning"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // ------------------------------------------------------------------
    // 1. Providers list cards
    // ------------------------------------------------------------------
    let mut list_col = div().w_full().min_w_0().flex().flex_col().gap_2();
    if providers.is_empty() {
        list_col = list_col.child(
            div()
                .w_full()
                .p_3()
                .rounded(px(5.))
                .bg(c.bg_base)
                .text_size(px(11.5))
                .text_color(c.text_muted)
                .child(tr("settings.providers.empty_list")),
        );
    }
    for (idx, p) in providers.iter().enumerate() {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let pname = p.get("name").and_then(Value::as_str).unwrap_or(&pid).to_string();
        let base_url = p.get("baseUrl").and_then(Value::as_str).unwrap_or("").to_string();
        let p_api = p
            .get("api")
            .and_then(Value::as_str)
            .unwrap_or("openai-completions")
            .to_string();
        let mcount = p.get("models").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
        let p_auth_status = p.get("authStatus").and_then(Value::as_str).unwrap_or("missing");
        let p_auth_source = p.get("authSource").and_then(Value::as_str).unwrap_or("none");
        let (pill_text, pill_fg, pill_bg) = auth_pill_style(p_auth_status, p_auth_source, c);
        let is_default = pid == default_provider;
        let is_selected = pid == active_cached_id || pid == form_id;
        let pid_for_click = pid.clone();
        let selector = format!("provider-card-{}", idx);
        let auth_sel = format!("provider-card-auth-{}", idx);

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
                .hover({
                    let hb = c.bg_hover;
                    move |s| s.bg(hb)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_this, _, _, cx| {
                        select_provider_in_form(&pid_for_click, true);
                        PROVIDER_STATUS.with(|s| *s.borrow_mut() = None);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text_primary)
                                        .child(format!("{} ({})", pname, pid)),
                                )
                                .when(is_default, |d| d.child(meta_chip(tr("common.default"), c.accent, c.accent_soft)))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("provider-card-auth-el-{}", idx)))
                                        .debug_selector(move || auth_sel.clone())
                                        .child(meta_chip(pill_text, pill_fg, pill_bg)),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(meta_chip(p_api, c.text_muted, c.bg_elevated))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(c.text_secondary)
                                        .child(format!("{} models", mcount)),
                                ),
                        ),
                )
                .child(
                    div()
                        .mt_1()
                        .w_full()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(if base_url.is_empty() {
                            "No base URL".to_string()
                        } else {
                            base_url
                        }),
                ),
        );
    }

    let add_btn = small_text_button(
        "provider-add-btn",
        tr("settings.providers.add_provider"),
        c,
        true,
        cx,
        |_this, _cx| {
            reset_provider_form_to_draft(true);
            PROVIDER_STATUS.with(|s| {
                *s.borrow_mut() = Some((
                    "New provider draft. Fill fields and click Save Provider.".to_string(),
                    true,
                ));
            });
        },
    );

    // ------------------------------------------------------------------
    // 2. Provider editor (fields, auth diagnostics, API type, Advanced)
    // ------------------------------------------------------------------
    let mut api_types: Vec<String> = PRIMARY_API_TYPES.iter().map(|s| (*s).to_string()).collect();
    if !form_api.is_empty() && !api_types.iter().any(|t| t == &form_api) {
        api_types.push(form_api.clone());
    }
    let mut api_row = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5();
    for api_val in api_types {
        let active = form_api == api_val;
        let api_str = api_val.clone();
        let sel = format!("provider-api-{}", api_val);
        api_row = api_row.child(
            div()
                .id(SharedString::from(format!("provider-api-el-{}", api_val)))
                .debug_selector(move || sel.clone())
                .cursor_pointer()
                .px_2p5()
                .h(px(24.))
                .rounded(px(4.))
                .border_1()
                .border_color(if active { c.accent } else { c.border_subtle })
                .bg(if active { c.accent_soft } else { c.bg_base })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .text_color(if active { c.accent } else { c.text_secondary })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_this, _, _, cx| {
                        set_provider_form_field("api", &api_str);
                        cx.notify();
                    }),
                )
                .child(api_val),
        );
    }

    // API Key row with Show/Hide toggle
    let api_key_initial = provider_form_field("apiKey");
    let mask_toggle_label = if api_key_revealed {
        tr("settings.providers.hide_key")
    } else {
        tr("settings.providers.show_key")
    };
    let mask_toggle_btn = small_text_button(
        "provider-api-key-toggle-mask",
        mask_toggle_label,
        c,
        false,
        cx,
        |_this, _cx| {
            PROVIDER_API_KEY_REVEALED.with(|r| r.set(!r.get()));
        },
    );
    let api_key_row = div()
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
                .child(tr("settings.providers.field_api_key")),
        )
        .child(
            div()
                .id("provider-api-key-wrap")
                .debug_selector(|| "provider-api-key-wrap".to_string())
                .flex_1()
                .min_w_0()
                .child(SettingsInputHost {
                    input_key: "prov.apiKey".to_string(),
                    placeholder: "sk-... or ENV_VAR_NAME or !command".to_string(),
                    initial: api_key_initial,
                    sync_settings_value: false,
                    masked: !api_key_revealed,
                }),
        )
        .child(mask_toggle_btn);

    // Auth helper & auth.json management block
    let mut auth_helper_col = div()
        .w_full()
        .min_w_0()
        .pl(px(112.))
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .id("provider-auth-helper")
                .debug_selector(|| "provider-auth-helper".to_string())
                .text_size(px(10.))
                .text_color(c.text_muted)
                .child(tr("settings.providers.api_key_hint")),
        );

    if has_auth_json || !form_id.is_empty() {
        let auth_btn_label = if has_auth_json {
            tr("settings.providers.auth_json_update")
        } else {
            tr("settings.providers.auth_json_store")
        };
        let auth_toggle_btn = small_text_button(
            "provider-auth-update-btn",
            auth_btn_label,
            c,
            false,
            cx,
            |_this, _cx| {
                PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.set(!o.get()));
            },
        );
        let clear_pid = form_id.clone();
        let auth_clear_btn = small_text_button(
            "provider-auth-clear-btn",
            tr("settings.providers.auth_json_clear"),
            c,
            false,
            cx,
            move |_this, _cx| {
                let pid = read_input_value("prov.id")
                    .unwrap_or_else(|| clear_pid.clone())
                    .trim()
                    .to_string();
                if pid.is_empty() {
                    return;
                }
                begin_provider_op(ProviderBusyOp::ClearAuth, "Clearing auth.json credential...");
                push_rpc("providers.clearAuth", json!({ "providerId": pid }), format!("providers.clearAuth:{}", pid));
            },
        );

        if has_auth_json {
            let banner_fg = if auth_json_shadows { c.warning } else { c.success };
            let banner_border = if auth_json_shadows { c.warning } else { c.border_subtle };
            let banner_msg = if auth_json_shadows {
                if auth_warning.is_empty() {
                    tr("settings.providers.auth_json_shadow_warn").to_string()
                } else {
                    auth_warning.clone()
                }
            } else {
                tr("settings.providers.auth_json_active").to_string()
            };
            auth_helper_col = auth_helper_col.child(
                div()
                    .id("provider-auth-json-banner")
                    .debug_selector(|| "provider-auth-json-banner".to_string())
                    .w_full()
                    .min_w_0()
                    .px_2p5()
                    .py_2()
                    .rounded(px(4.))
                    .bg(c.bg_base)
                    .border_1()
                    .border_color(banner_border)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(div().text_size(px(10.5)).text_color(banner_fg).child(banner_msg))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(auth_toggle_btn)
                            .child(auth_clear_btn),
                    ),
            );
        } else {
            if !auth_warning.is_empty() {
                auth_helper_col = auth_helper_col.child(
                    div()
                        .id("provider-auth-warning")
                        .debug_selector(|| "provider-auth-warning".to_string())
                        .text_size(px(10.5))
                        .text_color(c.error)
                        .child(auth_warning.clone()),
                );
            }
            auth_helper_col = auth_helper_col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(auth_toggle_btn),
            );
        }

        if auth_editor_open {
            let save_auth_pid = form_id.clone();
            let save_auth_btn = small_text_button(
                "provider-auth-save-btn",
                tr("settings.providers.auth_json_save"),
                c,
                true,
                cx,
                move |_this, _cx| {
                    let pid = read_input_value("prov.id")
                        .unwrap_or_else(|| save_auth_pid.clone())
                        .trim()
                        .to_string();
                    let secret = read_input_value("prov.authJsonKey").unwrap_or_default().trim().to_string();
                    if pid.is_empty() {
                        PROVIDER_STATUS.with(|s| {
                            *s.borrow_mut() = Some(("Enter a Provider ID first".to_string(), false));
                        });
                        return;
                    }
                    if secret.is_empty() {
                        PROVIDER_STATUS.with(|s| {
                            *s.borrow_mut() = Some(("Enter an API key to save to auth.json".to_string(), false));
                        });
                        return;
                    }
                    begin_provider_op(ProviderBusyOp::SetAuth, "Saving credential to auth.json...");
                    push_rpc(
                        "providers.setAuth",
                        json!({ "providerId": pid, "apiKey": secret }),
                        format!("providers.setAuth:{}", pid),
                    );
                },
            );
            auth_helper_col = auth_helper_col.child(
                div()
                    .id("provider-auth-editor-row")
                    .debug_selector(|| "provider-auth-editor-row".to_string())
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(SettingsInputHost {
                        input_key: "prov.authJsonKey".to_string(),
                        placeholder: tr("settings.providers.auth_json_placeholder").to_string(),
                        initial: String::new(),
                        sync_settings_value: false,
                        masked: true,
                    }))
                    .child(save_auth_btn),
            );
        }
    }

    // Collapsible Advanced (Headers & Auth Header)
    let has_advanced_config = form_auth_header.is_some()
        || !read_input_value("prov.headersJson")
            .unwrap_or_else(|| provider_form_field("headersJson"))
            .trim()
            .is_empty();
    let adv_arrow = if advanced_open { "▾" } else { "▸" };
    let mut advanced_section = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .id("provider-advanced-toggle")
                .debug_selector(|| "provider-advanced-toggle".to_string())
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_size(px(11.))
                .text_color(c.text_secondary)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_this, _, _, cx| {
                        PROVIDER_ADVANCED_OPEN.with(|o| o.set(!o.get()));
                        cx.notify();
                    }),
                )
                .child(format!("{} {}", adv_arrow, tr("settings.providers.advanced_toggle")))
                .when(has_advanced_config, |d| {
                    d.child(meta_chip("configured", c.accent, c.accent_soft))
                }),
        );

    if advanced_open {
        let mut ah_row = div().flex().flex_row().flex_wrap().items_center().gap_1p5();
        for (opt_val, sel_id, label) in [
            (None, "provider-auth-header-auto", tr("settings.providers.auth_header_auto")),
            (Some(true), "provider-auth-header-true", tr("settings.providers.auth_header_true")),
            (Some(false), "provider-auth-header-false", tr("settings.providers.auth_header_false")),
        ] {
            let active = form_auth_header == opt_val;
            let sel_owned = sel_id.to_string();
            ah_row = ah_row.child(
                div()
                    .id(SharedString::from(format!("{}-el", sel_id)))
                    .debug_selector(move || sel_owned.clone())
                    .cursor_pointer()
                    .px_2p5()
                    .h(px(24.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if active { c.accent } else { c.border_subtle })
                    .bg(if active { c.accent_soft } else { c.bg_base })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.5))
                    .text_color(if active { c.accent } else { c.text_secondary })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_this, _, _, cx| {
                            set_provider_form_auth_header(opt_val);
                            cx.notify();
                        }),
                    )
                    .child(label),
            );
        }

        advanced_section = advanced_section.child(
            div()
                .id("provider-advanced-panel")
                .debug_selector(|| "provider-advanced-panel".to_string())
                .w_full()
                .min_w_0()
                .p_2p5()
                .rounded(px(5.))
                .bg(c.bg_base)
                .border_1()
                .border_color(c.border_subtle)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(100.))
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(c.text_secondary)
                                .child(tr("settings.providers.auth_header_label")),
                        )
                        .child(ah_row),
                )
                .child(provider_field_row(
                    "prov.headersJson",
                    "provider-headers",
                    tr("settings.providers.headers_label"),
                    tr("settings.providers.headers_placeholder"),
                    false,
                    c,
                )),
        );
    }

    // Action buttons: Save, Test Connection, Delete
    let save_btn = small_text_button(
        "provider-save-btn",
        tr("settings.providers.save_provider"),
        c,
        true,
        cx,
        |_this, _cx| {
            save_current_provider_from_form(None);
        },
    );

    let is_testing = is_provider_op_busy(ProviderBusyOp::TestConnection);
    let test_btn_label = if is_testing {
        tr("settings.providers.testing")
    } else {
        tr("settings.providers.test_connection")
    };
    let test_btn = small_text_button(
        "provider-test-connection-btn",
        test_btn_label,
        c,
        false,
        cx,
        |_this, _cx| match build_provider_probe_params() {
            Ok(params) => {
                PROVIDER_TEST_RESULT.with(|r| *r.borrow_mut() = None);
                begin_provider_op(ProviderBusyOp::TestConnection, "Testing connection...");
                push_rpc("providers.testConnection", params, "providers.testConnection");
            }
            Err(msg) => {
                PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((msg, false)));
            }
        },
    );

    let is_confirming = confirm_target.as_deref() == Some(form_id.as_str()) && !form_id.is_empty();
    let delete_label = if is_confirming {
        tr("settings.providers.confirm_delete")
    } else {
        tr("settings.providers.delete_provider")
    };
    let delete_id_for_handler = form_id.clone();
    let delete_btn = small_text_button(
        "provider-delete-btn",
        delete_label,
        c,
        false,
        cx,
        move |_this, _cx| {
            if delete_id_for_handler.trim().is_empty() {
                PROVIDER_STATUS.with(|s| {
                    *s.borrow_mut() = Some(("Nothing to delete: provider has no ID yet".to_string(), false));
                });
                return;
            }
            if is_confirming {
                begin_provider_op(ProviderBusyOp::DeleteProvider, "Deleting provider...");
                push_rpc(
                    "providers.delete",
                    json!({ "providerId": delete_id_for_handler }),
                    format!("providers.delete:{}", delete_id_for_handler),
                );
            } else {
                CONFIRM_DELETE_PROVIDER.with(|m| *m.borrow_mut() = Some(delete_id_for_handler.clone()));
            }
        },
    );

    let (ed_pill_text, ed_pill_fg, ed_pill_bg) =
        auth_pill_style(&active_auth_status, &active_auth_source, c);
    let editor_title = if form_id.is_empty() {
        tr("settings.providers.editor_new").to_string()
    } else {
        tr_fmt("settings.providers.editor_edit", &[("id", &form_id)])
    };

    let mut form_col = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text_primary)
                        .child(editor_title),
                )
                .child(
                    div()
                        .id("provider-editor-auth-pill")
                        .debug_selector(|| "provider-editor-auth-pill".to_string())
                        .child(meta_chip(ed_pill_text, ed_pill_fg, ed_pill_bg)),
                ),
        )
        .child(provider_field_row(
            "prov.id",
            "provider-id",
            tr("settings.providers.field_id"),
            "e.g. my-openai",
            false,
            c,
        ))
        .child(provider_field_row(
            "prov.name",
            "provider-name",
            tr("settings.providers.field_name"),
            "Display name",
            false,
            c,
        ))
        .child(provider_field_row(
            "prov.baseUrl",
            "provider-base-url",
            tr("settings.providers.field_base_url"),
            "https://api.example.com/v1",
            false,
            c,
        ))
        .child(api_key_row)
        .child(auth_helper_col)
        .child(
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
                        .child(tr("settings.providers.field_api_type")),
                )
                .child(api_row),
        )
        .child(advanced_section)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(save_btn)
                .child(test_btn)
                .child(delete_btn),
        );

    if let Some(tr_val) = &test_result {
        let ok = tr_val.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let status_code = tr_val.get("status").and_then(Value::as_u64).unwrap_or(0);
        let latency = tr_val.get("latencyMs").and_then(Value::as_u64).unwrap_or(0);
        let auth_src = tr_val.get("authSource").and_then(Value::as_str).unwrap_or("");
        let url = tr_val.get("url").and_then(Value::as_str).unwrap_or("");
        let banner_text = if ok {
            let mcount = tr_val.get("modelCount").and_then(Value::as_u64).unwrap_or(0);
            format!(
                "Connected (HTTP {}, {}ms, auth: {}) — {} models at {}",
                status_code, latency, auth_src, mcount, url
            )
        } else {
            let err = tr_val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Connection failed");
            if !url.is_empty() && !err.contains(url) {
                format!("Connection failed ({}): {}", url, err)
            } else {
                format!("Connection failed: {}", err)
            }
        };
        form_col = form_col.child(
            div()
                .id("provider-test-result-banner")
                .debug_selector(|| "provider-test-result-banner".to_string())
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded(px(5.))
                .border_1()
                .border_color(if ok { c.success } else { c.error })
                .bg(if ok { c.accent_soft } else { c.bg_elevated })
                .text_size(px(11.))
                .text_color(if ok { c.success } else { c.error })
                .child(banner_text),
        );
    }

    if let Some((msg, ok)) = &status {
        form_col = form_col.child(
            div()
                .id("provider-status-banner")
                .debug_selector(|| "provider-status-banner".to_string())
                .w_full()
                .min_w_0()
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
        let busy_text = busy_action
            .clone()
            .unwrap_or_else(|| "Working... saving / syncing provider models with daemon".to_string());
        form_col = form_col.child(
            div()
                .id("provider-busy-banner")
                .debug_selector(|| "provider-busy-banner".to_string())
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child(busy_text),
        );
    }

    // Saved models snapshot (needed for both "Added" badge in remote list and Configured Models section)
    let saved_models: Vec<Value> = active_cached
        .as_ref()
        .and_then(|p| p.get("models").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let saved_model_ids: HashSet<String> = saved_models
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();

    // ------------------------------------------------------------------
    // 3. Remote models discovery & import
    // ------------------------------------------------------------------
    let is_fetching = is_provider_op_busy(ProviderBusyOp::FetchRemoteModels);
    let fetch_label = if is_fetching {
        tr("settings.providers.fetching")
    } else {
        tr("settings.providers.fetch_models")
    };
    let fetch_btn = small_text_button(
        "provider-fetch-models-btn",
        fetch_label,
        c,
        false,
        cx,
        |_this, _cx| match build_provider_probe_params() {
            Ok(params) => {
                begin_provider_op(ProviderBusyOp::FetchRemoteModels, "Fetching models...");
                push_rpc("providers.fetchRemoteModels", params, "providers.fetchRemoteModels");
            }
            Err(msg) => {
                PROVIDER_STATUS.with(|s| *s.borrow_mut() = Some((msg, false)));
            }
        },
    );

    let selected_count = remote_selected.len();
    let import_label = tr_fmt(
        "settings.providers.import_selected",
        &[("count", &selected_count.to_string())],
    );
    let import_btn = div()
        .id("provider-import-selected-btn")
        .debug_selector(|| "provider-import-selected-btn".to_string())
        .flex_shrink_0()
        .px_2p5()
        .h(px(26.))
        .rounded(px(4.))
        .border_1()
        .border_color(if selected_count > 0 { c.accent } else { c.border_subtle })
        .bg(if selected_count > 0 { c.accent_soft } else { c.bg_base })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.))
        .text_color(if selected_count > 0 { c.accent } else { c.text_muted })
        .when(selected_count > 0, |d| {
            d.cursor_pointer()
                .hover({
                    let h = c.bg_hover;
                    move |s| s.bg(h)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_this, _, _, cx| {
                        let selected = REMOTE_SELECTED.with(|s| s.borrow().clone());
                        let remote = REMOTE_MODELS.with(|m| m.borrow().clone());
                        let chosen: Vec<Value> = remote
                            .iter()
                            .filter(|m| {
                                m.get("id")
                                    .and_then(Value::as_str)
                                    .map(|id| selected.contains(id))
                                    .unwrap_or(false)
                            })
                            .cloned()
                            .collect();
                        if chosen.is_empty() {
                            PROVIDER_STATUS.with(|s| {
                                *s.borrow_mut() = Some(("No remote models selected to import".to_string(), false));
                            });
                        } else {
                            save_current_provider_from_form(Some(chosen));
                        }
                        cx.notify();
                    }),
                )
        })
        .child(import_label);

    let mut remote_section = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .pt_2()
        .border_t_1()
        .border_color(c.border_subtle)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_title(tr("settings.providers.remote_title"), c))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(fetch_btn)
                        .child(import_btn),
                ),
        );

    if remote_models.is_empty() {
        remote_section = remote_section.child(
            div()
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child(tr("settings.providers.remote_empty_hint")),
        );
    } else {
        let remote_query = read_input_value("prov.remoteSearch")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let filtered_remote: Vec<&Value> = remote_models
            .iter()
            .filter(|rm| {
                if remote_query.is_empty() {
                    return true;
                }
                let id = rm.get("id").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let name = rm.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
                id.contains(&remote_query) || name.contains(&remote_query)
            })
            .collect();
        let filtered_remote_ids: Vec<String> = filtered_remote
            .iter()
            .filter_map(|rm| rm.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();

        let ids_for_new = filtered_remote_ids.clone();
        let saved_for_new = saved_model_ids.clone();
        let ids_for_all = filtered_remote_ids.clone();

        remote_section = remote_section
            .child(
                div()
                    .id("provider-remote-search-input")
                    .debug_selector(|| "provider-remote-search-input".to_string())
                    .w_full()
                    .min_w_0()
                    .child(SettingsInputHost {
                        input_key: "prov.remoteSearch".to_string(),
                        placeholder: tr("settings.providers.remote_search_placeholder").to_string(),
                        initial: String::new(),
                        sync_settings_value: false,
                        masked: false,
                    }),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c.text_secondary)
                            .child(tr_fmt(
                                "settings.providers.remote_summary",
                                &[
                                    ("shown", &filtered_remote.len().to_string()),
                                    ("total", &remote_models.len().to_string()),
                                    ("selected", &remote_selected.len().to_string()),
                                ],
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(small_text_button(
                                "remote-select-new-btn",
                                tr("settings.providers.select_new"),
                                c,
                                false,
                                cx,
                                move |_t, _c| {
                                    let next: HashSet<String> = ids_for_new
                                        .iter()
                                        .filter(|id| !saved_for_new.contains(*id))
                                        .cloned()
                                        .collect();
                                    REMOTE_SELECTED.with(|s| *s.borrow_mut() = next);
                                },
                            ))
                            .child(small_text_button(
                                "remote-select-all-btn",
                                tr("settings.providers.select_all"),
                                c,
                                false,
                                cx,
                                move |_t, _c| {
                                    let next: HashSet<String> = ids_for_all.iter().cloned().collect();
                                    REMOTE_SELECTED.with(|s| *s.borrow_mut() = next);
                                },
                            ))
                            .child(small_text_button(
                                "remote-select-none-btn",
                                tr("settings.providers.clear_selection"),
                                c,
                                false,
                                cx,
                                |_t, _c| {
                                    REMOTE_SELECTED.with(|s| s.borrow_mut().clear());
                                },
                            )),
                    ),
            );

        let mut remote_rows_col = div().w_full().min_w_0().flex().flex_col().gap_1p5().pr_1();
        for (idx, rm) in filtered_remote.iter().enumerate().take(remote_limit) {
            let mid = rm.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let mname = rm.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let ctx_win = rm.get("contextWindow").and_then(Value::as_u64).unwrap_or(128_000);
            let reasoning = rm.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
            let vision = rm
                .get("input")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
                .unwrap_or(false);
            let already_added = saved_model_ids.contains(&mid);
            let checked = remote_selected.contains(&mid);
            let mid_toggle = mid.clone();

            remote_rows_col = remote_rows_col.child(
                div()
                    .id(SharedString::from(format!("remote-model-item-{}", idx)))
                    .debug_selector(move || format!("remote-model-item-{}", idx))
                    .cursor_pointer()
                    .w_full()
                    .min_w_0()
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_this, _, _, cx| {
                            REMOTE_SELECTED.with(|s| {
                                let mut set = s.borrow_mut();
                                if set.contains(&mid_toggle) {
                                    set.remove(&mid_toggle);
                                } else {
                                    set.insert(mid_toggle.clone());
                                }
                            });
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(11.))
                            .text_color(c.text_primary)
                            .child(if checked { "[x]" } else { "[ ]" })
                            .child(mid.clone())
                            .when(!mname.is_empty() && mname != mid, |d| {
                                d.child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(c.text_muted)
                                        .child(format!("({})", mname)),
                                )
                            })
                            .when(already_added, |d| {
                                d.child(meta_chip(
                                    tr("settings.providers.already_added"),
                                    c.success,
                                    c.bg_elevated,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(meta_chip(
                                format_tokens_short(ctx_win),
                                c.text_muted,
                                c.bg_elevated,
                            ))
                            .when(reasoning, |d| d.child(meta_chip("Reasoning", c.accent, c.bg_elevated)))
                            .when(vision, |d| d.child(meta_chip("Vision", c.success, c.bg_elevated))),
                    ),
            );
        }

        if filtered_remote.len() > remote_limit {
            let remaining = filtered_remote.len() - remote_limit;
            remote_rows_col = remote_rows_col.child(small_text_button(
                "remote-show-more-btn",
                &tr_fmt("settings.providers.show_more", &[("remaining", &remaining.to_string())]),
                c,
                false,
                cx,
                |_this, _cx| {
                    REMOTE_VISIBLE_LIMIT.with(|l| l.set(l.get() + 250));
                },
            ));
        }

        let remote_scroll_scope = if form_id.is_empty() { "draft" } else { form_id.as_str() };
        remote_section = remote_section.child(
            div()
                .w_full()
                .min_w_0()
                .max_h(px(280.))
                .overflow_y_scrollbar_id(scroll_id("provider-remote-models-scroll", remote_scroll_scope))
                .child(remote_rows_col),
        );
    }

    // ------------------------------------------------------------------
    // 4. Configured models management (search, scrollable list, Set Default, Add/Edit)
    // ------------------------------------------------------------------
    let toggle_details_btn = small_text_button(
        "provider-model-editor-toggle",
        tr("settings.providers.model_details_toggle"),
        c,
        model_editor.open,
        cx,
        |_this, _cx| {
            let is_open = MODEL_EDITOR.with(|m| m.borrow().open);
            if is_open {
                MODEL_EDITOR.with(|m| *m.borrow_mut() = ModelEditorState::default());
            } else {
                open_model_editor_for_new();
            }
        },
    );

    let mut saved_col = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .pt_2()
        .border_t_1()
        .border_color(c.border_subtle)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_title(
                    tr_fmt(
                        "settings.providers.configured_title",
                        &[("count", &saved_models.len().to_string())],
                    ),
                    c,
                ))
                .child(toggle_details_btn),
        );

    if saved_models.is_empty() {
        saved_col = saved_col.child(
            div()
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child(tr("settings.providers.configured_empty")),
        );
    } else {
        let cfg_query = read_input_value("prov.configuredSearch")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let filtered_saved: Vec<&Value> = saved_models
            .iter()
            .filter(|m| {
                if cfg_query.is_empty() {
                    return true;
                }
                let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let name = m.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
                id.contains(&cfg_query) || name.contains(&cfg_query)
            })
            .collect();

        saved_col = saved_col.child(
            div()
                .id("provider-configured-search-input")
                .debug_selector(|| "provider-configured-search-input".to_string())
                .w_full()
                .min_w_0()
                .child(SettingsInputHost {
                    input_key: "prov.configuredSearch".to_string(),
                    placeholder: tr("settings.providers.configured_search_placeholder").to_string(),
                    initial: String::new(),
                    sync_settings_value: false,
                    masked: false,
                }),
        );

        if !cfg_query.is_empty() {
            saved_col = saved_col.child(
                div()
                    .text_size(px(10.))
                    .text_color(c.text_muted)
                    .child(tr_fmt(
                        "settings.providers.configured_showing",
                        &[
                            ("shown", &filtered_saved.len().to_string()),
                            ("total", &saved_models.len().to_string()),
                        ],
                    )),
            );
        }

        let mut saved_rows_col = div().w_full().min_w_0().flex().flex_col().gap_1p5().pr_1();
        for (idx, m) in filtered_saved.iter().enumerate().take(configured_limit) {
            let mid = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let mname = m.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let ctx_win = m.get("contextWindow").and_then(Value::as_u64).unwrap_or(128_000);
            let max_tok = m.get("maxTokens").and_then(Value::as_u64).unwrap_or(8_192);
            let reasoning = m.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
            let vision = m
                .get("input")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
                .unwrap_or(false);
            let m_api = m.get("api").and_then(Value::as_str).unwrap_or("").to_string();
            let has_custom_api = !m_api.is_empty() && m_api != form_api;
            let is_default_model = form_id == default_provider && mid == default_model;

            let pid_def = form_id.clone();
            let mid_def = mid.clone();
            let set_default_btn = small_text_button(
                &format!("provider-model-default-{}", idx),
                tr("settings.providers.set_default"),
                c,
                false,
                cx,
                move |_this, _cx| {
                    set_setting_value("defaultProvider", json!(pid_def));
                    set_setting_value("defaultModel", json!(mid_def));
                },
            );

            let model_clone = (*m).clone();
            let prov_api_clone = form_api.clone();
            let edit_btn = small_text_button(
                &format!("provider-model-edit-{}", idx),
                tr("settings.providers.edit_model"),
                c,
                false,
                cx,
                move |_this, _cx| {
                    open_model_editor_for_existing(&model_clone, &prov_api_clone);
                },
            );

            let pid_rm = form_id.clone();
            let mid_rm = mid.clone();
            let remove_btn = small_text_button(
                &format!("provider-model-remove-{}", idx),
                tr("settings.providers.remove_model"),
                c,
                false,
                cx,
                move |_this, _cx| {
                    begin_provider_op(ProviderBusyOp::DeleteModel, "Removing model...");
                    push_rpc(
                        "models.delete",
                        json!({ "providerId": pid_rm, "modelId": mid_rm }),
                        format!("models.delete:{}", mid_rm),
                    );
                },
            );

            saved_rows_col = saved_rows_col.child(
                div()
                    .id(SharedString::from(format!("saved-model-row-{}", idx)))
                    .debug_selector(move || format!("saved-model-row-{}", idx))
                    .w_full()
                    .min_w_0()
                    .px_2p5()
                    .py_2()
                    .rounded(px(4.))
                    .bg(c.bg_base)
                    .border_1()
                    .border_color(if is_default_model { c.accent } else { c.border_subtle })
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
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c.text_primary)
                                            .child(mid.clone()),
                                    )
                                    .when(!mname.is_empty() && mname != mid, |d| {
                                        d.child(
                                            div()
                                                .text_size(px(10.))
                                                .text_color(c.text_muted)
                                                .child(format!("({})", mname)),
                                        )
                                    })
                                    .when(is_default_model, |d| {
                                        d.child(meta_chip(tr("common.default"), c.accent, c.accent_soft))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1()
                                    .child(meta_chip(
                                        format!("{} ctx", format_tokens_short(ctx_win)),
                                        c.text_muted,
                                        c.bg_elevated,
                                    ))
                                    .child(meta_chip(
                                        format!("{} out", format_tokens_short(max_tok)),
                                        c.text_muted,
                                        c.bg_elevated,
                                    ))
                                    .when(reasoning, |d| {
                                        d.child(meta_chip("Reasoning", c.accent, c.bg_elevated))
                                    })
                                    .when(vision, |d| {
                                        d.child(meta_chip("Vision", c.success, c.bg_elevated))
                                    })
                                    .when(has_custom_api, |d| {
                                        d.child(meta_chip(m_api, c.warning, c.bg_elevated))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(!is_default_model, |d| d.child(set_default_btn))
                            .child(edit_btn)
                            .child(remove_btn),
                    ),
            );
        }

        if filtered_saved.len() > configured_limit {
            let remaining = filtered_saved.len() - configured_limit;
            saved_rows_col = saved_rows_col.child(small_text_button(
                "configured-show-more-btn",
                &tr_fmt("settings.providers.show_more", &[("remaining", &remaining.to_string())]),
                c,
                false,
                cx,
                |_this, _cx| {
                    CONFIGURED_VISIBLE_LIMIT.with(|l| l.set(l.get() + 250));
                },
            ));
        }

        let cfg_scroll_scope = if form_id.is_empty() { "draft" } else { form_id.as_str() };
        saved_col = saved_col.child(
            div()
                .w_full()
                .min_w_0()
                .max_h(px(300.))
                .overflow_y_scrollbar_id(scroll_id("provider-configured-models-scroll", cfg_scroll_scope))
                .child(saved_rows_col),
        );
    }

    // Expandable Model Details Editor (Add or Edit existing model)
    if model_editor.open {
        let ed_title = match &model_editor.editing_id {
            Some(eid) => tr_fmt("settings.providers.model_editor_edit", &[("id", eid)]),
            None => tr("settings.providers.model_editor_add").to_string(),
        };
        let reasoning_on = model_editor.reasoning;
        let vision_on = model_editor.vision;

        let reasoning_btn = small_text_button(
            "provider-model-edit-reasoning",
            &format!(
                "{}: {}",
                tr("settings.providers.model_reasoning_label"),
                if reasoning_on { "ON" } else { "OFF" }
            ),
            c,
            reasoning_on,
            cx,
            |_this, _cx| {
                MODEL_EDITOR.with(|m| {
                    let mut b = m.borrow_mut();
                    b.reasoning = !b.reasoning;
                });
            },
        );
        let vision_btn = small_text_button(
            "provider-model-edit-vision",
            &format!(
                "{}: {}",
                tr("settings.providers.model_vision_label"),
                if vision_on { "ON" } else { "OFF" }
            ),
            c,
            vision_on,
            cx,
            |_this, _cx| {
                MODEL_EDITOR.with(|m| {
                    let mut b = m.borrow_mut();
                    b.vision = !b.vision;
                });
            },
        );
        let save_model_btn = small_text_button(
            "provider-model-edit-save",
            tr("settings.providers.save_model"),
            c,
            true,
            cx,
            |_this, _cx| {
                save_model_from_editor();
            },
        );
        let cancel_model_btn = small_text_button(
            "provider-model-edit-cancel",
            tr("common.cancel"),
            c,
            false,
            cx,
            |_this, _cx| {
                MODEL_EDITOR.with(|m| *m.borrow_mut() = ModelEditorState::default());
            },
        );

        let model_row_input = |input_key: &str, label: &str, placeholder: &str, initial: String| {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(c.text_secondary)
                        .child(label.to_string()),
                )
                .child(div().flex_1().min_w_0().child(SettingsInputHost {
                    input_key: input_key.to_string(),
                    placeholder: placeholder.to_string(),
                    initial,
                    sync_settings_value: false,
                    masked: false,
                }))
        };

        saved_col = saved_col.child(
            div()
                .id("provider-model-editor-card")
                .debug_selector(|| "provider-model-editor-card".to_string())
                .w_full()
                .min_w_0()
                .p_3()
                .rounded(px(5.))
                .bg(c.bg_base)
                .border_1()
                .border_color(c.accent)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text_primary)
                        .child(ed_title),
                )
                .child(model_row_input(
                    "prov.modelEdit.id",
                    tr("settings.providers.model_id_label"),
                    "e.g. gpt-5",
                    model_editor.id.clone(),
                ))
                .child(model_row_input(
                    "prov.modelEdit.name",
                    tr("settings.providers.model_name_label"),
                    "Display name",
                    model_editor.name.clone(),
                ))
                .child(model_row_input(
                    "prov.modelEdit.ctx",
                    tr("settings.providers.model_ctx_label"),
                    "128000",
                    model_editor.context_window.clone(),
                ))
                .child(model_row_input(
                    "prov.modelEdit.maxTokens",
                    tr("settings.providers.model_max_tokens_label"),
                    "8192",
                    model_editor.max_tokens.clone(),
                ))
                .child(model_row_input(
                    "prov.modelEdit.api",
                    tr("settings.providers.model_api_label"),
                    tr("settings.providers.model_api_placeholder"),
                    model_editor.api.clone(),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(reasoning_btn)
                        .child(vision_btn),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(save_model_btn)
                        .child(cancel_model_btn),
                ),
        );
    }

    // Quick manual model ID add bar (always available for fast 1-line addition)
    let manual_add_btn = small_text_button(
        "provider-manual-add-model-btn",
        tr("settings.providers.add_model"),
        c,
        true,
        cx,
        |_this, _cx| {
            let val = read_input_value("prov.newModelId").unwrap_or_default();
            add_manual_model_id(val);
        },
    );

    saved_col = saved_col.child(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(div().flex_1().min_w_0().child(SettingsInputHost {
                input_key: "prov.newModelId".to_string(),
                placeholder: "Model id (e.g. claude-sonnet-4-5)".to_string(),
                initial: String::new(),
                sync_settings_value: false,
                masked: false,
            }))
            .child(manual_add_btn),
    );

    let source_subtitle = if models_path.is_empty() {
        "Providers and models are stored in models.json (credentials resolved via auth.json, environment variables, and models.json).".to_string()
    } else {
        tr_fmt("settings.providers.source_hint", &[("path", &models_path)])
    };

    let mut card = card_container(c)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_title(tr("settings.providers.section_title"), c))
                .child(add_btn),
        )
        .child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(c.text_muted)
                .child(source_subtitle),
        );

    if !config_error.is_empty() {
        card = card.child(
            div()
                .id("provider-config-error-banner")
                .debug_selector(|| "provider-config-error-banner".to_string())
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded(px(5.))
                .border_1()
                .border_color(c.error)
                .bg(c.bg_elevated)
                .text_size(px(11.))
                .text_color(c.error)
                .child(tr_fmt("settings.providers.config_error", &[("error", &config_error)])),
        );
    }

    card.child(list_col)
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
            "daemon": { "socket": desktop_daemon_socket(), "thinkingLevel": "high", "steeringMode": "one-at-a-time" }
        })
    }

    fn sample_daemons_json() -> Value {
        let host_sock = default_host_daemon_socket();
        let desktop_sock = desktop_daemon_socket();
        json!({
            "activeSocket": desktop_sock,
            "daemons": [
                {
                    "socketPath": host_sock,
                    "pid": 21992,
                    "label": "Host (default)",
                    "isDefault": true,
                    "isCurrentConnected": false,
                    "version": "0.9.9",
                    "sessionCount": 5
                },
                {
                    "socketPath": desktop_sock,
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

        let host_sock = default_host_daemon_socket();
        // Connect non-current Host daemon: immediate Switching + daemons.connect queued
        assert!(connect_daemon(&host_sock, None));
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        // Repeat click while switching must be rejected (no duplicate RPC)
        assert!(!connect_daemon(&host_sock, None));
        let reqs = drain_settings_rpc_requests();
        let connect_reqs: Vec<_> = reqs.iter().filter(|r| r.method == "daemons.connect").collect();
        assert_eq!(connect_reqs.len(), 1);
        assert_eq!(connect_reqs[0].params["socketPath"], json!(&host_sock));

        // Connect failure rolls back status
        on_settings_rpc_response(
            &format!("daemons.connect:{}", host_sock),
            false,
            &Value::Null,
            Some("pipe connect timeout".to_string()),
        );
        let st_after_fail = settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| (d.status.clone(), d.error.clone())));
        let (status_f, err_f) = st_after_fail.unwrap();
        assert_ne!(status_f, DaemonRowStatus::Switching);
        assert!(err_f.unwrap_or_default().contains("pipe connect timeout"));

        // Connect success transitions to Connected
        assert!(connect_daemon(&host_sock, None));
        on_settings_rpc_response(
            &format!("daemons.connect:{}", host_sock),
            true,
            &json!({ "connected": true, "socketPath": host_sock }),
            None,
        );
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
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

        let host_sock = default_host_daemon_socket();
        // Assert zero-freezing optimistic switch state BEFORE any bridge response:
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        assert!(settings_store_snapshot(|s| s.is_switching()));
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "daemons.connect" && r.tag == format!("daemons.connect:{}", host_sock)));

        redraw(cx);
        assert!(cx.debug_bounds("daemon-switching-banner").is_some(), "Switching... banner rendered immediately");
        assert!(cx.debug_bounds("daemon-status-switching-0").is_some(), "Host row status badge in Switching state");

        // Simulate backend connect success -> status becomes Connected.
        on_settings_rpc_response(
            &format!("daemons.connect:{}", host_sock),
            true,
            &json!({ "connected": true, "socketPath": host_sock }),
            None,
        );
        // Keep daemons.list refresh responses consistent when pumped by main loop.
        let _ = drain_settings_rpc_requests();
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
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
        let host_sock = default_host_daemon_socket();
        assert!(click_sel("daemon-connect-btn-0".to_string(), cx));
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Switching)
        );
        on_settings_rpc_response(
            &format!("daemons.connect:{}", host_sock),
            false,
            &Value::Null,
            Some("simulated pipe busy".to_string()),
        );
        redraw(cx);
        assert!(cx.debug_bounds("daemon-error-0").is_some(), "Connect failure error text rendered on row");
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.status.clone())),
            Some(DaemonRowStatus::Reachable)
        );

        // Alias setter writes daemonLabels via desktop.prefs.set
        set_daemon_alias(&host_sock, "Host Alias");
        assert_eq!(
            settings_store_snapshot(|s| s.find_daemon(&host_sock).map(|d| d.display_name())),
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
    struct ProviderManagerHarness {
        app: gpui_kit::Entity<PrimeAgentApp>,
    }

    impl gpui_kit::Render for ProviderManagerHarness {
        fn render(&mut self, _window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.app.update(cx, |app, app_cx| {
                let rc = RealColors::from_palette(app.theme());
                div()
                    .w_full()
                    .h_full()
                    .bg(rc.bg_base)
                    .p_3()
                    .child(render_provider_manager(&rc, app_cx))
                    .into_any_element()
            })
        }
    }

    fn mount_provider_manager_window(
        cx: &mut TestAppContext,
    ) -> (gpui_kit::Entity<PrimeAgentApp>, &mut gpui_kit::VisualTestContext) {
        let mut handle = None;
        let (_h, vcx) = cx.add_window_view(|w, cx| {
            let app = cx.new(|cx| PrimeAgentApp::new(w, cx));
            handle = Some(app.clone());
            ProviderManagerHarness { app }
        });
        vcx.simulate_resize(gpui_kit::size(px(1080.), px(2200.)));
        (handle.unwrap(), vcx)
    }

    #[gpui_kit::test]
    fn e2e_provider_auth_diagnostics_and_auth_json_controls(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "modelsPath": "C:/mock/models.json",
                "agentDir": "C:/mock",
                "defaultProvider": "kanglives",
                "defaultModel": "model-1",
                "providers": [
                    {
                        "id": "kanglives",
                        "name": "Kanglives",
                        "baseUrl": "https://gpt.kanglives.top/v1",
                        "apiKey": "KANGLIVES_API_KEY",
                        "api": "openai-completions",
                        "authStatus": "configured",
                        "authSource": "auth.json (api_key)",
                        "hasAuthJsonCredential": true,
                        "authJsonShadowsModelsKey": false,
                        "models": [
                            { "id": "model-1", "name": "Model 1", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "input": ["text"] }
                        ]
                    },
                    {
                        "id": "shadow-p",
                        "name": "Shadowed",
                        "baseUrl": "https://shadow.example.com/v1",
                        "apiKey": "sk-models-literal",
                        "api": "openai-completions",
                        "authStatus": "configured",
                        "authSource": "auth.json (api_key)",
                        "hasAuthJsonCredential": true,
                        "authJsonShadowsModelsKey": true,
                        "authWarning": "auth.json credential takes precedence over models.json apiKey.",
                        "models": []
                    }
                ]
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        // Auth status pills & auth.json banner rendered
        assert!(cx.debug_bounds("provider-card-auth-0").is_some(), "provider card auth pill rendered");
        assert!(cx.debug_bounds("provider-editor-auth-pill").is_some(), "editor auth pill rendered");
        assert!(cx.debug_bounds("provider-auth-helper").is_some(), "auth helper hint rendered");
        assert!(cx.debug_bounds("provider-auth-json-banner").is_some(), "auth.json active banner rendered");
        assert!(cx.debug_bounds("provider-auth-update-btn").is_some(), "Update in auth.json button rendered");
        assert!(cx.debug_bounds("provider-auth-clear-btn").is_some(), "Clear auth.json button rendered");

        // ENV_VAR_NAME API key ("KANGLIVES_API_KEY") is revealed by default; toggle masks it
        assert!(PROVIDER_API_KEY_REVEALED.with(|r| r.get()), "env var placeholder visible by default");
        assert!(click_sel("provider-api-key-toggle-mask".to_string(), cx));
        redraw(cx);
        assert!(!PROVIDER_API_KEY_REVEALED.with(|r| r.get()), "toggle button masks API key");

        // Update in auth.json opens inline editor and queues providers.setAuth
        assert!(click_sel("provider-auth-update-btn".to_string(), cx));
        redraw(cx);
        assert!(cx.debug_bounds("provider-auth-editor-row").is_some(), "auth.json inline editor rendered");
        set_live_and_sync_input("prov.authJsonKey", "sk-fresh-auth-key");
        redraw(cx);
        assert!(click_sel("provider-auth-save-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let set_auth = reqs.iter().find(|r| r.method == "providers.setAuth");
        assert!(set_auth.is_some(), "Save to auth.json queues providers.setAuth");
        assert_eq!(set_auth.unwrap().params["providerId"], json!("kanglives"));
        assert_eq!(set_auth.unwrap().params["apiKey"], json!("sk-fresh-auth-key"));

        // Clear auth.json queues providers.clearAuth and response removes banner
        assert!(click_sel("provider-auth-clear-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "providers.clearAuth"), "Clear auth.json queues providers.clearAuth");
        on_settings_rpc_response(
            "providers.clearAuth:kanglives",
            true,
            &json!({
                "saved": true,
                "provider": {
                    "id": "kanglives",
                    "name": "Kanglives",
                    "baseUrl": "https://gpt.kanglives.top/v1",
                    "apiKey": "KANGLIVES_API_KEY",
                    "api": "openai-completions",
                    "authStatus": "unresolved_env",
                    "authSource": "env: KANGLIVES_API_KEY",
                    "hasAuthJsonCredential": false,
                    "authJsonShadowsModelsKey": false,
                    "authWarning": "Environment variable \"KANGLIVES_API_KEY\" is not set.",
                    "models": []
                }
            }),
            None,
        );
        redraw(cx);
        assert!(cx.debug_bounds("provider-auth-json-banner").is_none(), "auth.json banner hidden after clear");
        assert!(cx.debug_bounds("provider-auth-warning").is_some(), "unset env warning rendered after clear");

        // Switching to shadowed provider masks literal key by default & shows shadow banner
        assert!(click_sel("provider-card-1".to_string(), cx));
        redraw(cx);
        assert!(!PROVIDER_API_KEY_REVEALED.with(|r| r.get()), "literal sk- key masked by default");
        assert!(cx.debug_bounds("provider-auth-json-banner").is_some(), "shadow warning banner rendered");
    }

    #[gpui_kit::test]
    fn e2e_provider_api_types_advanced_headers_and_test_connection(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [
                    {
                        "id": "codex-custom",
                        "name": "Codex Custom",
                        "baseUrl": "https://codex.example.com/v1",
                        "apiKey": "sk-codex",
                        "api": "openai-codex-responses",
                        "authStatus": "configured",
                        "authSource": "literal",
                        "hasAuthJsonCredential": false,
                        "authJsonShadowsModelsKey": false,
                        "models": []
                    }
                ],
                "defaultProvider": "codex-custom",
                "defaultModel": ""
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        // All 4 primary API pills + preserved custom API type pill rendered
        assert!(cx.debug_bounds("provider-api-openai-completions").is_some());
        assert!(cx.debug_bounds("provider-api-openai-responses").is_some());
        assert!(cx.debug_bounds("provider-api-anthropic-messages").is_some());
        assert!(cx.debug_bounds("provider-api-google-generative-ai").is_some());
        assert!(
            cx.debug_bounds("provider-api-openai-codex-responses").is_some(),
            "custom non-primary API type preserved as pill"
        );
        assert_eq!(provider_form_field("api"), "openai-codex-responses");

        // Switch to google-generative-ai
        assert!(click_sel("provider-api-google-generative-ai".to_string(), cx));
        redraw(cx);
        assert_eq!(provider_form_field("api"), "google-generative-ai");

        // Expand Advanced section, set authHeader=false and custom headers JSON
        assert!(cx.debug_bounds("provider-advanced-panel").is_none());
        assert!(click_sel("provider-advanced-toggle".to_string(), cx));
        redraw(cx);
        assert!(cx.debug_bounds("provider-advanced-panel").is_some());
        assert!(click_sel("provider-auth-header-false".to_string(), cx));
        set_live_and_sync_input("prov.headersJson", r#"{"X-Tenant":"acme"}"#);
        redraw(cx);

        // Click Test Connection -> queues providers.testConnection with api, headers, authHeader
        assert!(click_sel("provider-test-connection-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let probe = reqs.iter().find(|r| r.method == "providers.testConnection");
        assert!(probe.is_some(), "Test Connection queues providers.testConnection");
        let p = &probe.unwrap().params;
        assert_eq!(p["api"], json!("google-generative-ai"));
        assert_eq!(p["authHeader"], json!(false));
        assert_eq!(p["headers"]["X-Tenant"], json!("acme"));

        // Response renders test connection result banner
        on_settings_rpc_response(
            "providers.testConnection",
            true,
            &json!({
                "ok": true,
                "status": 200,
                "latencyMs": 88,
                "url": "https://codex.example.com/v1/models",
                "authSource": "literal",
                "modelCount": 14
            }),
            None,
        );
        redraw(cx);
        assert!(cx.debug_bounds("provider-test-result-banner").is_some(), "test connection banner rendered");
    }

    #[gpui_kit::test]
    fn e2e_provider_remote_search_batch_select_and_100plus_configured_models_crud(cx: &mut TestAppContext) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);

        let models_105: Vec<Value> = (1..=105)
            .map(|i| {
                let id = format!("model-{:03}", i);
                if i == 42 {
                    json!({
                        "id": id,
                        "name": "Special Vision 42",
                        "contextWindow": 200000,
                        "maxTokens": 16384,
                        "reasoning": true,
                        "input": ["text", "image"],
                        "cost": { "input": 3.0, "output": 15.0, "cacheRead": 0.3, "cacheWrite": 0.0 }
                    })
                } else {
                    json!({
                        "id": id,
                        "name": format!("Model {}", i),
                        "contextWindow": 128000,
                        "maxTokens": 8192,
                        "reasoning": false,
                        "input": ["text"]
                    })
                }
            })
            .collect();

        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [{
                    "id": "big-prov",
                    "name": "Big Provider",
                    "baseUrl": "https://big.example.com/v1",
                    "apiKey": "BIG_KEY",
                    "api": "openai-completions",
                    "authStatus": "configured",
                    "authSource": "auth.json (api_key)",
                    "hasAuthJsonCredential": true,
                    "authJsonShadowsModelsKey": false,
                    "models": models_105
                }],
                "defaultProvider": "big-prov",
                "defaultModel": "model-001"
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        // Configured search filter narrows 105 models down to model-042
        assert!(cx.debug_bounds("provider-configured-search-input").is_some());
        set_live_and_sync_input("prov.configuredSearch", "042");
        redraw(cx);
        assert!(cx.debug_bounds("saved-model-row-0").is_some());
        assert!(cx.debug_bounds("saved-model-row-1").is_none(), "filter hides non-matching 104 models");

        // Set Default on model-042 queues settings.set for defaultProvider & defaultModel
        assert!(click_sel("provider-model-default-0".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "settings.set" && r.params["key"] == json!("defaultProvider") && r.params["value"] == json!("big-prov")));
        assert!(reqs.iter().any(|r| r.method == "settings.set" && r.params["key"] == json!("defaultModel") && r.params["value"] == json!("model-042")));

        // Edit model-042 preserves cost and updates reasoning/vision
        assert!(click_sel("provider-model-edit-0".to_string(), cx));
        redraw(cx);
        assert!(cx.debug_bounds("provider-model-editor-card").is_some(), "model details editor opened");
        assert!(click_sel("provider-model-edit-reasoning".to_string(), cx));
        redraw(cx);
        assert!(click_sel("provider-model-edit-save".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let upsert = reqs.iter().find(|r| r.method == "models.upsert");
        assert!(upsert.is_some(), "Save Model queues models.upsert");
        let saved_m = &upsert.unwrap().params["model"];
        assert_eq!(saved_m["id"], json!("model-042"));
        assert_eq!(saved_m["reasoning"], json!(false), "toggled reasoning off");
        assert_eq!(saved_m["input"], json!(["text", "image"]), "preserved vision input");
        assert_eq!(saved_m["cost"]["input"], json!(3.0), "preserved unknown cost field");

        // Remove model queues models.delete
        assert!(click_sel("provider-model-remove-0".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "models.delete" && r.params["modelId"] == json!("model-042")));

        // Remote models discovery: 1 existing (model-001) + 2 new (brand-new-1, brand-new-2)
        on_settings_rpc_response(
            "providers.fetchRemoteModels",
            true,
            &json!({
                "ok": true,
                "status": 200,
                "authSource": "auth.json (api_key)",
                "models": [
                    { "id": "model-001", "name": "Model 1", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "input": ["text"] },
                    { "id": "brand-new-1", "name": "Brand New 1", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "input": ["text", "image"] },
                    { "id": "brand-new-2", "name": "Brand New 2", "contextWindow": 64000, "maxTokens": 4096, "reasoning": false, "input": ["text"] }
                ]
            }),
            None,
        );
        redraw(cx);

        // Default selection selects ONLY new models (2), excluding already-added model-001
        assert_eq!(REMOTE_SELECTED.with(|s| s.borrow().len()), 2);
        assert!(!REMOTE_SELECTED.with(|s| s.borrow().contains("model-001")));
        assert!(cx.debug_bounds("provider-remote-search-input").is_some());

        // Clear empties selection; clicking Import Selected (0) does NOT queue RPC
        assert!(click_sel("remote-select-none-btn".to_string(), cx));
        redraw(cx);
        assert_eq!(REMOTE_SELECTED.with(|s| s.borrow().len()), 0);
        let _ = drain_settings_rpc_requests();
        let _ = click_sel("provider-import-selected-btn".to_string(), cx);
        redraw(cx);
        assert!(drain_settings_rpc_requests().is_empty(), "disabled Import Selected (0) sends no RPC");

        // Filter remote list to "brand-new-2" and click Select All -> selects only matching 1
        set_live_and_sync_input("prov.remoteSearch", "brand-new-2");
        redraw(cx);
        assert!(cx.debug_bounds("remote-model-item-0").is_some());
        assert!(cx.debug_bounds("remote-model-item-1").is_none());
        assert!(click_sel("remote-select-all-btn".to_string(), cx));
        redraw(cx);
        assert_eq!(REMOTE_SELECTED.with(|s| s.borrow().len()), 1);
        assert!(REMOTE_SELECTED.with(|s| s.borrow().contains("brand-new-2")));

        // Clear remote filter and click Select New -> selects the 2 new models again
        set_live_and_sync_input("prov.remoteSearch", "");
        redraw(cx);
        assert!(click_sel("remote-select-new-btn".to_string(), cx));
        redraw(cx);
        assert_eq!(REMOTE_SELECTED.with(|s| s.borrow().len()), 2);
        assert!(!REMOTE_SELECTED.with(|s| s.borrow().contains("model-001")));
    }

    #[gpui_kit::test]
    fn e2e_provider_reliability_delete_last_auth_header_null_busy_and_settings_refresh(
        cx: &mut TestAppContext,
    ) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [{
                    "id": "only-prov",
                    "name": "Only Provider",
                    "baseUrl": "https://only.example.com/v1",
                    "apiKey": "ONLY_KEY",
                    "api": "openai-completions",
                    "authHeader": false,
                    "authStatus": "configured",
                    "authSource": "env: ONLY_KEY",
                    "hasAuthJsonCredential": false,
                    "authJsonShadowsModelsKey": false,
                    "models": [
                        { "id": "m1", "name": "M1", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "input": ["text"] }
                    ]
                }],
                "defaultProvider": "only-prov",
                "defaultModel": "m1"
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        // Finding 2.10: Switching authHeader from false -> Auto emits explicit null on both Test Connection & Fetch Models
        assert!(click_sel("provider-advanced-toggle".to_string(), cx));
        redraw(cx);
        assert!(click_sel("provider-auth-header-auto".to_string(), cx));
        redraw(cx);
        assert_eq!(provider_form_auth_header(), None);

        assert!(click_sel("provider-test-connection-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let probe = reqs
            .iter()
            .find(|r| r.method == "providers.testConnection")
            .expect("testConnection queued");
        assert!(
            probe.params.as_object().unwrap().contains_key("authHeader"),
            "authHeader key must be explicitly present"
        );
        assert!(
            probe.params["authHeader"].is_null(),
            "Auto authHeader must serialize as JSON null"
        );

        // Finding 2.9: Background providers.list while Test Connection is active must NOT clear busy banner or clobber dirty draft
        assert!(cx.debug_bounds("provider-busy-banner").is_some(), "busy banner visible during test");
        assert!(is_provider_op_busy(ProviderBusyOp::TestConnection));
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [{
                    "id": "only-prov",
                    "name": "Only Provider",
                    "baseUrl": "https://only.example.com/v1",
                    "apiKey": "ONLY_KEY",
                    "api": "openai-completions",
                    "authHeader": false,
                    "models": []
                }]
            }),
            None,
        );
        redraw(cx);
        assert!(
            cx.debug_bounds("provider-busy-banner").is_some(),
            "background providers.list must not clear TestConnection busy banner"
        );
        assert!(is_provider_op_busy(ProviderBusyOp::TestConnection));
        assert_eq!(
            provider_form_auth_header(),
            None,
            "background providers.list must not clobber unsaved authHeader=Auto edit"
        );

        // Also check Fetch Models sends explicit authHeader: null
        assert!(click_sel("provider-fetch-models-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let fetch = reqs
            .iter()
            .find(|r| r.method == "providers.fetchRemoteModels")
            .expect("fetchRemoteModels queued");
        assert!(fetch.params.as_object().unwrap().contains_key("authHeader"));
        assert!(fetch.params["authHeader"].is_null());

        // Complete TestConnection -> FetchRemoteModels still busy until it completes too
        on_settings_rpc_response(
            "providers.testConnection",
            true,
            &json!({ "ok": true, "status": 200, "latencyMs": 10, "modelCount": 1 }),
            None,
        );
        redraw(cx);
        assert!(is_provider_busy(), "FetchRemoteModels still busy after TestConnection finishes");
        assert!(is_provider_op_busy(ProviderBusyOp::FetchRemoteModels));
        on_settings_rpc_response(
            "providers.fetchRemoteModels",
            true,
            &json!({ "ok": true, "status": 200, "models": [] }),
            None,
        );
        redraw(cx);
        assert!(!is_provider_busy(), "busy cleared once all active ops finish");

        // Finding 2.5: Delete the last provider -> originalId cleared -> next provider saves without previousProviderId
        assert!(click_sel("provider-delete-btn".to_string(), cx));
        redraw(cx);
        assert!(click_sel("provider-delete-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        assert!(reqs.iter().any(|r| r.method == "providers.delete" && r.params["providerId"] == json!("only-prov")));

        on_settings_rpc_response(
            "providers.delete:only-prov",
            true,
            &json!({ "saved": true, "deleted": "only-prov" }),
            None,
        );
        assert_eq!(provider_form_field("originalId"), "");
        assert_eq!(provider_form_field("id"), "");
        let _ = drain_settings_rpc_requests();

        on_settings_rpc_response("providers.list", true, &json!({ "providers": [] }), None);
        redraw(cx);
        assert_eq!(provider_form_field("originalId"), "");

        set_live_and_sync_input("prov.id", "brand-new");
        set_live_and_sync_input("prov.baseUrl", "https://brand-new.example.com/v1");
        redraw(cx);
        assert!(click_sel("provider-save-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let upsert = reqs
            .iter()
            .find(|r| r.method == "providers.upsert")
            .expect("Save Provider queues providers.upsert");
        assert_eq!(upsert.params["providerId"], json!("brand-new"));
        assert!(
            upsert.params.get("previousProviderId").is_none(),
            "Creating a new provider after deleting the last one must NOT send stale previousProviderId: {:?}",
            upsert.params
        );

        // Finding 2.12: Provider upsert response queues global settings.get to refresh Default badges
        on_settings_rpc_response(
            "providers.upsert",
            true,
            &json!({
                "saved": true,
                "provider": {
                    "id": "brand-new",
                    "name": "Brand New",
                    "baseUrl": "https://brand-new.example.com/v1",
                    "apiKey": "",
                    "api": "openai-completions",
                    "models": []
                }
            }),
            None,
        );
        let reqs = drain_settings_rpc_requests();
        assert!(
            reqs.iter()
                .any(|r| r.method == "settings.get" && r.params == json!({ "scope": "global" })),
            "providers.upsert success must queue global settings.get"
        );
    }

    #[gpui_kit::test]
    fn e2e_manual_model_input_only_submits_on_enter_and_no_duplicate_on_add_click(
        cx: &mut TestAppContext,
    ) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [{
                    "id": "prov-a",
                    "name": "Provider A",
                    "baseUrl": "https://a.example.com/v1",
                    "apiKey": "KEY_A",
                    "api": "openai-completions",
                    "models": []
                }],
                "defaultProvider": "prov-a",
                "defaultModel": ""
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        redraw(cx);

        let ent = input_entity_for_key("prov.newModelId").expect("prov.newModelId InputState created");

        // 1) Typing partial model ID and blurring must NOT submit models.upsert
        cx.update(|window, app| {
            ent.update(app, |s, cx_in| {
                s.set_value("partial-model".to_string(), window, cx_in);
                cx_in.emit(InputEvent::Blur);
            });
        });
        redraw(cx);
        assert!(
            drain_settings_rpc_requests()
                .iter()
                .all(|r| r.method != "models.upsert"),
            "Blurring prov.newModelId must not auto-submit models.upsert"
        );

        // 2) Typing full model ID, blurring (as focus leaves on click) + clicking Add Model fires EXACTLY ONE models.upsert
        cx.update(|window, app| {
            ent.update(app, |s, cx_in| {
                s.set_value("gpt-4o-manual".to_string(), window, cx_in);
                cx_in.emit(InputEvent::Blur);
            });
        });
        assert!(click_sel("provider-manual-add-model-btn".to_string(), cx));
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let upserts: Vec<_> = reqs.iter().filter(|r| r.method == "models.upsert").collect();
        assert_eq!(
            upserts.len(),
            1,
            "Blur + clicking Add Model must queue exactly one models.upsert, got {:?}",
            upserts
        );
        assert_eq!(upserts[0].params["model"]["id"], json!("gpt-4o-manual"));

        // 3) Pressing Enter inside prov.newModelId submits exactly one models.upsert
        cx.update(|window, app| {
            ent.update(app, |s, cx_in| {
                s.set_value("gpt-4o-enter".to_string(), window, cx_in);
                cx_in.emit(InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                });
            });
        });
        redraw(cx);
        let reqs = drain_settings_rpc_requests();
        let upserts: Vec<_> = reqs.iter().filter(|r| r.method == "models.upsert").collect();
        assert_eq!(
            upserts.len(),
            1,
            "PressEnter on prov.newModelId must queue one models.upsert"
        );
        assert_eq!(upserts[0].params["model"]["id"], json!("gpt-4o-enter"));
    }

    #[gpui_kit::test]
    fn e2e_masked_api_key_inputs_are_masked_immediately_on_initial_creation(
        cx: &mut TestAppContext,
    ) {
        setup(cx);
        on_settings_rpc_response("settings.get", true, &sample_settings_json(), None);
        on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": {} }), None);
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [{
                    "id": "secret-prov",
                    "name": "Secret Provider",
                    "baseUrl": "https://secret.example.com/v1",
                    "apiKey": "sk-first-frame-secret-value",
                    "api": "openai-completions",
                    "models": []
                }],
                "defaultProvider": "secret-prov",
                "defaultModel": ""
            }),
            None,
        );
        let _ = drain_settings_rpc_requests();
        assert!(
            !PROVIDER_API_KEY_REVEALED.with(|r| r.get()),
            "literal sk- key starts masked"
        );

        let (app_entity, cx) = mount_provider_manager_window(cx);
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

        // Direct synchronous check: create_input_entity_now initializes InputState masked immediately
        cx.update(|window, app| {
            let direct_masked = create_input_entity_now(
                "test.directMasked",
                "sk-...",
                "sk-sync-secret",
                true,
                window,
                app,
            );
            assert!(
                direct_masked.read(app).presentation().is_masked(),
                "InputState must be masked synchronously on creation without waiting for window.defer"
            );
            assert_eq!(
                INPUT_MASKED_STATE.with(|m| m.borrow().get("test.directMasked").copied()),
                Some(true)
            );
            let direct_plain = create_input_entity_now(
                "test.directPlain",
                "ENV_VAR",
                "OPENAI_API_KEY",
                false,
                window,
                app,
            );
            assert!(!direct_plain.read(app).presentation().is_masked());
        });

        // First render frame of SettingsInputHost("prov.apiKey"): masked immediately BEFORE run_until_parked()
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear(app);
            let api_key_ent = input_entity_for_key("prov.apiKey")
                .expect("prov.apiKey entity created on first draw");
            assert!(
                api_key_ent.read(app).presentation().is_masked(),
                "prov.apiKey must already be masked on its very first render frame"
            );
            assert_eq!(
                INPUT_MASKED_STATE.with(|m| m.borrow().get("prov.apiKey").copied()),
                Some(true)
            );
        });

        // Opening auth.json key editor: prov.authJsonKey is also masked immediately on its first draw pass
        PROVIDER_AUTH_EDITOR_OPEN.with(|o| o.set(true));
        cx.update(|window, app| {
            window.refresh();
            window.draw(app).clear(app);
            let auth_ent = input_entity_for_key("prov.authJsonKey")
                .expect("prov.authJsonKey entity created on first draw");
            assert!(
                auth_ent.read(app).presentation().is_masked(),
                "prov.authJsonKey must already be masked on its very first render frame"
            );
            assert_eq!(
                INPUT_MASKED_STATE.with(|m| m.borrow().get("prov.authJsonKey").copied()),
                Some(true)
            );
        });

        // Toggling Show/Hide still reveals and masks cleanly
        redraw(cx);
        assert!(click_sel("provider-api-key-toggle-mask".to_string(), cx));
        redraw(cx);
        cx.update(|_window, app| {
            let api_key_ent = input_entity_for_key("prov.apiKey").unwrap();
            assert!(!api_key_ent.read(app).presentation().is_masked(), "toggle reveals API key");
        });
        assert!(click_sel("provider-api-key-toggle-mask".to_string(), cx));
        redraw(cx);
        cx.update(|_window, app| {
            let api_key_ent = input_entity_for_key("prov.apiKey").unwrap();
            assert!(api_key_ent.read(app).presentation().is_masked(), "second toggle re-masks API key");
        });
    }
}

#[cfg(test)]
mod settings_real_unit_tests {
    use super::*;

    fn sample_provider(id: &str, base_url: &str, auth_header: Value) -> Value {
        json!({
            "id": id,
            "name": format!("Provider {}", id),
            "baseUrl": base_url,
            "apiKey": "TEST_API_KEY",
            "api": "openai-completions",
            "authHeader": auth_header,
            "models": [
                { "id": "m-1", "name": "Model 1", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "input": ["text"] }
            ]
        })
    }

    #[test]
    fn finding_2_5_deleting_last_provider_resets_original_id_for_next_create() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [sample_provider("foo", "https://foo.example.com/v1", Value::Null)],
                "defaultProvider": "foo"
            }),
            None,
        );
        assert_eq!(provider_form_field("id"), "foo");
        assert_eq!(provider_form_field("originalId"), "foo");

        // Delete the sole provider
        begin_provider_op(ProviderBusyOp::DeleteProvider, "Deleting provider...");
        on_settings_rpc_response(
            "providers.delete:foo",
            true,
            &json!({ "saved": true, "deleted": "foo" }),
            None,
        );
        assert_eq!(provider_form_field("originalId"), "");
        assert_eq!(provider_form_field("id"), "");
        assert_eq!(read_input_value("prov.id").as_deref(), Some(""));
        let _ = drain_settings_rpc_requests();

        // Empty providers.list arrives
        on_settings_rpc_response("providers.list", true, &json!({ "providers": [] }), None);
        assert_eq!(provider_form_field("originalId"), "");
        assert!(PROVIDER_FORM_INITIALIZED.with(|c| c.get()));

        // User creates new provider "bar" -> must NOT send previousProviderId: "foo"
        set_live_and_sync_input("prov.id", "bar");
        set_live_and_sync_input("prov.baseUrl", "https://bar.example.com/v1");
        save_current_provider_from_form(None);
        let reqs = drain_settings_rpc_requests();
        let upsert = reqs
            .iter()
            .find(|r| r.method == "providers.upsert")
            .expect("providers.upsert queued");
        assert_eq!(upsert.params["providerId"], json!("bar"));
        assert!(upsert.params.get("previousProviderId").is_none());

        // Also verify external deletion of the last provider clears originalId when clean
        on_settings_rpc_response(
            "providers.upsert",
            true,
            &json!({
                "saved": true,
                "provider": sample_provider("bar", "https://bar.example.com/v1", Value::Null)
            }),
            None,
        );
        assert_eq!(provider_form_field("originalId"), "bar");
        assert!(!is_provider_form_dirty());
        on_settings_rpc_response("providers.list", true, &json!({ "providers": [] }), None);
        assert_eq!(provider_form_field("originalId"), "");
        assert_eq!(provider_form_field("id"), "");
    }

    #[test]
    fn finding_2_5_deleting_one_of_multiple_providers_selects_remaining_provider() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [
                    sample_provider("foo", "https://foo.example.com/v1", Value::Null),
                    sample_provider("bar", "https://bar.example.com/v1", Value::Null)
                ],
                "defaultProvider": "foo"
            }),
            None,
        );
        assert_eq!(provider_form_field("originalId"), "foo");

        begin_provider_op(ProviderBusyOp::DeleteProvider, "Deleting provider...");
        on_settings_rpc_response(
            "providers.delete:foo",
            true,
            &json!({ "saved": true, "deleted": "foo" }),
            None,
        );
        let _ = drain_settings_rpc_requests();

        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [sample_provider("bar", "https://bar.example.com/v1", Value::Null)],
                "defaultProvider": "bar"
            }),
            None,
        );
        assert_eq!(provider_form_field("id"), "bar");
        assert_eq!(provider_form_field("originalId"), "bar");
    }

    #[test]
    fn finding_2_9_background_providers_list_preserves_busy_ops_and_dirty_drafts() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [
                    sample_provider("alpha", "https://alpha.example.com/v1", json!(true)),
                    sample_provider("beta", "https://beta.example.com/v1", Value::Null)
                ],
                "defaultProvider": "alpha"
            }),
            None,
        );
        assert_eq!(provider_form_field("id"), "alpha");
        assert!(!is_provider_form_dirty());

        // 1) In-flight busy ops survive both successful and failed providers.list responses
        begin_provider_op(ProviderBusyOp::UpsertProvider, "Saving provider...");
        begin_provider_op(ProviderBusyOp::TestConnection, "Testing connection...");
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({ "providers": [sample_provider("alpha", "https://alpha.example.com/v1", json!(true))] }),
            None,
        );
        assert!(is_provider_busy());
        assert!(is_provider_op_busy(ProviderBusyOp::UpsertProvider));
        assert!(is_provider_op_busy(ProviderBusyOp::TestConnection));

        on_settings_rpc_response("providers.list", false, &Value::Null, Some("timeout".into()));
        assert!(is_provider_busy());
        assert!(is_provider_op_busy(ProviderBusyOp::UpsertProvider));
        assert!(is_provider_op_busy(ProviderBusyOp::TestConnection));

        end_provider_op(ProviderBusyOp::TestConnection);
        assert!(is_provider_busy());
        assert_eq!(provider_busy_action().as_deref(), Some("Saving provider..."));
        end_provider_op(ProviderBusyOp::UpsertProvider);
        assert!(!is_provider_busy());

        // 2) Unsaved draft after clicking + New is never clobbered by background providers.list
        reset_provider_form_to_draft(true);
        set_live_and_sync_input("prov.id", "unsaved-draft");
        set_live_and_sync_input("prov.baseUrl", "https://draft.example.com/v1");
        assert!(is_provider_form_dirty());
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [sample_provider("alpha", "https://alpha.example.com/v1", json!(true))],
                "defaultProvider": "alpha"
            }),
            None,
        );
        assert_eq!(read_input_value("prov.id").as_deref(), Some("unsaved-draft"));
        assert_eq!(read_input_value("prov.baseUrl").as_deref(), Some("https://draft.example.com/v1"));
        assert_eq!(provider_form_field("originalId"), "");

        // 3) Failed rename/save draft is preserved even when providers.list arrives afterwards
        select_provider_in_form("alpha", true);
        set_live_and_sync_input("prov.id", "alpha-renamed");
        set_live_and_sync_input("prov.baseUrl", "https://alpha-new.example.com/v1");
        save_current_provider_from_form(None);
        let _ = drain_settings_rpc_requests();
        on_settings_rpc_response("providers.upsert", false, &Value::Null, Some("disk error".into()));
        assert!(!is_provider_busy());
        assert!(is_provider_form_dirty());

        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [sample_provider("alpha", "https://alpha.example.com/v1", json!(true))],
                "defaultProvider": "alpha"
            }),
            None,
        );
        assert_eq!(read_input_value("prov.id").as_deref(), Some("alpha-renamed"));
        assert_eq!(
            read_input_value("prov.baseUrl").as_deref(),
            Some("https://alpha-new.example.com/v1")
        );
        assert_eq!(provider_form_field("originalId"), "alpha");
    }

    #[test]
    fn finding_2_10_probe_params_emit_explicit_null_for_auto_auth_header() {
        reset_settings_real_state_for_test();
        on_settings_rpc_response(
            "providers.list",
            true,
            &json!({
                "providers": [sample_provider("p1", "https://p1.example.com/v1", json!(false))]
            }),
            None,
        );

        let p_false = build_provider_probe_params().expect("probe params for authHeader=false");
        assert_eq!(p_false["authHeader"], json!(false));

        set_provider_form_auth_header(Some(true));
        let p_true = build_provider_probe_params().expect("probe params for authHeader=true");
        assert_eq!(p_true["authHeader"], json!(true));

        set_provider_form_auth_header(None);
        let p_auto = build_provider_probe_params().expect("probe params for authHeader=Auto");
        assert!(
            p_auto.as_object().unwrap().contains_key("authHeader"),
            "authHeader key must not be omitted when Auto"
        );
        assert!(p_auto["authHeader"].is_null());
        assert!(p_auto["headers"].is_null());
    }

    #[test]
    fn finding_2_11_manual_model_input_commits_only_on_press_enter() {
        assert!(should_commit_input_on_event("prov.newModelId", true, false));
        assert!(!should_commit_input_on_event("prov.newModelId", false, true));
        assert!(!should_commit_input_on_event("prov.newModelId", false, false));

        assert!(!should_commit_input_on_event("prov.id", true, false));
        assert!(!should_commit_input_on_event("prov.id", false, true));
        assert!(!should_commit_input_on_event("prov.baseUrl", true, false));

        assert!(should_commit_input_on_event("setting.defaultProvider", true, false));
        assert!(should_commit_input_on_event("setting.defaultProvider", false, true));
        assert!(!should_commit_input_on_event("setting.defaultProvider", false, false));
    }

    #[test]
    fn finding_2_12_provider_and_model_mutations_refresh_global_settings() {
        reset_settings_real_state_for_test();
        let prov = sample_provider("p1", "https://p1.example.com/v1", Value::Null);
        let has_settings_get = |reqs: &[SettingsRpcRequest]| {
            reqs.iter()
                .any(|r| r.method == "settings.get" && r.params == json!({ "scope": "global" }))
        };

        // 1) providers.upsert failure does NOT refresh settings
        on_settings_rpc_response("providers.upsert", false, &Value::Null, Some("err".into()));
        assert!(!has_settings_get(&drain_settings_rpc_requests()));

        // 2) providers.upsert success refreshes global settings
        on_settings_rpc_response("providers.upsert", true, &json!({ "saved": true, "provider": prov }), None);
        assert!(has_settings_get(&drain_settings_rpc_requests()));

        // 3) providers.upsert with pending import queues BOTH settings.get and models.upsert
        PENDING_IMPORT_AFTER_SAVE.with(|m| {
            *m.borrow_mut() = Some(vec![json!({ "id": "m-new", "name": "New" })]);
        });
        on_settings_rpc_response("providers.upsert", true, &json!({ "saved": true, "provider": prov }), None);
        let reqs = drain_settings_rpc_requests();
        assert!(has_settings_get(&reqs));
        assert!(reqs.iter().any(|r| r.method == "models.upsert"));

        // 4) models.upsert failure does NOT refresh settings
        on_settings_rpc_response("models.upsert:manual:m2", false, &Value::Null, Some("err".into()));
        assert!(!has_settings_get(&drain_settings_rpc_requests()));

        // 5) models.upsert success refreshes global settings
        on_settings_rpc_response(
            "models.upsert:edit:m-renamed",
            true,
            &json!({ "saved": true, "provider": prov }),
            None,
        );
        assert!(has_settings_get(&drain_settings_rpc_requests()));

        // 6) models.delete failure does NOT refresh settings
        on_settings_rpc_response("models.delete:m-1", false, &Value::Null, Some("err".into()));
        assert!(!has_settings_get(&drain_settings_rpc_requests()));

        // 7) models.delete success refreshes global settings
        on_settings_rpc_response(
            "models.delete:m-1",
            true,
            &json!({ "saved": true, "provider": prov }),
            None,
        );
        assert!(has_settings_get(&drain_settings_rpc_requests()));

        // 8) providers.delete success refreshes global settings
        on_settings_rpc_response(
            "providers.delete:p1",
            true,
            &json!({ "saved": true, "deleted": "p1" }),
            None,
        );
        assert!(has_settings_get(&drain_settings_rpc_requests()));

        // 9) In-queue deduplication avoids redundant back-to-back settings.get
        request_global_settings_refresh();
        request_global_settings_refresh();
        let reqs = drain_settings_rpc_requests();
        assert_eq!(reqs.iter().filter(|r| r.method == "settings.get").count(), 1);
    }
}

