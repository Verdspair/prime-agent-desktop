//! Prime Agent GUI internationalization (i18n) module.
//!
//! Drop-in module: `src/i18n.rs` (add `pub mod i18n;` in `src/lib.rs`).
//! Direct dependencies used: `serde` and `serde_json` only (both already in `Cargo.toml`).
//!
//! Design goals:
//! 1. Zero-friction migration: `tr(key)` returns `&'static str` (interned once, never allocated per call),
//!    which satisfies GPUI `.child(...)`, `.label(...)`, `Tooltip::new(...)`, `.placeholder(...)` and
//!    existing struct fields of type `&'static str` (for example `MenuItemSpec.label`).
//! 2. Instant hot switch without restart: `set_locale("zh-CN")` / `set_locale("en")` / `set_locale("system")`.
//!    After switching, call `cx.refresh_windows()` (and `gpui_kit::component::set_locale(resolved)` so
//!    built-in `gpui-component` strings such as Dialog OK/Cancel and Select placeholder follow along).
//! 3. Layered catalogs: embedded `include_str!` JSON is always available (zero file dependency),
//!    optional external JSON files in an override directory can override existing locales or add new locales.
//! 4. Stable semantic keys (`namespace.component.element`), never English sentences as keys.
//! 5. Deterministic fallback chain (for example `zh-TW` -> `zh-CN` -> `en`), and `tr_fmt` interpolation
//!    plus simple `tr_plural` category selection.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::SystemTime;

const EMBEDDED_EN_JSON: &str = include_str!("../locales/en.json");
const EMBEDDED_ZH_CN_JSON: &str = include_str!("../locales/zh-CN.json");

const FALLBACK_LOCALE: &str = "en";
const DEFAULT_ZH_LOCALE: &str = "zh-CN";

/// Mapping from a source locale tag to a string table whose keys and values are all interned `'static`.
type StringTable = HashMap<&'static str, &'static str>;

#[derive(Debug)]
struct CatalogState {
    /// Embedded base catalogs: locale tag -> key/value table.
    base: HashMap<String, StringTable>,
    /// Effective catalogs after applying external overrides: locale tag -> table.
    effective: HashMap<String, StringTable>,
    /// Sorted list of available effective locale tags.
    available: Vec<String>,
    /// Normalized file mtimes for `reload_external_if_changed`.
    external_mtimes: HashMap<PathBuf, Option<SystemTime>>,
    external_dir: Option<PathBuf>,
    /// User preference: `"system"` or a locale tag such as `"zh-CN"`.
    preference: String,
    /// Effective resolved locale tag (never `"system"`).
    resolved: &'static str,
    /// Active locale fallback chain (resolved locale, parent locales, `en`), stored as `'static` strings.
    chain: &'static [&'static str],
}

fn intern(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

/// Deduplicating string interner. Strings are only allocated once per distinct text content.
fn intern_dedup(s: &str) -> &'static str {
    static INTERN: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    let map = INTERN.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    guard.insert(leaked, leaked);
    leaked
}

fn intern_chain(tags: &[String]) -> &'static [&'static str] {
    static CHAINS: OnceLock<Mutex<HashMap<Vec<String>, &'static [&'static str]>>> = OnceLock::new();
    let map = CHAINS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(tags) {
        return existing;
    }
    let leaked_items: Vec<&'static str> = tags.iter().map(|s| intern(s)).collect();
    let leaked_slice: &'static [&'static str] = Box::leak(leaked_items.into_boxed_slice());
    guard.insert(tags.to_vec(), leaked_slice);
    leaked_slice
}

fn global_state() -> &'static RwLock<CatalogState> {
    static STATE: OnceLock<RwLock<CatalogState>> = OnceLock::new();
    STATE.get_or_init(|| {
        let base = build_embedded_base();
        let mut effective = base.clone();

        // Optional process-wide override directory supplied via environment variable at startup.
        let mut external_dir = None;
        let mut external_mtimes = HashMap::new();
        if let Ok(dir) = std::env::var("PA_LOCALES_DIR") {
            let p = PathBuf::from(dir.trim());
            if !p.as_os_str().is_empty() && p.is_dir() {
                apply_external_dir(&p, &base, &mut effective, &mut external_mtimes);
                external_dir = Some(p);
            }
        }
        let available = sorted_keys(&effective);

        let pref = read_saved_language_pref().unwrap_or_else(|| "system".to_string());
        let resolved_tag = resolve_requested_locale(&pref, &available);
        let chain = build_fallback_chain(&resolved_tag, &available);

        RwLock::new(CatalogState {
            base,
            effective,
            available,
            external_mtimes,
            external_dir,
            preference: pref,
            resolved: resolved_tag,
            chain,
        })
    })
}

