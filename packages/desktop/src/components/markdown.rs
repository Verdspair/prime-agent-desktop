//! Pure GPUI native GFM Markdown renderer (no WebView).
//!
//! Parsing uses the `markdown` crate (`markdown-rs` 1.0.0, already in the
//! dependency graph of GPUI) with GFM constructs enabled. AST nodes are
//! translated into native GPUI elements (`StyledText`, `InteractiveText`,
//! `Div` containers, SVG icons from `crate::icons`) styled exclusively from
//! `ThemePalette`.
//!
//! Streaming resilience:
//! - Unclosed fenced code blocks render to the end of the input.
//! - Half-typed inline emphasis or links fall back to literal text via
//!   CommonMark rules instead of dropping content.
//! - `markdown::to_mdast` is wrapped in `catch_unwind` (markdown-rs 1.0.0 can
//!   panic on rare inputs, see wooorm/markdown-rs#275) with a plain-text
//!   paragraph fallback so the UI never crashes or loses text.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    div, px, AnyElement, ClipboardItem, Context, FontStyle, FontWeight, HighlightStyle, Hsla,
    MouseButton, SharedString, StrikethroughStyle, TextAlign,
    UnderlineStyle,
};
use gpui_kit::prelude::*;
use markdown::mdast::{self, AlignKind, Node};
use markdown::{Constructs, ParseOptions};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

#[path = "chat_history_cache.rs"]
pub(crate) mod chat_history_cache;

#[cfg(test)]
#[path = "chat_history_cache_tests.rs"]
mod chat_history_cache_tests;

#[path = "link_pills.rs"]
pub(crate) mod link_pills;




const MONO_FONT: &str = "Maple Mono NF CN";

thread_local! {
    static MD_SEG_SEQ: Cell<usize> = const { Cell::new(0) };
}

fn next_md_seg_ord() -> usize {
    MD_SEG_SEQ.with(|c| { let v = c.get(); c.set(v + 1); v })
}



// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Render Markdown with default assistant body typography (14px / 21px, primary ink).
#[allow(dead_code)]
pub fn render_markdown(
    markdown: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    thread_local! { static DEFAULT_MD_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(1) }; }
    let seq = DEFAULT_MD_SEQ.with(|c| { let v = c.get(); c.set(v.wrapping_add(1)); v });
    let id_prefix = format!("md-auto-{}", seq);
    render_markdown_impl(&id_prefix, markdown, None, p, cx)
}

/// Render Markdown with explicit element id prefix and optional base color override.
///
/// `base_color_key` may be a `ThemePalette` hex field name (`"text_secondary"`,
/// `"text_primary"`, `"text_muted"`, `"accent"`, `"sibling"`, `"agent_msg"`, ...),
/// or a hex string (`"#rrggbb"`). When `"text_secondary"` is passed (used by
/// thinking blocks), typography switches to a quieter compact scale
/// (13px / 20px) and code/link colors are softened to match, mirroring the
/// official TUI `getThinkingMarkdownTheme` quiet palette.
pub fn render_markdown_with_id(
    id_prefix: &str,
    markdown: &str,
    base_color_key: Option<&str>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    render_markdown_impl(id_prefix, markdown, base_color_key, p, cx)
}

// ---------------------------------------------------------------------------
// Rendering context
// ---------------------------------------------------------------------------

struct RenderCtx<'a> {
    id_prefix: String,
    p: &'a ThemePalette,
    base_color: Hsla,
    body_size: f32,
    line_height: f32,
    code_font_size: f32,
    /// Quiet mode (thinking blocks): soften link/code/heading accents.
    quiet: bool,
    definitions: HashMap<String, String>,
    element_seq: Cell<usize>,
}

impl<'a> RenderCtx<'a> {
    fn next_seq(&self) -> usize {
        let n = self.element_seq.get();
        self.element_seq.set(n + 1);
        n
    }

    fn elem_id(&self, tag: &str) -> SharedString {
        let n = self.next_seq();
        SharedString::from(format!("{}-{}-{}", self.id_prefix, tag, n))
    }

    fn link_color(&self) -> Hsla {
        if self.quiet {
            self.base_color
        } else {
            self.p.c(&self.p.accent)
        }
    }

    fn code_text_color(&self) -> Hsla {
        if self.quiet {
            self.base_color
        } else {
            self.p.c(&self.p.code_fn)
        }
    }
}

fn stable_hash64(bytes: &[u8]) -> u64 {
    // FNV-1a 64-bit (deterministic across runs and frames, unlike DefaultHasher).
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn resolve_palette_color(p: &ThemePalette, key: &str) -> Hsla {
    match key {
        "text_primary" => p.c(&p.text_primary),
        "text_secondary" => p.c(&p.text_secondary),
        "text_muted" => p.c(&p.text_muted),
        "text_faint" => p.c(&p.text_faint),
        "accent" => p.c(&p.accent),
        "sibling" => p.c(&p.sibling),
        "agent_msg" => p.c(&p.agent_msg),
        "success" => p.c(&p.success),
        "warning" => p.c(&p.warning),
        "error" => p.c(&p.error),
        other => p.c(other),
    }
}

fn render_markdown_impl(
    id_prefix: &str,
    markdown_text: &str,
    base_color_key: Option<&str>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    MD_SEG_SEQ.with(|c| c.set(0));
    if markdown_text.trim().is_empty() {
        return div().w_full().into_any_element();
    }

    let quiet = matches!(base_color_key, Some("text_secondary") | Some("text_muted"));
    let base_color = match base_color_key {
        Some(k) => resolve_palette_color(p, k),
        None => p.c(&p.text_primary),
    };

    let (prefix_children, body_children) = parse_markdown_for_render(markdown_text);

    let mut definitions = HashMap::new();
    let mut footnotes = HashMap::new();
    if let Some(pnodes) = &prefix_children {
        collect_definitions(pnodes, &mut definitions, &mut footnotes);
    }
    collect_definitions(&body_children, &mut definitions, &mut footnotes);

    let ctx = RenderCtx {
        id_prefix: id_prefix.to_string(),
        p,
        base_color,
        body_size: if quiet { 13.0 } else { 14.0 },
        line_height: if quiet { 20.0 } else { 21.0 },
        code_font_size: if quiet { 11.5 } else { 12.0 },
        quiet,
        definitions,
        element_seq: Cell::new(0),
    };

    // Filter pure definition nodes (already indexed) and empty whitespace-only wrappers.
    let renderable: Vec<&Node> = prefix_children
        .as_deref()
        .into_iter()
        .flatten()
        .chain(body_children.iter())
        .filter(|n| !matches!(n, Node::Definition(_) | Node::Toml(_) | Node::Yaml(_) | Node::MdxjsEsm(_)))
        .collect();

    let mut col = div().w_full().min_w_0().flex().flex_col();
    let count = renderable.len();
    for (idx, node) in renderable.iter().enumerate() {
        if let Some(el) = render_block(node, &ctx, cx, 0) {
            let is_first = idx == 0;
            let is_last = idx + 1 == count;
            col = col.child(apply_block_spacing(el, node, is_first, is_last));
        }
    }
    crate::components::path_pills::flush_pending_bg_probes(cx);
    if crate::components::path_pills::path_pill_context_menu_is_open() {
        if let Some(menu_el) = crate::components::path_pills::render_path_pill_context_menu(p) {
            return div().w_full().min_w_0().child(col).child(menu_el).into_any_element();
        }
    }
    if link_pills::link_pill_context_menu_is_open() {
        if let Some(menu_el) = link_pills::render_link_pill_context_menu(p) {
            return div().w_full().min_w_0().child(col).child(menu_el).into_any_element();
        }
    }
    col.into_any_element()
}

/// Parse GFM markdown into mdast block nodes with panic guard, currency-safe
/// math post-processing and fallback plain-text recovery.
/// Exact-input results are cached (LRU, 8 entries) so re-rendering unchanged
/// messages never re-parses the AST.
#[allow(dead_code)]
pub(crate) fn parse_markdown_ast(markdown_text: &str) -> Vec<Node> {
    if let Some(hit) = md_full_cache_get(markdown_text) {
        return hit.as_ref().clone();
    }
    let nodes = parse_markdown_ast_uncached(markdown_text);
    let arc = Arc::new(nodes);
    md_full_cache_put(markdown_text, arc.clone());
    arc.as_ref().clone()
}

fn parse_markdown_ast_uncached(markdown_text: &str) -> Vec<Node> {
    let parsed = with_gfm_parse_options(|opts| catch_unwind(AssertUnwindSafe(|| markdown::to_mdast(markdown_text, opts))));
    let mut root_children: Vec<Node> = match parsed {
        Ok(Ok(Node::Root(root))) => root.children,
        Ok(Ok(other)) => vec![other],
        _ => vec![plain_fallback_root(markdown_text)],
    };
    sanitize_math_nodes(&mut root_children, markdown_text);
    link_pills::repair_link_nodes(&mut root_children);
    root_children
}

#[allow(dead_code)]
fn parse_markdown_root_arc(markdown_text: &str) -> Arc<Vec<Node>> {
    if let Some(hit) = md_full_cache_get(markdown_text) {
        return hit;
    }
    let arc = Arc::new(parse_markdown_ast_uncached(markdown_text));
    md_full_cache_put(markdown_text, arc.clone());
    arc
}

thread_local! {
    // Capacity for 1024+ distinct historical messages (previous capacity was 8 and never populated by
    // `render_markdown`, causing a 0% cache hit rate across long chat histories).
    static MD_FULL_CACHE: RefCell<chat_history_cache::StringKeyedCache<Vec<Node>>> =
        RefCell::new(chat_history_cache::StringKeyedCache::new(1024, 24 * 1024 * 1024));
    static MD_STREAM_PREFIX: RefCell<Option<(Arc<str>, Arc<Vec<Node>>)>> = const { RefCell::new(None) };
    static MD_CODE_HL_CACHE: RefCell<CodeHighlightLruCache> =
        RefCell::new(chat_history_cache::ContentKeyedCache::new(1024, 64 * 1024 * 1024));
}

fn md_full_cache_get(text: &str) -> Option<Arc<Vec<Node>>> {
    if text.len() > 4 * 1024 * 1024 {
        return None;
    }
    MD_FULL_CACHE.with(|c| c.borrow_mut().get(text))
}

fn md_full_cache_put(text: &str, nodes: Arc<Vec<Node>>) {
    if text.len() > 4 * 1024 * 1024 {
        return;
    }
    let weight = text.len();
    MD_FULL_CACHE.with(|c| c.borrow_mut().insert(Arc::from(text), nodes, weight));
}

#[cfg(test)]
pub(crate) fn md_full_cache_stats_for_test() -> chat_history_cache::CacheStats {
    MD_FULL_CACHE.with(|c| c.borrow().stats())
}

#[cfg(test)]
pub(crate) fn clear_md_caches_for_test() {
    MD_FULL_CACHE.with(|c| *c.borrow_mut() = chat_history_cache::StringKeyedCache::new(1024, 24 * 1024 * 1024));
    MD_CODE_HL_CACHE.with(|c| *c.borrow_mut() = CodeHighlightLruCache::new(1024, 64 * 1024 * 1024));
    MD_STREAM_PREFIX.with(|c| *c.borrow_mut() = None);
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn code_hl_cache_stats_for_test() -> chat_history_cache::CacheStats {
    MD_CODE_HL_CACHE.with(|c| c.borrow().stats())
}

#[cfg(test)]
pub(crate) fn parse_markdown_for_render_for_test(text: &str) -> (Option<Arc<Vec<Node>>>, Arc<Vec<Node>>) {
    parse_markdown_for_render(text)
}

#[cfg(test)]
pub(crate) fn render_ast_for_test(text: &str) {
    // Exercise the exact cached AST lookup used by `render_markdown_impl` without requiring a GPUI window.
    let (_p, nodes) = parse_markdown_for_render(text);
    std::hint::black_box(nodes.len());
}

/// Find a CommonMark-safe split byte offset for streaming prefix reuse:
/// - preceded by a blank line (`\n\n`),
/// - immediately followed by a top-level ATX heading (`## ...`),
/// - no unclosed code fence or math block before the split,
/// - no link/footnote reference definitions anywhere (those apply document-wide).
fn find_stable_prefix_split(text: &str) -> Option<usize> {
    if text.len() < 8192 {
        return None;
    }
    for line in text.split('\n') {
        let t = line.trim_start_matches(' ');
        if t.starts_with('[') && (t.contains("]:") || t.contains("] :")) {
            return None;
        }
    }
    let mut in_fence: Option<(u8, usize)> = None;
    let mut math_open = false;
    let mut prev_blank: Option<usize> = None; // byte start of the next line after a blank line
    let mut best_split: Option<usize> = None;
    let mut pos = 0usize;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_start = pos;
        pos += raw_line.len() + 1;

        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        if indent <= 3 {
            let fb = trimmed.as_bytes();
            if !math_open {
                if let Some((ch, open_n)) = in_fence {
                    let n = fb.iter().take_while(|&&b| b == ch).count();
                    if n >= open_n && trimmed.get(n..).map(|s| s.trim().is_empty()).unwrap_or(false) {
                        in_fence = None;
                    }
                } else if fb.starts_with(b"$$") {
                    // Single-line $$...$$ closes itself on the same line.
                    if !(fb.len() >= 4 && trimmed.trim_end().ends_with("$$") && !trimmed.trim_end().ends_with("\\$")) {
                        math_open = true;
                    }
                } else if fb.starts_with(b"```") {
                    let n = fb.iter().take_while(|&&b| b == b'`').count();
                    in_fence = Some((b'`', n));
                } else if fb.starts_with(b"~~~") {
                    let n = fb.iter().take_while(|&&b| b == b'~').count();
                    in_fence = Some((b'~', n));
                }
            } else if fb.starts_with(b"$$") {
                math_open = false;
            }
        }

        if prev_blank == Some(line_start) && is_atx_heading_line(line) {
            if in_fence.is_none() && !math_open && line_start >= 2048 && text.len() - line_start <= 64 * 1024 {
                best_split = Some(line_start);
            }
        }
        if trimmed.trim().is_empty() {
            prev_blank = Some(pos);
        } else {
            prev_blank = None;
        }
    }
    best_split
}

fn tail_src_line_offset(prefix: &str) -> usize {
    prefix.bytes().filter(|&b| b == b'\n').count()
}

fn shift_positions(nodes: &mut [Node], byte_off: usize, line_off: usize) {
    if byte_off == 0 && line_off == 0 {
        return;
    }
    for n in nodes.iter_mut() {
        if let Some(pos) = n.position_mut() {
            pos.start.offset += byte_off;
            pos.end.offset += byte_off;
            pos.start.line += line_off;
            pos.end.line += line_off;
        }
        if let Some(children) = n.children_mut() {
            shift_positions(children, byte_off, line_off);
        }
    }
}

fn is_atx_heading_line(line: &str) -> bool {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return false;
    }
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    t.as_bytes()
        .get(hashes)
        .map(|b| *b == b' ' || *b == b'\t')
        .unwrap_or(true)
}

