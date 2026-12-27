//! Interactive variable tokens inside Python code cells: hover shows live value tooltip,

//! click opens an inline Value Peek card (type, value preview / image / dict summary, Inspect jump).

//! Also used for clickable persistent variable pills in the cell toolbar.



use gpui_kit::component::scroll::ScrollableElement;



use std::cell::RefCell;

use gpui_kit::{prelude::*, div, px, FontWeight, SharedString, Context, AnyElement};

use crate::theme::ThemePalette;

use crate::state::PrimeAgentApp;

use crate::icons::icon;



#[derive(Clone, Debug, Default)]

pub struct VariablePeekState {

    pub card_key: String,     // unique code cell card key owning this peek

    pub var_name: String,     // full variable name (or dotted path)

    pub session_idx: usize,   // agent index whose kernel namespace we inspect

}



thread_local! {

    static ACTIVE_PEEK: RefCell<Option<VariablePeekState>> = const { RefCell::new(None) };

}



pub fn active_peek() -> Option<VariablePeekState> {

    ACTIVE_PEEK.with(|s| s.borrow().clone())

}



pub fn set_active_peek(peek: Option<VariablePeekState>) {

    ACTIVE_PEEK.with(|s| *s.borrow_mut() = peek);

}



thread_local! {

    static PEEK_VARS_SNAPSHOT: std::cell::RefCell<(usize, Vec<crate::mock::VarNode>, Option<serde_json::Value>)> = const { std::cell::RefCell::new((0, Vec::new(), None)) };

}



/// Called from the non-render bridge timer pump (outside entity render borrow) to refresh live variable snapshots for peek cards.

thread_local! {

    static HOVER_SESSION_IDX: std::cell::RefCell<Option<usize>> = const { std::cell::RefCell::new(None) };

}



pub fn set_inline_hover_session(agent_idx: Option<usize>) {

    HOVER_SESSION_IDX.with(|s| *s.borrow_mut() = agent_idx);

}



pub fn update_peek_snapshot(app: &crate::state::PrimeAgentApp) {

    let target = active_peek().map(|pk| pk.session_idx)

        .or_else(|| HOVER_SESSION_IDX.with(|s| s.borrow().clone()));

    if let Some(idx) = target {

        PEEK_VARS_SNAPSHOT.with(|s| {

            *s.borrow_mut() = (idx, app.vars_for_agent(idx).to_vec(), app.inspect_detail.clone());

        });

    }

}



pub fn close_variable_peek() {

    ACTIVE_PEEK.with(|s| *s.borrow_mut() = None);

}



/// Tokenize a Python source line preserving character order.

/// Returns (text, is_ident) segments; keywords and strings stay non-variable segments.

pub fn split_line_segments(line: &str) -> Vec<(String, bool)> {

    let mut out: Vec<(String, bool)> = Vec::new();

    let mut cur = String::new();

    let mut cur_ident = false;

    let mut in_str: Option<char> = None;

    let mut chars = line.chars().peekable();



    while let Some(ch) = chars.next() {

        if let Some(q) = in_str {

            cur.push(ch);

            if ch == '\\' {

                if let Some(n) = chars.next() { cur.push(n); }

            } else if ch == q {

                in_str = None;

            }

            continue;

        }

        if ch == '#' {

            // rest of line is comment

            cur.push(ch);

            for rest in chars.by_ref() { cur.push(rest); }

            break;

        }

        if ch == '"' || ch == '\'' {

            in_str = Some(ch);

            if cur_ident && is_identifier_str(&cur) { out.push((std::mem::take(&mut cur), true)); }

            else if !cur.is_empty() { out.push((std::mem::take(&mut cur), false)); }

            cur_ident = false;

            cur.push(ch);

            continue;

        }

        let is_id_char = ch.is_alphanumeric() || ch == '_';

        let this_ident = ch.is_alphabetic() || ch == '_';

        if cur.is_empty() {

            cur.push(ch);

            cur_ident = this_ident;

        } else if is_id_char && (cur_ident == this_ident) {

            cur.push(ch);

        } else {

            out.push((std::mem::take(&mut cur), cur_ident && is_identifier_str(&cur)));

            cur.push(ch);

            cur_ident = this_ident;

        }

    }

    if !cur.is_empty() {

        out.push((cur, cur_ident));

    }

    // Merge adjacent non-ident chunks for fewer elements

    let mut merged: Vec<(String, bool)> = Vec::new();

    for (s, id) in out {

        if let Some(last) = merged.last_mut() {

            if last.1 == id { last.0.push_str(&s); continue; }

        }

        merged.push((s, id));

    }

    merged

}



