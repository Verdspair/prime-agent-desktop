//! Clickable local file/directory path capsules inside Markdown text.
//!
//! - Default enabled, toggleable in Settings > Appearance.
//! - Only converts candidates whose path really exists on disk (30s TTL cache).
//! - Left click: file -> reveal in Explorer (`/select`), folder -> open in Explorer.
//!   Alt+Left on a file opens the file directly.
//! - Right click: pill context menu (Copy Absolute Path, Copy Relative Path, Open in Explorer).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    anchored, deferred, div, point, px, Anchor, AnchoredPositionMode, AnyElement, ClipboardItem,
    FontWeight, MouseButton, SharedString,
};
use gpui_kit::prelude::*;

use crate::icons::icon;
use crate::theme::ThemePalette;

const MAX_CANDIDATES_PER_TEXT: usize = 16;
const EXIST_CACHE_TTL_SECS: u64 = 30;

// ---------------------------------------------------------------------------
// Preference persistence (default enabled)
// ---------------------------------------------------------------------------

thread_local! {
    static PATH_PILLS_ENABLED: Cell<Option<bool>> = const { Cell::new(None) };
    static EXISTS_CACHE: RefCell<HashMap<String, (bool, Instant)>> = RefCell::new(HashMap::new());
    static WORKSPACE_ROOT_HINT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static PILL_MENU: RefCell<Option<PillContextMenuState>> = const { RefCell::new(None) };
    static ESC_SUB_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Debug)]
struct PillContextMenuState {
    pill_id: String,
    abs_path: String,
    rel_path: String,
    is_dir: bool,
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
}

fn prefs_file_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PA_DESKTOP_PREFS_PATH") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return Some(
            PathBuf::from(local)
                .join("prime-agent-desktop")
                .join("gui-desktop-prefs.json"),
        );
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        return Some(
            PathBuf::from(home)
                .join(".local/share/prime-agent-desktop")
                .join("gui-desktop-prefs.json"),
        );
    }
    None
}

fn read_enabled_from_disk() -> Option<bool> {
    let path = prefs_file_path()?;
    let txt = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&txt).ok()?;
    if let Some(v) = val.get("path_pills_enabled").and_then(|v| v.as_bool()) {
        return Some(v);
    }
    val.get("prefs")
        .and_then(|o| o.get("path_pills_enabled"))
        .and_then(|v| v.as_bool())
}

pub fn path_pills_enabled() -> bool {
    PATH_PILLS_ENABLED.with(|c| {
        if let Some(v) = c.get() {
            return v;
        }
        let v = read_enabled_from_disk().unwrap_or(true);
        c.set(Some(v));
        v
    })
}

pub fn set_path_pills_enabled(v: bool, cx: &mut gpui_kit::App) {
    PATH_PILLS_ENABLED.with(|c| c.set(Some(v)));
    if let Some(path) = prefs_file_path() {
        let mut root = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if !root.is_object() {
            root = serde_json::json!({});
        }
        root["path_pills_enabled"] = serde_json::json!(v);
        if root.get("prefs").and_then(|p| p.as_object()).is_some() {
            if let Some(pm) = root.get_mut("prefs").and_then(|p| p.as_object_mut()) {
                pm.insert("path_pills_enabled".to_string(), serde_json::json!(v));
            }
        } else {
            root["prefs"] = serde_json::json!({ "path_pills_enabled": v });
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(serialized) = serde_json::to_string_pretty(&root) {
            let _ = std::fs::write(path, serialized);
        }
    }
    cx.refresh_windows();
}

/// Optional workspace root hint for Copy Relative Path. Set from the active session cwd.
pub fn set_workspace_root_hint(path: impl Into<PathBuf>) {
    let p = path.into();
    WORKSPACE_ROOT_HINT.with(|h| {
        *h.borrow_mut() = if p.as_os_str().is_empty() { None } else { Some(p) };
    });
}

// ---------------------------------------------------------------------------
// Path detection & splitting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathTextSegment {
    Text(String),
    Path {
        full_path: String,
        display: String,
        is_dir: bool,
    },
}

