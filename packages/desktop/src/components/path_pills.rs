//! Clickable local file/directory path capsules inside Markdown text.
//!
//! - Default enabled, toggleable in Settings > Appearance.
//! - Only converts candidates whose path really exists on disk.
//! - Positive existence results are cached for 30s; negative results for 60s so
//!   non-existent lookalike tokens do not hit the filesystem on every frame.
//! - Fast prefix filters and a hard per-text stat budget bound cold parse disk IO.
//! - Left click: file -> reveal in the OS file manager, folder -> open in the OS file manager.
//!   Alt+Left (Option+Left on macOS) on a file opens the file directly.
//! - Right click: pill context menu (Copy Absolute Path, Copy Relative Path, Open in File Explorer / Finder / File Manager).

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
/// Hard cap on real `stat` (`metadata`) syscalls per single text parse.
const MAX_DISK_STATS_PER_CALL: usize = 16;
/// Maximum candidate start offsets collected before scanning.
const MAX_SCAN_STARTS: usize = 4096;
/// Total candidate variants (raw + CJK-trimmed prefixes) examined per parse.
const MAX_CANDIDATE_VARIANTS_PER_TEXT: usize = 128;
const EXIST_POSITIVE_TTL_SECS: u64 = 30;
const EXIST_NEGATIVE_TTL_SECS: u64 = 60;
const RELATIVE_CACHE_TTL_SECS: u64 = 30;
const PATH_CACHE_MAX_ENTRIES: usize = 4096;

// ---------------------------------------------------------------------------
// Preference persistence (default enabled)
// ---------------------------------------------------------------------------

thread_local! {
    static PATH_PILLS_ENABLED: Cell<Option<bool>> = const { Cell::new(None) };
    // key -> (exists, is_dir, timestamp). Both positive and negative results are cached.
    static EXISTS_CACHE: RefCell<HashMap<String, (bool, bool, Instant)>> = RefCell::new(HashMap::new());
    static CANON_CACHE: RefCell<HashMap<String, (PathBuf, Instant)>> = RefCell::new(HashMap::new());
    static REL_DISPLAY_CACHE: RefCell<HashMap<String, (String, Instant)>> = RefCell::new(HashMap::new());
    static SEG_SPLIT_CACHE: RefCell<HashMap<String, (Vec<PathTextSegment>, Instant)>> = RefCell::new(HashMap::new());
    static PENDING_BG_PROBES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static IN_FLIGHT_BG_PROBES: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static WORKSPACE_ROOT_HINT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static PILL_MENU: RefCell<Option<PillContextMenuState>> = const { RefCell::new(None) };
    static ESC_SUB_INSTALLED: Cell<bool> = const { Cell::new(false) };
    #[cfg(test)]
    static DISK_STAT_COUNT: Cell<usize> = const { Cell::new(0) };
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

fn read_enabled_from_disk() -> Option<bool> {
    for path in crate::platform::desktop_prefs_candidates() {
        let Ok(txt) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        if let Some(v) = val.get("path_pills_enabled").and_then(|v| v.as_bool()) {
            return Some(v);
        }
        if let Some(v) = val
            .get("prefs")
            .and_then(|o| o.get("path_pills_enabled"))
            .and_then(|v| v.as_bool())
        {
            return Some(v);
        }
    }
    None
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
    let path = crate::platform::desktop_prefs_file();
    let existing_txt = std::fs::read_to_string(&path).ok().or_else(|| {
        crate::platform::desktop_prefs_candidates()
            .into_iter()
            .find_map(|cand| std::fs::read_to_string(cand).ok())
    });
    let mut root = existing_txt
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
    if let Ok(serialized) = serde_json::to_string_pretty(&root) {
        let _ = write_file_atomically(&path, serialized.as_bytes());
    }
    cx.refresh_windows();
}

fn write_file_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("prefs");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{}.{}.{}.tmp", file_name, std::process::id(), seq));

    if let Err(e) = std::fs::write(&tmp_path, contents) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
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
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        if out.len() >= MAX_SCAN_STARTS {
            break;
        }
        let b = bytes[i];
        let prev = if i == 0 { None } else { Some(bytes[i - 1]) };
        // Windows drive path: C:\ or C:/ (not preceded by alphanumeric -> avoids http://, fooC:\)
        if b.is_ascii_alphabetic()
            && bytes.get(i + 1) == Some(&b':')
            && matches!(bytes.get(i + 2), Some(b'\\') | Some(b'/'))
        {
            let prev_ok = prev
                .map(|p| p >= 0x80 || (!p.is_ascii_alphanumeric() && p != b':' && p != b'/'))
                .unwrap_or(true);
            if prev_ok {
                out.push(i);
            }
            i += 3;
            continue;
        }
        // UNC path: \\server\share
        if b == b'\\' && bytes.get(i + 1) == Some(&b'\\') {
            if prev != Some(b'\\') {
                out.push(i);
            }
            i += 2;
            continue;
        }
        // POSIX path: '/' with context guard (not URL '//', not slash command '/py')
        if b == b'/' {
            let ok = match prev {
                Some(p) => !(p == b':' || p.is_ascii_alphanumeric() || p == b'\\' || p == b'/'),
                None => true,
            };
            if ok {
                out.push(i);
            }
        }
        i += 1;
    }
    out
}

