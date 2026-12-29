//! Shell-style prompt input history navigation for the composer (Up/Down arrows).
//!
//! History entries are sourced from the conversation's `Block::UserText` blocks so
//! reopened sessions and restored `.jsonl` history are immediately navigable.
//! While browsing history we preserve the user's in-progress draft and restore it
//! when navigating back past the newest entry or pressing Escape.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::mock::Block;

#[derive(Clone, Debug)]
pub(crate) struct HistoryBrowseState {
    /// Index into the history vector (0 = oldest, len-1 = newest).
    pub cursor_idx: usize,
    /// Text typed by the user right before entering history mode.
    pub draft_before: String,
    /// Exact text most recently written into the Textarea by history navigation.
    pub last_applied_text: String,
    pub total_len: usize,
}

thread_local! {
    static HISTORY_BROWSE: RefCell<HashMap<String, HistoryBrowseState>> = RefCell::new(HashMap::new());
}

/// Extract ordered user prompt texts from session blocks, trimming empty/whitespace-only
/// prompts and collapsing adjacent duplicates (common after steer/retry or daemon replay).
pub(crate) fn history_entries_from_blocks(blocks: &[Block]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in blocks {
        if let Block::UserText { text, .. } = b {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if out.last().map(|prev| prev == text).unwrap_or(false) {
                continue;
            }
            out.push(text.clone());
        }
    }
    out
}

/// Active history status `(cursor_idx + 1, total_len)` for display, if browsing.
pub(crate) fn active_history_status(leaf_id: &str) -> Option<(usize, usize)> {
    HISTORY_BROWSE.with(|m| m.borrow().get(leaf_id).map(|st| (st.cursor_idx, st.total_len)))
}

#[allow(dead_code)]
pub(crate) fn is_browsing_history(leaf_id: &str) -> bool {
    HISTORY_BROWSE.with(|m| m.borrow().contains_key(leaf_id))
}

pub(crate) fn clear_history_browse(leaf_id: &str) {
    HISTORY_BROWSE.with(|m| {
        m.borrow_mut().remove(leaf_id);
    });
}

/// Called on `InputEvent::Change`. Returns `true` if this change came from user typing
/// (as opposed to programmatic `set_value` during history navigation), in which case
/// history browsing mode is exited so subsequent arrows behave normally.
pub(crate) fn note_text_changed(leaf_id: &str, new_text: &str) -> bool {
    HISTORY_BROWSE.with(|m| {
        let mut map = m.borrow_mut();
        if let Some(st) = map.get(leaf_id) {
            if st.last_applied_text != new_text {
                map.remove(leaf_id);
                return true;
            }
        }
        false
    })
}

/// Handle an Up-arrow request. Returns `Some((text_to_set, new_cursor_idx))` if history
/// navigation handled it, or `None` if the caller should let normal cursor movement run.
pub(crate) fn history_step_up(
    leaf_id: &str,
    entries: &[String],
    current_text: &str,
    cursor_at_first_line: bool,
) -> Option<(String, usize)> {
    if entries.is_empty() {
        return None;
    }
    let prev_state = HISTORY_BROWSE.with(|m| m.borrow().get(leaf_id).cloned());
    match prev_state {
        Some(mut st) => {
            st.total_len = entries.len();
            // In history browsing mode: Up always moves to an older entry (clamped within bounds
            // even if `entries` shrank after a session switch or compaction).
            if st.cursor_idx >= entries.len() {
                st.cursor_idx = entries.len() - 1;
            } else if st.cursor_idx > 0 {
                st.cursor_idx -= 1;
            }
            let chosen = entries[st.cursor_idx].clone();
            st.last_applied_text = chosen.clone();
            let out = (chosen, st.cursor_idx);
            HISTORY_BROWSE.with(|m| {
                m.borrow_mut().insert(leaf_id.to_string(), st);
            });
            Some(out)
        }
        None => {
            if !cursor_at_first_line {
                return None;
            }
            let idx = entries.len() - 1;
            let chosen = entries[idx].clone();
            // If draft equals the newest history entry, do not redundantly browse nothing:
            // allow stepping up from newest directly on the next press (or start one step above if desired).
            let st = HistoryBrowseState {
                cursor_idx: idx,
                draft_before: current_text.to_string(),
                last_applied_text: chosen.clone(),
                total_len: entries.len(),
            };
            HISTORY_BROWSE.with(|m| {
                m.borrow_mut().insert(leaf_id.to_string(), st);
            });
            Some((chosen, idx))
        }
    }
}