fn sorted_keys(map: &HashMap<String, StringTable>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

fn flatten_json(value: &serde_json::Value, prefix: &str, out: &mut StringTable) {
    match value {
        serde_json::Value::String(s) => {
            if !prefix.is_empty() {
                out.insert(intern_dedup(prefix), intern_dedup(s));
            }
        }
        serde_json::Value::Object(obj) => {
            for (k, v) in obj {
                // Allow nested objects and already-flat dotted keys to coexist.
                let full_key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{}.{}", prefix, k)
                };
                flatten_json(v, &full_key, out);
            }
        }
        _ => {}
    }
}

fn parse_locale_json(content: &str, source_label: &str) -> Option<StringTable> {
    match serde_json::from_str::<serde_json::Value>(content) {
        Ok(val) => {
            // Support either `{ "key": "..." }` or `{ "prefs": ..., ... }`? Only pure dictionaries expected,
            // but unwrap a single-locale wrapper `{ "zh-CN": { ... } }` when given to `load_locale_str` explicitly.
            let mut out = StringTable::new();
            flatten_json(&val, "", &mut out);
            if out.is_empty() {
                report_problem(format!("[i18n] locale JSON `{}` contained no string keys", source_label));
            }
            Some(out)
        }
        Err(e) => {
            report_problem(format!("[i18n] failed to parse locale JSON `{}`: {}", source_label, e));
            None
        }
    }
}

fn build_embedded_base() -> HashMap<String, StringTable> {
    let mut base = HashMap::new();
    if let Some(en) = parse_locale_json(EMBEDDED_EN_JSON, "embedded:en.json") {
        base.insert("en".to_string(), en);
    }
    if let Some(zh) = parse_locale_json(EMBEDDED_ZH_CN_JSON, "embedded:zh-CN.json") {
        base.insert("zh-CN".to_string(), zh);
    }
    base
}

/// Apply external `<locale>.json` files in `dir` over embedded dictionaries.
/// Files are named `en.json`, `zh-CN.json`, `ja.json`, etc. Unknown keys and new locales are accepted.
pub fn load_external_dir(dir: impl AsRef<Path>) -> Result<Vec<String>, String> {
    let dir = dir.as_ref().to_path_buf();
    if !dir.is_dir() {
        return Err(format!("locales directory does not exist: {}", dir.display()));
    }
    let mut st = global_state().write().unwrap_or_else(|e| e.into_inner());
    let mut mtimes = HashMap::new();
    let base_snapshot = st.base.clone();
    apply_external_dir(&dir, &base_snapshot, &mut st.effective, &mut mtimes);
    st.available = sorted_keys(&st.effective);
    st.external_mtimes = mtimes;
    st.external_dir = Some(dir);
    recompute_locale(&mut st);
    Ok(st.available.clone())
}

fn apply_external_dir(
    dir: &Path,
    base: &HashMap<String, StringTable>,
    effective: &mut HashMap<String, StringTable>,
    mtimes: &mut HashMap<PathBuf, Option<SystemTime>>,
) {
    *effective = base.clone();
    let entries = match std::fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) => {
            report_problem(format!("[i18n] cannot read override dir {}: {}", dir.display(), e));
            return;
        }
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if let Some(tag) = normalize_locale_tag(stem) {
                files.append(&mut vec![(tag, path)]);
            }
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    for (tag, path) in files {
        let meta_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        mtimes.insert(path.clone(), meta_mtime);
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Some(table) = parse_locale_json(&txt, &path.display().to_string()) {
                let merged = effective.entry(tag.clone()).or_insert_with(StringTable::new);
                for (k, v) in table {
                    merged.insert(k, v);
                }
            }
        }
    }
}