const KNOWN_EXTS: &[&str] = &[
    "md", "markdown", "txt", "json", "jsonl", "py", "rs", "toml", "js", "ts", "tsx", "jsx",
    "html", "htm", "css", "scss", "i64", "idb", "exe", "dll", "sys", "lib", "pdb", "map",
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "tsv", "log", "xml", "yaml",
    "yml", "ini", "cfg", "conf", "env", "sh", "bat", "cmd", "ps1", "c", "cc", "cpp", "h",
    "hpp", "java", "go", "rb", "php", "swift", "kt", "sql", "db", "sqlite", "zip", "7z",
    "tar", "gz", "rar", "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "mp4",
    "mp3", "wav", "avi", "mov", "mkv", "lock", "bak", "tmp",
];

fn is_known_extension_end(s: &str) -> bool {
    let last = s.rsplit(['\\', '/']).next().unwrap_or(s);
    let Some((_, ext)) = last.rsplit_once('.') else { return false };
    let ext = ext.to_ascii_lowercase();
    KNOWN_EXTS.iter().any(|e| *e == ext.as_str())
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// Hard delimiters that never belong to an unquoted path in prose.
fn is_hard_path_delim(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | '|' | '*'
            | '?' | ',' | '，' | ';' | '；' | '。' | '、' | '：' | '!' | '！'
        )
}

fn path_candidate_starts(text: &str) -> Vec<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    for (idx, &(byte_i, ch)) in chars.iter().enumerate() {
        if out.len() >= MAX_CANDIDATES_PER_TEXT * 4 {
            break;
        }
        let prev_char = if idx == 0 { None } else { Some(chars[idx - 1].1) };
        // Windows drive path: C:\ or C:/ (not preceded by alphanumeric -> avoids http://, fooC:\)
        if ch.is_ascii_alphabetic()
            && chars.get(idx + 1).map(|x| x.1) == Some(':')
            && matches!(chars.get(idx + 2).map(|x| x.1), Some('\\') | Some('/'))
        {
            if prev_char.map(|p| !p.is_ascii_alphanumeric() && p != ':' && p != '/').unwrap_or(true) {
                out.push(byte_i);
            }
            continue;
        }
        // UNC path: \\server\share
        if ch == '\\' && chars.get(idx + 1).map(|x| x.1) == Some('\\') {
            if prev_char.map(|p| p != '\\').unwrap_or(true) {
                out.push(byte_i);
            }
            continue;
        }
        // POSIX path: '/' with context guard (not URL '//', not slash command '/py')
        if ch == '/' {
            if let Some(p) = prev_char {
                if p == ':' || p.is_ascii_alphanumeric() || p == '\\' || p == '/' {
                    continue;
                }
            }
            out.push(byte_i);
        }
    }
    out
}

fn scan_raw_candidate(text: &str, start: usize) -> String {
    let mut end = start;
    for ch in text[start..].chars() {
        if is_hard_path_delim(ch) {
            break;
        }
        // ':' inside path only allowed right after drive letter (already consumed) or ADS
        end += ch.len_utf8();
    }
    let mut raw = &text[start..end];

    // Strip trailing punctuation that often follows paths in Chinese/English prose.
    const TRIM_END: &[char] = &['.', ',', '，', '。', '；', ';', '、', ':', '：', ')', '）', ']', '】'];
    loop {
        let trimmed = raw.trim_end_matches(TRIM_END);
        if trimmed.len() == raw.len() {
            break;
        }
        raw = trimmed;
    }

    // Handle CJK suffix run after the last separator or extension:
    // e.g. C:\foo\我的报告.md已保存 -> keep up to .md; C:\foo\中文目录 (dir) handled by existence fallback.
    if raw.chars().any(is_cjk) {
        // First try: find longest known-extension end anywhere in raw.
        let mut best_ext_end = 0usize;
        for (i, ch) in raw.char_indices() {
            if ch == '.' {
                let tail = &raw[i + 1..];
                // take alphabetic run of extension
                let ext_len: usize = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .map(|c| c.len_utf8())
                    .sum();
                if ext_len > 0 {
                    let cand = &raw[..i + 1 + ext_len];
                    if is_known_extension_end(cand) && i + 1 + ext_len > best_ext_end {
                        best_ext_end = i + 1 + ext_len;
                    }
                }
            }
        }
        if best_ext_end > 0 {
            raw = &raw[..best_ext_end];
        }
    }

    raw.to_string()
}