/// Handle a Down-arrow request. Only intercepts when already browsing history.
/// Returns `Some((text_to_set, exited_history))`: when the user moves below the newest
/// history entry, returns the preserved draft and exits browsing mode.
pub(crate) fn history_step_down(leaf_id: &str, entries: &[String]) -> Option<(String, bool)> {
    let prev_state = HISTORY_BROWSE.with(|m| m.borrow().get(leaf_id).cloned())?;
    if entries.is_empty() {
        clear_history_browse(leaf_id);
        return Some((prev_state.draft_before, true));
    }
    let next_idx = prev_state.cursor_idx.saturating_add(1);
    if next_idx < entries.len() {
        let chosen = entries[next_idx].clone();
        HISTORY_BROWSE.with(|m| {
            let mut map = m.borrow_mut();
            if let Some(st) = map.get_mut(leaf_id) {
                st.cursor_idx = next_idx;
                st.total_len = entries.len();
                st.last_applied_text = chosen.clone();
            }
        });
        Some((chosen, false))
    } else {
        // Moved past the newest entry: restore the user's pre-browse draft and exit.
        let draft = prev_state.draft_before;
        clear_history_browse(leaf_id);
        Some((draft, true))
    }
}

/// Cancel history browsing via Escape, returning the draft to restore if browsing.
pub(crate) fn cancel_history_browse(leaf_id: &str) -> Option<String> {
    HISTORY_BROWSE.with(|m| m.borrow_mut().remove(leaf_id).map(|st| st.draft_before))
}

