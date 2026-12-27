//! Display verbosity levels for the conversation stream, aligned 1:1 with the
//! official Prime Agent TUI `Ctrl+O` (`app.tools.expand`) `chatDetail` cycle:
//!
//! `Overview` (TUI "Collapsed") -> `Details` (TUI "Details") -> `All` (TUI "Expanded") -> `Overview`.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Verbosity {
    /// TUI "Collapsed" / overview: hide thinking blocks, collapse edit diffs,
    /// hide internal tool detail blocks and tool output expansion.
    Overview,
    /// TUI "Details": show and expand thinking blocks by default, expand edit
    /// diffs by default, show internal tool blocks (ordinary tool output stays
    /// folded unless expanded individually).
    #[default]
    Details,
    /// TUI "Expanded" / all: everything open including internal tool details,
    /// full tool logs, parameters and raw metadata.
    All,
}

impl Verbosity {
    pub const ALL: [Verbosity; 3] = [Verbosity::Overview, Verbosity::Details, Verbosity::All];

    /// Advance to the next verbosity level:
    /// Overview -> Details -> All -> Overview.
    pub fn next(self) -> Self {
        match self {
            Verbosity::Overview => Verbosity::Details,
            Verbosity::Details => Verbosity::All,
            Verbosity::All => Verbosity::Overview,
        }
    }

    /// Label matching the official TUI status-bar `chatDetail` text:
    /// `"Collapsed"` / `"Details"` / `"Expanded"`.
    pub fn label(self) -> &'static str {
        match self {
            Verbosity::Overview => "Collapsed",
            Verbosity::Details => "Details",
            Verbosity::All => "Expanded",
        }
    }

    /// Whether thinking blocks should be rendered at all.
    /// (`Overview` hides thinking blocks; `Details` and `All` show them.)
    pub fn show_thinking(self) -> bool {
        !matches!(self, Verbosity::Overview)
    }

    /// Whether thinking blocks should start expanded by default.
    /// (`Overview` false; `Details` / `All` true. Users can still toggle each
    /// card manually to override the default.)
    pub fn thinking_default_open(self) -> bool {
        !matches!(self, Verbosity::Overview)
    }

    /// Whether edit diff cards should start expanded by default.
    pub fn diff_default_expanded(self) -> bool {
        !matches!(self, Verbosity::Overview)
    }

    /// Whether internal tool detail blocks should be shown.
    /// (`Details` and `All` true, `Overview` false.)
    pub fn show_internal_tools(self) -> bool {
        matches!(self, Verbosity::Details | Verbosity::All)
    }

    /// Whether ordinary tool output bodies should be expanded by default.
    /// In the TUI, ordinary tool output stays folded in `Details` and only
    /// expands in `All`.
    pub fn tool_output_default_expanded(self) -> bool {
        matches!(self, Verbosity::All)
    }

    /// Whether raw tool arguments / parameters and full logs should be shown.
    pub fn expand_tool_details(self) -> bool {
        matches!(self, Verbosity::All)
    }

    /// Whether raw metadata blocks should be shown.
    pub fn show_metadata(self) -> bool {
        matches!(self, Verbosity::All)
    }

    /// Parse TUI `chatDetail` or label strings back into a verbosity level.
    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "overview" | "collapsed" | "compact" => Some(Verbosity::Overview),
            "details" | "normal" | "detailed" => Some(Verbosity::Details),
            "all" | "expanded" | "full" => Some(Verbosity::All),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_chat_detail_cycle_and_flags() {
        let mut v = Verbosity::Overview;
        assert_eq!(v.label(), "Collapsed");
        assert!(!v.show_thinking());
        assert!(!v.thinking_default_open());
        assert!(!v.diff_default_expanded());
        assert!(!v.show_internal_tools());

        v = v.next();
        assert_eq!(v, Verbosity::Details);
        assert_eq!(v.label(), "Details");
        assert!(v.show_thinking());
        assert!(v.thinking_default_open());
        assert!(v.diff_default_expanded());
        assert!(v.show_internal_tools());
        assert!(!v.tool_output_default_expanded());

        v = v.next();
        assert_eq!(v, Verbosity::All);
        assert_eq!(v.label(), "Expanded");
        assert!(v.expand_tool_details() && v.tool_output_default_expanded() && v.show_metadata());

        assert_eq!(v.next(), Verbosity::Overview);
        assert_eq!(Verbosity::default(), Verbosity::Details);
        for level in Verbosity::ALL {
            assert_eq!(Verbosity::from_label(level.label()), Some(level));
        }
    }
}