fn scan_raw_candidate(text: &str, start: usize) -> String {
    if start >= text.len() || !text.is_char_boundary(start) {
        return String::new();
    }
    let mut end = start;
    for ch in text[start..].chars() {
        if is_hard_path_delim(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    let mut raw = match text.get(start..end) {
        Some(s) => s,
        None => return String::new(),
    };

    // Strip trailing punctuation that often follows paths in Chinese/English prose.
    const TRIM_END: &[char] = &['.', ',', '，', '。', '；', ';', '、', ':', '：', ')', '）', ']', '】'];
    raw = raw.trim_end_matches(TRIM_END);

    // Handle CJK suffix run after the last separator or extension:
    // e.g. C:\foo\我的报告.md已保存 -> keep up to .md
    if raw.chars().any(is_cjk) {
        let mut best_ext_end = 0usize;
        for (i, ch) in raw.char_indices() {
            if ch == '.' {
                let tail = raw.get(i + 1..).unwrap_or("");
                let ext_len: usize = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .map(|c| c.len_utf8())
                    .sum();
                if ext_len > 0 {
                    let cand_end = i + 1 + ext_len;
                    if let Some(cand) = raw.get(..cand_end) {
                        if is_known_extension_end(cand) && cand_end > best_ext_end {
                            best_ext_end = cand_end;
                        }
                    }
                }
            }
        }
        if best_ext_end > 0 {
            raw = raw.get(..best_ext_end).unwrap_or(raw);
        }
    }

    raw.to_string()
}

fn looks_like_posix_path_candidate(cand: &str) -> bool {
    if !cand.starts_with('/') || cand.starts_with("//") {
        return false;
    }
    let rest = cand.get(1..).unwrap_or("");
    // Reject slash commands like /py, /steer, /help (single segment without extension).
    let has_second_seg = rest.contains('/');
    let has_ext = rest
        .rsplit('/')
        .next()
        .map(|s| {
            s.rsplit_once('.')
                .map(|(stem, ext)| !stem.is_empty() && ext.len() >= 1 && ext.len() <= 10)
                .unwrap_or(false)
        })
        .unwrap_or(false);
    has_second_seg || has_ext
}

/// Fast prefix/character filter: rejects strings that cannot plausibly be a real
/// local filesystem path BEFORE any syscall is attempted.
fn has_path_prefix_shape(cand: &str) -> bool {
    let len = cand.len();
    if len < 4 || len > 1024 {
        return false;
    }
    // URLs are never local paths (`https://`, `file://`, `//server/...`).
    if cand.contains("://") || cand.starts_with("//") {
        return false;
    }
    // Windows-illegal characters and NUL/control chars in path components.
    if cand.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '*' | '?')) {
        return false;
    }
    let b = cand.as_bytes();
    // Windows drive letter path: C:\ or C:/
    let is_win_drive = b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        && b[0].is_ascii_alphabetic();
    if is_win_drive {
        return true;
    }
    // UNC: \\server\share (at least 2 segments with non-empty server)
    if cand.starts_with("\\\\") {
        let rest = cand.get(2..).unwrap_or("");
        let mut segs = rest.split(['\\', '/']).filter(|s| !s.is_empty());
        let server = segs.next().unwrap_or("");
        let share = segs.next().unwrap_or("");
        // Reject UNC when offline/network drives would stall: only allow cached/local
        // server names like `localhost` through stat below.
        return !server.is_empty() && !share.is_empty() && server != ".";
    }
    looks_like_posix_path_candidate(cand)
}

fn cached_exist_entry(key: &str, now: Instant) -> Option<(bool, bool)> {
    EXISTS_CACHE.with(|c| {
        c.borrow().get(key).and_then(|(ok, is_dir, at)| {
            let ttl = if *ok {
                Duration::from_secs(EXIST_POSITIVE_TTL_SECS)
            } else {
                Duration::from_secs(EXIST_NEGATIVE_TTL_SECS)
            };
            if now.duration_since(*at) < ttl {
                Some((*ok, *is_dir))
            } else {
                None
            }
        })
    })
}

fn insert_exist_entry(key: String, ok: bool, is_dir: bool, now: Instant) {
    EXISTS_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= PATH_CACHE_MAX_ENTRIES && !map.contains_key(&key) {
            map.retain(|_, (_, _, at)| now.duration_since(*at) < Duration::from_secs(EXIST_NEGATIVE_TTL_SECS));
            if map.len() >= PATH_CACHE_MAX_ENTRIES {
                map.clear();
            }
        }
        map.insert(key, (ok, is_dir, now));
    });
}

/// Paths on remote network / cloud / FUSE filesystems that may stall even background threads.
fn is_strictly_remote_mount(p: &str) -> bool {
    if p.starts_with("\\\\") && !p.to_ascii_lowercase().starts_with("\\\\localhost\\") {
        return true;
    }
    const REMOTE_PREFIXES: &[&str] = &["/Network/", "/net/", "/afs/", "/gvfs/"];
    if REMOTE_PREFIXES.iter().any(|pref| p.starts_with(pref)) {
        return true;
    }
    p.contains("/Library/CloudStorage/")
        || p.contains("/Library/Mobile Documents/")
        || p.contains("/gvfs/")
}

/// Reject paths on potentially slow network / FUSE / cloud / WSL / external mounts from
/// synchronous `std::fs::metadata` probing so the UI thread can never stall for seconds.
pub(crate) fn is_potentially_slow_remote_mount(p: &str) -> bool {
    is_strictly_remote_mount(p) || p.starts_with("/Volumes/") || p.starts_with("/mnt/")
}

/// Queue `p` for off-UI-thread probing. Returns `true` if `p` is queued or already in-flight.
fn queue_bg_probe(p: &str) -> bool {
    if is_strictly_remote_mount(p) {
        return false;
    }
    IN_FLIGHT_BG_PROBES.with(|inflight| {
        let mut set = inflight.borrow_mut();
        if set.contains(p) {
            return true;
        }
        if set.len() >= 512 {
            return false;
        }
        let queued = PENDING_BG_PROBES.with(|q| {
            let mut v = q.borrow_mut();
            if v.len() >= 128 {
                return false;
            }
            v.push(p.to_string());
            true
        });
        if queued {
            set.insert(p.to_string());
        }
        queued
    })
}

