//! Code block display preferences (default collapsed like the TUI receipt view).
//! Persisted in the desktop local preferences JSON without disturbing other keys.

use std::cell::Cell;

thread_local! {
    static CODE_EXPAND_DEFAULT: Cell<Option<bool>> = const { Cell::new(None) };
}

fn prefs_file_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("PA_DESKTOP_PREFS_PATH") {
        if !p.trim().is_empty() { return Some(std::path::PathBuf::from(p)); }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return Some(std::path::PathBuf::from(local).join("prime-agent-desktop").join("gui-desktop-prefs.json"));
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        return Some(std::path::PathBuf::from(home).join(".local/share/prime-agent-desktop/gui-desktop-prefs.json"));
    }
    None
}

pub fn code_expanded_by_default() -> bool {
    #[cfg(test)]
    {
        return TEST_OVERRIDE_TLS.with(|t| t.get()).unwrap_or(true);
    }
    #[allow(unreachable_code)]
    CODE_EXPAND_DEFAULT.with(|c| {
        if let Some(v) = c.get() { return v; }
        let v = read_from_disk().unwrap_or(false);
        c.set(Some(v));
        v
    })
}

#[cfg(test)]
thread_local! {
    static TEST_OVERRIDE_TLS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_code_expanded_default(v: Option<bool>) {
    CODE_EXPAND_DEFAULT.with(|c| c.set(None));
    TEST_OVERRIDE_TLS.with(|t| t.set(v));
}

fn read_from_disk() -> Option<bool> {
    let path = prefs_file_path()?;
    let txt = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let obj = val.get("prefs").unwrap_or(&val);
    obj.get("expand_code_blocks_by_default").and_then(|v| v.as_bool())
}

pub fn set_code_expanded_by_default(v: bool, cx: &mut gpui_kit::App) {
    CODE_EXPAND_DEFAULT.with(|c| c.set(Some(v)));
    if let Some(path) = prefs_file_path() {
        let mut root = std::fs::read_to_string(&path).ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if !root.is_object() { root = serde_json::json!({}); }
        // Write under top-level `prefs` if that structure is already used, else top-level field too for compatibility
        root["expand_code_blocks_by_default"] = serde_json::json!(v);
        if let Some(prefs) = root.get_mut("prefs") {
            if let Some(pm) = prefs.as_object_mut() {
                pm.insert("expand_code_blocks_by_default".to_string(), serde_json::json!(v));
            }
        }
        if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
        if let Ok(serialized) = serde_json::to_string_pretty(&root) {
            let _ = std::fs::write(path, serialized);
        }
    }
    cx.refresh_windows();
}

#[allow(dead_code)]
pub fn toggle_code_expanded_by_default(cx: &mut gpui_kit::App) {
    let next = !code_expanded_by_default();
    set_code_expanded_by_default(next, cx);
}