/// Reload external override files if any file was added, removed, or modified on disk.
/// Returns `true` when the active tables were rebuilt. Suitable for a low-frequency timer (e.g. every 2s in debug builds).
pub fn reload_external_if_changed() -> bool {
    let (dir, prev_mtimes) = {
        let st = global_state().read().unwrap_or_else(|e| e.into_inner());
        match &st.external_dir {
            Some(d) => (d.clone(), st.external_mtimes.clone()),
            None => return false,
        }
    };
    let mut now_mtimes = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                now_mtimes.insert(p.clone(), std::fs::metadata(&p).ok().and_then(|m| m.modified().ok()));
            }
        }
    }
    if now_mtimes != prev_mtimes {
        return load_external_dir(dir).is_ok();
    }
    false
}

/// Parse and overlay a single locale's JSON string at runtime (useful for bridge-pushed locale packs).
pub fn overlay_locale_json(locale: &str, json: &str) -> Result<usize, String> {
    let tag = normalize_locale_tag(locale).ok_or_else(|| format!("invalid locale tag: {}", locale))?;
    let table = parse_locale_json(json, "runtime-overlay").ok_or_else(|| "invalid JSON dictionary".to_string())?;
    let count = table.len();
    let mut st = global_state().write().unwrap_or_else(|e| e.into_inner());
    let entry = st.effective.entry(tag).or_insert_with(StringTable::new);
    for (k, v) in table {
        entry.insert(k, v);
    }
    st.available = sorted_keys(&st.effective);
    recompute_locale(&mut st);
    Ok(count)
}

// ---------------------------------------------------------------------------
// Locale tag normalization, system locale detection, and fallback chains
// ---------------------------------------------------------------------------

/// Normalize a locale tag to canonical casing (`zh_cn` -> `zh-CN`, `en_us` -> `en-US`).
pub fn normalize_locale_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip encoding and modifier suffixes from POSIX-style locale strings (`zh_CN.UTF-8@pinyin`).
    let trimmed = trimmed.split('@').next().unwrap_or(trimmed);
    let trimmed = trimmed.split('.').next().unwrap_or(trimmed);
    let lower = trimmed.replace('_', "-");
    let mut parts: Vec<String> = Vec::new();
    for (idx, part) in lower.split('-').filter(|s| !s.is_empty()).enumerate() {
        if part == "x" {
            parts.push("x".to_string());
        } else if idx == 0 {
            if !part.chars().all(|c| c.is_ascii_alphabetic()) || !(2..=8).contains(&part.len()) {
                return None;
            }
            parts.push(part.to_ascii_lowercase());
        } else if part.len() == 4 && part.chars().all(|c| c.is_ascii_alphabetic()) {
            let mut c = part.chars();
            let first = c.next().unwrap().to_ascii_uppercase();
            parts.push(format!("{}{}", first, c.as_str().to_ascii_lowercase()));
        } else if (part.len() == 2 && part.chars().all(|c| c.is_ascii_alphabetic()))
            || (part.len() == 3 && part.chars().all(|c| c.is_ascii_digit()))
        {
            parts.push(part.to_ascii_uppercase());
        } else {
            parts.push(part.to_ascii_lowercase());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("-"))
    }
}

/// Detect the user's OS UI language (Windows `GetUserDefaultLocaleName`, Unix `LC_ALL`/`LC_MESSAGES`/`LANG`).
pub fn system_locale() -> &'static str {
    intern_dedup(&detect_system_locale_raw())
}

fn detect_system_locale_raw() -> String {
    #[cfg(target_os = "windows")]
    {
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(locale_name: *mut u16, cch_locale_name: i32) -> i32;
        }
        const LOCALE_NAME_MAX_LENGTH: usize = 85;
        let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
        let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 {
            let slice = &buf[..(len as usize).saturating_sub(1).min(buf.len())];
            let s = String::from_utf16_lossy(slice);
            if let Some(norm) = normalize_locale_tag(&s) {
                return norm;
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(var) {
                if !val.trim().is_empty() && val.trim() != "C" && val.trim() != "POSIX" {
                    if let Some(norm) = normalize_locale_tag(&val) {
                        return norm;
                    }
                }
            }
        }
    }
    FALLBACK_LOCALE.to_string()
}