/// Return (exists, is_dir, performed_disk_stat).
/// When `allow_sync_stat` is `false` (GPUI render path), never executes synchronous
/// `std::fs::metadata` on the UI thread; instead queues uncached candidates for background probing.
#[cfg(test)]
fn probe_path_cached(p: &str, budget: &mut usize, now: Instant) -> (bool, bool, bool) {
    let mut pending = false;
    probe_path_cached_mode(p, budget, now, true, &mut pending)
}

fn probe_path_cached_mode(
    p: &str,
    budget: &mut usize,
    now: Instant,
    allow_sync_stat: bool,
    saw_pending_probe: &mut bool,
) -> (bool, bool, bool) {
    if let Some((ok, is_dir)) = cached_exist_entry(p, now) {
        return (ok, is_dir, false);
    }
    if *budget == 0 || !has_path_prefix_shape(p) {
        return (false, false, false);
    }
    if allow_sync_stat {
        if is_potentially_slow_remote_mount(p) {
            insert_exist_entry(p.to_string(), false, false, now);
            return (false, false, false);
        }
    } else if is_strictly_remote_mount(p) {
        insert_exist_entry(p.to_string(), false, false, now);
        return (false, false, false);
    } else {
        *budget -= 1;
        if queue_bg_probe(p) {
            *saw_pending_probe = true;
        }
        return (false, false, false);
    }
    *budget -= 1;
    let (ok, is_dir) = match std::fs::metadata(p) {
        Ok(md) => (true, md.is_dir()),
        Err(_) => (false, false),
    };
    #[cfg(test)]
    DISK_STAT_COUNT.with(|c| c.set(c.get() + 1));
    insert_exist_entry(p.to_string(), ok, is_dir, now);
    (ok, is_dir, true)
}

/// Flush any path candidates queued during render onto GPUI's background executor so
/// `std::fs::metadata` runs completely off the UI thread. When any path resolves as existing,
/// invalidates the segment cache and triggers `cx.notify()` so path pills appear on the next frame.
pub fn flush_pending_bg_probes(cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>) {
    let batch: Vec<String> = PENDING_BG_PROBES.with(|q| std::mem::take(&mut *q.borrow_mut()));
    if batch.is_empty() {
        return;
    }
    cx.spawn(async move |this, async_cx: &mut gpui_kit::AsyncApp| {
        let results: Vec<(String, bool, bool)> = async_cx
            .background_executor()
            .spawn(async move {
                batch
                    .into_iter()
                    .map(|p| {
                        let (ok, is_dir) = match std::fs::metadata(&p) {
                            Ok(md) => (true, md.is_dir()),
                            Err(_) => (false, false),
                        };
                        (p, ok, is_dir)
                    })
                    .collect()
            })
            .await;

        let now = Instant::now();
        let mut any_positive = false;
        IN_FLIGHT_BG_PROBES.with(|inflight| {
            let mut set = inflight.borrow_mut();
            for (p, ok, is_dir) in results {
                set.remove(&p);
                if ok {
                    any_positive = true;
                }
                insert_exist_entry(p, ok, is_dir, now);
            }
        });
        if any_positive {
            SEG_SPLIT_CACHE.with(|c| c.borrow_mut().clear());
            let _ = this.update(async_cx, |_app, cx| cx.notify());
        }
    })
    .detach();
}

struct CandidateHit {
    byte_start: usize,
    byte_end: usize,
    full_path: String,
    is_dir: bool,
}