/// Return (cached stable prefix nodes, tail/full nodes). Never clones prefix AST.
fn parse_markdown_for_render(markdown_text: &str) -> (Option<Arc<Vec<Node>>>, Arc<Vec<Node>>) {
    if let Some(hit) = md_full_cache_get(markdown_text) {
        return (None, hit);
    }
    if let Some(split) = find_stable_prefix_split(markdown_text) {
        let prefix_src = &markdown_text[..split];
        let tail_src = &markdown_text[split..];
        let prefix_cached = MD_STREAM_PREFIX.with(|c| {
            let slot = c.borrow();
            if let Some((src, nodes)) = slot.as_ref() {
                if src.as_ref() == prefix_src {
                    return Some(nodes.clone());
                }
            }
            None
        });
        let prefix_nodes = match prefix_cached {
            Some(nodes) => nodes,
            None => {
                let nodes = Arc::new(parse_markdown_ast_uncached(prefix_src));
                MD_STREAM_PREFIX.with(|c| {
                    *c.borrow_mut() = Some((Arc::from(prefix_src), nodes.clone()));
                });
                nodes
            }
        };
        let mut tail_vec = parse_markdown_ast_uncached(tail_src);
        let line_off = tail_src_line_offset(prefix_src);
        shift_positions(&mut tail_vec, split, line_off);
        // Memoize the fully assembled AST for static messages that happen to contain a heading split point,
        // while still returning the split view on this initial build (callers rely on incremental prefix shape).
        if markdown_text.len() <= 512 * 1024 {
            let mut full_vec = Vec::with_capacity(prefix_nodes.len() + tail_vec.len());
            full_vec.extend(prefix_nodes.iter().cloned());
            full_vec.extend(tail_vec.iter().cloned());
            md_full_cache_put(markdown_text, Arc::new(full_vec));
        }
        let tail_nodes = Arc::new(tail_vec);
        return (Some(prefix_nodes), tail_nodes);
    }
    let full_arc = Arc::new(parse_markdown_ast_uncached(markdown_text));
    md_full_cache_put(markdown_text, full_arc.clone());
    (None, full_arc)
}

thread_local! {
    static GFM_PARSE_OPTS: std::cell::OnceCell<ParseOptions> = const { std::cell::OnceCell::new() };
}

fn with_gfm_parse_options<T>(f: impl FnOnce(&ParseOptions) -> T) -> T {
    GFM_PARSE_OPTS.with(|cell| {
        let opts = cell.get_or_init(|| {
            let constructs = Constructs {
                math_flow: true,
                math_text: true,
                ..Constructs::gfm()
            };
            ParseOptions {
                constructs,
                // Single dollars enabled; currency false positives are filtered
                // post-parse using source offsets in `sanitize_math_nodes` (pandoc rule).
                math_text_single_dollar: true,
                gfm_strikethrough_single_tilde: true,
                ..ParseOptions::default()
            }
        });
        f(opts)
    })
}

fn plain_fallback_root(text: &str) -> Node {
    let mut paragraphs = Vec::new();
    for para in text.split("\n\n") {
        if para.trim().is_empty() {
            continue;
        }
        paragraphs.push(Node::Paragraph(mdast::Paragraph {
            children: vec![Node::Text(mdast::Text {
                value: para.to_string(),
                position: None,
            })],
            position: None,
        }));
    }
    Node::Root(mdast::Root {
        children: paragraphs,
        position: None,
    })
}

fn apply_block_spacing(el: AnyElement, node: &Node, is_first: bool, is_last: bool) -> AnyElement {
    let mut wrapper = div().w_full().min_w_0().flex().flex_col().child(el);
    if !is_first {
        wrapper = match node {
            Node::Heading(h) => {
                let mt = match h.depth {
                    1 | 2 => 14.0,
                    _ => 10.0,
                };
                wrapper.mt(px(mt))
            }
            Node::ThematicBreak(_) => wrapper.mt(px(8.)),
            _ => wrapper.mt(px(7.)),
        };
    }
    if !is_last {
        wrapper = match node {
            Node::Heading(h) => {
                let mb = match h.depth {
                    1 | 2 => 8.0,
                    _ => 5.0,
                };
                wrapper.mb(px(mb))
            }
            Node::ThematicBreak(_) => wrapper.mb(px(8.)),
            Node::List(_) | Node::Code(_) | Node::Table(_) | Node::Blockquote(_) | Node::Math(_) => {
                wrapper.mb(px(9.))
            }
            _ => wrapper.mb(px(7.)),
        };
    }
    wrapper.into_any_element()
}

/// Enforce pandoc/GitHub single-dollar inline math rules on parsed AST:
/// - content must not start or end with whitespace
/// - closing `$` must not be followed by a digit (`$5 and $10` stays currency)
/// - opening `$` must not be preceded by a digit (`5$10` is not math)
/// Invalid single-dollar math spans are converted back to literal text so
/// no characters are lost and underscores inside them stay plain.
fn sanitize_math_nodes(nodes: &mut Vec<Node>, source: &str) {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    while i < nodes.len() {
        let is_inline_math = matches!(&nodes[i], Node::InlineMath(_));
        if is_inline_math {
            let keep = if let Node::InlineMath(m) = &nodes[i] {
                if let Some(pos) = &m.position {
                    let s = pos.start.offset.min(bytes.len());
                    let e = pos.end.offset.min(bytes.len());
                    let raw = source.get(s..e).unwrap_or("");
                    let single = raw.starts_with('$') && !raw.starts_with("$$") && raw.ends_with('$') && !raw.ends_with("$$");
                    if !single {
                        true
                    } else {
                        let inner = if raw.len() >= 2 { raw.get(1..raw.len() - 1).unwrap_or("") } else { "" };
                        let val_ok = !inner.is_empty()
                            && inner.chars().next().map(|c| !c.is_whitespace()).unwrap_or(false)
                            && inner.chars().last().map(|c| !c.is_whitespace()).unwrap_or(false);
                        let prev_digit = s > 0 && bytes[s - 1].is_ascii_digit();
                        let next_digit = e < bytes.len() && bytes[e].is_ascii_digit();
                        val_ok && !prev_digit && !next_digit
                    }
                } else {
                    // No position info (e.g. synthesized): accept non-space single dollar.
                    let v = &m.value;
                    !v.is_empty()
                        && v.chars().next().map(|c| !c.is_whitespace()).unwrap_or(false)
                        && v.chars().last().map(|c| !c.is_whitespace()).unwrap_or(false)
                        && !v.contains('\n')
                }
            } else {
                true
            };
            if !keep {
                let lit = if let Node::InlineMath(m) = &nodes[i] {
                    format!("${}$", m.value)
                } else {
                    String::new()
                };
                let pos = match &nodes[i] {
                    Node::InlineMath(m) => m.position.clone(),
                    _ => None,
                };
                nodes[i] = Node::Text(mdast::Text { value: lit, position: pos });
                i += 1;
                continue;
            }
        }
        // Recurse into child collections mutably.
        match &mut nodes[i] {
            Node::Blockquote(b) => sanitize_math_nodes(&mut b.children, source),
            Node::List(l) => sanitize_math_nodes(&mut l.children, source),
            Node::ListItem(li) => sanitize_math_nodes(&mut li.children, source),
            Node::Paragraph(p) => sanitize_math_nodes(&mut p.children, source),
            Node::Heading(h) => sanitize_math_nodes(&mut h.children, source),
            Node::Strong(s) => sanitize_math_nodes(&mut s.children, source),
            Node::Emphasis(e) => sanitize_math_nodes(&mut e.children, source),
            Node::Delete(d) => sanitize_math_nodes(&mut d.children, source),
            Node::Link(l) => sanitize_math_nodes(&mut l.children, source),
            Node::LinkReference(l) => sanitize_math_nodes(&mut l.children, source),
            Node::Table(t) => sanitize_math_nodes(&mut t.children, source),
            Node::TableRow(r) => sanitize_math_nodes(&mut r.children, source),
            Node::TableCell(c) => sanitize_math_nodes(&mut c.children, source),
            Node::FootnoteDefinition(f) => sanitize_math_nodes(&mut f.children, source),
            _ => {}
        }
        i += 1;
    }
    // Merge adjacent Text nodes produced by reverting invalid math spans.
    let mut merged: Vec<Node> = Vec::with_capacity(nodes.len());
    for n in nodes.drain(..) {
        if let (Some(Node::Text(last)), Node::Text(cur)) = (merged.last_mut(), &n) {
            last.value.push_str(&cur.value);
        } else {
            merged.push(n);
        }
    }
    *nodes = merged;
}

fn collect_definitions(
    nodes: &[Node],
    defs: &mut HashMap<String, String>,
    footnotes: &mut HashMap<String, String>,
) {
    for n in nodes {
        match n {
            Node::Definition(d) => {
                defs.entry(d.identifier.to_lowercase())
                    .or_insert_with(|| d.url.clone());
            }
            Node::FootnoteDefinition(f) => {
                let label = f.label.clone().unwrap_or_else(|| f.identifier.clone());
                footnotes.entry(f.identifier.to_lowercase()).or_insert(label);
                collect_definitions(&f.children, defs, footnotes);
            }
            _ => {
                if let Some(children) = node_children(n) {
                    collect_definitions(children, defs, footnotes);
                }
            }
        }
    }
}