fn is_identifier_str(s: &str) -> bool {

    let mut chars = s.chars();

    let Some(first) = chars.next() else { return false; };

    if !(first.is_alphabetic() || first == '_') { return false; }

    chars.all(|c| c.is_alphanumeric() || c == '_')

}



fn is_python_keyword(word: &str) -> bool {

    matches!(word,

        "False" | "None" | "True" | "and" | "as" | "assert" | "async" | "await" | "break" |

        "class" | "continue" | "def" | "del" | "elif" | "else" | "except" | "finally" | "for" |

        "from" | "global" | "if" | "import" | "in" | "is" | "lambda" | "nonlocal" | "not" | "or" |

        "pass" | "raise" | "return" | "try" | "while" | "with" | "yield" | "self")

}



fn lookup_var(app: &PrimeAgentApp, agent_idx: usize, name: &str) -> Option<crate::mock::VarNode> {

    let root = name.split('.').next().unwrap_or(name);

    app.vars_for_agent(agent_idx).iter().find(|v| v.name == root || v.name == name).cloned()

}



fn request_var_detail(this: &mut PrimeAgentApp, agent_idx: usize, var_name: &str, cx: &mut Context<PrimeAgentApp>) {

    this.inspect_state.selected_var = Some(var_name.to_string());

    this.request_inspect_detail_for(agent_idx, var_name.to_string(), cx);

}



/// Interactive variable token span inside a code line. Renders underline accent text,

/// hover highlight + tooltip with live type and value preview; click toggles inline value peek.

pub fn interactive_var_span(

    id_key: &str,

    var_name: &str,

    display_text: &str,

    agent_idx: usize,

    card_key: &str,

    base_color: gpui_kit::Hsla,

    hover_bg: gpui_kit::Hsla,

    badge_bg: gpui_kit::Hsla,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

) -> impl IntoElement {

    let info = active_peek();

    let is_active = info.as_ref().map(|s| s.card_key == card_key && s.var_name == var_name).unwrap_or(false);



    // Build tooltip string from live namespace value if available (looked up per render via app vars in caller;

    // here tooltip shows crisp variable name and action hint to avoid reading cx entity during render).

    let var_name_c = var_name.to_string();

    let card_key_c = card_key.to_string();

    let tip_str = PEEK_VARS_SNAPSHOT.with(|s| {

        let ref_vars = s.borrow(); let vars = &ref_vars.1;

        if let Some(v) = vars.iter().find(|v| v.name == var_name) {

            let prev: String = v.preview.chars().take(120).collect();

            format!("{}: {} = {}", var_name, v.type_name, prev)

        } else {

            format!("{} | click to inspect live value", var_name)

        }

    });



    div()

        .id(SharedString::from(format!("cvar-{}", id_key)))

        .cursor_pointer()

        .px(px(1.))

        .mx(px(0.5))

        .rounded(px(3.))

        .bg(if is_active { badge_bg } else { gpui_kit::Hsla { a: 0., ..badge_bg } })

        .text_color(if is_active { p.c(&p.accent) } else { base_color })

        .font_weight(FontWeight::MEDIUM)

        .hover(move |s| s.bg(hover_bg))

        .tooltip(crate::components::inspect::tooltip_for_var(tip_str))

        .on_click(cx.listener(move |this, ev, _window, cx| {

            use gpui_kit::InteractiveElement;

            if let gpui_kit::ClickEvent::Mouse(_) = &ev { cx.stop_propagation(); }

            let cur = active_peek();

            let already = cur.as_ref().map(|s| s.card_key == card_key_c && s.var_name == var_name_c).unwrap_or(false);

            if already {

                close_variable_peek();

            } else {

                set_active_peek(Some(VariablePeekState {

                    card_key: card_key_c.clone(),

                    var_name: var_name_c.clone(),

                    session_idx: agent_idx,

                }));

            }

            // Also refresh this variable's detail from the real kernel namespace

            request_var_detail(this, agent_idx, &var_name_c, cx);

            cx.notify();

        }))

        .child(display_text.to_string())

}



/// Inline peek card rendered directly beneath the code cell when a variable is clicked.

/// Uses real namespace value from `app.vars_for_agent(agent_idx)` and `app.inspect_detail`.