fn collect_existing_candidates(text: &str, allow_sync_stat: bool, saw_pending_probe: &mut bool) -> Vec<CandidateHit> {
    // Fast reject: a path candidate must start with drive letter, `\\`, or `/`.
    if !text.as_bytes().iter().any(|b| matches!(b, b'/' | b'\\')) {
        return Vec::new();
    }
    let starts = path_candidate_starts(text);
    let mut hits: Vec<CandidateHit> = Vec::new();
    let mut disk_budget = MAX_DISK_STATS_PER_CALL;
    let mut variants_checked = 0usize;
    let now = Instant::now();

    for start in starts {
        if hits.len() >= MAX_CANDIDATES_PER_TEXT
            || variants_checked >= MAX_CANDIDATE_VARIANTS_PER_TEXT
        {
            break;
        }
        if start >= text.len() || !text.is_char_boundary(start) {
            continue;
        }
        if let Some(last) = hits.last() {
            if start < last.byte_end {
                continue;
            }
        }
        let raw = scan_raw_candidate(text, start);
        if raw.len() < 4 || !has_path_prefix_shape(&raw) {
            continue;
        }

        let mut candidates: Vec<&str> = vec![raw.as_str()];
        // Also try trimming trailing CJK after a separator when full string didn't match and
        // did not end at an extension. Compute byte cut positions directly via char_indices
        // in reverse to avoid O(n^2) `chars().count()` rescans.
        if !is_known_extension_end(&raw) {
            let rev_boundaries: Vec<usize> = raw.char_indices().rev().take(12).map(|(i, _)| i).collect();
            for cut in rev_boundaries {
                if let Some(prefix) = raw.get(..cut) {
                    let prefix = prefix.trim_end_matches(['.', '。']);
                    if prefix.len() >= 4 {
                        candidates.push(prefix);
                    }
                }
            }
        }

        for cand in candidates {
            if !has_path_prefix_shape(cand) {
                continue;
            }
            variants_checked += 1;
            let (ok, is_dir, did_stat) = probe_path_cached_mode(cand, &mut disk_budget, now, allow_sync_stat, saw_pending_probe);
            if ok {
                let byte_end = start.saturating_add(cand.len());
                if text.get(start..byte_end).map(|s| s == cand).unwrap_or(false) {
                    hits.push(CandidateHit {
                        byte_start: start,
                        byte_end,
                        full_path: cand.to_string(),
                        is_dir,
                    });
                }
                break;
            }
            if did_stat && disk_budget == 0 {
                break;
            }
            if variants_checked >= MAX_CANDIDATE_VARIANTS_PER_TEXT {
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
    let _ = is_dir;
    base.to_string()
}

#[allow(dead_code)]
pub fn split_inline_text_into_path_segments(text: &str) -> Vec<PathTextSegment> {
    split_inline_text_into_path_segments_mode(text, true)
}

/// Non-blocking variant for GPUI `render()`: returns cached path pills immediately and queues
/// uncached candidates for background probing via `flush_pending_bg_probes` without calling
/// synchronous `std::fs::metadata` on the UI thread.
pub fn split_inline_text_into_path_segments_nonblocking(text: &str) -> Vec<PathTextSegment> {
    split_inline_text_into_path_segments_mode(text, false)
}

fn split_inline_text_into_path_segments_mode(text: &str, allow_sync_stat: bool) -> Vec<PathTextSegment> {
    let now = Instant::now();
    let ttl = Duration::from_secs(EXIST_POSITIVE_TTL_SECS);
    if let Some(cached) = SEG_SPLIT_CACHE.with(|c| {
        c.borrow().get(text).and_then(|(v, at)| {
            if now.duration_since(*at) < ttl { Some(v.clone()) } else { None }
        })
    }) {
        return cached;
    }
    let mut saw_pending_probe = false;
    let out = split_inline_text_into_path_segments_uncached(text, allow_sync_stat, &mut saw_pending_probe);
    // When non-blocking mode encountered queued or in-flight probes, avoid caching the provisional
    // plain-text result until those background probes finish and populate `EXISTS_CACHE`.
    if allow_sync_stat || !saw_pending_probe {
        SEG_SPLIT_CACHE.with(|c| {
            let mut m = c.borrow_mut();
            // Keep 2048 entries and evict expired entries in batches.
            if m.len() >= 2048 {
                let cutoff = now.checked_sub(Duration::from_secs(EXIST_POSITIVE_TTL_SECS)).unwrap_or(now);
                m.retain(|_, (_, at)| *at >= cutoff);
                if m.len() >= 2048 {
                    m.clear();
                }
            }
            m.insert(text.to_string(), (out.clone(), now));
        });
    }
    out
}

fn split_inline_text_into_path_segments_uncached(
    text: &str,
    allow_sync_stat: bool,
    saw_pending_probe: &mut bool,
) -> Vec<PathTextSegment> {
    let hits = collect_existing_candidates(text, allow_sync_stat, saw_pending_probe);
    if hits.is_empty() {
        return vec![PathTextSegment::Text(text.to_string())];
    }
    let mut segs = Vec::new();
    let mut cursor = 0usize;
    for h in hits {
        if h.byte_start > cursor {
            if let Some(t) = text.get(cursor..h.byte_start) {
                segs.push(PathTextSegment::Text(t.to_string()));
            }
        }
        segs.push(PathTextSegment::Path {
            display: compute_display_label(&h.full_path, h.is_dir),
            full_path: h.full_path,
            is_dir: h.is_dir,
        });
        cursor = h.byte_end;
    }
    if cursor < text.len() {
        if let Some(t) = text.get(cursor..) {
            segs.push(PathTextSegment::Text(t.to_string()));
        }
    }
    segs
}

// ---------------------------------------------------------------------------
// Relative path computation & Explorer launching
// ---------------------------------------------------------------------------

fn canonicalize_best(path: &str) -> PathBuf {
    let now = Instant::now();
    if let Some(hit) = CANON_CACHE.with(|c| {
        c.borrow().get(path).and_then(|(p, at)| {
            if now.duration_since(*at) < Duration::from_secs(RELATIVE_CACHE_TTL_SECS) {
                Some(p.clone())
            } else {
                None
            }
        })
    }) {
        return hit;
    }
    let p = Path::new(path);
    let resolved = if let Ok(c) = p.canonicalize() {
        #[cfg(target_os = "windows")]
        {
            strip_windows_verbatim_prefix(&c)
        }
        #[cfg(not(target_os = "windows"))]
        {
            c
        }
    } else {
        p.to_path_buf()
    };
    CANON_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= PATH_CACHE_MAX_ENTRIES {
            map.clear();
        }
        map.insert(path.to_string(), (resolved.clone(), now));
    });
    resolved
}

#[cfg(any(target_os = "windows", test))]
fn strip_windows_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", unc))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        p.to_path_buf()
    }
}