fn looks_like_posix_path_candidate(cand: &str) -> bool {
    if !cand.starts_with('/') || cand.starts_with("//") {
        return false;
    }
    let rest = &cand[1..];
    // Reject slash commands like /py, /steer, /help (single segment without extension).
    let has_second_seg = rest.contains('/');
    let has_ext = rest.rsplit('/').next().map(|s| {
        s.rsplit_once('.').map(|(stem, ext)| !stem.is_empty() && ext.len() >= 1 && ext.len() <= 10).unwrap_or(false)
    }).unwrap_or(false);
    has_second_seg || has_ext
}

fn path_exists_cached(p: &str) -> bool {
    let key = p.to_string();
    if let Some(hit) = EXISTS_CACHE.with(|c| {
        c.borrow().get(&key).and_then(|(ok, at)| {
            if at.elapsed() < Duration::from_secs(EXIST_CACHE_TTL_SECS) {
                Some(*ok)
            } else {
                None
            }
        })
    }) {
        return hit;
    }
    let ok = Path::new(p).exists();
    EXISTS_CACHE.with(|c| {
        c.borrow_mut().insert(key, (ok, Instant::now()));
    });
    ok
}

struct CandidateHit {
    byte_start: usize,
    byte_end: usize,
    full_path: String,
    is_dir: bool,
}

fn collect_existing_candidates(text: &str) -> Vec<CandidateHit> {
    let starts = path_candidate_starts(text);
    let mut hits: Vec<CandidateHit> = Vec::new();
    let mut checks = 0usize;

    for start in starts {
        if hits.len() >= MAX_CANDIDATES_PER_TEXT || checks >= MAX_CANDIDATES_PER_TEXT * 3 {
            break;
        }
        if let Some(last) = hits.last() {
            if start < last.byte_end {
                continue;
            }
        }
        let raw = scan_raw_candidate(text, start);
        if raw.len() < 4 {
            continue;
        }
        let is_win_or_unc = raw.as_bytes().get(1) == Some(&b':') || raw.starts_with("\\\\");
        if !is_win_or_unc && !looks_like_posix_path_candidate(&raw) {
            continue;
        }

        let mut candidates: Vec<String> = Vec::new();
        candidates.push(raw.clone());
        // Also try trimming trailing CJK after a separator when full string didn't match and
        // did not end at an extension: e.g. `C:\foo\bar目录下` where `bar目录下` has no ext.
        // And try stripping trailing CJK characters progressively (bounded to 12 chars).
        let cjk_tail_chars: Vec<char> = raw.chars().rev().take_while(|c| is_cjk(*c)).collect();
        if !cjk_tail_chars.is_empty() && !is_known_extension_end(&raw) {
            for drop_n in 1..=cjk_tail_chars.len().min(12) {
                let byte_len: usize = raw.chars().take(raw.chars().count() - drop_n).map(|c| c.len_utf8()).sum();
                let prefix = raw[..byte_len].trim_end_matches(['.', '。']);
                if prefix.len() >= 4 {
                    candidates.push(prefix.to_string());
                }
            }
        }

        for cand in candidates {
            checks += 1;
            let path_obj = Path::new(&cand);
            if path_exists_cached(&cand) {
                let is_dir = path_obj.is_dir();
                let end = start + cand.len();
                hits.push(CandidateHit {
                    byte_start: start,
                    byte_end: end,
                    full_path: cand,
                    is_dir,
                });
                break;
            }
            if checks >= MAX_CANDIDATES_PER_TEXT * 3 {
                break;
            }
        }
    }

    hits.sort_by_key(|h| h.byte_start);
    // Remove overlaps conservatively
    let mut merged: Vec<CandidateHit> = Vec::new();
    for h in hits {
        if let Some(last) = merged.last() {
            if h.byte_start < last.byte_end {
                continue;
            }
        }
        merged.push(h);
    }
    merged
}