pub fn render_variable_peek_snapshot(peek: &VariablePeekState, p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> AnyElement {

    let (_idx, vars, detail) = PEEK_VARS_SNAPSHOT.with(|s| s.borrow().clone());

    render_variable_peek_from_data(peek, &vars, detail.as_ref(), p, cx)

}



pub fn render_variable_peek_from_data(

    peek: &VariablePeekState,

    vars: &[crate::mock::VarNode],

    detail: Option<&serde_json::Value>,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    let root = peek.var_name.split('.').next().unwrap_or(&peek.var_name);

    let var = vars.iter().find(|v| v.name == root || v.name == peek.var_name).cloned();

    let detail = detail.cloned();



    let (ty_name, preview) = if let Some(ref v) = var {

        let t = if v.type_name.is_empty() { "--".to_string() } else { v.type_name.clone() };

        (t, v.preview.clone())

    } else {

        ("pending".to_string(), "Loading value from kernel...".to_string())

    };



    let detail_repr = detail.as_ref().and_then(|d| {

        // Only use detail if it matches the current variable name (avoid showing another variable's detail!)

        let dname = d.get("name").and_then(|x| x.as_str()).unwrap_or("");

        if dname == peek.var_name || dname == peek.var_name.split('.').next().unwrap_or("") {

            d.get("repr").and_then(|x| x.as_str())

                .or_else(|| d.get("reprPreview").and_then(|x| x.as_str()))

                .map(|s| s.to_string())

        } else { None }

    });

    let full_text = detail_repr.unwrap_or(preview);



    // Extract image path from detail if variable is an image

    let image_path = detail.as_ref().and_then(|d| {

        let is_img = d.get("isImage").and_then(|v| v.as_bool()).unwrap_or(false);

        if is_img {

            d.get("imagePath").and_then(|s| s.as_str()).map(|s| s.to_string()).or_else(|| {

                d.get("image").and_then(|im| im.get("path")).and_then(|p| p.as_str()).map(|s| s.to_string())

            })

        } else { None }

    });



    let accent = p.c(&p.accent);

    let agent_msg_col = p.c(&p.agent_msg);

    let target_idx = peek.session_idx;

    let var_name_c = peek.var_name.clone();

    let close_key_c = peek.card_key.clone();



    let mut card = div()

        .w_full()

        .rounded(px(6.))

        .bg(p.c(&p.bg_card))

        .border_1().border_color(p.c(&p.border_strong))

        .px_3().py_2p5()

        .flex().flex_col().gap_2()

        // Header row: icon + variable name + type badge + Inspect jump button + close

        .child(

            div().w_full().flex().items_center().gap_2()

                .child(icon("code", 12., agent_msg_col))

                .child(div().text_size(px(11.5)).font_family("Maple Mono NF CN").font_weight(FontWeight::SEMIBOLD).text_color(p.c(&p.text_primary)).child(peek.var_name.clone()))

                .child(

                    div().px(px(5.)).py(px(1.)).rounded(px(3.)).bg(p.c(&p.bg_hover))

                        .text_size(px(10.)).font_family("Maple Mono NF CN").text_color(accent)

                        .child(ty_name)

                )

                .child(div().flex_1())

                .child(

                    div().id(SharedString::from(format!("peek-goto-{}", close_key_c))).cursor_pointer()

                        .px_2().py(px(2.)).rounded(px(4.)).bg(p.c(&p.bg_hover))

                        .hover(|s| s.bg(p.c(&p.bg_active)))

                        .on_click(cx.listener(move |this, _, _, cx| {

                            close_variable_peek();

                            this.inspect_state.selected_var = Some(var_name_c.clone());

                            this.request_inspect_detail_for(target_idx, var_name_c.clone(), cx);

                            // Switch active tool tab of focused tool leaf to Inspect (0) and focus it if desired without rebinding conv

                            for (leaf_id, tab_idx) in this.leaf_tool_tabs.iter_mut() {

                                *tab_idx = 0;

                            }

                            this.leaf_tool_tabs.insert(format!("inspect-{}", target_idx), 0);

                            cx.notify();

                        }))

                        .child(icon("arrow-up-right", 12., p.c(&p.text_secondary)))

                )

                .child(

                    div().id(SharedString::from(format!("peek-close-{}", close_key_c))).cursor_pointer()

                        .px_1p5().py(px(2.)).rounded(px(4.)).bg(p.c(&p.bg_hover))

                        .hover(|s| s.bg(p.c(&p.bg_active)))

                        .on_click(cx.listener(|this, _, _, cx| {

                            close_variable_peek();

                            cx.notify();

                        }))

                        .child(icon("x", 12., p.c(&p.text_muted)))

                )

        );



    if let Some(ipath) = image_path {

        let pb = std::path::PathBuf::from(ipath);

        if pb.exists() {

            card = card.child(

                div().w_full().max_h(px(240.)).bg(p.c(&p.bg_base)).rounded(px(4.)).p_1().flex().items_center().justify_center()

                    .child(gpui_kit::img(pb).max_w_full().max_h(px(220.)).object_fit(gpui_kit::ObjectFit::Contain))

            );

        }

    }



    card = card.child(

        div().w_full().max_h(px(200.)).overflow_y_scrollbar()

            .rounded(px(4.)).bg(p.c(&p.bg_base)).p_2()

            .text_size(px(11.)).font_family("Maple Mono NF CN").line_height(px(16.)).text_color(p.c(&p.text_secondary))

            .child(full_text)

    );



    card.into_any_element()

}



/// Render a syntax-highlighted line where known persistent variable identifiers become

/// interactive spans with hover highlight and click-to-peek.

/// Non-variable segments keep full Python syntax coloring from `cards::python_highlight_spans`.

pub fn interactive_code_line(

    line_idx: usize,

    line: &str,

    persistent_vars: &[String],

    session_idx: usize,

    card_key: &str,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    let segments = split_line_segments(line);

    let normal_col = p.c(&p.text_primary);

    let kw_col = p.c(&p.code_kw);

    let str_col = p.c(&p.code_str);

    let num_col = p.c(&p.code_num);

    let comment_col = p.c(&p.code_comment);

    let fn_col = p.c(&p.code_fn);

    let agent_col = p.c(&p.agent_msg);

    let hover_bg = p.c(&p.bg_hover);

    let badge_bg = p.c(&p.bg_selected);



    let mut row = div()

        .w_full()

        .h(px(18.))

        .min_w_0()

        .overflow_hidden()

        .whitespace_nowrap()

        .flex().flex_row().items_center()

        .font_family("Maple Mono NF CN")

        .text_size(px(12.));



    // Determine if line is a comment line or string literal line to color remaining non-ident segments

    let trimmed = line.trim_start();

    let line_is_comment = trimmed.starts_with('#');

    let line_is_string_only = false;



    for (seg_idx, (text, is_ident)) in segments.into_iter().enumerate() {

        let seg_key = format!("{}:l{}:s{}", card_key, line_idx, seg_idx);

        if is_ident && persistent_vars.iter().any(|v| v == &text) {

            row = row.child(interactive_var_span(

                &seg_key, &text, &text, session_idx, card_key,

                agent_col, hover_bg, badge_bg, p, cx,

            ));

        } else {

            let col = if line_is_comment {

                comment_col

            } else if is_ident && is_python_keyword(&text) {

                kw_col

            } else if is_ident {

                normal_col

            } else if text.contains('"') || text.contains('\'') {

                str_col

            } else if text.chars().all(|c| c.is_ascii_digit() || c == '.' || c.is_whitespace() || "(),:=+-*/[]{}<".contains(c)) {

                num_col

            } else {

                normal_col

            };

            let _ = line_is_string_only;

            let _ = fn_col;

            row = row.child(

                div().text_color(col).flex_shrink_0().whitespace_nowrap().child(text)

            );

        }

    }



    row.into_any_element()

}



pub fn peek_snapshot_value_text(var_name: &str) -> String {

    PEEK_VARS_SNAPSHOT.with(|s| {

        let b = s.borrow(); let vars = &b.1;

        if let Some(v) = vars.iter().find(|v| v.name == var_name) {

            let prev: String = v.preview.chars().take(140).collect();

            format!("{}: {} = {}", var_name, v.type_name, prev)

        } else {

            format!("{} | click to inspect live value", var_name)

        }

    })

}



/// Render a Python code line with ORIGINAL syntax highlighting (full StyledText) and native

/// per-range click + hover tooltip on variable identifiers using GPUI `InteractiveText`.

pub fn interactive_styled_code_line(

    line_idx: usize,

    line: &str,

    persistent_vars: &[String],

    session_idx: usize,

    card_key: &str,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

) -> gpui_kit::AnyElement {

    use gpui_kit::InteractiveText;

    let line_text = if line.is_empty() { " ".to_string() } else { line.to_string() };

    let base_col = p.c(&p.text_primary);

    let kw_col = p.c(&p.code_kw);

    let str_col = p.c(&p.code_str);

    let num_col = p.c(&p.code_num);

    let comment_col = p.c(&p.code_comment);

    let var_col = p.c(&p.agent_msg);

    let fn_col = p.c(&p.code_fn);



    // Compute persistent variable token ranges (only identifiers in code not inside strings/comments, approximate via split_line_segments positions)

    let mut ranges: Vec<(std::ops::Range<usize>, String)> = Vec::new();

    let mut byte_pos = 0usize;

    for (seg, is_ident) in split_line_segments(line) {

        let len_b = seg.len();

        if is_ident && !is_python_keyword(&seg) {

            if persistent_vars.iter().any(|v| v == &seg) {

                ranges.push((byte_pos..byte_pos + len_b, seg.clone()));

            }

        }

        byte_pos += len_b;

    }



    // Build highlights using original highlight mapping logic (keyword/string/number/comment plus persistent var underline)

    let mut hl = highlight_py_simple(&line_text, &ranges, kw_col, str_col, num_col, comment_col, var_col, fn_col);

    let mut clickable: Vec<std::ops::Range<usize>> = ranges.iter().map(|(r, _)| r.clone()).collect();

    for r in &ranges {

        hl.push((r.0.clone(), gpui_kit::HighlightStyle {

            color: Some(var_col),

            underline: Some(gpui_kit::UnderlineStyle { color: Some(var_col), thickness: px(1.), wavy: false }),

            ..Default::default()

        }));

    }

    hl.sort_by_key(|(r, _)| r.start);



    // Build tooltip strings per range from PEEK_VARS_SNAPSHOT (thread_local, render-safe)

    let tips: Vec<String> = ranges.iter().map(|(_, vn)| peek_snapshot_value_text(vn)).collect();

    let var_names_for_click: Vec<String> = ranges.iter().map(|(_, vn)| vn.clone()).collect();

    let card_key_c = card_key.to_string();

    let tips_for_closure = tips.clone();



    let clickable_tip = clickable.clone();

    let st = gpui_kit::StyledText::new(line_text).with_highlights(hl);

    let it = InteractiveText::new(SharedString::from(format!("icode-{}-{}", card_key, line_idx)), st)

        .tooltip(move |char_ix, w, app_cx| {

            for (i, r) in clickable_tip.iter().enumerate() {

                if char_ix >= r.start && char_ix < r.end {

                    let msg = tips_for_closure.get(i).cloned().unwrap_or_default();

                    return Some(gpui_kit::component::tooltip::Tooltip::new(msg).build(w, app_cx));

                }

            }

            None

        })

        .on_click(clickable.clone(), move |range_ix, _window, _app_cx| {

            if let Some(vn) = var_names_for_click.get(range_ix) {

                let vn_c = vn.clone();

                let ck_c = card_key_c.clone();

                // Open variable peek card in-place below code cell and refresh value via MAIN_APP (safe outside render!)

                let _ = crate::MAIN_APP.with(|m| {

                    let guard = m.borrow();

                    if let Some(ref weak) = *guard {

                        let _ = weak.update(_app_cx, move |this: &mut PrimeAgentApp, app_cx: &mut Context<PrimeAgentApp>| {

                            let already = active_peek().map(|pk| pk.card_key == ck_c && pk.var_name == vn_c).unwrap_or(false);

                            if already {

                                close_variable_peek();

                            } else {

                                set_active_peek(Some(VariablePeekState {

                                    card_key: ck_c.clone(),

                                    var_name: vn_c.clone(),

                                    session_idx: session_idx,

                                }));

                                update_peek_snapshot(this);

                            }

                            this.request_inspect_detail_for(session_idx, vn_c.clone(), app_cx);

                            app_cx.notify();

                        });

                    }

                });

            }

        });



    div()

        .w_full()

        .h(px(18.))

        .min_w_0()

        .overflow_hidden()

        .whitespace_nowrap()

        .font_family("Maple Mono NF CN")

        .text_size(px(11.5))

        .text_color(base_col)

        .line_height(px(18.))

        .child(it)

        .into_any_element()

}



fn highlight_py_simple(

    line: &str,

    _var_ranges: &[(std::ops::Range<usize>, String)],

    kw_col: gpui_kit::Hsla, str_col: gpui_kit::Hsla, num_col: gpui_kit::Hsla,

    comment_col: gpui_kit::Hsla, _var_col: gpui_kit::Hsla, fn_col: gpui_kit::Hsla,

) -> Vec<(std::ops::Range<usize>, gpui_kit::HighlightStyle)> {

    // Match cards.rs color palette for Python tokens (keywords, strings, comments, numbers, function names)

    let keywords = ["def", "return", "for", "in", "if", "else", "elif", "import", "from", "as", "with", "try", "except", "finally", "raise", "class", "while", "and", "or", "not", "None", "True", "False", "lambda", "yield", "pass", "break", "continue", "await", "async"];

    let mut out: Vec<(std::ops::Range<usize>, gpui_kit::HighlightStyle)> = Vec::new();

    let mut i = 0usize;

    let bytes = line.as_bytes();

    while i < bytes.len() {

        let ch = bytes[i] as char;

        if ch == '#' {

            out.push((i..bytes.len(), gpui_kit::HighlightStyle { color: Some(comment_col), ..Default::default() }));

            break;

        }

        if ch == '"' || ch == '\'' {

            let q = ch; let s = i; i += 1;

            while i < bytes.len() {

                if bytes[i] as char == '\\' { i += 2; continue; }

                if bytes[i] as char == q { i += 1; break; }

                i += 1;

            }

            out.push((s..i.min(bytes.len()), gpui_kit::HighlightStyle { color: Some(str_col), ..Default::default() }));

            continue;

        }

        if ch.is_ascii_alphabetic() || ch == '_' {

            let s = i;

            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }

            let w = &line[s..i];

            if keywords.contains(&w) {

                out.push((s..i, gpui_kit::HighlightStyle { color: Some(kw_col), ..Default::default() }));

            } else if i < bytes.len() && bytes[i] as char == '(' {

                out.push((s..i, gpui_kit::HighlightStyle { color: Some(fn_col), ..Default::default() }));

            }

            continue;

        }

        if ch.is_ascii_digit() {

            let s = i;

            while i < bytes.len() && ((bytes[i] as char).is_ascii_digit() || bytes[i] == b'.') { i += 1; }

            out.push((s..i, gpui_kit::HighlightStyle { color: Some(num_col), ..Default::default() }));

            continue;

        }

        i += 1;

    }

    out

}