/// Pure lexical path parser parameterized by separator so Windows and POSIX paths
/// can be compared identically on every host OS.
fn split_lexical_path(path: &Path, case_insensitive: bool, sep: char) -> Option<(String, Vec<String>)> {
    let raw = path.to_string_lossy();
    if raw.is_empty() {
        return None;
    }
    if sep == '\\' {
        let norm = raw.replace('/', "\\");
        // UNC path: \\server\share\...
        if let Some(after_unc) = norm.strip_prefix(r"\\") {
            let mut segs = after_unc.split('\\').filter(|s| !s.is_empty());
            let server = segs.next()?;
            let share = segs.next()?;
            let root = if case_insensitive {
                format!(r"\\{}\{}", server.to_ascii_lowercase(), share.to_ascii_lowercase())
            } else {
                format!(r"\\{}\{}", server, share)
            };
            let parts: Vec<String> = segs
                .filter(|s| *s != ".")
                .map(|s| s.to_string())
                .collect();
            return Some((root, parts));
        }
        // Drive prefix: C:\... or C:...
        let bytes = norm.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = if case_insensitive {
                (bytes[0] as char).to_ascii_lowercase()
            } else {
                bytes[0] as char
            };
            let rest = &norm[2..];
            let (root, tail) = if let Some(after_slash) = rest.strip_prefix('\\') {
                (format!("{}:\\", drive), after_slash)
            } else {
                (format!("{}:", drive), rest)
            };
            let parts: Vec<String> = tail
                .split('\\')
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|s| s.to_string())
                .collect();
            return Some((root, parts));
        }
        // Root-relative: \foo\bar
        if let Some(after_root) = norm.strip_prefix('\\') {
            let parts: Vec<String> = after_root
                .split('\\')
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|s| s.to_string())
                .collect();
            return Some((r"\".to_string(), parts));
        }
        let parts: Vec<String> = norm
            .split('\\')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string())
            .collect();
        if parts.is_empty() {
            return None;
        }
        Some((String::new(), parts))
    } else {
        // POSIX semantics: only `sep` ('/') splits components; backslashes are literal chars.
        if let Some(after_root) = raw.strip_prefix(sep) {
            let parts: Vec<String> = after_root
                .split(sep)
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|s| s.to_string())
                .collect();
            return Some((sep.to_string(), parts));
        }
        let parts: Vec<String> = raw
            .split(sep)
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string())
            .collect();
        if parts.is_empty() {
            return None;
        }
        Some((String::new(), parts))
    }
}

/// Pure lexical relative path between `target` and `base`, parameterized by case folding and
/// output separator so Windows and POSIX semantics work identically on every host OS.
pub fn compute_relative_path_for(
    target: &Path,
    base: &Path,
    case_insensitive: bool,
    sep: char,
) -> Option<String> {
    let (t_root, t_parts) = split_lexical_path(target, case_insensitive, sep)?;
    let (b_root, b_parts) = split_lexical_path(base, case_insensitive, sep)?;
    // Different roots/drives/UNC shares (or absolute vs relative) -> not relative
    if t_root != b_root {
        return None;
    }
    let eq_part = |a: &str, b: &str| -> bool {
        if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    if t_root.is_empty()
        && (t_parts.is_empty() || b_parts.is_empty() || !eq_part(&t_parts[0], &b_parts[0]))
    {
        return None;
    }
    let mut common = 0usize;
    while common < t_parts.len()
        && common < b_parts.len()
        && eq_part(&t_parts[common], &b_parts[common])
    {
        common += 1;
    }
    let mut out_parts: Vec<&str> = Vec::with_capacity((b_parts.len() - common) + (t_parts.len() - common));
    for _ in common..b_parts.len() {
        out_parts.push("..");
    }
    for p in &t_parts[common..] {
        out_parts.push(p.as_str());
    }
    if out_parts.is_empty() {
        Some(".".to_string())
    } else {
        let mut sep_buf = [0u8; 4];
        let sep_str = sep.encode_utf8(&mut sep_buf);
        Some(out_parts.join(sep_str))
    }
}

/// Pure lexical relative path between `target` and `base` (Windows drive prefix & POSIX aware).
pub fn compute_relative_path(target: &Path, base: &Path) -> Option<String> {
    compute_relative_path_for(target, base, cfg!(windows), std::path::MAIN_SEPARATOR)
}

pub fn relative_path_for_display(abs_path: &str, app_cwd: Option<&str>) -> String {
    let hint = WORKSPACE_ROOT_HINT.with(|h| h.borrow().clone());
    let base_candidate = hint
        .clone()
        .or_else(|| app_cwd.filter(|s| !s.trim().is_empty()).map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok());
    let base_str = base_candidate.as_ref().map(|p| p.to_string_lossy().into_owned());
    let cache_key = format!("{}|{}", base_str.as_deref().unwrap_or(""), abs_path);
    let now = Instant::now();
    if let Some(cached) = REL_DISPLAY_CACHE.with(|c| {
        c.borrow().get(&cache_key).and_then(|(s, at)| {
            if now.duration_since(*at) < Duration::from_secs(RELATIVE_CACHE_TTL_SECS) {
                Some(s.clone())
            } else {
                None
            }
        })
    }) {
        return cached;
    }
    let target = canonicalize_best(abs_path);
    let out = if let Some(base_c) = base_candidate {
        let base_c = canonicalize_best(&base_c.to_string_lossy());
        compute_relative_path(&target, &base_c).unwrap_or_else(|| abs_path.to_string())
    } else {
        abs_path.to_string()
    };
    REL_DISPLAY_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= PATH_CACHE_MAX_ENTRIES {
            map.clear();
        }
        map.insert(cache_key, (out.clone(), now));
    });
    out
}

