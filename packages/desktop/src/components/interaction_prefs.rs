use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SidebarClickAction {
    /// Default: replace the primary Conversation pane's Agent binding in place
    MainPane,
    /// Only change global focus, keep pane slots untouched
    FocusOnly,
    /// Open clicked session in a new side-by-side split
    NewPane,
}

#[allow(dead_code)]
impl SidebarClickAction {
    pub fn label(&self) -> &'static str {
        match self {
            Self::MainPane => "Replace main pane",
            Self::FocusOnly => "Focus only (keep slots)",
            Self::NewPane => "Open in new split",
        }
    }
    pub fn description(&self) -> &'static str {
        match self {
            Self::MainPane => "Click swaps the active conversation slot to this session",
            Self::FocusOnly => "Click changes focus target without rebinding any pane",
            Self::NewPane => "Click creates a side-by-side split for this session",
        }
    }
    pub fn next(&self) -> Self {
        match self {
            Self::MainPane => Self::FocusOnly,
            Self::FocusOnly => Self::NewPane,
            Self::NewPane => Self::MainPane,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuiPrefs {
    #[serde(default = "default_sidebar_action")]
    pub sidebar_click_action: SidebarClickAction,
}

fn default_sidebar_action() -> SidebarClickAction { SidebarClickAction::MainPane }

impl Default for GuiPrefs {
    fn default() -> Self { Self { sidebar_click_action: SidebarClickAction::MainPane } }
}

impl GuiPrefs {
    pub(crate) fn load_from_paths(paths: &[std::path::PathBuf]) -> Self {
        for path in paths {
            if path.is_file() {
                if let Ok(raw) = std::fs::read_to_string(path) {
                    if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                        return parsed;
                    }
                }
            }
        }
        Self::default()
    }

    pub(crate) fn save_to_path(&self, path: &std::path::Path) {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, s);
        }
    }

    pub fn load() -> Self {
        Self::load_from_paths(&crate::platform::ui_pref_read_paths("gui_prefs.json"))
    }

    pub fn save(&self) {
        self.save_to_path(&crate::platform::ui_pref_write_path("gui_prefs.json"));
    }
}

thread_local! {
    pub static GUI_PREFS: std::cell::RefCell<GuiPrefs> = std::cell::RefCell::new(GuiPrefs::load());
}

pub fn sidebar_click_action() -> SidebarClickAction {
    GUI_PREFS.with(|g| g.borrow().sidebar_click_action)
}

pub fn set_sidebar_click_action(action: SidebarClickAction) {
    GUI_PREFS.with(|g| {
        let mut b = g.borrow_mut();
        b.sidebar_click_action = action;
        b.save();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_prefs_roundtrip_and_candidate_fallback() {
        let base = std::env::temp_dir().join(format!("pa-interaction-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let primary = base.join("cfg").join("gui_prefs.json");
        let legacy = base.join("legacy").join("gui_prefs.json");

        // Legacy candidate used when primary does not exist yet
        let legacy_prefs = GuiPrefs { sidebar_click_action: SidebarClickAction::NewPane };
        legacy_prefs.save_to_path(&legacy);
        let loaded = GuiPrefs::load_from_paths(&[primary.clone(), legacy.clone()]);
        assert_eq!(loaded.sidebar_click_action, SidebarClickAction::NewPane);

        // Primary overrides legacy once written
        let primary_prefs = GuiPrefs { sidebar_click_action: SidebarClickAction::FocusOnly };
        primary_prefs.save_to_path(&primary);
        let loaded2 = GuiPrefs::load_from_paths(&[primary.clone(), legacy.clone()]);
        assert_eq!(loaded2.sidebar_click_action, SidebarClickAction::FocusOnly);

        let _ = std::fs::remove_dir_all(&base);
    }
}