/// Render a code line with full syntax highlights AND drag-select + Ctrl+C copy via `SelectableText`.

pub fn selectable_code_line(

    line_idx: usize,

    line: &str,

    persistent_vars: &[String],

    session_idx: usize,

    card_key: &str,

    p: &ThemePalette,

) -> gpui_kit::AnyElement {

    use crate::components::chat_interaction::SelectableText;

    use crate::components::chat_search::find_text_match_ranges;

    let line_text = if line.is_empty() { " ".to_string() } else { line.to_string() };

    let var_col = p.c(&p.agent_msg);

    let kw_col = p.c(&p.code_kw);

    let str_col = p.c(&p.code_str);

    let num_col = p.c(&p.code_num);

    let comment_col = p.c(&p.code_comment);

    let fn_col = p.c(&p.code_fn);

    let var_ranges: Vec<(std::ops::Range<usize>, String)> = {

        let mut acc = Vec::new(); let mut pos = 0usize;

        for (seg, is_id) in split_line_segments(line) {

            if is_id && persistent_vars.iter().any(|v| v == &seg) {

                acc.push((pos..pos + seg.len(), seg.clone()));

            }

            pos += seg.len();

        }

        acc

    };

    let mut lower = highlight_py_simple(&line_text, &var_ranges, kw_col, str_col, num_col, comment_col, var_col, fn_col);

    for (r, _) in &var_ranges {

        lower.push((r.clone(), gpui_kit::HighlightStyle {

            color: Some(var_col),

            underline: Some(gpui_kit::UnderlineStyle { color: Some(var_col), thickness: px(1.), wavy: false }),

            ..Default::default()

        }));

    }

    // Merge lower syntax ranges into non-overlapping runs (keep simple: sort by start and clip overlaps)

    lower.sort_by_key(|(r, _)| r.start);

    let mut clean_lower: Vec<(std::ops::Range<usize>, gpui_kit::HighlightStyle)> = Vec::new();

    let mut cursor = 0usize;

    for (r, st) in lower {

        let s = r.start.max(cursor);

        if r.end > s { clean_lower.push((s..r.end, st)); cursor = r.end; }

    }

    // Search highlights

    let q = PEEK_VARS_SNAPSHOT.with(|_| chat_search_query_global());

    if !q.is_empty() {

        for r in find_text_match_ranges(&line_text, &q) {

            clean_lower.push((r, gpui_kit::HighlightStyle { background_color: Some(p.c(&p.accent).alpha(0.3)), ..Default::default() }));

        }

    }

    let sel_bg = p.c(&p.accent).alpha(0.38);

    div().w_full().h(px(18.)).min_w_0().overflow_hidden().whitespace_nowrap()

        .text_size(px(11.5)).font_family("Maple Mono NF CN")

        .child(SelectableText::new(&line_text, &format!("{}:{}", card_key, line_idx), card_key, session_idx, None, sel_bg, clean_lower))

        .into_any_element()

}