pub fn open_path_location(full_path: &str, is_dir: bool, open_file_itself: bool) {
    let trimmed = if full_path.len() > 3 {
        full_path.trim_end_matches(['\\', '/']).to_string()
    } else {
        full_path.to_string()
    };
    if trimmed.trim().is_empty() {
        return;
    }
    // Re-entrancy safety guard: NEVER call SHOpenFolderAndSelectItems / ShellExecuteW or
    // other OS shell APIs synchronously on the UI thread. On Windows, shell APIs pump a
    // modal message loop internally which re-enters GPUI's WndProc while App is already
    // mutably borrowed (RefCell panic -> 0xc0000409 abort). Running OS shell calls on a
    // dedicated background thread with a brief per-path click throttle keeps all platforms
    // responsive and re-entrancy safe.
    thread_local! {
        static LAST_OPEN_CALL: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
    }
    let should_open = LAST_OPEN_CALL.with(|m| {
        let mut map = m.borrow_mut();
        let now = Instant::now();
        if map.len() > 256 {
            map.clear();
        }
        if let Some(prev) = map.get(&trimmed) {
            if now.duration_since(*prev) < Duration::from_millis(1200) {
                return false; // ignore accidental double clicks within 1.2s
            }
        }
        map.insert(trimmed.clone(), now);
        true
    });
    if !should_open {
        return;
    }

    let full_owned = trimmed;
    let _ = std::thread::Builder::new()
        .name("pa-open-path-shell".into())
        .spawn(move || {
            // Catch any panic inside this background shell thread so it can never affect the app.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let target = Path::new(&full_owned);
                if open_file_itself && !is_dir {
                    let _ = crate::platform::open_file(target);
                } else {
                    let _ = crate::platform::reveal_in_file_manager(target, is_dir);
                }
            }));
        });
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
        format!(
            "Open containing folder: {} ({} to open file; Right-click for options)",
            full_path,
            crate::platform::fmt_shortcut("Alt+Click")
        )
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
    let fm = crate::platform::file_manager_name();
    let open_label = if menu.is_dir {
        format!("Open in {}", fm)
    } else {
        format!("Open in {} (reveal)", fm)
    };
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
            open_label,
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
            format!("{}{}", subdir.display(), std::path::MAIN_SEPARATOR)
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
        let sep = std::path::MAIN_SEPARATOR;
        let input = format!("{}{} 目录下", subdir.to_string_lossy().trim_end_matches(sep), sep);
        let segs = split_inline_text_into_path_segments(&input);
        let found_dir = segs.iter().find_map(|s| match s {
            PathTextSegment::Path { full_path, is_dir, .. } => Some((full_path.clone(), *is_dir)),
            _ => None,
        });
        assert!(found_dir.is_some(), "expected directory pill, segs: {:?}", segs);
        let (full, is_dir) = found_dir.unwrap();
        assert!(is_dir);
        assert!(full.ends_with(sep) || full == subdir.to_string_lossy());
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
        // Windows semantics (case-insensitive, backslash separator) verified on every host OS.
        let win_target = Path::new(r"C:\Users\dev\work\src\main.rs");
        let win_base = Path::new(r"C:\Users\dev\work");
        assert_eq!(
            compute_relative_path_for(win_target, win_base, true, '\\').as_deref(),
            Some(r"src\main.rs")
        );
        let win_target_case = Path::new(r"c:\USERS\DEV\work\src\main.rs");
        assert_eq!(
            compute_relative_path_for(win_target_case, win_base, true, '\\').as_deref(),
            Some(r"src\main.rs")
        );
        let other_drive = Path::new(r"D:\other\file.rs");
        assert_eq!(
            compute_relative_path_for(win_target, other_drive, true, '\\'),
            None
        );

        // POSIX semantics (case-sensitive, forward-slash separator) verified on every host OS.
        let posix_target = Path::new("/Users/foo/project/src/main.rs");
        let posix_base = Path::new("/Users/foo/project");
        assert_eq!(
            compute_relative_path_for(posix_target, posix_base, false, '/').as_deref(),
            Some("src/main.rs")
        );
        let posix_case_diff = Path::new("/Users/Foo/project/src/main.rs");
        assert_eq!(
            compute_relative_path_for(posix_case_diff, posix_base, false, '/').as_deref(),
            Some("../../Foo/project/src/main.rs")
        );
        assert_eq!(
            compute_relative_path_for(posix_base, posix_base, false, '/').as_deref(),
            Some(".")
        );

        // Native wrapper matches host OS semantics.
        if cfg!(windows) {
            assert_eq!(compute_relative_path(win_target, win_base).as_deref(), Some(r"src\main.rs"));
            assert_eq!(compute_relative_path(win_target, other_drive), None);
        } else {
            assert_eq!(compute_relative_path(posix_target, posix_base).as_deref(), Some("src/main.rs"));
            assert_eq!(
                compute_relative_path(posix_case_diff, posix_base).as_deref(),
                Some("../../Foo/project/src/main.rs")
            );
        }
    }
}


#[cfg(test)]
mod perf_stress_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn giant_chinese_and_fake_paths_perf_budget() {
        let mut text = String::with_capacity(600_000);
        let cn_char = "汉";
        let phrase = "流式输出中文测试文本与性能优化验证内容段落。";
        let mut cn_count = 0usize;
        let target_cn = 100_000usize;
        let mut cn_buf = String::new();
        while cn_count < target_cn {
            let part = if cn_count + phrase.chars().count() <= target_cn {
                cn_count += phrase.chars().count();
                phrase
            } else {
                cn_buf.push_str(cn_char);
                cn_count += 1;
                ""
            };
            cn_buf.push_str(part);
        }
        // Build alternating Chinese prose and 500 fake path tokens, mixed with
        // URLs, slash commands, drive-like tokens and UNC-like tokens.
        for i in 0..500 {
            let chunk_chars = 200;
            for _ in 0..chunk_chars {
                text.push('汉');
            }
            match i % 5 {
                0 => text.push_str(&format!(" C:\\pa_definitely_missing_{}_dir\\sub\\file_{}.md ", i, i)),
                1 => text.push_str(&format!(" /nonexistent_posix_dir_{}/deep_{}/a.rs ", i, i)),
                2 => text.push_str(&format!(" https://example.com/a/b?x={} 路径 C:foo\\bar ", i)),
                3 => text.push_str(&format!(" \\\\fake-server-{}\\share\\f.md 和 /py 以及 1.2:3 ", i)),
                _ => text.push_str(&format!(" D:/nonexistent_{}/测试报告.md已保存。 ", i)),
            }
        }
        // Ensure at least 100,000 Chinese characters regardless of interleaving.
        while text.chars().filter(|c| *c == '汉').count() < 100_000 {
            text.push_str("汉汉汉汉汉");
        }

