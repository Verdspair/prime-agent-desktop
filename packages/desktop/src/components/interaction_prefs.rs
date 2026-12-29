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
    pub fn load() -> Self {
        std::fs::read_to_string("assets/gui_prefs.json")
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write("assets/gui_prefs.json", s);
        }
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