thread_local! { pub static GLOBAL_SEARCH_QUERY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) }; }

pub fn set_global_search_query(q: &str) { GLOBAL_SEARCH_QUERY.with(|g| *g.borrow_mut() = q.to_string()); }

pub fn chat_search_query_global() -> String { GLOBAL_SEARCH_QUERY.with(|g| g.borrow().clone()) }



// ---------------------------------------------------------------------------

// Inline variable tokens (VS Code style): range lookup, hover session, Inspect jump.

// ---------------------------------------------------------------------------



fn cv_is_ident_start(c: char) -> bool {

    c == '_' || c.is_alphabetic()

}



fn cv_is_ident_char(c: char) -> bool {

    c == '_' || c.is_alphanumeric()

}



/// Find byte ranges of `persistent_vars` identifier occurrences in a Python source line.

/// Skips string literals (with quotes, escapes and simple prefixes) and `#` comments,

/// and never matches Python keywords. Returned ranges are UTF-8 char boundaries.

pub fn find_variable_ranges(line: &str, persistent_vars: &[String]) -> Vec<(std::ops::Range<usize>, String)> {

    let chars: Vec<(usize, char)> = line.char_indices().collect();

    let n = chars.len();

    let mut out = Vec::new();

    let mut i = 0usize;

    while i < n {

        let (b, ch) = chars[i];

        if ch == '#' {

            break;

        }

        // Optional 1-char string prefix (r, b, f, u) followed by quote

        let mut quote_pos = i;

        if matches!(ch, 'r' | 'b' | 'f' | 'u' | 'R' | 'B' | 'F' | 'U')

            && i + 1 < n

            && (chars[i + 1].1 == '"' || chars[i + 1].1 == '\'')

        {

            quote_pos = i + 1;

        }

        if ch == '"' || ch == '\'' || quote_pos != i {

            let q = chars[quote_pos].1;

            let mut j = quote_pos + 1;

            while j < n {

                if chars[j].1 == '\\' {

                    j += 2;

                    continue;

                }

                if chars[j].1 == q {

                    j += 1;

                    break;

                }

                j += 1;

            }

            i = j.min(n);

            continue;

        }

        if cv_is_ident_start(ch) {

            let mut j = i + 1;

            while j < n && cv_is_ident_char(chars[j].1) {

                j += 1;

            }

            let end = if j >= n { line.len() } else { chars[j].0 };

            let word = &line[b..end];

            if !is_python_keyword(word) && persistent_vars.iter().any(|v| v == word) {

                out.push((b..end, word.to_string()));

            }

            i = j;

            continue;

        }

        i += 1;

    }

    out

}