fn compute_display_label(cand: &str, is_dir: bool) -> String {
    let normalized = cand.replace('/', "\\");
    // Root like C:\ or UNC root \\server\share: show full
    if normalized.len() <= 3 && normalized.ends_with('\\') {
        return cand.to_string();
    }
    let trimmed = normalized.trim_end_matches('\\');
    if trimmed.starts_with("\\\\") && trimmed.matches('\\').count() <= 3 {
        return cand.to_string();
    }
    let base = trimmed.rsplit('\\').next().unwrap_or(trimmed);
    if base.len() == 2 && base.ends_with(':') {
        return cand.to_string();
    }
    if is_dir {
        base.to_string()
    } else {
        base.to_string()
    }
}

pub fn split_inline_text_into_path_segments(text: &str) -> Vec<PathTextSegment> {
    let hits = collect_existing_candidates(text);
    if hits.is_empty() {
        return vec![PathTextSegment::Text(text.to_string())];
    }
    let mut segs = Vec::new();
    let mut cursor = 0usize;
    for h in hits {
        if h.byte_start > cursor {
            segs.push(PathTextSegment::Text(text[cursor..h.byte_start].to_string()));
        }
        segs.push(PathTextSegment::Path {
            display: compute_display_label(&h.full_path, h.is_dir),
            full_path: h.full_path,
            is_dir: h.is_dir,
        });
        cursor = h.byte_end;
    }
    if cursor < text.len() {
        segs.push(PathTextSegment::Text(text[cursor..].to_string()));
    }
    segs
}

// ---------------------------------------------------------------------------
// Relative path computation & Explorer launching
// ---------------------------------------------------------------------------