fn node_children(n: &Node) -> Option<&[Node]> {
    match n {
        Node::Blockquote(b) => Some(&b.children),
        Node::List(l) => Some(&l.children),
        Node::ListItem(li) => Some(&li.children),
        Node::Paragraph(p) => Some(&p.children),
        Node::Heading(h) => Some(&h.children),
        Node::Strong(s) => Some(&s.children),
        Node::Emphasis(e) => Some(&e.children),
        Node::Delete(d) => Some(&d.children),
        Node::Link(l) => Some(&l.children),
        Node::LinkReference(l) => Some(&l.children),
        Node::Table(t) => Some(&t.children),
        Node::TableRow(r) => Some(&r.children),
        Node::TableCell(c) => Some(&c.children),
        Node::FootnoteDefinition(f) => Some(&f.children),
        Node::MdxJsxFlowElement(e) => Some(&e.children),
        Node::MdxJsxTextElement(e) => Some(&e.children),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Block rendering
// ---------------------------------------------------------------------------

fn render_block(
    node: &Node,
    ctx: &RenderCtx<'_>,
    cx: &mut Context<PrimeAgentApp>,
    list_depth: usize,
) -> Option<AnyElement> {
    let p = ctx.p;
    match node {
        Node::Paragraph(para) => {
            if inline_nodes_are_blank(&para.children) {
                return None;
            }
            let inline = build_inline(&para.children, &InlineStyle::default(), ctx);
            Some(render_inline_element(inline, ctx, TextAlign::Left).into_any_element())
        }
        Node::Heading(h) => {
            let depth = h.depth.clamp(1, 6);
            let (size, lh, weight): (f32, f32, FontWeight) = match depth {
                1 => (22.0, 30.0, FontWeight::BOLD),
                2 => (18.5, 26.0, FontWeight::BOLD),
                3 => (16.0, 23.0, FontWeight::SEMIBOLD),
                4 => (14.5, 21.0, FontWeight::SEMIBOLD),
                5 => (13.5, 20.0, FontWeight::SEMIBOLD),
                _ => (13.0, 19.0, FontWeight::SEMIBOLD),
            };
            let color = if ctx.quiet {
                ctx.base_color
            } else if depth <= 2 {
                p.c(&p.text_primary)
            } else {
                p.c(&p.text_primary)
            };
            let inline = build_inline(&h.children, &InlineStyle::default(), ctx);
            let mut text_col = div()
                .w_full()
                .min_w_0()
                .text_size(px(size))
                .line_height(px(lh))
                .font_weight(weight)
                .text_color(color);
            if depth == 6 {
                text_col = text_col.text_color(p.c(&p.text_secondary));
            }
            text_col = text_col.child(build_inline_mixed_pills(&inline, ctx, TextAlign::Left, false));

            if depth <= 2 {
                let mut wrap = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .pb(px(5.))
                    .border_b_1()
                    .border_color(p.c(&p.border_subtle))
                    .child(text_col);
                if ctx.quiet {
                    wrap = wrap.border_color(p.c(&p.border_subtle));
                }
                Some(wrap.into_any_element())
            } else {
                Some(text_col.into_any_element())
            }
        }
        Node::Code(code) => Some(code_block_card(
            ctx.elem_id("code").to_string(),
            code.lang.as_deref(),
            &code.value,
            ctx,
            cx,
        )),
        Node::Math(m) => {
            let pretty = latex_to_unicode_cached(&m.value);
            Some(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(6.))
                    .bg(p.c(&p.code_bg))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .px(px(12.))
                    .py(px(8.))
                    .font_family(MONO_FONT)
                    .text_size(px(ctx.code_font_size))
                    .line_height(px(ctx.code_font_size * 1.6))
                    .text_color(ctx.code_text_color())
                    .child(pretty)
                    .into_any_element(),
            )
        }
        Node::Blockquote(bq) => {
            let mut inner_col = div().flex_1().min_w_0().flex().flex_col();
            let visible: Vec<&Node> = bq.children.iter().collect();
            let n = visible.len();
            for (i, child) in visible.iter().enumerate() {
                if let Some(el) = render_block(child, ctx, cx, list_depth) {
                    let mut wrap = div().w_full().min_w_0().flex().flex_col().child(el);
                    if i + 1 < n {
                        wrap = wrap.mb(px(6.));
                    }
                    inner_col = inner_col.child(wrap);
                }
            }
            let bar_color = if ctx.quiet {
                p.c(&p.text_muted)
            } else {
                p.c(&p.accent)
            };
            Some(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(5.))
                    .bg(p.c(&p.bg_card))
                    .px(px(12.))
                    .py(px(8.))
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .child(
                        div()
                            .w(px(3.))
                            .self_stretch()
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(bar_color)
                            .opacity(if ctx.quiet { 0.55 } else { 0.8 }),
                    )
                    .child(inner_col)
                    .into_any_element(),
            )
        }
        Node::List(list) => {
            let mut col = div().w_full().min_w_0().flex().flex_col();
            let start = list.start.unwrap_or(1) as usize;
            let n = list.children.len();
            for (i, item) in list.children.iter().enumerate() {
                if let Node::ListItem(li) = item {
                    col = col.child(render_list_item(
                        li,
                        list.ordered,
                        start + i,
                        ctx,
                        cx,
                        list_depth,
                        i + 1 < n,
                    ));
                }
            }
            Some(col.into_any_element())
        }
        Node::ThematicBreak(_) => Some(
            div()
                .w_full()
                .h(px(1.))
                .bg(p.c(&p.border_subtle))
                .into_any_element(),
        ),
        Node::Table(table) => Some(render_table(table, ctx, cx)),
        Node::FootnoteDefinition(f) => {
            // Render as a quiet footnote paragraph with its label badge.
            let label = f.label.clone().unwrap_or_else(|| f.identifier.clone());
            let mut inner_col = div().flex_1().min_w_0().flex().flex_col();
            for child in &f.children {
                if let Some(el) = render_block(child, ctx, cx, list_depth) {
                    inner_col = inner_col.child(el);
                }
            }
            Some(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(p.c(&p.text_muted))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .text_color(p.c(&p.accent))
                            .child(format!("[{}]", label)),
                    )
                    .child(inner_col)
                    .into_any_element(),
            )
        }
        Node::MdxFlowExpression(e) => Some(code_block_card(
            ctx.elem_id("expr").to_string(),
            Some("javascript"),
            &e.value,
            ctx,
            cx,
        )),
        Node::MdxjsEsm(e) => Some(code_block_card(
            ctx.elem_id("esm").to_string(),
            Some("javascript"),
            &e.value,
            ctx,
            cx,
        )),
        Node::MdxJsxTextElement(_) | Node::MdxJsxFlowElement(_) => {
            let text = node.to_string();
            if text.trim().is_empty() {
                None
            } else {
                Some(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(ctx.body_size))
                        .line_height(px(ctx.line_height))
                        .text_color(ctx.base_color)
                        .child(text)
                        .into_any_element(),
                )
            }
        }
        _ => {
            let text = node.to_string();
            if text.trim().is_empty() {
                None
            } else {
                Some(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(ctx.body_size))
                        .line_height(px(ctx.line_height))
                        .text_color(ctx.base_color)
                        .child(text)
                        .into_any_element(),
                )
            }
        }
    }
}

fn inline_nodes_are_blank(nodes: &[Node]) -> bool {
    nodes.iter().all(|n| match n {
        Node::Text(t) => t.value.trim().is_empty(),
        _ => false,
    })
}

fn render_list_item(
    li: &mdast::ListItem,
    ordered: bool,
    index: usize,
    ctx: &RenderCtx<'_>,
    cx: &mut Context<PrimeAgentApp>,
    list_depth: usize,
    has_next: bool,
) -> gpui_kit::Div {
    let p = ctx.p;
    let indent_px = 18.0 + (list_depth as f32 * 18.0).min(72.0);
    let marker_w = if ordered { 24.0 } else { 16.0 };

    // Top-level item content (paragraphs, code blocks, blockquotes) and nested lists.
    let mut body_col = div().flex_1().min_w_0().w_full().flex().flex_col();
    let mut para_parts: Vec<Node> = Vec::new();
    let mut body_blocks: Vec<AnyElement> = Vec::new();

    // Group consecutive paragraphs softly (tight list items typically hold a
    // single paragraph followed by a nested list); flush paragraphs before
    // non-paragraph blocks so lists and code cards never get swallowed.
    for child in &li.children {
        match child {
            Node::List(_) => {
                flush_list_paragraphs(&mut para_parts, &mut body_blocks, ctx);
                if let Some(el) = render_block(child, ctx, cx, list_depth + 1) {
                    let w = div().w_full().min_w_0().pl(px(10.)).pt(px(3.)).child(el);
                    body_blocks.push(w.into_any_element());
                }
            }
            Node::Paragraph(para) => {
                para_parts.push(Node::Paragraph(para.clone()));
            }
            other => {
                flush_list_paragraphs(&mut para_parts, &mut body_blocks, ctx);
                if let Some(el) = render_block(other, ctx, cx, list_depth) {
                    body_blocks.push(el);
                }
            }
        }
    }
    flush_list_paragraphs(&mut para_parts, &mut body_blocks, ctx);

    for (i, el) in body_blocks.into_iter().enumerate() {
        if i > 0 {
            body_col = body_col.child(div().h(px(3.)).w_full());
        }
        body_col = body_col.child(el);
    }

    let marker: AnyElement = if let Some(checked) = li.checked {
        // GFM task list item: small square box, optional check SVG.
        let box_col = if checked {
            p.c(&p.accent)
        } else {
            p.c(&p.text_muted)
        };
        let mut sq = div()
            .mt(px(3.5))
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .rounded(px(3.))
            .border_1()
            .border_color(box_col)
            .flex()
            .items_center()
            .justify_center();
        if checked {
            sq = sq.bg(p.c(&p.accent_soft)).child(icon("check", 9.5, p.c(&p.accent)));
        }
        sq.into_any_element()
    } else if ordered {
        div()
            .w(px(marker_w - 4.))
            .flex_shrink_0()
            .font_family(MONO_FONT)
            .text_size(px((ctx.body_size - 1.0).max(10.)))
            .line_height(px(ctx.line_height))
            .text_color(p.c(&p.text_muted))
            .text_right()
            .pr(px(2.))
            .child(format!("{}.", index))
            .into_any_element()
    } else {
        // Geometric bullet (filled dot or small ring for deeper levels).
        let dot_size = if list_depth == 0 { 5.0 } else { 4.0 };
        div()
            .w(px(16.))
            .flex_shrink_0()
            .pt(px(7.5))
            .flex()
            .items_start()
            .child(
                div()
                    .w(px(dot_size))
                    .h(px(dot_size))
                    .rounded_full()
                    .bg(if ctx.quiet {
                        p.c(&p.text_muted)
                    } else {
                        p.c(&p.text_secondary)
                    }),
            )
            .into_any_element()
    };

    let gap = if li.checked.is_some() { 8.0 } else if ordered { 8.0 } else { 0.0 };

    div()
        .w_full()
        .min_w_0()
        .pl(px(if list_depth == 0 { indent_px - 18.0 } else { 0.0 }))
        .flex()
        .flex_row()
        .gap(px(gap))
        .child(
            div()
                .w(px(if li.checked.is_some() || ordered { marker_w } else { 16.0 }))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .justify_end()
                .child(marker),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pt(px(0.5))
                .pb(px(if has_next { 3.0 } else { 0.0 }))
                .child(body_col),
        )
}

fn flush_list_paragraphs(
    pending: &mut Vec<Node>,
    out: &mut Vec<AnyElement>,
    ctx: &RenderCtx<'_>,
) {
    if pending.is_empty() {
        return;
    }
    // Flatten paragraphs into lines separated by a line break (tight list item feel).
    let mut children: Vec<Node> = Vec::new();
    for (i, pnode) in pending.drain(..).enumerate() {
        if let Node::Paragraph(p) = pnode {
            if i > 0 {
                children.push(Node::Break(mdast::Break { position: None }));
            }
            children.extend(p.children);
        }
    }
    if !inline_nodes_are_blank(&children) {
        let inline = build_inline(&children, &InlineStyle::default(), ctx);
        out.push(render_inline_element(inline, ctx, TextAlign::Left).into_any_element());
    }
}