thread_local! {

    static INLINE_INSPECT_SPLIT_SEQ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

}



/// Select `var_name` in the Inspect panel, focus/switch the Inspect tab, and request its detail.

/// Must be called from an event closure (never from render/prepaint).

pub fn focus_variable_in_inspect(

    this: &mut PrimeAgentApp,

    agent_idx: usize,

    var_name: &str,

    cx: &mut Context<PrimeAgentApp>,

) {

    let var_name = var_name.trim();

    if var_name.is_empty() {

        return;

    }

    close_variable_peek();

    this.inspect_state.selected_var = Some(var_name.to_string());

    this.inspect_state.target_agent_idx = Some(agent_idx);

    this.inspect_state.confirm_delete = None;

    this.inspect_state.editing_var = None;

    #[cfg(all(test, feature = "test-support"))]

    crate::components::inspect::qa_test_set_selected_detail(Some(var_name.to_string()), Some(agent_idx));

    this.request_inspect_detail_for(agent_idx, var_name.to_string(), cx);



    use crate::state::{PaneType, TileNode};

    fn collect_leaves(node: &TileNode, out: &mut Vec<(String, PaneType)>) {

        match node {

            TileNode::Leaf { id, pane_type, .. } => out.push((id.clone(), pane_type.clone())),

            TileNode::Split { first, second, .. } => {

                collect_leaves(first, out);

                collect_leaves(second, out);

            }

        }

    }



    let mut leaves: Vec<(String, PaneType)> = Vec::new();

    if let Some(tree) = this.bundle.trees.get(this.preset_idx) {

        collect_leaves(tree, &mut leaves);

    }

    let tool_leaves: Vec<(String, PaneType)> = leaves

        .iter()

        .filter(|(_, pt)| !matches!(pt, PaneType::Conversation))

        .cloned()

        .collect();



    if tool_leaves.is_empty() {

        // No tool slot exists yet: split a new Inspect leaf beside the focused conversation pane.

        let target = {

            let focused = this.focused_leaf_id_real();

            if leaves.iter().any(|(id, pt)| id == &focused && matches!(pt, PaneType::Conversation)) {

                Some(focused)

            } else {

                leaves.iter().find(|(_, pt)| matches!(pt, PaneType::Conversation)).map(|(id, _)| id.clone())

            }

        };

        if let Some(target) = target {

            let seq = INLINE_INSPECT_SPLIT_SEQ.with(|s| { let v = s.get(); s.set(v + 1); v });

            let new_id = format!("inspect-inline-{}-{}", agent_idx, seq);

            let new_leaf = TileNode::Leaf { id: new_id.clone(), pane_type: PaneType::Inspect, agent_idx };

            if let Some(tree) = this.bundle.trees.get_mut(this.preset_idx) {

                if crate::tile_ops::split_leaf_with(tree, &target, true, new_leaf) {

                    this.leaf_tool_tabs.insert(new_id.clone(), 0);

                    this.bindings.insert(new_id.clone(), agent_idx);

                    this.select_tool_tab(&new_id, 0, cx);

                }

            }

        }

    } else {

        let chosen = tool_leaves

            .iter()

            .find(|(_, pt)| matches!(pt, PaneType::Inspect))

            .or_else(|| tool_leaves.iter().find(|(_, pt)| !matches!(pt, PaneType::Graph)))

            .or_else(|| tool_leaves.first())

            .unwrap();

        let tabs = crate::agent_gui::tool_tabs_for_leaf(this, &chosen.1);

        let tab_idx = tabs.iter().position(|t| matches!(t.pane_type, PaneType::Inspect)).unwrap_or(0);

        this.leaf_tool_tabs.insert(chosen.0.clone(), tab_idx);

        this.locked_leaves.insert(chosen.0.clone());

        this.leaf_locked_agents.insert(chosen.0.clone(), agent_idx);

        this.bindings.insert(chosen.0.clone(), agent_idx);

        crate::components::tool_link_badge::set_link_mode(

            &chosen.0,

            crate::components::tool_link_badge::ToolLinkMode::PinAgent(agent_idx),

        );

        this.select_tool_tab(&chosen.0, tab_idx, cx);

    }

    cx.notify();

    crate::components::inspect::set_selected_detail_var(Some(var_name.to_string()), Some(agent_idx));

}