fn canonicalize_best(path: &str) -> PathBuf {
    let p = Path::new(path);
    if let Ok(c) = p.canonicalize() {
        #[cfg(target_os = "windows")]
        {
            // Strip \\?\ verbatim prefix from canonicalize() for readable paths.
            let s = c.to_string_lossy();
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
        return c;
    }
    p.to_path_buf()
}

/// Pure lexical relative path between `target` and `base` (Windows drive prefix aware).
pub fn compute_relative_path(target: &Path, base: &Path) -> Option<String> {
    let t_comps: Vec<_> = target.components().collect();
    let b_comps: Vec<_> = base.components().collect();
    if t_comps.is_empty() || b_comps.is_empty() {
        return None;
    }
    // Different prefixes (e.g. C: vs D:, or UNC shares) -> not relative
    if t_comps[0] != b_comps[0] {
        return None;
    }
    let mut common = 0usize;
    while common < t_comps.len()
        && common < b_comps.len()
        && t_comps[common].as_os_str().eq_ignore_ascii_case(b_comps[common].as_os_str())
    {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..b_comps.len() {
        rel.push("..");
    }
    for c in &t_comps[common..] {
        rel.push(c.as_os_str());
    }
    let s = rel.to_string_lossy().replace('/', "\\");
    Some(if s.is_empty() { ".".to_string() } else { s })
}

pub fn relative_path_for_display(abs_path: &str, app_cwd: Option<&str>) -> String {
    let target = canonicalize_best(abs_path);
    let base_candidate = WORKSPACE_ROOT_HINT
        .with(|h| h.borrow().clone())
        .or_else(|| app_cwd.filter(|s| !s.trim().is_empty()).map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok());
    if let Some(base) = base_candidate {
        let base_c = canonicalize_best(&base.to_string_lossy());
        if let Some(rel) = compute_relative_path(&target, &base_c) {
            return rel;
        }
    }
    abs_path.to_string()
}

#[cfg(target_os = "windows")]
fn sh_open_folder_and_select(full_path: &str, select_item: bool) {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    extern "system" {
        fn ILCreateFromPathW(path: *const u16) -> *mut std::ffi::c_void;
        fn ILFree(pidl: *mut std::ffi::c_void);
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *mut std::ffi::c_void,
            cidl: u32,
            apidl: *const *mut std::ffi::c_void,
            dw_flags: u32,
        ) -> i32;
    }

    let p_path = std::path::Path::new(full_path);
    // Strip trailing separator except for drive roots like C:\
    let trimmed = if full_path.len() > 3 { full_path.trim_end_matches(['\\', '/']) } else { full_path };

    let to_wide = |s: &str| -> Vec<u16> {
        std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    };

    unsafe {
        if select_item && !full_path.is_empty() {
            let parent = p_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| trimmed.to_string());
            let parent_w = to_wide(&parent);
            let item_w = to_wide(trimmed);
            let pidl_parent = ILCreateFromPathW(parent_w.as_ptr());
            let pidl_item = ILCreateFromPathW(item_w.as_ptr());
            if !pidl_parent.is_null() && !pidl_item.is_null() {
                let arr = [pidl_item];
                let _ = SHOpenFolderAndSelectItems(pidl_parent, 1, arr.as_ptr(), 0);
            }
            if !pidl_item.is_null() { ILFree(pidl_item); }
            if !pidl_parent.is_null() { ILFree(pidl_parent); }
        } else {
            // Directory: open the directory itself via parent + child selection so Explorer
            // reliably navigates to it (falls back to opening the folder location if root).
            let parent_opt = if trimmed.len() > 3 {
                p_path.parent().map(|p| p.to_string_lossy().into_owned())
            } else { None };
            if let Some(parent_dir) = parent_opt {
                let parent_w = to_wide(&parent_dir);
                let item_w = to_wide(trimmed);
                let pidl_parent = ILCreateFromPathW(parent_w.as_ptr());
                let pidl_item = ILCreateFromPathW(item_w.as_ptr());
                if !pidl_parent.is_null() && !pidl_item.is_null() {
                    let arr = [pidl_item];
                    let _ = SHOpenFolderAndSelectItems(pidl_parent, 1, arr.as_ptr(), 0);
                } else {
                    // Root drive fallback: use ILCreateFromPathW directly on directory PIDL
                    let dir_w = to_wide(trimmed);
                    let pidl_dir = ILCreateFromPathW(dir_w.as_ptr());
                    if !pidl_dir.is_null() {
                        let _ = SHOpenFolderAndSelectItems(pidl_dir, 0, std::ptr::null(), 0);
                        ILFree(pidl_dir);
                    }
                }
                if !pidl_item.is_null() { ILFree(pidl_item); }
                if !pidl_parent.is_null() { ILFree(pidl_parent); }
            } else {
                let dir_w = to_wide(trimmed);
                let pidl_dir = ILCreateFromPathW(dir_w.as_ptr());
                if !pidl_dir.is_null() {
                    let _ = SHOpenFolderAndSelectItems(pidl_dir, 0, std::ptr::null(), 0);
                    ILFree(pidl_dir);
                }
            }
        }
    }
}