fn render_table(table: &mdast::Table, ctx: &RenderCtx<'_>, _cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let p = ctx.p;
    let mut rows: Vec<Vec<Vec<Node>>> = Vec::new();
    for r in &table.children {
        if let Node::TableRow(row) = r {
            rows.push(
                row.children
                    .iter()
                    .map(|c| match c {
                        Node::TableCell(tc) => tc.children.clone(),
                        _ => vec![c.clone()],
                    })
                    .collect(),
            );
        }
    }
    if rows.is_empty() {
        return div().into_any_element();
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);

    // Compute proportional column weights and readable minimum widths from cell text lengths
    // so narrow tables fill 100% width while wide tables scroll horizontally instead of crushing.
    let mut weights = vec![4.0f32; cols];
    let mut col_min_w = vec![72.0f32; cols];
    for c in 0..cols {
        let mut max_len = 4usize;
        for r in &rows {
            if let Some(cell) = r.get(c) {
                let plain: String = cell.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
                let len = plain.chars().count().min(28).max(3);
                max_len = max_len.max(len);
            }
        }
        weights[c] = max_len as f32;
        col_min_w[c] = (max_len as f32 * 6.8 + 24.0).clamp(72.0, 180.0);
    }
    let sum_w: f32 = weights.iter().sum::<f32>().max(1.0);
    for w in &mut weights {
        *w = *w / sum_w;
    }

    let mut table_col = div()
        .min_w_full()
        .rounded(px(6.))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .overflow_hidden()
        .flex()
        .flex_col()
        .bg(p.c(&p.bg_base));

    let nrows = rows.len();
    for (ri, row) in rows.iter().enumerate() {
        let is_header = ri == 0;

        let mut row_div = div().w_full().flex().flex_row();
        if is_header {
            row_div = row_div.bg(p.c(&p.bg_card));
            if nrows > 1 {
                row_div = row_div.border_b_1().border_color(p.c(&p.border_subtle));
            }
        } else if ri + 1 < nrows {
            row_div = row_div.border_b_1().border_color(p.c(&p.border_subtle));
        }

        for c in 0..cols {
            let align = table.align.get(c).copied().unwrap_or(AlignKind::None);
            let ta = match align {
                AlignKind::Right => TextAlign::Right,
                AlignKind::Center => TextAlign::Center,
                _ => TextAlign::Left,
            };
            let cell_children = row.get(c).cloned().unwrap_or_default();
            let inline = build_inline(&cell_children, &InlineStyle::default(), ctx);
            let mut cell_div = div()
                .min_w(px(col_min_w[c]))
                .px(px(10.))
                .py(px(6.))
                .flex()
                .flex_col()
                .text_size(px(ctx.body_size - 0.5))
                .line_height(px(ctx.line_height - 2.))
                .text_align(ta);
            cell_div = cell_div
                .flex_grow(weights[c].max(0.05))
                .flex_shrink(1.0)
                .flex_basis(px(col_min_w[c]));
            if is_header {
                cell_div = cell_div
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if ctx.quiet { ctx.base_color } else { p.c(&p.text_primary) });
            } else {
                cell_div = cell_div.text_color(ctx.base_color);
            }
            cell_div = cell_div.child(build_inline_mixed_pills(&inline, ctx, ta, false));

            row_div = row_div.child(cell_div);
        }
        table_col = table_col.child(row_div);
    }

    // Horizontal scroll wrapper for wide tables (stateful id required).
    div()
        .id(ctx.elem_id("tbl-scroll"))
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .child(table_col)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Inline rendering with flat non-overlapping byte runs
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct InlineStyle {
    color: Option<Hsla>,
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

#[derive(Default, Clone)]
struct InlineBuffer {
    text: String,
    // (range, style, font_family_override)
    spans: Vec<(Range<usize>, InlineStyle)>,
    // Byte ranges in `text` covered by an explicit Markdown Link (or LinkReference).
    // These render as link pills rather than bare URL pills or underline text.
    link_ranges: Vec<Range<usize>>,
}

impl InlineBuffer {
    fn push_str(&mut self, s: &str, style: &InlineStyle) {
        if s.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(s);
        let end = self.text.len();
        if let Some(last) = self.spans.last_mut() {
            if last.1.same_run(style) && last.0.end == start {
                last.0.end = end;
                return;
            }
        }
        self.spans.push((start..end, style.clone()));
    }
}

impl InlineStyle {
    fn same_run(&self, other: &Self) -> bool {
        self.color == other.color
            && self.bold == other.bold
            && self.italic == other.italic
            && self.strike == other.strike
            && self.code == other.code
            && self.link == other.link
    }

    fn to_highlight(&self, ctx: &RenderCtx<'_>) -> Option<HighlightStyle> {
        let p = ctx.p;
        let mut h = HighlightStyle::default();
        let mut changed = false;
        if let Some(c) = self.color {
            h.color = Some(c);
            changed = true;
        } else if self.link.is_some() {
            h.color = Some(ctx.link_color());
            h.underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: None,
                wavy: false,
            });
            changed = true;
        } else if self.code {
            h.color = Some(ctx.code_text_color());
            changed = true;
        }
        if self.bold {
            h.font_weight = Some(FontWeight::BOLD);
            changed = true;
        }
        if self.italic {
            h.font_style = Some(FontStyle::Italic);
            changed = true;
        }
        if self.strike {
            h.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.),
                color: Some(p.c(&p.text_muted)),
            });
            changed = true;
        }
        if self.code {
            h.background_color = Some(p.c(&p.code_bg));
            changed = true;
        }
        if changed {
            Some(h)
        } else {
            None
        }
    }
}

fn build_inline(nodes: &[Node], base: &InlineStyle, ctx: &RenderCtx<'_>) -> InlineBuffer {
    let mut buf = InlineBuffer::default();
    append_inline(nodes, base, ctx, &mut buf, 0);
    buf
}

fn append_inline(
    nodes: &[Node],
    style: &InlineStyle,
    ctx: &RenderCtx<'_>,
    buf: &mut InlineBuffer,
    depth: usize,
) {
    if depth > 32 {
        // Deep nesting guard: emit literal plain text rather than recursing forever.
        for n in nodes {
            buf.push_str(&n.to_string(), style);
        }
        return;
    }
    for node in nodes {
        match node {
            Node::Text(t) => {
                // Replace soft newlines from CommonMark with a space for natural flow,
                // unless already preceded by whitespace. InlineCode sets `code = true`
                // and never comes through here, so backtick code is never linkified.
                let v = normalize_soft_newlines(&t.value);
                if style.code || !v.contains("://") {
                    buf.push_str(&v, style);
                } else {
                    for seg in link_pills::split_bare_urls_in_text(&v) {
                        match seg {
                            link_pills::BareUrlSegment::Text(s) => buf.push_str(&s, style),
                            link_pills::BareUrlSegment::Url(u) => {
                                let mut st = style.clone();
                                if style.link.is_none() && u.to_ascii_lowercase().starts_with("file://") {
                                    st.link = Some(u.clone());
                                }
                                buf.push_str(&u, &st);
                            }
                        }
                    }
                }
            }
            Node::Strong(s) => {
                let mut st = style.clone();
                st.bold = true;
                append_inline(&s.children, &st, ctx, buf, depth + 1);
            }
            Node::Emphasis(e) => {
                let mut st = style.clone();
                st.italic = true;
                append_inline(&e.children, &st, ctx, buf, depth + 1);
            }
            Node::Delete(d) => {
                let mut st = style.clone();
                st.strike = true;
                append_inline(&d.children, &st, ctx, buf, depth + 1);
            }
            Node::InlineCode(c) => {
                let mut st = style.clone();
                st.code = true;
                buf.push_str(&c.value, &st);
            }
            Node::InlineMath(m) => {
                let pretty = latex_to_unicode_cached(&m.value);
                let mut st = style.clone();
                st.code = true;
                buf.push_str(&pretty, &st);
            }
            Node::Break(_) => {
                buf.push_str("\n", style);
            }
            Node::Link(l) => {
                let mut st = style.clone();
                st.link = Some(l.url.clone());
                let start = buf.text.len();
                append_inline(&l.children, &st, ctx, buf, depth + 1);
                if buf.text.len() > start {
                    buf.link_ranges.push(start..buf.text.len());
                }
            }
            Node::LinkReference(lr) => {
                if let Some(url) = ctx.definitions.get(&lr.identifier.to_lowercase()) {
                    let mut st = style.clone();
                    st.link = Some(url.clone());
                    let start = buf.text.len();
                    append_inline(&lr.children, &st, ctx, buf, depth + 1);
                    if buf.text.len() > start {
                        buf.link_ranges.push(start..buf.text.len());
                    }
                } else {
                    append_inline(&lr.children, style, ctx, buf, depth + 1);
                }
            }
            Node::FootnoteReference(fr) => {
                let label = fr.label.clone().unwrap_or_else(|| fr.identifier.clone());
                buf.push_str(&format!("[{}]", label), style);
            }
            Node::Image(img) => {
                // Render a compact image reference chip text (never fetch remote images).
                let alt = if img.alt.trim().is_empty() {
                    "image".to_string()
                } else {
                    img.alt.clone()
                };
                let label = format!("[{}]", alt);
                let mut st = style.clone();
                st.link = Some(img.url.clone());
                buf.push_str(&label, &st);
            }
            Node::ImageReference(ir) => {
                let label = format!("[{}]", if ir.alt.trim().is_empty() { "image" } else { &ir.alt });
                buf.push_str(&label, style);
            }
            Node::Html(h) => {
                let cleaned = clean_inline_html(&h.value);
                if !cleaned.is_empty() {
                    buf.push_str(&cleaned, style);
                }
            }
            Node::MdxTextExpression(e) => {
                let mut st = style.clone();
                st.code = true;
                buf.push_str(&e.value, &st);
            }
            other => {
                // Any future mdast node type: never drop its text content.
                buf.push_str(&other.to_string(), style);
            }
        }
    }
}

fn normalize_soft_newlines(s: &str) -> String {
    if !s.contains('\n') {
        return s.to_string();
    }
    s.replace("\r\n", "\n").replace('\n', " ")
}

fn clean_inline_html(s: &str) -> String {
    // Drop pure tags (e.g. <br>, <span>) and keep text outside tags.
    if !s.contains('<') {
        return s.to_string();
    }
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    if s.contains("<br") {
        out.push('\n');
    }
    out
}

fn render_inline_element(inline: InlineBuffer, ctx: &RenderCtx<'_>, align: TextAlign) -> gpui_kit::Div {
    let dbg_id = format!("md-body-{}-{}", ctx.id_prefix, MD_SEG_SEQ.with(|c| c.get()));
    let body = build_inline_or_path_pills(&inline, ctx, align);
    let block_key = ctx.id_prefix.clone();
    let leaf_ctx = crate::components::chat_interaction::extract_leaf_id_from_block_key(&block_key).to_string();
    let text_ctx = chat_history_cache::shared_block_text(&inline.text);
    div()
        .debug_selector(move || dbg_id)
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .text_size(px(ctx.body_size))
        .line_height(px(ctx.line_height))
        .text_color(ctx.base_color)
        .text_align(align)
        .cursor_text()
        .on_mouse_down(MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
            if crate::components::path_pills::path_pill_context_menu_is_open()
                || link_pills::link_pill_context_menu_is_open()
            {
                return;
            }
            crate::components::chat_interaction::open_context_menu_for_block(
                &leaf_ctx,
                &block_key,
                text_ctx.as_ref(),
                f32::from(ev.position.x),
                f32::from(ev.position.y),
                0,
                None,
            );
            cx.stop_propagation();
        })
        .child(body)
}

/// When path pills are enabled and at least one real local path is present in the inline text,
/// split the inline buffer into Text spans (preserving inline highlights / code fonts) and
/// clickable path capsules laid out in a wrapping row.
fn build_inline_or_path_pills(
    inline: &InlineBuffer,
    ctx: &RenderCtx<'_>,
    align: TextAlign,
) -> AnyElement {
    build_inline_mixed_pills(inline, ctx, align, true)
}