/// Read a preference string (`"system"`, `"en"`, `"zh-CN"`, ...) from desktop preferences.
/// Honors `PA_DESKTOP_PREFS_PATH`, `LOCALAPPDATA/prime-agent-desktop/gui-desktop-prefs.json`,
/// and `<USERPROFILE>/.local/share/prime-agent-desktop/gui-desktop-prefs.json`.
/// Both flat JSON (`{"language": "..."}`) and wrapped JSON (`{"prefs": {"language": "..."}}`) are accepted.
#[cfg(not(test))]
pub fn read_saved_language_pref() -> Option<String> {
    for path in candidate_desktop_prefs_paths() {
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                let lang = val
                    .get("language")
                    .and_then(|v| v.as_str())
                    .or_else(|| val.get("prefs").and_then(|p| p.get("language")).and_then(|v| v.as_str()));
                if let Some(s) = lang {
                    let s = s.trim();
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

#[cfg(not(test))]
fn candidate_desktop_prefs_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(custom) = std::env::var("PA_DESKTOP_PREFS_PATH") {
        if !custom.trim().is_empty() {
            // Match TS `resolveDesktopPrefsPath()`: explicit env override is authoritative.
            paths.push(PathBuf::from(custom.trim()));
            return paths;
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        paths.push(PathBuf::from(home).join(".local/share/prime-agent-desktop/gui-desktop-prefs.json"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        paths.push(PathBuf::from(local).join("prime-agent-desktop").join("gui-desktop-prefs.json"));
    }
    paths
}

/// Persist the language preference directly to the local `gui-desktop-prefs.json` file
/// (merge with existing keys, atomic temp-file rename). Also send `desktop.prefs.set` through
/// the bridge (`gpui_integration.rs` does this via `push_pref_set("language", json!(pref))`).
#[cfg(test)]
pub fn read_saved_language_pref() -> Option<String> { None }

#[cfg(test)]
pub fn persist_language_pref_local(pref: &str) -> Result<Vec<PathBuf>, String> { let _ = pref; Ok(Vec::new()) }

#[cfg(not(test))]
pub fn persist_language_pref_local(pref: &str) -> Result<Vec<PathBuf>, String> {
    let candidates = candidate_desktop_prefs_paths();
    // Update every candidate file that already exists so Rust and the gui-host TS hub always agree.
    // If none exist yet, write to the canonical gui-host hub path (`<home>/.local/share/...`).
    let existing: Vec<PathBuf> = candidates.iter().filter(|p| p.is_file()).cloned().collect();
    let targets = if existing.is_empty() {
        // First candidate is `<USERPROFILE>/.local/share/...`, matching `resolveDesktopPrefsPath()` in session-daemon-hub.ts.
        candidates.first().cloned().into_iter().collect::<Vec<_>>()
    } else {
        existing
    };
    if targets.is_empty() {
        return Err("no desktop prefs path available".to_string());
    }
    let mut written = Vec::new();
    for path in targets {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create prefs dir failed: {}", e))?;
        }
        let mut obj = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(prefs_inner) = obj.get_mut("prefs").and_then(|v| v.as_object_mut()) {
            prefs_inner.insert("language".to_string(), serde_json::Value::String(pref.to_string()));
        } else {
            obj.insert("language".to_string(), serde_json::Value::String(pref.to_string()));
        }
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
            .map_err(|e| format!("serialize prefs failed: {}", e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("write temp prefs failed: {}", e))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("rename prefs failed: {}", e))?;
        written.push(path);
    }
    Ok(written)
}

fn canonical_group(tag: &str) -> Option<&'static str> {
    // Known Chinese script/region equivalents: simplified maps to zh-CN, traditional maps to zh-TW first.
    let lower = tag.to_ascii_lowercase();
    if lower == "zh" || lower == "zh-cn" || lower == "zh-sg" || lower == "zh-hans" || lower == "zh-hans-cn" || lower == "zh-hans-sg" {
        Some(DEFAULT_ZH_LOCALE)
    } else if lower == "zh-tw" || lower == "zh-hk" || lower == "zh-mo" || lower == "zh-hant" || lower.starts_with("zh-hant-") {
        Some("zh-TW")
    } else {
        None
    }
}

fn build_fallback_chain(resolved: &str, available: &[String]) -> &'static [&'static str] {
    let mut chain: Vec<String> = Vec::new();
    let push_unique = |chain: &mut Vec<String>, cand: &str| {
        if !chain.iter().any(|c| c.eq_ignore_ascii_case(cand)) {
            chain.push(cand.to_string());
        }
    };

    // 1. Exact resolved tag
    push_unique(&mut chain, resolved);

    // 2. Special language/script bridges
    let lower = resolved.to_ascii_lowercase();
    if lower.starts_with("zh") {
        match canonical_group(resolved) {
            Some("zh-TW") => {
                // Requirement: zh-TW -> zh-CN -> en (prefer native zh-TW dictionary when present via `resolved` step above).
                push_unique(&mut chain, DEFAULT_ZH_LOCALE);
            }
            _ => {
                push_unique(&mut chain, DEFAULT_ZH_LOCALE);
            }
        }
    }
    // Base language subtag (`fr-CA` -> `fr`) when an exact `fr` dictionary is loaded.
    if let Some(base) = resolved.split('-').next() {
        if !base.eq_ignore_ascii_case(resolved) {
            push_unique(&mut chain, base);
        }
    }

    // 3. Any available locale sharing the same base language (best-effort prefix match: fr-CA -> fr-FR before en).
    if let Some(base) = resolved.split('-').next() {
        let matches: Vec<&String> = available
            .iter()
            .filter(|av| av.split('-').next().map(|p| p.eq_ignore_ascii_case(base)).unwrap_or(false))
            .collect();
        for m in matches {
            push_unique(&mut chain, m);
        }
    }

    // 4. Ultimate fallback English.
    push_unique(&mut chain, FALLBACK_LOCALE);

    // Only keep tags that exist in `available` (or `en` as last resort), preserving order.
    let filtered: Vec<String> = chain
        .into_iter()
        .filter(|tag| tag.eq_ignore_ascii_case(FALLBACK_LOCALE) || available.iter().any(|av| av.eq_ignore_ascii_case(tag)))
        .collect();
    intern_chain(&filtered)
}

/// Resolve a user preference (`"system"`, locale tag) to an effective locale tag present in `available` (or `"en"`).
fn resolve_requested_locale(pref: &str, available: &[String]) -> &'static str {
    let normalized = if pref.trim().eq_ignore_ascii_case("system") || pref.trim().is_empty() {
        system_locale().to_string()
    } else {
        normalize_locale_tag(pref).unwrap_or_else(|| FALLBACK_LOCALE.to_string())
    };

    let lower = normalized.to_ascii_lowercase();
    // Exact match (case-insensitive)
    if let Some(hit) = available.iter().find(|av| av.to_ascii_lowercase() == lower) {
        return intern_dedup(hit);
    }
    // Canonical alias (e.g. `zh` -> `zh-CN`, `zh-SG` -> `zh-CN`)
    if let Some(canon) = canonical_group(&normalized) {
        if let Some(hit) = available.iter().find(|av| av.eq_ignore_ascii_case(canon)) {
            return intern_dedup(hit);
        }
    }
    // Base language match (`fr-CA` -> `fr` or first `fr-*` locale)
    if let Some(base) = normalized.split('-').next() {
        if let Some(hit) = available.iter().find(|av| av.split('-').next().map(|p| p.eq_ignore_ascii_case(base)).unwrap_or(false)) {
            return intern_dedup(hit);
        }
    }
    // Traditional Chinese fallback preference: zh-TW -> zh-CN when zh-CN exists and zh-TW missing
    if canonical_group(&normalized) == Some("zh-TW") {
        if let Some(hit) = available.iter().find(|av| av.eq_ignore_ascii_case(DEFAULT_ZH_LOCALE)) {
            return intern_dedup(hit);
        }
    }
    // System locale may still resolve to English fallback even if `en` was removed.
    if let Some(en_hit) = available.iter().find(|av| av.eq_ignore_ascii_case(FALLBACK_LOCALE)) {
        return intern_dedup(en_hit);
    }
    intern_dedup(available.first().map(String::as_str).unwrap_or(FALLBACK_LOCALE))
}

fn recompute_locale(st: &mut CatalogState) {
    let resolved = resolve_requested_locale(&st.preference, &st.available);
    let chain = build_fallback_chain(&resolved, &st.available);
    st.resolved = resolved;
    st.chain = chain;
}

// ---------------------------------------------------------------------------
// Public API: switching, lookup, formatting, pluralization
// ---------------------------------------------------------------------------

/// Set the desired UI language. Accepts `"system"`, `"en"`, `"zh-CN"`, `"zh-TW"`, or any loaded external locale tag.
/// Returns the resolved effective locale tag (for example `"zh-CN"`).
///
/// Also syncs `gpui-component`'s built-in `rust-i18n` locale when called through the companion GPUI helper.
pub fn set_locale(locale: &str) -> &'static str {
    let mut st = global_state().write().unwrap_or_else(|e| e.into_inner());
    st.preference = if locale.trim().is_empty() {
        "system".to_string()
    } else {
        locale.trim().to_string()
    };
    recompute_locale(&mut st);
    st.resolved
}