pub fn open_path_location(full_path: &str, is_dir: bool, open_file_itself: bool) {
    #[cfg(target_os = "windows")]
    {
        if is_dir && !open_file_itself {
            // Open folder directly. Strip trailing separator (except drive root C:\) so
            // Command::arg never produces a trailing backslash-quote issue.
            let trimmed = if full_path.len() > 3 { full_path.trim_end_matches(['\\', '/']) } else { full_path };
            let mut cmd = std::process::Command::new("explorer.exe");
            cmd.arg(trimmed);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let _ = cmd.spawn();
        } else {
            // File: reliably reveal & select the file in its containing folder via Shell API.
            sh_open_folder_and_select(full_path, true);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (full_path, is_dir, open_file_itself);
    }
}

fn close_pill_menu_and_refresh(cx: &mut gpui_kit::App) {
    PILL_MENU.with(|m| *m.borrow_mut() = None);
    cx.refresh_windows();
}

pub fn path_pill_context_menu_is_open() -> bool {
    PILL_MENU.with(|m| m.borrow().is_some())
}

pub fn close_path_pill_context_menu(cx: &mut gpui_kit::App) {
    let was_open = path_pill_context_menu_is_open();
    PILL_MENU.with(|m| *m.borrow_mut() = None);
    if was_open {
        cx.refresh_windows();
    }
}

fn ensure_esc_subscription(cx: &mut gpui_kit::App) {
    let installed = ESC_SUB_INSTALLED.with(|c| {
        if c.get() {
            false
        } else {
            c.set(true);
            true
        }
    });
    if installed {
        cx.observe_keystrokes(|ev, _window, cx| {
            if ev.keystroke.key.as_str() == "escape" && path_pill_context_menu_is_open() {
                close_pill_menu_and_refresh(cx);
            }
        })
        .detach();
    }
}

// ---------------------------------------------------------------------------
// Capsule component
// ---------------------------------------------------------------------------

pub fn render_path_pill(
    elem_id: impl Into<SharedString>,
    full_path: &str,
    display: &str,
    is_dir: bool,
    body_size: f32,
    p: &ThemePalette,
    app_cwd: Option<&str>,
) -> AnyElement {
    let elem_id: SharedString = elem_id.into();
    let full_path_owned = full_path.to_string();
    let display_owned = display.to_string();
    let tip_text = if is_dir {
        format!("Open folder: {} (Right-click for options)", full_path)
    } else {
        format!("Open containing folder: {} (Alt+Click to open file; Right-click for options)", full_path)
    };
    let bg = p.c(&p.bg_card);
    let bg_hover = p.c(&p.bg_hover);
    let border = p.c(&p.border_subtle);
    let accent = p.c(&p.accent);
    let fg = p.c(&p.text_primary);
    let icon_name = if is_dir { "folder" } else { "file" };
    let font_sz = (body_size - 2.0).clamp(11.0, 12.5);
    let pill_id_for_menu = elem_id.to_string();
    let rel_for_menu = relative_path_for_display(full_path, app_cwd);

    div()
        .id(elem_id)
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .max_w_full()
        .gap(px(4.))
        .px_2()
        .py(px(1.))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover).border_color(accent))
        .tooltip(move |window, cx| Tooltip::new(tip_text.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
            if crate::components::path_pills::path_pill_context_menu_is_open() {
                close_path_pill_context_menu(cx);
            }
            open_path_location(&full_path_owned, is_dir, ev.modifiers.alt && !is_dir);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, {
            let abs_path = full_path.to_string();
            let rel_path = rel_for_menu;
            let pill_id_for_menu = pill_id_for_menu.clone();
            move |ev: &gpui_kit::MouseDownEvent, w: &mut gpui_kit::Window, cx| {
                // Bubble phase on the pill runs before the outer paragraph's Bubble handler
                // in GPUI's inner-to-outer bubble order; stop_propagation blocks the outer handler.
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                let vp = w.viewport_size();
                let win_w = f32::from(vp.width).max(320.0);
                let win_h = f32::from(vp.height).max(200.0);
                PILL_MENU.with(|m| {
                    *m.borrow_mut() = Some(PillContextMenuState {
                        pill_id: pill_id_for_menu.clone(),
                        abs_path: abs_path.clone(),
                        rel_path: rel_path.clone(),
                        is_dir,
                        x,
                        y,
                        win_w,
                        win_h,
                    });
                });
                ensure_esc_subscription(cx);
                cx.refresh_windows();
                cx.stop_propagation();
            }
        })
        .child(icon(icon_name, 12., p.c(&p.text_secondary)))
        .child(
            div()
                .max_w(px(360.))
                .truncate()
                .text_size(px(font_sz))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(SharedString::from(display_owned)),
        )
        .into_any_element()
}