/// Render an inline buffer with interactive link pills for explicit Markdown
/// `Link` ranges and bare URLs (never inline code), plus optional `path_pills`
/// on remaining plain text runs.
fn build_inline_mixed_pills(
    inline: &InlineBuffer,
    ctx: &RenderCtx<'_>,
    align: TextAlign,
    allow_path_pills: bool,
) -> AnyElement {
    // Collect non-overlapping (byte range, url, explicit label) link intervals
    // from `inline.link_ranges` (explicit Markdown links), plus bare `http(s)://`
    // and `file://` URLs appearing inside plain (non-code, non-link) text spans.
    let mut link_hits: Vec<(Range<usize>, String, String)> = Vec::new();
    for r in &inline.link_ranges {
        if r.start < r.end && r.end <= inline.text.len() && inline.text.is_char_boundary(r.start) && inline.text.is_char_boundary(r.end) {
            let label = inline.text[r.clone()].to_string();
            let url = link_url_for_range(inline, r).unwrap_or_else(|| label.clone());
            link_hits.push((r.clone(), url, label));
        }
    }
    // Sort and merge/drop overlapping explicit ranges.
    link_hits.sort_by_key(|h| h.0.start);
    let mut merged: Vec<(Range<usize>, String, String)> = Vec::new();
    for h in link_hits {
        if let Some(last) = merged.last_mut() {
            if h.0.start < last.0.end {
                continue;
            }
        }
        merged.push(h);
    }

    // Scan non-code gaps for bare `http(s)://` URLs that survived GFM (e.g. after
    // punctuation that GFM left outside, or inside non-Link text runs).
    if inline.text.contains("://") {
        // Exact scan over text spans with `code == false` and `link.is_none()`:
        for (r, st) in &inline.spans {
            if st.code || st.link.is_some() || r.start >= r.end || r.end > inline.text.len() {
                continue;
            }
            if !inline.text.is_char_boundary(r.start) || !inline.text.is_char_boundary(r.end) {
                continue;
            }
            let slice = &inline.text[r.clone()];
            if !slice.contains("://") {
                continue;
            }
            let mut off = 0usize;
            for seg in link_pills::split_bare_urls_in_text(slice) {
                match seg {
                    link_pills::BareUrlSegment::Text(s) => off += s.len(),
                    link_pills::BareUrlSegment::Url(u) => {
                        let a = r.start + off;
                        let b = a + u.len();
                        off += u.len();
                        if link_pills::is_supported_link_url(&u)
                            && !merged.iter().any(|m| a < m.0.end && b > m.0.start)
                        {
                            merged.push((a..b, u.clone(), u));
                        }
                    }
                }
            }
        }
        merged.sort_by_key(|h| h.0.start);
        merged.dedup_by_key(|h| h.0.start);
    }

    // Only produce link pills for URLs with a supported scheme; unsafe URLs
    // (javascript:, etc.) stay styled plain text without a clickable capsule.
    merged.retain(|(r, url, label)| {
        link_pills::parsed_link_cached(url, Some(label.as_str()))
            .or_else(|| link_pills::parsed_link_cached(url, None))
            .is_some()
            && inline.text.get(r.clone()).is_some()
    });
    let has_links = !merged.is_empty();

    // Path pills: optional, skipped cleanly on segments overlapping link pills.
    let allow_paths = allow_path_pills
        && crate::components::path_pills::path_pills_enabled()
        && inline.text.as_bytes().iter().any(|b| matches!(b, b'/' | b'\\'));

    if !has_links && !allow_paths {
        return build_styled_or_interactive(inline, ctx);
    }
    if has_links && !allow_paths {
        return build_wrapping_rich_row(inline, ctx, align, &merged, None);
    }

    // Compute path hits only on non-link plain text so URL path segments never
    // get misinterpreted as local file paths.
    let mut non_link_segments: Vec<(usize, String)> = Vec::new();
    let mut cur = 0usize;
    for (r, _, _) in &merged {
        if r.start > cur && inline.text.is_char_boundary(cur) && inline.text.is_char_boundary(r.start) {
            non_link_segments.push((cur, inline.text[cur..r.start].to_string()));
        }
        cur = cur.max(r.end);
    }
    if cur < inline.text.len() {
        non_link_segments.push((cur, inline.text[cur..].to_string()));
    }

    let mut path_hits: Vec<(Range<usize>, String, String, bool)> = Vec::new();
    for (base_off, txt) in &non_link_segments {
        if !txt.contains('/') && !txt.contains('\\') {
            continue;
        }
        // Use running byte cursor over segment pieces.
        let mut off = 0usize;
        for pseg in crate::components::path_pills::split_inline_text_into_path_segments_nonblocking(txt) {
            match pseg {
                crate::components::path_pills::PathTextSegment::Text(t) => off += t.len(),
                crate::components::path_pills::PathTextSegment::Path { full_path, display, is_dir } => {
                    let a = base_off + off;
                    let b = a + full_path.len();
                    off = b - base_off;
                    path_hits.push((a..b, full_path, display, is_dir));
                }
            }
        }
    }
    path_hits.sort_by_key(|h| h.0.start);
    if !has_links && path_hits.is_empty() {
        return build_styled_or_interactive(inline, ctx);
    }

    build_wrapping_rich_row_with_paths(inline, ctx, align, &merged, &path_hits)
}

fn link_url_for_range(inline: &InlineBuffer, range: &Range<usize>) -> Option<String> {
    // Prefer explicit URL stored on span covering range start.
    for (r, st) in &inline.spans {
        if r.start >= range.start && r.start < range.end || (range.start >= r.start && range.start < r.end) {
            if let Some(u) = &st.link {
                return Some(u.clone());
            }
        }
    }
    None
}

struct RichPillItem {
    range: Range<usize>,
    url: Option<String>,
    label: String,
    path: Option<(String, String, bool)>,
}

fn build_wrapping_rich_row(
    inline: &InlineBuffer,
    ctx: &RenderCtx<'_>,
    align: TextAlign,
    links: &[(Range<usize>, String, String)],
    paths: Option<&[(Range<usize>, String, String, bool)]>,
) -> AnyElement {
    let mut items: Vec<RichPillItem> = links
        .iter()
        .map(|(r, u, l)| RichPillItem {
            range: r.clone(),
            url: Some(u.clone()),
            label: l.clone(),
            path: None,
        })
        .collect();
    if let Some(ps) = paths {
        for (r, fp, disp, is_dir) in ps {
            items.push(RichPillItem {
                range: r.clone(),
                url: None,
                label: disp.clone(),
                path: Some((fp.clone(), disp.clone(), *is_dir)),
            });
        }
    }
    items.sort_by_key(|it| it.range.start);
    items.dedup_by_key(|it| it.range.start);

    let row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(0.))
        .text_size(px(ctx.body_size))
        .line_height(px(ctx.line_height))
        .text_color(ctx.base_color)
        .text_align(align);

    let row = render_rich_items_into_row(row, inline, ctx, &items);
    row.into_any_element()
}

fn build_wrapping_rich_row_with_paths(
    inline: &InlineBuffer,
    ctx: &RenderCtx<'_>,
    align: TextAlign,
    links: &[(Range<usize>, String, String)],
    paths: &[(Range<usize>, String, String, bool)],
) -> AnyElement {
    build_wrapping_rich_row(inline, ctx, align, links, Some(paths))
}

fn render_rich_items_into_row(
    mut row: gpui_kit::Div,
    inline: &InlineBuffer,
    ctx: &RenderCtx<'_>,
    items: &[RichPillItem],
) -> gpui_kit::Div {
    let sel_bg = ctx.p.c(&ctx.p.accent).alpha(0.38);
    let group_key = ctx.id_prefix.clone();
    let mut cwd_hint_lazy: Option<Option<String>> = None;
    let mut byte_cursor = 0usize;
    let mut seg_ord = 0usize;

    let push_text = |row: gpui_kit::Div, t: &str, start: usize, end: usize, seg_ord: &mut usize| -> gpui_kit::Div {
        if t.is_empty() || start >= end || end > inline.text.len() {
            return row;
        }
        if !inline.text.is_char_boundary(start) || !inline.text.is_char_boundary(end) {
            return row;
        }
        let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
        let mut fonts: Vec<(Range<usize>, SharedString)> = Vec::new();
        for (range, st) in &inline.spans {
            let a = range.start.max(start);
            let b = range.end.min(end);
            if a >= b || b > inline.text.len() || !inline.text.is_char_boundary(a) || !inline.text.is_char_boundary(b) {
                continue;
            }
            if let Some(h) = st.to_highlight(ctx) {
                let local = (a - start)..(b - start);
                if let Some(last) = highlights.last_mut() {
                    if last.0.end == local.start && last.1 == h {
                        last.0.end = local.end;
                        continue;
                    }
                }
                highlights.push((local, h));
            }
            if st.code {
                fonts.push(((a - start)..(b - start), SharedString::new_static(MONO_FONT)));
            }
        }
        let ord = next_md_seg_ord();
        let seg_id = format!("{}-pillseg-{}-{}", ctx.id_prefix, seg_ord, ord);
        *seg_ord += 1;
        let sel = crate::components::chat_interaction::SelectableText::new(
            t,
            &ctx.id_prefix,
            &ctx.id_prefix,
            0,
            None,
            sel_bg,
            highlights,
        )
        .with_group_key(group_key.clone())
        .with_segment_id(seg_id, ord)
        .with_font_family_overrides(fonts);
        row.child(div().min_w_0().max_w_full().child(sel))
    };

    for item in items {
        if item.range.start < byte_cursor
            || item.range.end > inline.text.len()
            || !inline.text.is_char_boundary(item.range.start)
            || !inline.text.is_char_boundary(item.range.end)
        {
            continue;
        }
        if item.range.start > byte_cursor {
            row = push_text(row, &inline.text[byte_cursor..item.range.start], byte_cursor, item.range.start, &mut seg_ord);
        }
        byte_cursor = item.range.end;
        let pill_id = format!("{}-pill-{}", ctx.id_prefix, seg_ord);
        seg_ord += 1;
        if let Some((full_path, display, is_dir)) = &item.path {
            let cwd_val = cwd_hint_lazy.get_or_insert_with(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()));
            let app_cwd = cwd_val.as_deref();
            row = row.child(crate::components::path_pills::render_path_pill(
                pill_id,
                full_path,
                display,
                *is_dir,
                ctx.body_size,
                ctx.p,
                app_cwd,
            ));
        } else if let Some(url) = &item.url {
            if let Some(pl) = link_pills::parsed_link_cached(url, Some(&item.label))
                .or_else(|| link_pills::parsed_link_cached(url, None))
            {
                row = row.child(link_pills::render_link_pill(pill_id, &pl, ctx.body_size, ctx.p));
            } else {
                row = push_text(row, &inline.text[item.range.clone()], item.range.start, item.range.end, &mut seg_ord);
            }
        }
    }

    if byte_cursor < inline.text.len() {
        row = push_text(row, &inline.text[byte_cursor..], byte_cursor, inline.text.len(), &mut seg_ord);
    }
    row
}

