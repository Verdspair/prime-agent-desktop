//! Rich variable hover card rendered as an independent GPUI component inside `AnyTooltip`.
//!
//! Designed after Linear / VS Code hover cards, adapted to Prime Agent's compact style:
//! - Fixed `max_w` (420px) with pre-wrapped / hard-chunked monospace lines so long
//!   unbroken repr strings (base64, URLs, hashes, CJK) never overflow horizontally.
//! - Header: variable name + compact type pill + right-aligned structure summary (`len=...`).
//! - Body: multi-line preview with dict/list item splitting, bracket/indent preservation,
//!   and a hard cap on rendered lines (`MAX_BODY_LINES`) with a truncation footer row.
//! - Footer: context hint (if available) and a muted click-to-inspect hint.
use gpui_kit::{
    div, prelude::*, px, AnyElement, FontWeight, Hsla, Render, Window,
};
use crate::theme::ThemePalette;
pub const CARD_MAX_W: f32 = 420.0;
pub const CARD_MIN_W: f32 = 220.0;
/// Conservative char budget per line for `Maple Mono NF CN` at 11.5px inside 420px minus
/// 20px horizontal padding (68 * ~7.2px = ~490px for wide CJK? CJK glyphs are ~11.5px wide,
/// so the chunker measures display columns: ASCII=1, CJK/wide=2 -> <=136 cols).
pub const BODY_WRAP_COLS: usize = 96;
pub const HEADER_NAME_MAX_CHARS: usize = 48;
pub const TYPE_BADGE_MAX_CHARS: usize = 22;
pub const MAX_BODY_LINES: usize = 14;
pub const MAX_INPUT_CHARS: usize = 16_000;
const MONO_FONT: &str = "Maple Mono NF CN";
/// Payload rendered by [`VarHoverCardView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VarHoverData {
    pub name: String,
    pub type_label: String,
    pub repr_preview: String,
    pub context_hint: Option<String>,
}
impl VarHoverData {
    #[allow(dead_code)]
    pub fn new(
        name: impl Into<String>,
        type_label: impl Into<String>,
        repr_preview: impl Into<String>,
        context_hint: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            type_label: type_label.into(),
            repr_preview: repr_preview.into(),
            context_hint,
        }
    }
    /// Parse legacy single/multi-line `tip_text` produced by `VarSummary::tooltip_text`.
    pub fn from_tip_text(tip_text: &str) -> Self {
        Self::from_tip_text_with_name(tip_text, "")
    }
    /// Same as [`Self::from_tip_text`], preferring the caller's authoritative variable name
    /// so `tip_text` values like `foo | click to inspect live value` or loading placeholders
    /// still show `foo` in the header.
    pub fn from_tip_text_with_name(tip_text: &str, fallback_name: &str) -> Self {
        let clean = tip_text.replace("\r\n", "\n").replace('\r', "\n");
        let mut context_hint = None;
        let mut body_lines = Vec::new();
        for line in clean.lines() {
            let trimmed = line.trim_start();
            if let Some(hint) = trimmed.strip_prefix("Source:") {
                let h = hint.trim();
                if !h.is_empty() {
                    context_hint = Some(truncate_chars(h, 120));
                }
            } else if !line.trim().is_empty() {
                body_lines.push(line);
            }
        }
        let mut name = fallback_name.trim().to_string();
        let mut type_label = String::new();
        let preview;
        let first = body_lines.first().copied().unwrap_or("").trim();
        if let Some((lhs, rhs)) = split_header_first_line(first) {
            if name.is_empty() {
                name = lhs.0;
            }
            type_label = lhs.1;
            let mut p = rhs;
            if body_lines.len() > 1 {
                let rest: Vec<&str> = body_lines[1..].iter().map(|s| *s).collect();
                p.push('\n');
                p.push_str(&rest.join("\n"));
            }
            preview = clean_placeholder_value(&p);
        } else {
            if let Some((before_bar, _)) = first.split_once('|') {
                if name.is_empty() {
                    name = before_bar.trim().to_string();
                }
            } else if name.is_empty() {
                name = first.to_string();
            }
            // Surface loading / value-less message in the body so the card body is never blank.
            preview = if first.is_empty() {
                "(value loading... click to inspect live value)".to_string()
            } else {
                first.to_string()
            };
        }
        if name.is_empty() {
            name = if fallback_name.trim().is_empty() { "variable".to_string() } else { fallback_name.trim().to_string() };
        }
        if type_label.trim().is_empty() {
            type_label = infer_type_from_preview(&preview).to_string();
        }
        Self {
            name: truncate_chars(&name, HEADER_NAME_MAX_CHARS),
            type_label: truncate_chars(type_label.trim(), TYPE_BADGE_MAX_CHARS),
            repr_preview: if preview.chars().count() > MAX_INPUT_CHARS {
                truncate_chars(&preview, MAX_INPUT_CHARS)
            } else {
                preview
            },
            context_hint,
        }
    }
}
/// Returns `((name, type), preview)` for a first line like `foo: dict = {...}`.
/// Handles `name (value loading...)`, `name (click to inspect...)`, `name: type (value preview not loaded...)`.
fn split_header_first_line(first: &str) -> Option<((String, String), String)> {
    if first.is_empty() {
        return None;
    }
    if let Some(colon) = first.find(':') {
        let lhs_name = first[..colon].trim();
        let after_colon = first[colon + 1..].trim_start();
        if !lhs_name.is_empty()
            && lhs_name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '[' || c == ']' || c == '\'' || c == '"')
        {
            if let Some(eq_idx) = find_top_level_assign(after_colon) {
                let ty = after_colon[..eq_idx].trim();
                let val = after_colon[eq_idx + 1..].trim_start();
                if !ty.is_empty() {
                    return Some(((lhs_name.to_string(), ty.to_string()), val.to_string()));
                }
            }
            // `name: type (value preview not loaded; click to inspect)` -> no value part
            if let Some(open) = after_colon.find(" (") {
                let ty = after_colon[..open].trim();
                if !ty.is_empty() {
                    return Some(((lhs_name.to_string(), ty.to_string()), after_colon[open..].trim().to_string()));
                }
            }
            // `name: type` with nothing after
            let ty = after_colon.split_whitespace().next().unwrap_or("");
            if !ty.is_empty() && !ty.starts_with('(') {
                return Some(((lhs_name.to_string(), ty.to_string()), String::new()));
            }
        }
    }
    // `foo (click to inspect live value)` or `foo (value loading... click to inspect live value)`
    if let Some(open) = first.find(" (") {
        let lhs_name = first[..open].trim();
        if !lhs_name.is_empty() && !lhs_name.contains(' ') {
            return Some(((lhs_name.to_string(), String::new()), first[open..].trim().to_string()));
        }
    }
    None
}
fn clean_placeholder_value(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("(value preview not loaded") || t.starts_with("(click to inspect live value)") {
        String::new()
    } else {
        raw.to_string()
    }
}
/// Find the first ` = ` separator that sits outside quotes and brackets, so strings like
/// `{'a': 1}` or `a == b` in the value never break parsing of `type = value`.
fn find_top_level_assign(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'=' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                i += 2;
                continue;
            }
            b'=' if depth == 0 && (i == 0 || bytes[i - 1] != b'<' && bytes[i - 1] != b'>' && bytes[i - 1] != b'!') => {
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}
fn infer_type_from_preview(preview: &str) -> &'static str {
    let t = preview.trim_start();
    if t.starts_with('(') && t.contains("click to inspect") {
        return "object";
    }
    if t.starts_with('{') {
        "dict"
    } else if t.starts_with('[') {
        "list"
    } else if t.starts_with('(') {
        "tuple"
    } else if t.starts_with('"') || t.starts_with('\'') {
        "str"
    } else if t == "True" || t == "False" {
        "bool"
    } else if t.parse::<i64>().is_ok() {
        "int"
    } else if t.parse::<f64>().is_ok() {
        "float"
    } else {
        "object"
    }
}
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}
/// Approximate terminal display columns: CJK / fullwidth glyphs take 2 columns.
pub(crate) fn display_cols(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}
fn char_display_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x1100 {
        1
    } else if (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE30..=0xFE4F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x1F300..=0x1FAFF).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u)
    {
        2
    } else {
        1
    }
}
/// Split a logical line into chunks whose display width never exceeds `max_cols`.
/// Also breaks at spaces near the limit (soft wrap) and hard-chunks long unbroken tokens.
/// Preserves indentation on every continuation line. Pure UTF-8 char iteration (never slices mid-char).
pub fn wrap_line_cols(line: &str, max_cols: usize) -> Vec<String> {
    let max_cols = max_cols.max(8);
    let expanded = line.replace('\t', "    ");
    if expanded.trim().is_empty() {
        return vec![String::new()];
    }
    // Strip trailing spaces so wrapped rows do not end with invisible trailing runs.
    let trimmed_right = expanded.trim_end_matches(' ').to_string();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_cols = 0usize;
    let mut last_space_idx_in_out: Option<usize> = None;
    // Compute leading indent prefix so hard-wrapped chunks align nicely (capped at max_cols/2).
    let indent_str: String = trimmed_right.chars().take_while(|c| *c == ' ').collect();
    let indent_cols = display_cols(&indent_str).min(max_cols / 2);
    let indent: String = " ".repeat(indent_cols);
    let mut chars = trimmed_right.chars().peekable();
    let mut idx_in_line = 0usize;
    while let Some(c) = chars.next() {
        let w = char_display_width(c);
        // Handle soft break at a space when current line already has content and next word won't fit.
        if c == ' ' && current_cols > indent_cols && current_cols >= max_cols.saturating_mul(3) / 4 {
            // Peek next word width
            let next_word: String = chars.clone().take_while(|&n| n != ' ').collect();
            let nw = display_cols(&next_word);
            if nw > 0 && nw <= max_cols && current_cols + w + nw > max_cols {
                out.push(current.trim_end().to_string());
                current = indent.clone();
                current_cols = indent_cols;
                idx_in_line += 1;
                continue;
            }
        }
        if current_cols + w > max_cols {
            out.push(current.trim_end().to_string());
            current = indent.clone();
            current_cols = indent_cols;
            if c == ' ' {
                idx_in_line += 1;
                continue;
            }
        }
        if c == ' ' && current_cols == indent_cols && out.is_empty() && indent_cols > 0 {
            // Leading indent handled by `indent` when wrapping; keep original leading spaces on first line.
        }
        current.push(c);
        current_cols += w;
        last_space_idx_in_out = None;
        idx_in_line += 1;
    }
    let _ = (last_space_idx_in_out, idx_in_line);
    if !current.is_empty() {
        out.push(current.trim_end().to_string());
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}
/// Split top-level commas inside `{...}`, `[...]`, or `(...)` so long dict/list/tuple reprs
/// display one item per line instead of a single unreadable run. Returns None when not applicable.
pub fn split_collection_items(preview: &str) -> Option<Vec<String>> {
    let t = preview.trim();
    if t.len() < 2 {
        return None;
    }
    let (open, close) = match (t.as_bytes()[0], t.as_bytes()[t.len() - 1]) {
        (b'{', b'}') => ("{", "}"),
        (b'[', b']') => ("[", "]"),
        (b'(', b')') => ("(", ")"),
        _ => return None,
    };
    let inner = &t[open.len()..t.len() - close.len()];
    if inner.trim().is_empty() {
        return Some(vec![format!("{open}{close}")]);
    }
    let mut items: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if let Some(q) = quote {
            buf.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                buf.push(ch);
            }
            '(' | '[' | '{' => {
                depth += 1;
                buf.push(ch);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                buf.push(ch);
            }
            ',' if depth == 0 => {
                let piece = buf.trim();
                if !piece.is_empty() {
                    items.push(piece.to_string());
                }
                buf.clear();
            }
            _ => buf.push(ch),
        }
    }
    let tail = buf.trim();
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    if items.len() <= 1 {
        return None;
    }
    let mut out = Vec::with_capacity(items.len() + 2);
    out.push(open.to_string());
    for item in items {
        out.push(format!("  {},", item));
    }
    out.push(close.to_string());
    Some(out)
}
/// Structure hint for the right side of the header: `len=5`, or `N items`.
pub fn structure_hint(type_label: &str, preview: &str) -> Option<String> {
    let t = preview.trim();
    if t.len() >= 2 {
        let b = t.as_bytes();
        let pair = (b[0], b[b.len() - 1]);
        let kind_ok = matches!(pair, (b'{', b'}') | (b'[', b']') | (b'(', b')'));
        if kind_ok {
            if b[0] == b'{' || b[0] == b'[' || b[0] == b'(' {
                let inner = &t[1..t.len() - 1];
                if inner.trim().is_empty() {
                    return Some("empty".to_string());
                }
                if let Some(items) = split_collection_items(t) {
                    let count = items.len().saturating_sub(2);
                    return Some(format!("{} item{}", count, if count == 1 { "" } else { "s" }));
                }
            }
        }
    }
    let tl = type_label.to_ascii_lowercase();
    if (tl.contains("str") || tl.contains("bytes") || tl.contains("ndarray") || tl.contains("dataframe")) && t.chars().count() >= 40 {
        Some(format!("{} chars", t.chars().count()))
    } else {
        None
    }
}
/// Build the capped, pre-wrapped lines for the body region.
/// Returns `(lines_to_render, omitted_line_count)`.
pub fn build_body_lines(preview: &str, max_cols: usize, max_lines: usize) -> (Vec<String>, usize) {
    let clean = preview.replace("\r\n", "\n").replace('\r', "\n");
    let clean: String = if clean.chars().count() > MAX_INPUT_CHARS {
        truncate_chars(&clean, MAX_INPUT_CHARS)
    } else {
        clean
    };
    let logical: Vec<String> = if let Some(items) = split_collection_items(&clean) {
        // Only split if the raw single-line preview was wide enough to need it.
        if display_cols(clean.trim()) > max_cols {
            items
        } else {
            clean.lines().map(|s| s.to_string()).collect()
        }
    } else {
        clean.lines().map(|s| s.to_string()).collect()
    };
    let mut wrapped = Vec::new();
    for line in &logical {
        for w in wrap_line_cols(line, max_cols) {
            wrapped.push(w);
        }
    }
    if wrapped.is_empty() {
        wrapped.push("(empty preview)".to_string());
    }
    if wrapped.len() > max_lines {
        let omitted = wrapped.len() - max_lines;
        wrapped.truncate(max_lines);
        (wrapped, omitted)
    } else {
        (wrapped, 0)
    }
}
pub struct VarHoverCardView {
    pub data: VarHoverData,
    pub palette: ThemePalette,
}
impl VarHoverCardView {
    pub fn new(data: VarHoverData, palette: ThemePalette) -> Self {
        Self { data, palette }
    }
    fn render_body(&self, p: &ThemePalette) -> Vec<AnyElement> {
        let (lines, omitted) = build_body_lines(&self.data.repr_preview, BODY_WRAP_COLS, MAX_BODY_LINES);
        let is_placeholder = lines.len() == 1 && lines[0].starts_with('(');
        let body_color = if is_placeholder { p.c(&p.text_muted) } else { p.c(&p.text_primary) };
        let mut out: Vec<AnyElement> = Vec::with_capacity(lines.len() + 2);
        for line in lines {
            // Color hint: keys/strings slightly tinted in multi-item dicts, values primary.
            out.push(
                div()
                    .w_full()
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .whitespace_normal()
                    .text_color(body_color)
                    .child(if line.is_empty() { " ".to_string() } else { line })
                    .into_any_element(),
            );
        }
        if omitted > 0 {
            out.push(
                div()
                    .w_full()
                    .mt(px(2.))
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .text_color(p.c(&p.text_muted))
                    .child(format!("... ({} more lines, click to inspect full value)", omitted))
                    .into_any_element(),
            );
        }
        out
    }
}
impl Render for VarHoverCardView {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        let p = &self.palette;
        let bg = p.card_bg();
        let border = p.c(&p.border_strong);
        let name_color = p.c(&p.text_primary);
        let badge_bg = p.c(&p.bg_elevated);
        let badge_fg = badge_type_color(&self.data.type_label, p);
        let muted = p.c(&p.text_muted);
        let secondary = p.c(&p.text_secondary);
        let name_text = self.data.name.clone();
        let type_text = if self.data.type_label.trim().is_empty() { "object".to_string() } else { self.data.type_label.clone() };
        let hint = structure_hint(&type_text, &self.data.repr_preview);
        let context_hint = self.data.context_hint.clone().filter(|h| !h.trim().is_empty());
        let mut card = div()
            .id("var-hover-card-root")
            .min_w(px(CARD_MIN_W))
            .max_w(px(CARD_MAX_W))
            .overflow_hidden()
            .rounded(px(8.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow_2xl()
            .flex()
            .flex_col()
            .font_family(MONO_FONT);
        #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
        {
            card = card.debug_selector(|| "var-hover-card-root".to_string());
        }
        // Header: name + type pill on left; structure summary on right.
        let header_left = div()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(7.))
            .child(
                div()
                    .max_w(px(270.))
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(12.5))
                    .text_color(name_color)
                    .child(name_text),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(badge_bg)
                    .text_size(px(10.5))
                    .line_height(px(14.))
                    .text_color(badge_fg)
                    .child(type_text.clone()),
            );
        let mut header = div()
            .w_full()
            .px(px(10.))
            .pt(px(8.))
            .pb(px(7.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(header_left);
        if let Some(h) = hint {
            header = header.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(muted)
                    .child(h),
            );
        }
        card = card.child(header);
        // Divider
        card = card.child(div().w_full().h(px(1.)).bg(p.c(&p.border_subtle)));
        // Body value section (max height capped by MAX_BODY_LINES * line_height)
        let body_container = div()
            .w_full()
            .max_h(px(MAX_BODY_LINES as f32 * 17.0 + 22.0))
            .overflow_hidden()
            .px(px(10.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(1.))
            .children(self.render_body(p));
        card = card.child(body_container);
        // Footer: context hint (if present) + click-to-inspect hint
        let mut footer = div()
            .w_full()
            .px(px(10.))
            .pb(px(7.))
            .flex()
            .flex_col()
            .gap(px(2.));
        if let Some(ch) = context_hint {
            footer = footer.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(10.))
                    .text_color(secondary)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("Source: {}", truncate_chars(&ch, 90))),
            );
        }
        footer = footer.child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_size(px(10.5))
                .text_color(muted)
                .child("Click to inspect in panel"),
        );
        card.child(footer)
    }
}
fn badge_type_color(type_name: &str, p: &ThemePalette) -> Hsla {
    let t = type_name.to_ascii_lowercase();
    if t.starts_with("dict") || t.starts_with("map") {
        p.c(&p.code_kw)
    } else if t.starts_with("list") || t.starts_with("tuple") || t.starts_with("set") {
        p.c(&p.agent_msg)
    } else if t.starts_with("int") || t.starts_with("float") || t.starts_with("bool") || t.contains("ndarray") {
        p.c(&p.sibling)
    } else if t.starts_with("str") || t == "bytes" {
        p.c(&p.code_str)
    } else if t.starts_with("module") || t.contains("function") {
        p.c(&p.text_muted)
    } else {
        p.c(&p.accent)
    }
}
/// Fallback palette used when neither `MAIN_APP` nor `ThemeRegistry` is initialized (e.g. unit tests).
pub fn default_test_palette(cx: &gpui_kit::App) -> ThemePalette {
    if cx.has_global::<crate::ThemeRegistry>() {
        if let Some(p) = crate::ThemeRegistry::preset_list(cx).into_iter().next() {
            return p;
        }
    }
    for (key, content) in crate::bundled_assets_vec().iter() {
        if key.starts_with("themes/") && key.ends_with(".json") {
            if let Some(p) = crate::icons::load_theme_json(content) {
                return p;
            }
        }
    }
    serde_json::from_value(serde_json::json!({
        "name": "fallback", "bg_window": "#1e1e1e", "bg_sidebar": "#1e1e1e", "bg_base": "#181818",
        "bg_card": "#242424", "bg_elevated": "#2a2a2a", "bg_input": "#1e1e1e", "bg_hover": "#2e2e2e",
        "bg_active": "#333333", "bg_selected": "#334455", "border_subtle": "#333333", "border_strong": "#555555",
        "border_focus": "#55bfd1", "text_primary": "#e0e0e0", "text_secondary": "#bbbbbb", "text_muted": "#888888",
        "text_faint": "#666666", "accent": "#55bfd1", "accent_soft": "#223a40", "agent_msg": "#55bfd1",
        "agent_msg_bg": "#242424", "sibling": "#55bfd1", "sibling_bg": "#242424", "success": "#99cda3",
        "warning": "#eab866", "error": "#e06c75", "running": "#eab866", "idle": "#888888",
        "diff_add_bg": "#1d3a2a", "diff_add_text": "#99cda3", "diff_del_bg": "#3a1d1d", "diff_del_text": "#e06c75",
        "code_bg": "#1b1b1b", "code_kw": "#b2a4f1", "code_str": "#99cda3", "code_fn": "#7acae9",
        "code_num": "#f1b77e", "code_comment": "#808283"
    })).expect("valid fallback palette")
}

#[cfg(test)]
mod structure_hint_regression_tests {
    use super::structure_hint;

    #[test]
    fn structure_hint_matches_dataframe_case_insensitively() {
        let long_df = "col_a  col_b  col_c  col_d  col_e  col_f  col_g  col_h";
        assert!(structure_hint("DataFrame", long_df).is_some());
        assert!(structure_hint("pandas.core.frame.DataFrame", long_df).is_some());
    }
}