/// Render the open pill right-click context menu as a window-anchored deferred overlay.
/// Self-contained: attach this into any high-level root, or call it from the Markdown root.
pub fn render_path_pill_context_menu(p: &ThemePalette) -> Option<AnyElement> {
    let menu = PILL_MENU.with(|m| m.borrow().clone())?;
    let win_w = menu.win_w;
    let win_h = menu.win_h;
    let width = 320.0_f32.min(win_w - 16.0).max(220.0);
    let height = 3.0 * 30.0 + 14.0;
    let x = menu.x.min(win_w - width - 8.0).max(4.0);
    let y = menu.y.min(win_h - height - 8.0).max(4.0);

    let abs_for_copy = menu.abs_path.clone();
    let rel_for_copy = menu.rel_path.clone();
    let rel_label = format!("Copy Relative Path ({})", truncate_middle(&menu.rel_path, 48));
    let abs_label = format!("Copy Absolute Path ({})", truncate_middle(&menu.abs_path, 42));
    let open_label = if menu.is_dir { "Open in Explorer" } else { "Open in Explorer (reveal)" };
    let abs_for_open = menu.abs_path.clone();
    let is_dir_for_open = menu.is_dir;

    let panel = div()
        .w(px(width))
        .p(px(4.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .shadow_md()
        .flex()
        .flex_col()
        .gap(px(2.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .child(pill_menu_row(
            format!("{}-copy-abs", menu.pill_id),
            abs_label,
            &menu.pill_id,
            p,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(abs_for_copy.clone()));
            },
        ))
        .child(pill_menu_row(
            format!("{}-copy-rel", menu.pill_id),
            rel_label,
            &menu.pill_id,
            p,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(rel_for_copy.clone()));
            },
        ))
        .child(pill_menu_row(
            format!("{}-open", menu.pill_id),
            open_label.to_string(),
            &menu.pill_id,
            p,
            move |_cx| {
                open_path_location(&abs_for_open, is_dir_for_open, false);
            },
        ));

    let backdrop = div()
        .id(SharedString::from(format!("pp-backdrop-{}", menu.pill_id)))
        .w(px(win_w))
        .h(px(win_h))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            close_pill_menu_and_refresh(cx);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            close_pill_menu_and_refresh(cx);
            cx.stop_propagation();
        });

    // Window-level capture listener closes the menu on outside click or Esc even when backdrop
    // position is offset inside deferred layers.
    let root = div()
        .w(px(0.))
        .h(px(0.))
        .child(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .anchor(Anchor::TopLeft)
                .position(point(px(0.), px(0.)))
                .child(backdrop),
        )
        .child(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .anchor(Anchor::TopLeft)
                .position(point(px(x), px(y)))
                .child(div().w(px(width)).child(panel)),
        );

    Some(
        deferred(root)
        .with_priority(80)
        .into_any_element(),
    )
}