fn build_styled_or_interactive(inline: &InlineBuffer, ctx: &RenderCtx<'_>) -> AnyElement {
    use crate::components::chat_interaction::SelectableText;
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut fonts: Vec<(Range<usize>, SharedString)> = Vec::new();

    for (range, st) in &inline.spans {
        if range.start >= range.end || range.end > inline.text.len() || !inline.text.is_char_boundary(range.start) || !inline.text.is_char_boundary(range.end) {
            continue;
        }
        if let Some(h) = st.to_highlight(ctx) {
            if let Some(last) = highlights.last_mut() {
                if last.0.end == range.start && last.1 == h {
                    last.0.end = range.end;
                } else {
                    highlights.push((range.clone(), h));
                }
            } else {
                highlights.push((range.clone(), h));
            }
        }
        if st.code {
            fonts.push((range.clone(), SharedString::new_static(MONO_FONT)));
        }
    }

    let ord = next_md_seg_ord();
    let seg_id = format!("{}-seg-{}", ctx.id_prefix, ord);
    let block_key = ctx.id_prefix.clone();
    let leaf_id = crate::components::chat_interaction::extract_leaf_id_from_block_key(&block_key).to_string();
    let sel_bg = ctx.p.c(&ctx.p.accent).alpha(0.38);
    let group_key = ctx.id_prefix.clone();
    let sel = SelectableText::new(&inline.text, &block_key, &leaf_id, 0, None, sel_bg, highlights)
        .with_group_key(group_key)
        .with_segment_id(seg_id, ord)
        .with_font_family_overrides(fonts);
    div()
        .w_full()
        .min_w_0()
        .cursor_text()
        .on_mouse_down(MouseButton::Right, {
            let leaf_ctx = leaf_id.clone();
            let key_ctx = block_key.clone();
            let text_ctx = inline.text.clone();
            move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                if crate::components::path_pills::path_pill_context_menu_is_open()
                    || link_pills::link_pill_context_menu_is_open()
                {
                    return;
                }
                crate::components::chat_interaction::open_context_menu_for_block(&leaf_ctx, &key_ctx, &text_ctx, f32::from(ev.position.x), f32::from(ev.position.y), 0, None);
                cx.stop_propagation();
            }
        })
        .child(sel)
        .into_any_element()
}

#[allow(dead_code)]
fn is_safe_link(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://") || u.starts_with("mailto:")
}

#[allow(dead_code)]
fn open_external_url(cx: &mut gpui_kit::App, url: &str) {
    if !is_safe_link(url) {
        return;
    }
    cx.open_url(url);
}

// ---------------------------------------------------------------------------
// Fenced code block card + lightweight multi-language syntax highlighter
// ---------------------------------------------------------------------------

fn code_copied_map() -> &'static Mutex<HashMap<String, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

type CodeHighlightLruCache = chat_history_cache::ContentKeyedCache<Vec<Vec<(Range<usize>, HighlightStyle)>>>;

fn code_highlight_key(code: &str, lang_kind: LangKind, colors: &HlColors, quiet: bool) -> u64 {
    let mut h = stable_hash64(code.as_bytes());
    let lang_tag = lang_kind as u64 + 1;
    h ^= lang_tag.wrapping_mul(0x9e3779b97f4a7c15);
    h = h.rotate_left(17);
    let channel_bits = [
        colors.kw.h.to_bits(), colors.kw.s.to_bits(), colors.kw.l.to_bits(), colors.kw.a.to_bits(),
        colors.string.h.to_bits(), colors.string.s.to_bits(), colors.string.l.to_bits(), colors.string.a.to_bits(),
        colors.num.h.to_bits(), colors.num.s.to_bits(), colors.num.l.to_bits(), colors.num.a.to_bits(),
        colors.comment.h.to_bits(), colors.comment.s.to_bits(), colors.comment.l.to_bits(), colors.comment.a.to_bits(),
        colors.func.h.to_bits(), colors.func.s.to_bits(), colors.func.l.to_bits(), colors.func.a.to_bits(),
        if quiet { 1 } else { 0 },
    ];
    for b in channel_bits {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn code_block_card(
    elem_base: String,
    lang: Option<&str>,
    code: &str,
    ctx: &RenderCtx<'_>,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let p = ctx.p;
    let lang_clean = lang
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    let lang_label = if lang_clean.is_empty() {
        "text".to_string()
    } else {
        canonical_lang_label(&lang_clean)
    };

    let copy_id = format!("{}-copy", elem_base);
    let code_for_click = code.to_string();
    let copy_id_for_task = copy_id.clone();

    let recently_copied = code_copied_map()
        .lock()
        .ok()
        .and_then(|m| m.get(&copy_id).map(|t| t.elapsed() < Duration::from_millis(1500)))
        .unwrap_or(false);

    let icon_name = if recently_copied { "check" } else { "copy" };
    let icon_color = if recently_copied {
        p.c(&p.success)
    } else {
        p.c(&p.text_muted)
    };
    let hover_bg = p.c(&p.bg_hover);
    let tip_text = if recently_copied { "Copied" } else { "Copy code" };

    let mut copy_btn = div()
        .id(SharedString::from(copy_id.clone()))
        .h(px(22.))
        .rounded(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .tooltip(move |window, cx| {
            Tooltip::new(tip_text).build(window, cx)
        })
        .on_click(cx.listener(move |_this, _, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(ClipboardItem::new_string(code_for_click.clone()));
            if let Ok(mut m) = code_copied_map().lock() {
                m.insert(copy_id.clone(), Instant::now());
            }
            let task_key = copy_id_for_task.clone();
            cx.spawn(async move |weak, async_cx| {
                async_cx
                    .background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                let _ = weak.update(async_cx, |_app, cx| {
                    if let Ok(mut m) = code_copied_map().lock() {
                        m.remove(&task_key);
                    }
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
        }))
        .child(icon(icon_name, 12.5, icon_color));
    if recently_copied {
        copy_btn = copy_btn
            .px(px(6.))
            .bg(p.c(&p.success).alpha(0.12))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(icon_color)
                    .child("Copied"),
            );
    } else {
        copy_btn = copy_btn.w(px(24.));
    }

    let header = div()
        .w_full()
        .h(px(27.))
        .min_w_0()
        .px(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(p.c(&p.bg_card))
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(icon("code", 12., p.c(&p.text_muted)))
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .text_color(p.c(&p.text_muted))
                        .child(lang_label),
                ),
        )
        .child(copy_btn);

    // Code body: highlight lines with cross-line block comment state.
    let lang_kind = LangKind::from_tag(&lang_clean);
    let code_lines: Vec<&str> = code.split('\n').collect();
    let mut body_col = div()
        .w_full()
        .min_w_0()
        .bg(p.c(&p.code_bg))
        .font_family(MONO_FONT)
        .text_size(px(ctx.code_font_size))
        .line_height(px(ctx.code_font_size * 1.55))
        .px(px(12.))
        .py(px(9.))
        .flex()
        .flex_col()
        .gap(px(0.));

    let fg = if ctx.quiet {
        p.c(&p.text_secondary)
    } else {
        p.c(&p.text_primary)
    };
    let colors = HlColors::from_palette(p);

    // Cache cross-line syntax highlight runs per code block content + language + theme colors.
    // Previously every frame re-lexed every line of every code block in the rendered history window.
    let hl_cache_key = (code_highlight_key(code, lang_kind, &colors, ctx.quiet), code.len());
    let cached_hl = MD_CODE_HL_CACHE.with(|c| c.borrow_mut().get(hl_cache_key));
    let hl_lines: Arc<Vec<Vec<(Range<usize>, HighlightStyle)>>> = match cached_hl {
        Some(entry) => entry,
        None => {
            let mut hl_state = HlState::default();
            let computed = Arc::new(
                code_lines
                    .iter()
                    .map(|line| highlight_code_line(line, lang_kind, &mut hl_state, &colors))
                    .collect::<Vec<_>>(),
            );
            let weight = code.len().max(512) * 3;
            MD_CODE_HL_CACHE.with(|c| c.borrow_mut().insert(hl_cache_key, computed.clone(), weight));
            computed
        }
    };

    let code_group = format!("{}-code", elem_base);
    let code_sel_bg = p.c(&p.accent).alpha(0.38);
    let code_font_overrides: Vec<(Range<usize>, SharedString)> = Vec::new();
    for (li, line) in code_lines.iter().enumerate() {
        let display = if line.is_empty() { " " } else { line };
        let hl = hl_lines.get(li).cloned().unwrap_or_default();
        let seg = crate::components::chat_interaction::SelectableText::new(
            display,
            &code_group,
            &code_group,
            0,
            None,
            code_sel_bg,
            hl,
        )
        .with_group_key(code_group.clone())
        .with_segment_id(format!("{}-line-{}", code_group, li), li)
        .with_logical_text(line)
        .with_font_family_overrides(code_font_overrides.clone());
        let line_el = div()
            .w_full()
            .min_w_0()
            .text_color(fg)
            .cursor_text()
            .child(seg);
        body_col = body_col.child(line_el);
    }

    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.c(&p.code_bg))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(header)
        .child(body_col)
        .into_any_element()
}

fn canonical_lang_label(lang: &str) -> String {
    match lang.to_ascii_lowercase().as_str() {
        "rs" => "rust".into(),
        "py" | "py3" => "python".into(),
        "js" => "javascript".into(),
        "ts" => "typescript".into(),
        "sh" | "shell" => "bash".into(),
        "yml" => "yaml".into(),
        "c++" => "cpp".into(),
        other => other.to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LangKind {
    Rust,
    Python,
    JsTs,
    Go,
    CLike,
    Java,
    Sql,
    Bash,
    Toml,
    Json,
    Yaml,
    Plain,
}

impl LangKind {
    fn from_tag(tag: &str) -> Self {
        match tag.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => LangKind::Rust,
            "python" | "py" | "py3" => LangKind::Python,
            "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "mjs" | "cjs" => LangKind::JsTs,
            "go" | "golang" => LangKind::Go,
            "c" | "h" | "cpp" | "c++" | "cc" | "hpp" | "cxx" | "cs" | "csharp" => LangKind::CLike,
            "java" | "kt" | "kotlin" | "swift" | "scala" => LangKind::Java,
            "sql" | "mysql" | "postgres" | "postgresql" | "sqlite" => LangKind::Sql,
            "bash" | "sh" | "shell" | "zsh" | "ps1" | "powershell" => LangKind::Bash,
            "toml" => LangKind::Toml,
            "json" | "jsonc" => LangKind::Json,
            "yaml" | "yml" => LangKind::Yaml,
            _ => LangKind::Plain,
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            LangKind::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
                "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
                "move", "mut", "pub", "ref", "return", "static", "struct", "super", "trait", "true",
                "type", "unsafe", "use", "where", "while", "Self", "self",
            ],
            LangKind::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
                "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
                "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return",
                "True", "try", "while", "with", "yield",
            ],
            LangKind::JsTs => &[
                "abstract", "any", "as", "async", "await", "boolean", "break", "case", "catch", "class",
                "const", "continue", "default", "delete", "do", "else", "enum", "export", "extends",
                "false", "finally", "for", "from", "function", "if", "implements", "import", "in",
                "instanceof", "interface", "let", "new", "null", "number", "of", "private", "public",
                "readonly", "return", "static", "string", "super", "switch", "this", "throw", "true",
                "try", "type", "typeof", "undefined", "unknown", "var", "void", "while", "yield",
            ],
            LangKind::Go => &[
                "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough",
                "false", "for", "func", "go", "goto", "if", "import", "interface", "map", "nil",
                "package", "range", "return", "select", "struct", "switch", "true", "type", "var",
            ],
            LangKind::CLike => &[
                "auto", "break", "bool", "case", "catch", "char", "class", "const", "constexpr",
                "continue", "default", "delete", "do", "double", "else", "enum", "explicit", "extern",
                "false", "float", "for", "friend", "goto", "if", "inline", "int", "long", "namespace",
                "new", "nullptr", "operator", "private", "protected", "public", "return", "short",
                "signed", "sizeof", "static", "struct", "switch", "template", "this", "throw", "true",
                "try", "typedef", "typename", "union", "unsigned", "using", "virtual", "void",
                "volatile", "while",
            ],
            LangKind::Java => &[
                "abstract", "assert", "boolean", "break", "case", "catch", "class", "const", "continue",
                "default", "do", "double", "else", "enum", "extends", "false", "final", "finally",
                "float", "for", "if", "implements", "import", "instanceof", "int", "interface", "long",
                "native", "new", "null", "package", "private", "protected", "public", "return", "short",
                "static", "strictfp", "super", "switch", "synchronized", "this", "throw", "throws",
                "transient", "true", "try", "void", "volatile", "while",
            ],
            LangKind::Sql => &[
                "select", "from", "where", "group", "by", "order", "having", "limit", "offset", "join",
                "left", "right", "inner", "outer", "full", "cross", "on", "as", "and", "or", "not",
                "null", "is", "in", "like", "between", "insert", "into", "values", "update", "set",
                "delete", "create", "table", "index", "view", "drop", "alter", "add", "primary", "key",
                "foreign", "references", "distinct", "union", "all", "case", "when", "then", "else",
                "end", "asc", "desc",
            ],
            LangKind::Bash => &[
                "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "until",
                "case", "esac", "function", "return", "export", "local", "readonly", "set", "source",
            ],
            LangKind::Toml => &[],
            LangKind::Json => &["true", "false", "null"],
            LangKind::Yaml => &["true", "false", "null", "yes", "no", "on", "off"],
            LangKind::Plain => &[],
        }
    }

    fn line_comment_prefix(self) -> &'static str {
        match self {
            LangKind::Python | LangKind::Bash | LangKind::Yaml | LangKind::Toml => "#",
            LangKind::Sql => "--",
            LangKind::Json => "//",
            LangKind::Plain => "\u{1}", // never matched
            _ => "//",
        }
    }

    fn block_comment_delims(self) -> Option<(&'static str, &'static str)> {
        match self {
            LangKind::Rust | LangKind::JsTs | LangKind::Go | LangKind::CLike | LangKind::Java => Some(("/*", "*/")),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct HlColors {
    kw: Hsla,
    string: Hsla,
    num: Hsla,
    comment: Hsla,
    func: Hsla,
}

impl HlColors {
    fn from_palette(p: &ThemePalette) -> Self {
        Self {
            kw: p.c(&p.code_kw),
            string: p.c(&p.code_str),
            num: p.c(&p.code_num),
            comment: p.c(&p.code_comment),
            func: p.c(&p.code_fn),
        }
    }
}

#[derive(Default)]
struct HlState {
    in_block_comment: bool,
    block_end: &'static str,
}

fn highlight_code_line(
    line: &str,
    lang: LangKind,
    state: &mut HlState,
    colors: &HlColors,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    if lang == LangKind::Plain {
        return out;
    }
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let lc = lang.line_comment_prefix();
    let bc = lang.block_comment_delims();

    while i < len {
        if state.in_block_comment {
            if let Some(pos) = find_subslice(&bytes[i..], state.block_end.as_bytes()) {
                let end = i + pos + state.block_end.len();
                out.push((i..end, HighlightStyle::color(colors.comment)));
                i = end;
                state.in_block_comment = false;
            } else {
                out.push((i..len, HighlightStyle::color(colors.comment)));
                return out;
            }
            continue;
        }

        let rest = &bytes[i..];
        // Line comment
        if rest.starts_with(lc.as_bytes()) {
            out.push((i..len, HighlightStyle::color(colors.comment)));
            break;
        }
        // Block comment start
        if let Some((bstart, bend)) = bc {
            if rest.starts_with(bstart.as_bytes()) {
                if let Some(pos) = find_subslice(&bytes[i + bstart.len()..], bend.as_bytes()) {
                    let end = i + bstart.len() + pos + bend.len();
                    out.push((i..end, HighlightStyle::color(colors.comment)));
                    i = end;
                } else {
                    state.in_block_comment = true;
                    state.block_end = bend;
                    out.push((i..len, HighlightStyle::color(colors.comment)));
                    return out;
                }
                continue;
            }
        }

        let b = bytes[i];
        // String literals ('...', "...", `...`)
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    // Skip backslash plus the next whole character (never split UTF-8).
                    let next_len = line
                        .get(i + 1..)
                        .and_then(|s| s.chars().next())
                        .map(|c| c.len_utf8())
                        .unwrap_or(1);
                    i = (i + 1 + next_len).min(len);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push((start..i, HighlightStyle::color(colors.string)));
            continue;
        }

        // Numbers (ASCII digit not preceded by identifier char)
        if b.is_ascii_digit() && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_') {
                i += 1;
            }
            out.push((start..i, HighlightStyle::color(colors.num)));
            continue;
        }

        // Identifiers / keywords / function calls
        if b == b'_' || b.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < len && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let word = line.get(start..i).unwrap_or("");
            let is_kw = if lang == LangKind::Sql {
                lang.keywords().iter().any(|k| k.eq_ignore_ascii_case(word))
            } else {
                lang.keywords().contains(&word)
            };
            let mut j = i;
            while j < len && bytes[j] == b' ' {
                j += 1;
            }
            let is_call = j < len && bytes[j] == b'(' && !is_kw;
            if is_kw {
                let mut hs = HighlightStyle::color(colors.kw);
                hs.font_weight = Some(FontWeight::MEDIUM);
                out.push((start..i, hs));
            } else if is_call {
                out.push((start..i, HighlightStyle::color(colors.func)));
            }
            continue;
        }

        if b >= 0x80 {
            let step = line
                .get(i..)
                .and_then(|s| s.chars().next())
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            i = (i + step).min(len);
        } else {
            i += 1;
        }
    }

    // Guarantee every highlight range is aligned to UTF-8 char boundaries.
    out.retain(|(r, _)| line.is_char_boundary(r.start) && line.is_char_boundary(r.end));
    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Lightweight LaTeX-to-Unicode pretty text (readability for reasoning formulas)
// ---------------------------------------------------------------------------

fn latex_to_unicode_cached(src: &str) -> String {
    thread_local! {
        static LATEX_CACHE: std::cell::RefCell<chat_history_cache::ContentKeyedCache<String>> =
            std::cell::RefCell::new(chat_history_cache::ContentKeyedCache::new(512, 4 * 1024 * 1024));
    }
    let key = (chat_history_cache::fnv1a64(src.as_bytes()), src.len());
    if let Some(hit) = LATEX_CACHE.with(|c| c.borrow_mut().get(key)) {
        return hit.as_ref().clone();
    }
    let out = latex_to_unicode(src);
    LATEX_CACHE.with(|c| c.borrow_mut().insert(key, Arc::new(out.clone()), src.len().max(64) * 4));
    out
}

fn latex_to_unicode(src: &str) -> String {
    let mut s = src.trim().replace("\n", " ");
    // Collapse whitespace runs.
    while s.contains("  ") {
        s = s.replace("  ", " ");
    }

    // \frac{a}{b} -> (a)/(b), \sqrt{x} -> √(x)
    for _ in 0..4 {
        if let Some(next) = replace_frac_once(&s) {
            s = next;
        } else {
            break;
        }
    }
    for _ in 0..4 {
        if let Some(next) = replace_sqrt_once(&s) {
            s = next;
        } else {
            break;
        }
    }

    // Symbols table (avoid middle dot char per UI convention; use cross dot operator).
    const SYMBOLS: &[(&str, &str)] = &[
        ("\\alpha", "α"), ("\\beta", "β"), ("\\gamma", "γ"), ("\\delta", "δ"),
        ("\\epsilon", "ε"), ("\\theta", "θ"), ("\\lambda", "λ"), ("\\mu", "μ"),
        ("\\nu", "ν"), ("\\pi", "π"), ("\\rho", "ρ"), ("\\sigma", "σ"),
        ("\\tau", "τ"), ("\\phi", "φ"), ("\\omega", "ω"), ("\\Gamma", "Γ"),
        ("\\Delta", "Δ"), ("\\Sigma", "Σ"), ("\\Omega", "Ω"), ("\\sum", "∑"),
        ("\\prod", "∏"), ("\\int", "∫"), ("\\infty", "∞"), ("\\partial", "∂"),
        ("\\nabla", "∇"), ("\\pm", "±"), ("\\times", "×"), ("\\div", "÷"),
        ("\\cdot", "⋅"), ("\\leq", "≤"), ("\\geq", "≥"), ("\\neq", "≠"),
        ("\\approx", "≈"), ("\\equiv", "≡"), ("\\in", "∈"), ("\\subset", "⊂"),
        ("\\rightarrow", "→"), ("\\to", "→"), ("\\leftarrow", "←"), ("\\Rightarrow", "⇒"),
        ("\\implies", "⇒"), ("\\iff", "⇔"), ("\\left", ""), ("\\right", ""),
        ("\\,", " "), ("\\;", " "), ("\\quad", "  "), ("\\!", ""),
        ("\\%", "%"), ("\\_", "_"), ("\\{", "{"), ("\\}", "}"), ("\\$", "$"),
    ];
    for (k, v) in SYMBOLS {
        s = s.replace(k, v);
    }
    // Strip $ delimiters if any, and remaining backslashes before bare words.
    s = s.replace('$', "");
    let mut cleaned = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if chars.peek().map(|n| n.is_ascii_alphabetic()).unwrap_or(false) {
                continue;
            }
        }
        cleaned.push(c);
    }
    cleaned
}

