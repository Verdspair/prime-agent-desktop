/// Actions emitted by components upward to the root application.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
    ToggleMaximizeHint,
    SelectModel(String),
    CycleModel,
    SelectThinking(String),
    CycleThinking,
    TogglePyMode,
    PickAttachment,
    AttachmentsCleared,
    RemoveAttachment(usize),
    SubmitComposer(String), // user prompt or /py command text
    ToggleBlockExpand(String), // card key -> toggle in-place details
    FocusAgent(usize),         // jump action: rebind current slot to this agent index
    OpenAgentBeside(usize),    // explicit action: open this agent in a new split pane
    ReplyToAgent(usize, String), // target agent index, draft prefix
    ToggleVar(String, String), // path key, leaf name
    SelectAgentRail(usize),
    ApplyPreset(usize),        // 0 focus, 1 command, 2 debug
    CycleTheme,
}

#[derive(Clone, Debug)]
pub struct ComposerProps {
    pub leaf_id: String,
    pub agent_idx: usize,
    pub model_name: String,
    pub thinking_level: String,
    pub available_thinking_levels: Vec<String>,
    pub ctx_percent: Option<u32>,      // None when compacted/unknown (show dashed ring, not 0%)
    pub py_mode: bool,
    pub is_running: bool,
    pub attachments: Vec<String>,      // file/image names
    #[allow(dead_code)]
    pub placeholder: String,
}

#[derive(Clone, Debug)]
pub struct AgentMessageProps {
    pub card_key: String,
    #[allow(dead_code)]
    pub session_idx: usize, // Agent index this card belongs to in mock
    pub expanded: bool,
    pub body: String,
    pub direction_in: bool, // true = received, false = sent
    pub peer_name: String,
    pub peer_role: String,  // "parent" | "child" | "sibling"
    pub peer_agent_idx: usize,
    pub delivery: String,
    pub time: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct CodeCellProps {
    pub card_key: String,
    pub session_idx: usize,
    pub code: String,
    pub status: String, // ok | running | error
    pub duration: String,
    pub result: String,
    pub stdout: String,
    pub stderr: String,
    pub expanded: bool,
    pub persistent_vars: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct DiffProps {
    pub file: String,
    pub adds: usize,
    pub dels: usize,
    pub lines: Vec<(char, String)>,
}

#[derive(Clone, Debug)]
pub struct SpawnProps {
    pub card_key: String,
    pub child_name: String,
    pub task: String,
    pub child_agent_idx: usize,
    pub model: String,
    pub expanded: bool,
}