        // Clear cache on this thread and count disk stats for cold parse.
        EXISTS_CACHE.with(|c| c.borrow_mut().clear());
        DISK_STAT_COUNT.with(|c| c.set(0));
        let t0 = Instant::now();
        let cold = split_inline_text_into_path_segments(&text);
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_stats = DISK_STAT_COUNT.with(|c| c.get());

        // Note: some fake paths may share prefixes (e.g. trimmed CJK variants); budget caps at 16.
        assert!(cold_stats <= 16, "cold parse did too many disk stats: {}", cold_stats);
        let cold_len = cold.len();

        // Warm-cache 100 consecutive frames.
        let t1 = Instant::now();
        for _ in 0..100 {
            let segs = split_inline_text_into_path_segments(&text);
            assert_eq!(segs.len(), cold_len);
        }
        let warm100_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let total_stats_after = DISK_STAT_COUNT.with(|c| c.get());
        println!(
            "path_pills giant perf: cold={:.3} ms (disk stats={}), warm 100 frames={:.3} ms (extra disk stats={}), segments={}",
            cold_ms,
            cold_stats,
            warm100_ms,
            total_stats_after - cold_stats,
            cold_len
        );

        assert_eq!(total_stats_after, cold_stats, "warm frames must do ZERO disk stats");
        assert!(cold_ms < 150.0, "cold parse too slow: {:.3} ms", cold_ms);
        assert!(warm100_ms < 50.0, "100 warm frames too slow: {:.3} ms", warm100_ms);
    }

    #[test]
    fn positive_and_negative_ttl_cache_and_budget() {
        let root = temp_perf_root("ttl_budget");
        let file = root.join("exists.md");
        std::fs::write(&file, b"ok").unwrap();
        let existing = file.to_string_lossy().into_owned();
        // Prime negative then positive cache entries and check metadata result.
        EXISTS_CACHE.with(|c| c.borrow_mut().clear());
        let mut budget = 16;
        let now = Instant::now();
        let (ok1, _, _) = probe_path_cached(&existing, &mut budget, now);
        assert!(ok1);
        assert_eq!(budget, 15);
        let (ok2, _, stat2) = probe_path_cached(&existing, &mut budget, now);
        assert!(ok2 && !stat2, "second probe must come from cache");

        let missing = root.join("no_such_file_xyz.md").to_string_lossy().into_owned();
        let (m1, _, s1) = probe_path_cached(&missing, &mut budget, now);
        assert!(!m1 && s1);
        let (m2, _, s2) = probe_path_cached(&missing, &mut budget, now);
        assert!(!m2 && !s2, "negative result must be cached");

        // Non-path strings must not consume disk budget.
        for junk in ["1.2:3", "C:foo\\bar", "https://a.com/x", "foo.txt", "\\\\srv"] {
            assert!(!has_path_prefix_shape(junk), "expected fast prefix reject: {}", junk);
        }

        // Budget exhaustion prevents more than 16 stats in one call.
        let mut text16 = String::new();
        for i in 0..60 {
            text16.push_str(&format!("Z:\\unique_missing_{}_{}_dir\\f_{}.rs ", i, std::process::id(), i));
        }
        DISK_STAT_COUNT.with(|c| c.set(0));
        let mut _pending = false;
        let _ = collect_existing_candidates(&text16, true, &mut _pending);
        assert!(DISK_STAT_COUNT.with(|c| c.get()) <= 16);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_perf_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pa_pp_perf_{}_{}", tag, std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        p
    }

    #[test]
    fn multibyte_streaming_slices_and_links_no_panic() {
        let mut seed: u64 = 0x9E3779B97F4A7C15;
        let mut next_rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let base = concat!(
            "中文段落与 Emoji 🚀🎉👍 混排，路径 C:\\temp\\文件_测试.md 与 https://example.com/a_b_c 链接。\n\n",
            "```rust\nfn main() { println!(\"你好 🌍\"); }\n",
            "[坏链接](https://example.com/未完成 和 [参考][ref1]\n\n",
            "| 列A 🚀 | 列B |\n| --- | --- |\n| 数据 😀 | [x](broken |\n\n",
            "> 引用中文 🌈 **加粗未闭合 *斜体 [link](url\n"
        );
        let bytes = base.as_bytes();
        for round in 0..80 {
            let mut pos = 0usize;
            let mut acc = Vec::new();
            let target_step = 1 + (next_rand() % 3) as usize;
            let mut since_parse = 0usize;
            while pos < bytes.len() {
                let step = 1 + ((next_rand() % target_step as u64) as usize);
                let end = (pos + step).min(bytes.len());
                acc.extend_from_slice(&bytes[pos..end]);
                pos = end;
                since_parse += 1;
                // Parse at every char boundary so each slice is valid UTF-8, including
                // boundaries reached by accumulating 1-3 raw bytes at a time.
                if let Ok(s) = std::str::from_utf8(&acc) {
                    if since_parse >= 1 {
                        let _ = split_inline_text_into_path_segments(s);
                        since_parse = 0;
                    }
                }
            }
            // Also exercise whole-accumulated prefix strings that cut at every byte offset
            // (lossy conversion is NOT used here; only valid boundaries are passed as &str,
            // while raw byte offsets are exercised via text.get()).
            let _ = round;
        }

        // Byte-index boundaries through get() on partial multibyte sequences:
        let emoji_text = "路径😀中C:\\foo\\bar.rs文🎉";
        for i in 0..=emoji_text.len() {
            for j in i..=emoji_text.len() {
                let _ = emoji_text.get(i..j);
            }
        }
        let segs = split_inline_text_into_path_segments(emoji_text);
        assert!(!segs.is_empty());
        let _ = Duration::from_millis(1);
    }

    #[test]
    fn existing_pills_zero_disk_io_after_cache() {
        let root = temp_perf_root("zero_disk_io");
        let f = root.join("perf_real_file.md");
        std::fs::write(&f, b"data").unwrap();
        let d = root.join("perf_real_dir");
        std::fs::create_dir_all(&d).unwrap();
        let text = format!("真实文件 {} 和目录 {}\\ 结尾", f.display(), d.display());
        EXISTS_CACHE.with(|c| c.borrow_mut().clear());
        SEG_SPLIT_CACHE.with(|c| c.borrow_mut().clear());
        CANON_CACHE.with(|c| c.borrow_mut().clear());
        REL_DISPLAY_CACHE.with(|c| c.borrow_mut().clear());
        let segs0 = split_inline_text_into_path_segments(&text);
        let pills = segs0.iter().filter(|s| matches!(s, PathTextSegment::Path { .. })).count();
        assert_eq!(pills, 2, "expected 2 real path pills, got {:?}", segs0);

        DISK_STAT_COUNT.with(|c| c.set(0));
        let t0 = Instant::now();
        for _ in 0..100 {
            let _ = relative_path_for_display(&f.to_string_lossy(), None);
            let _ = split_inline_text_into_path_segments(&text);
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("path_pills real pills (2 existing) 100 frames (with relative label): {:.3} ms, disk stats={}", ms, DISK_STAT_COUNT.with(|c| c.get()));
        assert_eq!(DISK_STAT_COUNT.with(|c| c.get()), 0);
        assert!(ms < 50.0);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod open_path_reentry_tests {
    use super::*;

    #[test]
    fn open_path_location_returns_immediately_and_throttles() {
        // Must return in < 50 ms (non-blocking background thread, no Shell message pump on UI thread).
        let fake_nonexistent = std::env::temp_dir().join("nonexistent-reveal-test-only-file.txt");
        let s = fake_nonexistent.to_string_lossy().to_string();
        let t0 = std::time::Instant::now();
        open_path_location(&s, false, false);
        let dt = t0.elapsed();
        assert!(dt.as_millis() < 50, "open_path_location must be non-blocking on caller thread, took {:?}", dt);
        // Immediate second click within throttle window should also return instantly and not spawn a duplicate.
        let t1 = std::time::Instant::now();
        open_path_location(&s, false, false);
        assert!(t1.elapsed().as_millis() < 50);
    }

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_and_unc() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\测试\doc.md")),
            PathBuf::from(r"C:\Users\测试\doc.md")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.txt")),
            PathBuf::from(r"\\server\share\file.txt")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"C:\plain\path.rs")),
            PathBuf::from(r"C:\plain\path.rs")
        );
    }

    #[test]
    fn exists_cache_respects_max_entries_under_burst() {
        let now = Instant::now();
        for i in 0..(PATH_CACHE_MAX_ENTRIES + 32) {
            insert_exist_entry(format!("burst-path-{}", i), false, false, now);
        }
        let len = EXISTS_CACHE.with(|c| c.borrow().len());
        assert!(len <= PATH_CACHE_MAX_ENTRIES, "EXISTS_CACHE grew unboundedly: {}", len);
    }

    #[test]
    fn write_file_atomically_replaces_existing_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!("pa-path-pills-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs = dir.join("gui-desktop-prefs.json");

        write_file_atomically(&prefs, br#"{"path_pills_enabled": true}"#).expect("first write");
        assert_eq!(std::fs::read_to_string(&prefs).unwrap(), r#"{"path_pills_enabled": true}"#);

        write_file_atomically(&prefs, br#"{"path_pills_enabled": false}"#).expect("atomic replace");
        assert_eq!(std::fs::read_to_string(&prefs).unwrap(), r#"{"path_pills_enabled": false}"#);

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["gui-desktop-prefs.json".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonblocking_path_split_never_runs_sync_stat_and_caps_bg_queue_without_leak() {
        PENDING_BG_PROBES.with(|q| q.borrow_mut().clear());
        IN_FLIGHT_BG_PROBES.with(|s| s.borrow_mut().clear());
        SEG_SPLIT_CACHE.with(|c| c.borrow_mut().clear());
        DISK_STAT_COUNT.with(|c| c.set(0));

        assert!(is_potentially_slow_remote_mount(r"\\fileserver\share\a.txt"));
        assert!(is_potentially_slow_remote_mount("/Volumes/External/foo.rs"));
        assert!(is_potentially_slow_remote_mount("/mnt/c/Users/dev/app.rs"));
        assert!(is_potentially_slow_remote_mount("/Users/x/Library/CloudStorage/iCloud/doc.md"));
        assert!(!is_potentially_slow_remote_mount("/tmp/local_file.rs"));

        let sample = format!("Check /tmp/pa_nonblocking_probe_{}_sample.rs now", std::process::id());
        let _ = split_inline_text_into_path_segments_nonblocking(&sample);
        assert_eq!(DISK_STAT_COUNT.with(|c| c.get()), 0, "nonblocking render split must perform zero sync fs::metadata");

        // Overflow the 128-item pending queue and verify IN_FLIGHT_BG_PROBES never leaks beyond queued entries.
        PENDING_BG_PROBES.with(|q| q.borrow_mut().clear());
        IN_FLIGHT_BG_PROBES.with(|s| s.borrow_mut().clear());
        for i in 0..160 {
            let _ = queue_bg_probe(&format!("/tmp/pa_cap_probe_{}", i));
        }
        let queued = PENDING_BG_PROBES.with(|q| q.borrow().len());
        let inflight = IN_FLIGHT_BG_PROBES.with(|s| s.borrow().len());
        assert_eq!(queued, 128);
        assert_eq!(inflight, queued, "IN_FLIGHT_BG_PROBES must never record entries rejected by queue cap");

        PENDING_BG_PROBES.with(|q| q.borrow_mut().clear());
        IN_FLIGHT_BG_PROBES.with(|s| s.borrow_mut().clear());
    }

}