fn replace_frac_once(s: &str) -> Option<String> {
    let idx = s.find("\\frac")?;
    let after = s.get(idx + 5..)?;
    let (num, rest1) = extract_braced(after)?;
    let (den, rest2) = extract_braced(rest1)?;
    let new_s = format!("{}/{}", num, den);
    let consumed = s.len().checked_sub(rest2.len())?;
    Some(format!("{}{}{}", s.get(..idx)?, new_s, s.get(consumed..)?))
}

fn replace_sqrt_once(s: &str) -> Option<String> {
    let idx = s.find("\\sqrt")?;
    let after = s.get(idx + 5..)?;
    let (body, rest) = extract_braced(after)?;
    let new_s = format!("√({})", body);
    let consumed = s.len().checked_sub(rest.len())?;
    Some(format!("{}{}{}", s.get(..idx)?, new_s, s.get(consumed..)?))
}

fn extract_braced(s: &str) -> Option<(String, &str)> {
    let t = s.trim_start();
    if !t.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    for (i, ch) in t.char_indices() {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((t.get(1..i)?.to_string(), t.get(i + 1..)?));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> Vec<Node> {
        parse_markdown_ast(src)
    }

    #[test]
    fn unclosed_fence_keeps_code_to_end() {
        let blocks = parse("Before\n\n```rust\nfn main() {\n    let x = 1;\n");
        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0], Node::Paragraph(_)));
        match &blocks[1] {
            Node::Code(c) => {
                assert_eq!(c.lang.as_deref(), Some("rust"));
                assert!(c.value.contains("fn main()"));
                assert!(c.value.contains("let x = 1;"));
            }
            other => panic!("expected code block, got {:?}", other.to_string()),
        }
    }

    #[test]
    fn half_typed_bold_renders_as_plain_text_without_loss() {
        let blocks = parse("Hello **world this is ** fine\n\nTail **wor");
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            Node::Paragraph(p) => {
                let text: String = p.children.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("");
                assert!(text.contains("world this is"));
                assert!(text.contains("fine"));
            }
            _ => panic!("expected paragraph"),
        }
        match &blocks[1] {
            Node::Paragraph(p) => {
                let text: String = p.children.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("");
                assert_eq!(text, "Tail **wor");
            }
            _ => panic!("expected paragraph"),
        }
    }

    #[test]
    fn nested_lists_and_task_lists_structure() {
        let src = "- [ ] todo **bold**\n- [x] done\n  - nested 2\n    - nested 4\n1. first\n2. second\n";
        let blocks = parse(src);
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            Node::List(l) => {
                assert!(!l.ordered);
                assert_eq!(l.children.len(), 2);
                if let Node::ListItem(li0) = &l.children[0] {
                    assert_eq!(li0.checked, Some(false));
                } else {
                    panic!("expected ListItem");
                }
                if let Node::ListItem(li1) = &l.children[1] {
                    assert_eq!(li1.checked, Some(true));
                    let nested = li1.children.iter().find(|c| matches!(c, Node::List(_)));
                    assert!(nested.is_some(), "expected nested list inside second item");
                    if let Some(Node::List(nl)) = nested {
                        if let Node::ListItem(nli) = &nl.children[0] {
                            let deep = nli.children.iter().any(|c| matches!(c, Node::List(_)));
                            assert!(deep, "expected depth-3 nested list");
                        }
                    }
                }
            }
            _ => panic!("expected unordered list"),
        }
        match &blocks[1] {
            Node::List(l) => {
                assert!(l.ordered);
                assert_eq!(l.start, Some(1));
                assert_eq!(l.children.len(), 2);
            }
            _ => panic!("expected ordered list"),
        }
    }

    #[test]
    fn gfm_table_alignment_and_rows() {
        let src = "| Name | Age | Score |\n| :--- | ---: | :---: |\n| a | 1 | 9.5 |\n| b | 22 | 8.0 |\n";
        let blocks = parse(src);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            Node::Table(t) => {
                assert_eq!(t.align, vec![AlignKind::Left, AlignKind::Right, AlignKind::Center]);
                assert_eq!(t.children.len(), 3);
            }
            _ => panic!("expected table"),
        }
        // Incomplete delimiter row during streaming still parses as a table header without panic.
        let partial = parse("| a | b |\n| --- | --");
        assert_eq!(partial.len(), 1);
        assert!(matches!(partial[0], Node::Table(_)));
    }

    #[test]
    fn inline_styles_links_strike_and_quiet_math_currency() {
        let src = "**bold** *it* ~~gone~~ `let x = 1` [site](https://example.com) and $5 vs $10, math $x^2$";
        let blocks = parse(src);
        match &blocks[0] {
            Node::Paragraph(p) => {
                assert!(p.children.iter().any(|n| matches!(n, Node::Strong(_))));
                assert!(p.children.iter().any(|n| matches!(n, Node::Emphasis(_))));
                assert!(p.children.iter().any(|n| matches!(n, Node::Delete(_))));
                assert!(p.children.iter().any(|n| matches!(n, Node::InlineCode(_))));
                assert!(p.children.iter().any(|n| matches!(n, Node::Link(l) if l.url == "https://example.com")));
                // Currency must stay plain text.
                assert!(p.children.iter().any(|n| matches!(n, Node::Text(t) if t.value.contains("$5") && t.value.contains("$10"))));
                assert!(p.children.iter().any(|n| matches!(n, Node::InlineMath(_))));
            }
            _ => panic!("expected paragraph"),
        }
    }

    #[test]
    fn inline_buffer_spans_non_overlapping_and_monotonic() {
        let src = "**bold and `code` and *both*** plain [link **bold link**](https://example.com)";
        let blocks = parse(src);
        if let Node::Paragraph(para) = &blocks[0] {
            let palette = test_palette();
            let ctx = RenderCtx {
                id_prefix: "test".into(),
                p: &palette,
                base_color: palette.c(&palette.text_primary),
                body_size: 14.0,
                line_height: 21.0,
                code_font_size: 12.0,
                quiet: false,
                definitions: HashMap::new(),
                element_seq: Cell::new(0),
            };
            let buf = build_inline(&para.children, &InlineStyle::default(), &ctx);
            assert!(!buf.text.is_empty());
            let mut cursor = 0usize;
            for (r, _) in &buf.spans {
                assert!(r.start >= cursor, "spans must be sorted and non-overlapping");
                assert!(r.end <= buf.text.len());
                assert!(buf.text.is_char_boundary(r.start) && buf.text.is_char_boundary(r.end));
                cursor = r.end;
            }
            assert_eq!(cursor, buf.text.len());
        }
    }

    #[test]
    fn blockquote_and_headings_and_hr() {
        let src = "# Title\n\n## Sub\n\n> Quote line\n> second\n> \n> - item a\n> - item b\n\n---\n";
        let blocks = parse(src);
        assert!(matches!(blocks[0], Node::Heading(ref h) if h.depth == 1));
        assert!(matches!(blocks[1], Node::Heading(ref h) if h.depth == 2));
        match &blocks[2] {
            Node::Blockquote(b) => {
                assert!(b.children.iter().any(|c| matches!(c, Node::List(_))));
            }
            _ => panic!("expected blockquote with nested list"),
        }
        assert!(blocks.iter().any(|n| matches!(n, Node::ThematicBreak(_))));
    }

    #[test]
    fn latex_pretty_and_html_sanitize() {
        assert!(latex_to_unicode(r"\frac{a+b}{2} + \alpha \leq \infty").contains("α"));
        assert_eq!(clean_inline_html("<b>hi</b>"), "hi");
        assert!(!is_safe_link("javascript:alert(1)"));
        assert!(is_safe_link("https://example.com"));
    }

    fn test_palette() -> ThemePalette {
        serde_json::from_value(serde_json::json!({
            "name": "test",
            "bg_window": "#14171e", "bg_sidebar": "#1f2022", "bg_base": "#14171e",
            "bg_card": "#1c1f27", "bg_elevated": "#232732", "bg_input": "#1c1f27",
            "bg_hover": "#2a2c30", "bg_active": "#2e333d", "bg_selected": "#2e333d",
            "border_subtle": "#282b33", "border_strong": "#404040", "border_focus": "#78a0e8",
            "text_primary": "#e6e8ec", "text_secondary": "#bfc3cc", "text_muted": "#8d939d",
            "text_faint": "#5f6570", "accent": "#78a0e8", "accent_soft": "#1d2a3d",
            "agent_msg": "#6eb5ae", "agent_msg_bg": "#182825", "sibling": "#b39ddb",
            "sibling_bg": "#251f33", "success": "#6ab04c", "warning": "#d4a353",
            "error": "#d46a6a", "running": "#78a0e8", "idle": "#8d939d",
            "diff_add_bg": "#1b2e22", "diff_add_text": "#9be39b",
            "diff_del_bg": "#331d20", "diff_del_text": "#f0a0a0",
            "code_bg": "#101218", "code_kw": "#c792ea", "code_str": "#a5d6ff",
            "code_fn": "#82aaff", "code_num": "#f78c6c", "code_comment": "#676e95"
        })).expect("valid palette")
    }

}