#[cfg(test)]

mod inline_var_tests {

    use super::*;



    #[test]

    fn find_variable_ranges_skips_strings_comments_and_keywords() {

        let vars = vec!["pathlib".to_string(), "p".to_string(), "f".to_string(), "for".to_string()];

        let line = "import pathlib  # pathlib in comment";

        let r = find_variable_ranges(line, &vars);

        assert_eq!(r.len(), 1);

        assert_eq!(&line[r[0].0.start..r[0].0.end], "pathlib");



        let line2 = r#"p = pathlib.Path('pathlib p') + len(f"{p}")  # p"#;

        let r2 = find_variable_ranges(line2, &vars);

        let words: Vec<&str> = r2.iter().map(|(rg, _)| &line2[rg.clone()]).collect();

        assert_eq!(words, vec!["p", "pathlib"]);



        let line3 = "for p in [p]:";

        let r3 = find_variable_ranges(line3, &vars);

        let words3: Vec<&str> = r3.iter().map(|(rg, _)| &line3[rg.clone()]).collect();

        assert_eq!(words3, vec!["p", "p"], "keyword 'for' must never be treated as variable");

    }



    #[test]

    fn find_variable_ranges_utf8_boundaries() {

        let vars = vec!["变量".to_string(), "p".to_string()];

        let line_s = r#"中文 = '变量' ; p = 变量 + "p""#;

        let r = find_variable_ranges(line_s, &vars);

        for (rg, _) in &r {

            assert!(line_s.is_char_boundary(rg.start) && line_s.is_char_boundary(rg.end));

        }

        let words: Vec<&str> = r.iter().map(|(rg, _)| &line_s[rg.clone()]).collect();

        assert_eq!(words, vec!["p", "变量"]);

    }

}