/// Switch language and persist to `gui-desktop-prefs.json`. Returns `(resolved_locale, persist_result)`.
pub fn set_locale_and_save(locale: &str) -> (&'static str, Result<Vec<PathBuf>, String>) {
    let resolved = set_locale(locale);
    let saved_pref = preference();
    (resolved, persist_language_pref_local(saved_pref))
}

/// Current user preference (`"system"` or a normalized locale tag such as `"zh-CN"`).
pub fn preference() -> &'static str {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    intern_dedup(&st.preference)
}

/// Current effective locale tag (never `"system"`).
pub fn locale() -> &'static str {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    st.resolved
}

/// List of available effective locale tags (for example `["en", "zh-CN"]`).
pub fn available_locales() -> Vec<String> {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    st.available.clone()
}

/// Look up the untranslated/raw translation for a specific locale (ignores current locale, does not fall back).
pub fn tr_in_locale(locale_tag: &str, key: &str) -> Option<&'static str> {
    let norm = normalize_locale_tag(locale_tag)?;
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    st.effective.get(&norm).and_then(|t| t.get(key)).copied()
}

fn report_problem(msg: String) {
    eprintln!("{}", msg);
}

fn report_missing_once(locale: &str, key: &str) {
    if cfg!(debug_assertions) || std::env::var("PA_I18N_DEBUG").is_ok() {
        static MISSING: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
        let set = MISSING.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        let pair = (locale.to_string(), key.to_string());
        if !guard.contains(&pair) {
            guard.insert(pair);
            report_problem(format!("[i18n] missing translation key `{}` (active locale `{}`); check en.json fallback", key, locale));
        }
    }
}

