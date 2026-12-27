//! Shared label-to-i18n-key mapping helper.
//!
//! Pure data lookup (no GPUI dependency) so it is safe to call from `render`,
//! event closures, `SidebarClickAction::label()`, and tests.
//! Note: to mount in the module tree, add `pub mod i18n_labels;` to `src/components/mod.rs`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::i18n;

/// Mapping from exact English label / description text to its i18n catalog key.
/// Only exact, well-known labels are listed here; dynamic values must use `tr_fmt` directly.
pub const LABEL_KEY_MAP: &[(&str, &str)] = &[
    // Common buttons & states
    ("Apply", "common.apply"),
    ("Cancel", "common.cancel"),
    ("Close", "common.close"),
    ("Copy", "common.copy"),
    ("Delete", "common.delete"),
    ("Loading...", "common.loading"),
    ("No", "common.no"),
    ("OK", "common.ok"),
    ("Open", "common.open"),
    ("Rename", "common.rename"),
    ("Save", "common.save"),
    ("Search", "common.search"),
    ("Select", "common.select"),
    ("Yes", "common.yes"),
    ("Reset", "common.reset"),
    ("Refresh", "common.refresh"),
    ("Reload", "common.reload"),
    ("Export", "common.export"),
    ("Import", "common.import"),
    ("Edit", "common.edit"),
    ("Connect", "common.connect"),
    ("Disconnect", "common.disconnect"),
    ("Retry", "common.retry"),
    ("Confirm", "common.confirm"),
    ("Enabled", "common.enabled"),
    ("Disabled", "common.disabled"),
    ("Default", "common.default"),
    // Status
    ("Connected", "status.connected"),
    ("Disconnected", "status.disconnected"),
    ("connected", "sidebar.status_connected"),
    ("Idle", "status.idle"),
    ("Loaded", "status.loaded"),
    ("Load failed", "status.load_failed"),
    ("Reachable", "status.reachable"),
    ("Esc to stop", "activity.esc_to_stop"),
    // Sidebar & composer
    ("New session", "sidebar.new_session"),
    ("Workspaces", "sidebar.workspaces"),
    ("Settings", "settings.title"),
    ("Steer", "composer.steer"),
    ("Queue", "composer.queue"),
    // Settings tab titles
    ("General", "settings.tab.general"),
    ("Appearance", "settings.tab.appearance"),
    ("Model", "settings.tab.model"),
    ("Agents", "settings.tab.agents"),
    ("Daemons", "settings.tab.daemons"),
    ("Layout", "settings.tab.layout"),
    ("Shortcuts", "settings.tab.shortcuts"),
    // Sidebar click actions & descriptions (interaction_prefs.rs)
    ("Replace main pane", "settings.click.replace_main"),
    ("Click swaps the active conversation slot to this session", "settings.click.replace_main_desc"),
    ("Focus only (keep slots)", "settings.click.focus_only"),
    ("Click changes focus target without rebinding any pane", "settings.click.focus_only_desc"),
    ("Open in new split", "settings.click.open_split"),
    ("Click creates a side-by-side split for this session", "settings.click.open_split_desc"),
    ("Focus only", "settings.real.focus_only_short"),
    ("Open in split", "settings.real.open_split_short"),
    // Sidebar right metric labels & descriptions (sidebar_prefs.rs)
    ("Context %", "sidebar.metric.context_pct"),
    ("Cost", "sidebar.metric.cost"),
    ("Age", "sidebar.metric.age"),
    ("Model", "sidebar.metric.model"),
    ("Show context usage percentage (34% or --%)", "sidebar.metric.context_tip"),
    ("Show session cost in USD (for example $0.12)", "sidebar.metric.cost_tip"),
    ("Show session age or last activity (for example 2h or 3d)", "sidebar.metric.age_tip"),
    ("Show shortened model name", "sidebar.metric.model_tip"),
    // settings_real.rs labels & descriptions
    ("Bridge connection status", "settings.real.bridge_status"),
    ("Refresh daemons", "settings.real.refresh_daemons"),
    ("Reload settings.json", "settings.real.reload_settings"),
    ("Session source filter (sessionFilterScope)", "settings.real.session_scope"),
    ("Choose whether sidebar sessions come only from the active daemon or aggregate all discovered daemons.", "settings.real.session_scope_desc"),
    ("Active daemon only", "settings.real.scope_active_only"),
    ("All daemons", "settings.real.scope_all_daemons"),
    ("All daemons scope enabled: sessions will be aggregated with daemon badges.", "settings.real.scope_all_hint"),
    ("Multi-daemon connections", "settings.real.multi_daemon"),
    ("Connect switches only the GUI bridge to the chosen daemon; other daemons keep running.", "settings.real.multi_daemon_desc"),
    ("Loading value from settings.json...", "settings.real.loading_settings_json"),
    ("Loading real settings from settings.json via settings.get...", "settings.real.loading_settings_get"),
    ("Default provider (defaultProvider)", "settings.real.default_provider"),
    ("Provider id used for new sessions in settings.json.", "settings.real.default_provider_desc"),
    ("Default model (defaultModel)", "settings.real.default_model"),
    ("Default model id written to defaultModel in settings.json.", "settings.real.default_model_desc"),
    ("Default thinking level (defaultThinkingLevel)", "settings.real.thinking_level_default"),
    ("Steering mode (steeringMode)", "settings.real.steering_mode"),
    ("Follow-up mode (followUpMode)", "settings.real.followup_mode"),
    ("Auto compaction (compaction.enabled)", "settings.real.auto_compaction"),
    ("Compaction reserve tokens (compaction.reserveTokens)", "settings.real.compaction_reserve"),
    ("Auto retry (retry.enabled)", "settings.real.retry_enabled"),
    ("Quiet startup (quietStartup)", "settings.real.quiet_startup"),
    ("Skip verbose startup notices when launching sessions.", "settings.real.quiet_startup_desc"),
    ("Show images in terminal (terminal.showImages)", "settings.real.show_images"),
    ("Render images inline in terminal output via SettingsManager.setShowImages.", "settings.real.show_images_desc"),
    ("Desktop interface preferences", "settings.real.desktop_prefs"),
    ("Font size (fontSize)", "settings.real.font_size"),
    ("12.0 to 16.0 px in 0.5 px steps; persisted via desktop.prefs.set.", "settings.real.font_size_desc"),
    ("UI density (uiDensity)", "settings.real.ui_density"),
    ("Compact", "settings.real.ui_density_compact"),
    ("Comfortable", "settings.real.ui_density_comfortable"),
    ("Session click behavior (defaultClickBehavior)", "settings.real.default_click"),
    ("Show daemon source labels (showDaemonBadge)", "settings.real.show_daemon_badge"),
    ("Display daemon origin badges on aggregated session rows.", "settings.real.show_daemon_badge_desc"),
    ("Sidebar right column metric", "settings.real.sidebar_metric"),
    ("Host (default)", "settings.real.host_default"),
    ("Desktop", "settings.real.desktop"),
    ("Daemon bridge is not connected", "settings.real.daemon_bridge_disconnected"),
    ("Follow-up mode (followUpMode)", "settings.real.followup_mode"),
    ("Controls how follow-up messages queue (current: %{value}).", "settings.real.followup_mode_desc"),
    ("Automatic retry (retry.enabled)", "settings.real.retry_enabled"),
    ("Retry failed LLM requests with exponential backoff.", "settings.real.retry_enabled_desc"),
    ("Automatically compact context when approaching the context window limit.", "settings.real.auto_compaction_desc"),
    ("Token budget reserved for prompt and response before compacting (1024 - 2000000).", "settings.real.compaction_reserve_desc"),
    ("Persisted default thinking level (current: %{value}). Focused session is controlled on the Model tab.", "settings.real.thinking_default_hint"),
    ("Controls how steering messages queue (current: %{value}).", "settings.real.steering_mode_hint"),
];