/// Compute whether a text cursor offset (UTF-8 byte index) is on the first line.
pub(crate) fn cursor_is_on_first_line(text: &str, cursor_byte_offset: usize) -> bool {
    let mut clamped = cursor_byte_offset.min(text.len());
    // Floor to the nearest valid UTF-8 char boundary so mid-codepoint offsets on later lines
    // still accurately detect preceding newlines without panicking.
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    !text[..clamped].contains('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(texts: &[&str]) -> Vec<Block> {
        texts.iter().map(|t| Block::UserText { text: t.to_string(), time: "12:00".into() }).collect()
    }

    #[test]
    fn history_extraction_skips_blank_and_adjacent_duplicates() {
        let b = blocks(&["first prompt", "   ", "first prompt", "second\nprompt", "third"]);
        let h = history_entries_from_blocks(&b);
        assert_eq!(h, vec!["first prompt", "second\nprompt", "third"]);
    }

    #[test]
    fn history_navigation_roundtrip_restores_draft() {
        let entries = vec!["cmd one".to_string(), "cmd two".to_string(), "cmd three".to_string()];
        let leaf = "test-leaf-history-roundtrip";
        clear_history_browse(leaf);

        // Press Up from draft "draft text" -> newest "cmd three"
        let (t1, idx1) = history_step_up(leaf, &entries, "draft text", true).unwrap();
        assert_eq!(t1, "cmd three");
        assert_eq!(idx1, 2);
        assert!(is_browsing_history(leaf));

        // Up again -> "cmd two", then oldest "cmd one", then clamps at oldest
        assert_eq!(history_step_up(leaf, &entries, &t1, true).unwrap().0, "cmd two");
        assert_eq!(history_step_up(leaf, &entries, "", true).unwrap().0, "cmd one");
        assert_eq!(history_step_up(leaf, &entries, "", true).unwrap().0, "cmd one");

        // Down -> newer entries, and past newest restores "draft text" and exits
        assert_eq!(history_step_down(leaf, &entries).unwrap(), ("cmd two".to_string(), false));
        assert_eq!(history_step_down(leaf, &entries).unwrap(), ("cmd three".to_string(), false));
        assert_eq!(history_step_down(leaf, &entries).unwrap(), ("draft text".to_string(), true));
        assert!(!is_browsing_history(leaf));
        // Once exited, Down is no longer intercepted
        assert_eq!(history_step_down(leaf, &entries), None);
        clear_history_browse(leaf);
    }

    #[test]
    fn multiline_cursor_not_on_first_line_moves_cursor_instead_of_history() {
        let entries = vec!["cmd one".to_string()];
        let leaf = "test-leaf-multiline-guard";
        clear_history_browse(leaf);
        let text = "line one\nline two";
        assert!(cursor_is_on_first_line(text, 4));
        assert!(!cursor_is_on_first_line(text, 12));
        assert!(history_step_up(leaf, &entries, text, false).is_none());
        assert!(!is_browsing_history(leaf));
        assert!(history_step_up(leaf, &entries, text, true).is_some());
        clear_history_browse(leaf);
    }

    #[test]
    fn manual_typing_and_escape_cancel_history() {
        let entries = vec!["cmd one".to_string(), "cmd two".to_string()];
        let leaf = "test-leaf-cancel";
        clear_history_browse(leaf);
        let (t, _) = history_step_up(leaf, &entries, "my draft", true).unwrap();
        // Programmatic set_value notification should NOT exit history
        assert!(!note_text_changed(leaf, &t));
        assert!(is_browsing_history(leaf));

        // Escape restores draft
        assert_eq!(cancel_history_browse(leaf), Some("my draft".to_string()));
        assert!(!is_browsing_history(leaf));

        // Enter history again and simulate user typing -> exits browsing
        let _ = history_step_up(leaf, &entries, "other draft", true).unwrap();
        assert!(note_text_changed(leaf, "edited prompt"));
        assert!(!is_browsing_history(leaf));
    }

    #[test]
    fn cursor_offset_on_utf8_boundary_never_panics() {
        let text = "中文测试\nabc";
        assert!(cursor_is_on_first_line(text, 3));
        assert!(cursor_is_on_first_line(text, 4)); // mid-codepoint -> safe fallback
        assert!(!cursor_is_on_first_line(text, 16)); // after newline
        assert!(!cursor_is_on_first_line(text, 999)); // past end clamps
    }

    #[test]
    fn history_step_up_clamps_when_entries_shrink() {
        let leaf = "test-leaf-shrink";
        clear_history_browse(leaf);
        let big: Vec<String> = (0..6).map(|i| format!("msg-{i}")).collect();
        let (t1, idx1) = history_step_up(leaf, &big, "draft", true).unwrap();
        assert_eq!(t1, "msg-5");
        assert_eq!(idx1, 5);
        // Simulate session compaction shrinking entries to 2 items.
        let small = vec!["only-0".to_string(), "only-1".to_string()];
        let (t2, idx2) = history_step_up(leaf, &small, "", true).unwrap();
        assert_eq!(idx2, 1);
        assert_eq!(t2, "only-1");
        clear_history_browse(leaf);
    }

    #[test]
    fn cursor_first_line_handles_mid_utf8_codepoint_offsets() {
        let text = "第一行\n第二行";
        let nl = text.find('\n').unwrap();
        // Mid-codepoint inside '第' on line 1 -> still first line
        assert!(cursor_is_on_first_line(text, 1));
        assert!(cursor_is_on_first_line(text, nl));
        // Mid-codepoint inside '第' on line 2 -> NOT first line!
        assert!(!cursor_is_on_first_line(text, nl + 2));
        assert!(!cursor_is_on_first_line(text, text.len() + 50));
    }
}