#[cfg(all(test, feature = "test-support"))]
mod ui_smoke_tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn renders_full_gfm_and_thinking_without_panic(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (_app_entity, _wcx) = cx.add_window_view(|window, cx| {
            crate::state::PrimeAgentApp::new(window, cx)
        });
        let rich = concat!(
            "# Heading 1\n\n## Heading 2\n\n### H3 ###\n",
            "Text with **bold**, *italic*, `code`, ~~strike~~, [link](https://example.com), and [ref][1].\n\n",
            "[1]: https://example.com/ref\n",
            "- item a\n  - [ ] sub todo\n  - [x] sub done\n- item b\n\n1. one\n2. two\n\n",
            "| Col A | Col B |\n| :--- | ---: |\n| 1 | 2 |\n\n",
            "> Quote with **bold** and `code`\n\n```python\ndef foo(x):\n    # comment\n    return \"hi\"\n\n",
            "Formula $x^2 + \\alpha$ and currency $5 and $10 and $$E = mc^2$$\n\n---\n"
        );
        let _ = _app_entity.update(cx, |app, cx| {
            let p = app.theme().clone();
            let el1 = render_markdown(rich, &p, cx);
            let el2 = render_markdown_with_id("smoke-md", "```rust\nfn main() {", Some("text_secondary"), &p, cx);
            let el3 = super::super::thinking_block::thinking_block("smoke-key", rich, true, &p, cx);
            let _ = (el1, el2, el3);
        });
    }
}


#[cfg(test)]
mod stress_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn markdown_giant_streaming_perf_and_cache() {
        let mut base = String::new();
        base.push_str("# 巨型文档标题 🚀\n\n");
        for s in 0..40 {
            base.push_str(&format!("## 第 {} 节 性能测试 🧪\n\n", s));
            for _ in 0..8 {
                base.push_str("这是一段包含 **粗体中文**、`inline_code`、*斜体*、$\\alpha + \\beta$ 公式以及 [链接](https://example.com) 的正文内容，用来模拟真实的长回复流式输出。🎉🎉🎉\n\n");
            }
            base.push_str(&format!("```rust\nfn section_{}() -> usize {{ let 变量 = {}; 变量 }}\n\n```\n\n", s, s));
        }
        let t0 = Instant::now();
        let full = parse_markdown_ast(&base);
        let full_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Warm repeated render of identical full AST cache.
        let t1 = Instant::now();
        for _ in 0..100 {
            let _ = md_full_cache_get(&base).expect("cached full AST");
        }
        let cached100_ms = t1.elapsed().as_secs_f64() * 1000.0;

        // Streaming tail growth after last section heading: stable prefix must be reused.
        let mut stream_text = String::new();
        let split_idx = base.rfind("\n## ").unwrap();
        stream_text.push_str(&base[..split_idx]);
        stream_text.push_str("\n\n## 流式进行中 🌊\n\n");
        let t2 = Instant::now();
        for step in 1..=100 {
            stream_text.push_str("中文流式片段 🚀 与未闭合 **加粗 [链接](https://x\n");
            let (prefix, tail) = parse_markdown_for_render(&stream_text);
            assert!(prefix.is_some(), "expected stable prefix cache to engage on frame {}", step);
            assert!(!tail.is_empty());
        }
        let stream100_ms = t2.elapsed().as_secs_f64() * 1000.0;

        // Verify incremental parse matches full uncached parse on a completed doc with headings and fences.
        let mut completed = base.clone();
        completed.push_str("\n## 最后一节 ✅\n\n结尾中文文本与 Emoji 🎊 **粗体** `code`。\n\n```python\nprint('ok 中文')\n```\n");
        let (p_opt, tail) = parse_markdown_for_render(&completed);
        let mut inc: Vec<Node> = match p_opt {
            Some(pn) => pn.as_ref().clone(),
            None => Vec::new(),
        };
        inc.extend(tail.iter().cloned());
        let full_ref = parse_markdown_ast_uncached(&completed);
        assert_eq!(format!("{:?}", inc), format!("{:?}", full_ref), "incremental AST must match full AST");

        // Compare 10 full uncached parses of a comparable size (scaled to 100 frames).
        let t3 = Instant::now();
        for _ in 0..10 {
            let _ = parse_markdown_ast_uncached(&completed);
        }
        let full10_ms = t3.elapsed().as_secs_f64() * 1000.0;
        let est_full100_ms = full10_ms * 10.0;
        println!(
            "markdown giant perf (chars={}): single full parse={:.3} ms, est full-reparse 100 frames={:.3} ms, full-cache 100 hits={:.3} ms, incremental stream 100 frames={:.3} ms (speedup {:.1}x), top blocks={}",
            base.chars().count(),
            full_ms,
            est_full100_ms,
            cached100_ms,
            stream100_ms,
            est_full100_ms / stream100_ms.max(0.001),
            full.len()
        );
        assert!(cached100_ms < 10.0, "100 full-cache hits too slow: {}", cached100_ms);
        assert!(stream100_ms < est_full100_ms * 0.5, "incremental streaming should beat full re-parse by >2x");
    }

    #[test]
    fn markdown_utf8_byte_streaming_and_malformed_no_panic() {
        let sample = concat!(
            "中文段落 🚀🎉👨‍👩‍👧‍👦 测试 **粗体未闭合 *斜体 `code 未闭合 $数学公式 未闭合\n\n",
            "[畸形链接](https://example.com/路径中文字符 🚀 [未闭合引用][missing]\n\n",
            "$$E = mc^2 + \\frac{中文字符 🚀}{\\sqrt{分母 🎉}}\n\n",
            "```python\n# 注释中文 🚀 未闭合字符串 \"\\中文字符 🎉\n```\n\n",
            "| 中文 🚀 | 列2 |\n| :--- | ---: |\n| 😀😀 | $5 和 $10 以及 5$10 |\n"
        );
        let bytes = sample.as_bytes();
        let mut seed: u64 = 12345678901234567;
        let mut next_r = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..120 {
            let mut acc: Vec<u8> = Vec::new();
            let mut pos = 0usize;
            while pos < bytes.len() {
                let n = 1 + (next_r() % 3) as usize;
                let end = (pos + n).min(bytes.len());
                acc.extend_from_slice(&bytes[pos..end]);
                pos = end;
                if let Ok(s) = std::str::from_utf8(&acc) {
                    let _ = parse_markdown_ast(s);
                    let _ = latex_to_unicode(s);
                    for line in s.split('\n') {
                        let mut st = HlState::default();
                        let colors = HlColors {
                            kw: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 },
                            string: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 },
                            num: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 },
                            comment: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 },
                            func: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 },
                        };
                        let spans = highlight_code_line(line, LangKind::Python, &mut st, &colors);
                        for (r, _) in spans {
                            assert!(line.is_char_boundary(r.start) && line.is_char_boundary(r.end));
                            assert!(line.get(r).is_some());
                        }
                    }
                }
            }
        }
    }
}