fn lookup_raw(st: &CatalogState, key: &str) -> Option<&'static str> {
    for cand in st.chain.iter() {
        if let Some(table) = st.effective.get(*cand) {
            if let Some(v) = table.get(key) {
                return Some(*v);
            }
        }
    }
    st.effective.get(FALLBACK_LOCALE).and_then(|t| t.get(key)).copied()
}

/// Translate `key` for the active locale, returning an interned `&'static str`.
///
/// Guaranteed to satisfy `.child(tr(k))`, `.label(tr(k))`, `Tooltip::new(tr(k))`, `.placeholder(tr(k))`
/// and fields typed `&'static str` without changing existing types.
/// If missing in all fallback locales, returns a `'static` interned form of the key itself (never panics).
pub fn tr(key: &str) -> &'static str {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    if let Some(val) = lookup_raw(&st, key) {
        return val;
    }
    let loc = st.resolved;
    drop(st);
    report_missing_once(loc, key);
    intern_dedup(key)
}

/// Translate and interpolate `%{name}` placeholders into a fresh `String`.
/// Unmatched placeholders are left intact; safe when translation omits a placeholder.
pub fn tr_fmt(key: &str, args: &[(&str, &str)]) -> String {
    let template = tr(key);
    replace_placeholders(template, args)
}