fn pill_menu_row(
    id: String,
    label: String,
    menu_key: &str,
    p: &ThemePalette,
    action: impl Fn(&mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let _ = menu_key;
    div()
        .id(SharedString::from(id))
        .w_full()
        .px(px(8.))
        .py(px(5.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover({
            let bg = p.c(&p.bg_hover);
            move |s| s.bg(bg)
        })
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            close_pill_menu_and_refresh(cx);
            action(cx);
            cx.stop_propagation();
        })
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_primary))
                .child(label),
        )
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let half = max_chars.saturating_sub(3) / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s
        .chars()
        .skip(count.saturating_sub(half))
        .collect();
    format!("{}...{}", head, tail)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "pa_path_pills_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        root
    }

    #[test]
    fn segments_concatenation_equals_original() {
        let root = temp_test_root("concat");
        let file = root.join("Windows_NT_Private_Hooks_调研报告.md");
        std::fs::write(&file, b"hello").unwrap();
        let subdir = root.join("decomp");
        std::fs::create_dir_all(&subdir).unwrap();

        let text = format!(
            "• 调研报告 {} 已生成，IDA 数据库：{}，反编译结果 JSON：{} 目录下。",
            file.to_string_lossy(),
            subdir.join("ntoskrnl.i64").to_string_lossy(), // non-existent file -> stays text
            format!("{}\\", subdir.display())
        );
        let segs = split_inline_text_into_path_segments(&text);
        let joined: String = segs
            .iter()
            .map(|s| match s {
                PathTextSegment::Text(t) => t.as_str(),
                PathTextSegment::Path { full_path, .. } => full_path.as_str(),
            })
            .collect();
        assert_eq!(joined, text);
        assert!(segs.iter().any(|s| matches!(s, PathTextSegment::Path { is_dir: true, .. })));
        assert!(segs.iter().any(|s| matches!(s, PathTextSegment::Path { is_dir: false, .. })));
    }

    #[test]
    fn trailing_dir_slash_stops_before_chinese_prose() {
        let root = temp_test_root("dirtrail");
        let subdir = root.join("decomp");
        std::fs::create_dir_all(&subdir).unwrap();
        let input = format!("{}\\ 目录下", subdir.to_string_lossy().trim_end_matches('\\'));
        let segs = split_inline_text_into_path_segments(&input);
        let found_dir = segs.iter().find_map(|s| match s {
            PathTextSegment::Path { full_path, is_dir, .. } => Some((full_path.clone(), *is_dir)),
            _ => None,
        });
        assert!(found_dir.is_some(), "expected directory pill, segs: {:?}", segs);
        let (full, is_dir) = found_dir.unwrap();
        assert!(is_dir);
        assert!(full.ends_with('\\') || full == subdir.to_string_lossy());
        let text_after: String = segs
            .iter()
            .filter_map(|s| match s {
                PathTextSegment::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(text_after.contains("目录下"));
        let _ = input;
    }

    #[test]
    fn chinese_filename_keeps_extension_strips_trailing_words() {
        let root = temp_test_root("cnname");
        let file = root.join("调研报告.md");
        std::fs::write(&file, b"test").unwrap();
        let input = format!("路径 {}已保存到本地。", file.display());
        let segs = split_inline_text_into_path_segments(&input);
        let matched = segs.iter().find_map(|s| match s {
            PathTextSegment::Path { full_path, .. } => Some(full_path.clone()),
            _ => None,
        });
        assert_eq!(matched.as_deref(), Some(file.to_string_lossy().as_ref()));
        let joined: String = segs
            .iter()
            .map(|s| match s {
                PathTextSegment::Text(t) => t.as_str(),
                PathTextSegment::Path { full_path, .. } => full_path.as_str(),
            })
            .collect();
        assert_eq!(joined, input);
        let rest: String = segs
            .iter()
            .filter_map(|s| match s {
                PathTextSegment::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(rest.contains("已保存到本地"));
        assert!(!rest.contains("调研报告.md"));
    }

    #[test]
    fn urls_and_slash_commands_and_nonexistent_not_pills() {
        let input = "visit https://github.com/a/b and run /py or /steer with C:\\definitely_not_existing_987654\\foo.md";
        let segs = split_inline_text_into_path_segments(input);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0], PathTextSegment::Text(input.to_string()));
    }

    #[test]
    fn relative_path_handles_same_and_cross_drive() {
        let target = Path::new(r"C:\Users\dev\work\src\main.rs");
        let base = Path::new(r"C:\Users\dev\work");
        assert_eq!(
            compute_relative_path(target, base).as_deref(),
            Some(r"src\main.rs")
        );
        let other_drive = Path::new(r"D:\other\file.rs");
        assert_eq!(compute_relative_path(target, &other_drive), None);
    }
}