/// Return the i18n key mapped to an exact English source label, if known.
pub fn i18n_key_for_label(text: &str) -> Option<&'static str> {
    LABEL_KEY_MAP.iter().find(|(en, _)| *en == text).map(|(_, k)| *k)
}

/// Translate an exact source label via the mapping table (or use it as an i18n key directly if present).
/// Unknown labels are interned once (deduplicated) and returned unchanged.
pub fn tr_label(text: &str) -> &'static str {
    if let Some(key) = i18n_key_for_label(text) {
        return i18n::tr(key);
    }
    if i18n::has_key(text) {
        return i18n::tr(text);
    }
    static DEDUP: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let map = DEDUP.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&s) = guard.get(text) {
        return s;
    }
    let leaked: &'static str = Box::leak(text.to_owned().into_boxed_str());
    guard.insert(leaked.to_string(), leaked);
    leaked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn parse_flat(json_text: &str) -> BTreeSet<String> {
        let val: serde_json::Value = serde_json::from_str(json_text).expect("valid JSON catalog");
        fn walk(v: &serde_json::Value, prefix: &str, out: &mut BTreeSet<String>) {
            match v {
                serde_json::Value::Object(map) => {
                    for (k, child) in map {
                        let full = if prefix.is_empty() { k.clone() } else { format!("{}.{}", prefix, k) };
                        walk(child, &full, out);
                    }
                }
                serde_json::Value::String(s) => {
                    assert!(!s.trim().is_empty(), "empty value for {}", prefix);
                    out.insert(prefix.to_string());
                }
                _ => panic!("non-string leaf at {}", prefix),
            }
        }
        let mut set = BTreeSet::new();
        walk(&val, "", &mut set);
        set
    }

    #[test]
    fn en_and_zh_catalogs_have_identical_keys_and_nonempty_values() {
        let en_set = parse_flat(include_str!("../../locales/en.json"));
        let zh_set = parse_flat(include_str!("../../locales/zh-CN.json"));
        let missing_in_zh: Vec<_> = en_set.difference(&zh_set).collect();
        let extra_in_zh: Vec<_> = zh_set.difference(&en_set).collect();
        assert!(missing_in_zh.is_empty(), "missing in zh-CN: {:?}", missing_in_zh);
        assert!(extra_in_zh.is_empty(), "extra in zh-CN: {:?}", extra_in_zh);
        assert!(en_set.len() >= 400, "expected comprehensive catalog, got {}", en_set.len());
        let (missing, extra) = crate::i18n::catalog_key_diff("zh-CN");
        assert!(missing.is_empty() && extra.is_empty(), "runtime diff: {:?} {:?}", missing, extra);
    }

    #[test]
    fn label_map_keys_exist_and_translate_correctly_in_zh() {
        for (_, key) in LABEL_KEY_MAP {
            assert!(crate::i18n::tr_in_locale("en", key).is_some(), "missing en key {}", key);
            assert!(crate::i18n::tr_in_locale("zh-CN", key).is_some(), "missing zh-CN key {}", key);
        }
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("Settings").unwrap()), Some("设置"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("New session").unwrap()), Some("新建会话"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("Workspaces").unwrap()), Some("工作区"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("Esc to stop").unwrap()), Some("按 Esc 停止"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("Steer").unwrap()), Some("立即引导"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("Queue").unwrap()), Some("排队发送"));
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", i18n_key_for_label("connected").unwrap()), Some("已连接"));
        assert_eq!(crate::i18n::tr_in_locale("en", i18n_key_for_label("Steer").unwrap()), Some("Steer"));
    }

    #[test]
    fn required_settings_and_common_entries_have_expected_zh_translations() {
        let cases = [
            ("settings.tab.general", "常规"),
            ("settings.tab.appearance", "外观"),
            ("settings.tab.model", "模型"),
            ("settings.tab.agents", "Agent"),
            ("settings.tab.daemons", "守护进程"),
            ("settings.tab.layout", "布局"),
            ("settings.tab.shortcuts", "快捷键"),
            ("settings.title", "设置"),
            ("common.save", "保存"),
            ("common.cancel", "取消"),
            ("common.apply", "应用"),
            ("common.reset", "重置"),
            ("common.refresh", "刷新"),
            ("common.reload", "重新加载"),
            ("common.open", "打开"),
            ("common.close", "关闭"),
            ("common.delete", "删除"),
            ("common.rename", "重命名"),
            ("common.export", "导出"),
            ("settings.real.bridge_status", "桥接连接状态"),
            ("settings.real.refresh_daemons", "刷新守护进程"),
            ("settings.real.reload_settings", "重新加载 settings.json"),
            ("settings.real.scope_active_only", "仅当前活跃守护进程"),
            ("settings.real.scope_all_daemons", "所有守护进程"),
            ("sidebar.new_session", "新建会话"),
            ("sidebar.workspaces", "工作区"),
        ];
        for (key, expected_zh) in cases {
            assert_eq!(crate::i18n::tr_in_locale("zh-CN", key), Some(expected_zh), "key {}", key);
            assert!(crate::i18n::tr_in_locale("en", key).unwrap().len() > 0);
        }
        assert_eq!(crate::i18n::tr_in_locale("zh-CN", "common.steer"), None); // negative control
    }
}