/// Replace `%{name}` markers in `template` with `args` values in a single pass (no repeated allocations).
pub fn replace_placeholders(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + args.iter().map(|(_, v)| v.len()).sum::<usize>().min(128));
    let bytes = template.as_bytes();
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && bytes.get(i + 1) == Some(&b'{') {
            if let Some(rel_end) = bytes[i + 2..].iter().position(|&b| b == b'}') {
                let name_start = i + 2;
                let name_end = name_start + rel_end;
                if let Ok(name) = std::str::from_utf8(&bytes[name_start..name_end]) {
                    if let Some((_, val)) = args.iter().find(|(k, _)| *k == name) {
                        out.push_str(&template[last..i]);
                        out.push_str(val);
                        i = name_end + 1;
                        last = i;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out.push_str(&template[last..]);
    out
}

/// Languages that do not grammatically inflect plurals (`zh`, `ja`, `ko`, `th`, `vi`, `id`).
fn locale_uses_other_only_for_plural(loc: &str) -> bool {
    matches!(loc.split('-').next().unwrap_or(loc), "zh" | "ja" | "ko" | "th" | "vi" | "id")
}

/// Plural lookup using `{key}.one` / `{key}.other` subkeys (falling back to `{key}` itself if subkeys absent).
/// `count` is automatically provided to interpolation unless already present in `args`.
pub fn tr_plural<'a>(key: &str, count: u64, args: &[(&'a str, &'a str)]) -> String {
    let loc = locale();
    let category = if count == 1 && !locale_uses_other_only_for_plural(loc) {
        "one"
    } else {
        "other"
    };
    let specific = format!("{}.{}", key, category);
    let generic = format!("{}.other", key);
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    let template = lookup_raw(&st, &specific).or_else(|| lookup_raw(&st, &generic)).or_else(|| lookup_raw(&st, key));
    drop(st);

    let count_str = count.to_string();
    let mut combined: Vec<(&str, &str)> = Vec::with_capacity(args.len() + 1);
    combined.push(("count", &count_str));
    for (k, v) in args {
        combined.push((*k, *v));
    }
    match template {
        Some(t) => replace_placeholders(t, &combined),
        None => {
            report_missing_once(loc, key);
            replace_placeholders(key, &combined)
        }
    }
}

/// Return `true` if a key exists in at least one dictionary in the active fallback chain.
pub fn has_key(key: &str) -> bool {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    lookup_raw(&st, key).is_some()
}

/// Check which keys from `expected` are missing from `en` and which keys in `other` are absent from `en`.
/// Useful for CI / startup consistency checks.
pub fn catalog_key_diff(other_locale: &str) -> (Vec<String>, Vec<String>) {
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    let en = st.effective.get("en").cloned().unwrap_or_default();
    let other = st.effective.get(other_locale).cloned().unwrap_or_default();
    let mut missing: Vec<String> = en.keys().filter(|k| !other.contains_key(**k)).map(|k| k.to_string()).collect();
    let mut extra: Vec<String> = other.keys().filter(|k| !en.contains_key(**k)).map(|k| k.to_string()).collect();
    missing.sort();
    extra.sort();
    (missing, extra)
}

/// Slash command description localization helper.
/// Maps stable command id (`/compact` or `"compact"`) to `slash.cmd.<id>.description`,
/// falling back to the provided upstream `default_description` (never translating the `/compact` command token itself).
pub fn slash_description<'a>(command_name: &'a str, default_description: &'a str) -> std::borrow::Cow<'a, str> {
    let id = command_name.strip_prefix('/').unwrap_or(command_name).trim();
    if id.is_empty() {
        return std::borrow::Cow::Borrowed(default_description);
    }
    let key = format!("slash.cmd.{}.description", id);
    let st = global_state().read().unwrap_or_else(|e| e.into_inner());
    if let Some(translated) = lookup_raw(&st, &key) {
        if !translated.trim().is_empty() && translated != key {
            return std::borrow::Cow::Owned(translated.to_string());
        }
    }
    std::borrow::Cow::Borrowed(default_description)
}

/// Eagerly initialize the module (loads embedded dictionaries and applies `gui-desktop-prefs.json` language setting).
pub fn init() {
    let _ = global_state();
}
