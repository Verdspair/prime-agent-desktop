//! Interactive link capsules for Markdown links and bare URLs.
//!
//! - Renders web URLs, GitHub/GitLab/Bitbucket repos and PR/issue links, local
//!   `file://` URLs, and `mailto:` links as compact inline pills with icons.
//! - Left click opens the link on a background thread (never re-enters the GPUI
//!   main-thread App RefCell from ShellExecute / Explorer message pumps), with a
//!   1.2s per-target double-click throttle.
//! - Right click opens a small context menu: open (or reveal location), copy URL,
//!   and copy link text.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    anchored, deferred, div, point, px, Anchor, AnchoredPositionMode, AnyElement, ClipboardItem,
    FontWeight, MouseButton, SharedString,
};
use gpui_kit::prelude::*;
use markdown::mdast::{self, Node};

use crate::icons::icon;
use crate::theme::ThemePalette;

const LINK_CACHE_MAX_ENTRIES: usize = 512;
const OPEN_THROTTLE: Duration = Duration::from_millis(1200);
const MAX_LINK_LABEL_CHARS: usize = 60;
const PILL_MAX_WIDTH_PX: f32 = 360.0;

// ---------------------------------------------------------------------------
// Data model and URL classification (pure functions)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    /// Generic http/https web page.
    Web,
    /// GitHub / GitLab / Bitbucket repository root (`owner/repo`).
    Repo { owner: String, repo: String },
    /// Issue / pull request / merge request item with owner/repo and number.
    RepoItem {
        owner: String,
        repo: String,
        number: u64,
        is_pr: bool,
    },
    /// `file://` URL pointing to a local file or directory.
    LocalFile { is_dir_hint: bool },
    /// Other safe schemes such as `mailto:`.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedLink {
    /// Canonical, cleaned URL used for opening and `Copy URL`.
    pub url: String,
    /// Compact, human-readable label shown inside the capsule.
    pub label: String,
    pub kind: LinkKind,
}

#[allow(dead_code)]
impl LinkKind {
    pub(crate) fn owner_repo(&self) -> Option<(&str, &str)> {
        match self {
            LinkKind::Repo { owner, repo }
            | LinkKind::RepoItem { owner, repo, .. } => Some((owner.as_str(), repo.as_str())),
            _ => None,
        }
    }

    pub(crate) fn item_number(&self) -> Option<u64> {
        match self {
            LinkKind::RepoItem { number, .. } => Some(*number),
            _ => None,
        }
    }
}

/// Schemes that are safe and meaningful to render as interactive link pills.
pub(crate) fn is_supported_link_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("mailto:")
}

/// Schemes that can appear as bare (non-bracketed) URLs in prose text.
fn is_bare_url_scheme_at(bytes: &[u8], pos: usize) -> bool {
    let lower_at = |lit: &[u8]| -> bool {
        pos + lit.len() <= bytes.len()
            && bytes[pos..pos + lit.len()]
                .iter()
                .zip(lit.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
    };
    lower_at(b"https://") || lower_at(b"http://") || lower_at(b"file://")
}

fn char_is_hard_url_stop(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>' | '`' | '"' | '*' | '|' | '\\' | '（' | '【' | '「' | '『' | '《'
                | '，' | '。' | '、' | '；' | '！' | '？' | '：' | '…'
        )
}

/// Split a candidate URL string into `(clean_url, leftover_tail)` at the first
/// character or trailing punctuation run that belongs to surrounding prose or
/// Markdown emphasis rather than the URL itself.
pub(crate) fn split_clean_url_and_tail(raw: &str) -> (&str, &str) {
    let s = raw.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '`'));
    let lead_ws = raw.len() - s.len();

    // Find hard stop byte index (UTF-8 safe via char_indices).
    let mut hard_end = s.len();
    for (idx, ch) in s.char_indices() {
        if char_is_hard_url_stop(ch) {
            hard_end = idx;
            break;
        }
    }

    // Trim trailing punctuation and unmatched closing brackets repeatedly.
    let mut end = hard_end;
    loop {
        let Some(prefix) = s.get(..end) else { break };
        let Some(ch) = prefix.chars().next_back() else { break };
        let pop = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' | '…' | '，' | '。' | '、' | '；' | '：' | '！'
            | '？' | '）' | '】' | '」' | '』' | '’' | '”' => true,
            ')' => {
                let opens = prefix.bytes().filter(|&b| b == b'(').count();
                let closes = prefix.bytes().filter(|&b| b == b')').count();
                closes > opens
            }
            ']' => {
                let opens = prefix.bytes().filter(|&b| b == b'[').count();
                let closes = prefix.bytes().filter(|&b| b == b']').count();
                closes > opens
            }
            '}' => {
                let opens = prefix.bytes().filter(|&b| b == b'{').count();
                let closes = prefix.bytes().filter(|&b| b == b'}').count();
                closes > opens
            }
            _ => false,
        };
        if !pop {
            break;
        }
        end -= ch.len_utf8();
    }

    // Must contain a non-empty host/path body after scheme.
    let clean = s.get(..end).unwrap_or("");
    let min_ok = if clean.to_ascii_lowercase().starts_with("file://") {
        clean.len() > "file:///".len()
    } else if clean.to_ascii_lowercase().starts_with("mailto:") {
        clean.len() > "mailto:".len()
    } else {
        clean.len() > "https://".len()
    };
    if !min_ok {
        // No usable URL here; give back nothing as clean URL.
        return ("", &raw[lead_ws.min(raw.len())..]);
    }
    let full_end = (lead_ws + end).min(raw.len());
    (&raw[lead_ws..full_end], &raw[full_end..])
}

/// Public pure cleaner for a bare URL token (strips wrapping quotes, emphasis
/// stars and trailing CJK/ASCII punctuation).
pub(crate) fn clean_bare_url(raw: &str) -> String {
    split_clean_url_and_tail(raw).0.to_string()
}

/// Split plain text into non-link runs and bare URLs (used for `file://` links
/// and any bare URLs not turned into GFM Link nodes). Inline code never passes
/// through this splitter because `append_inline` handles `InlineCode` directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BareUrlSegment {
    Text(String),
    Url(String),
}

pub(crate) fn split_bare_urls_in_text(text: &str) -> Vec<BareUrlSegment> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;
    let mut text_start = 0usize;
    let mut pushes = 0usize;

    while cursor < len && pushes < 64 {
        if is_bare_url_scheme_at(bytes, cursor)
            && (cursor == 0 || !bytes[cursor - 1].is_ascii_alphanumeric())
        {
            let rest = &text[cursor..];
            let (clean, _) = split_clean_url_and_tail(rest);
            if !clean.is_empty() {
                if text_start < cursor {
                    out.push(BareUrlSegment::Text(text[text_start..cursor].to_string()));
                }
                out.push(BareUrlSegment::Url(clean.to_string()));
                cursor += clean.len();
                text_start = cursor;
                pushes += 1;
                continue;
            }
        }
        // Advance one UTF-8 character.
        let step = text[cursor..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        cursor += step;
    }
    if text_start < len {
        out.push(BareUrlSegment::Text(text[text_start..].to_string()));
    }
    if out.is_empty() {
        out.push(BareUrlSegment::Text(text.to_string()));
    }
    out
}

fn host_without_www(url: &str) -> (String, Vec<String>, bool) {
    let rest = if let Some(r) = strip_prefix_ci(url, "https://") {
        r
    } else if let Some(r) = strip_prefix_ci(url, "http://") {
        r
    } else {
        url
    };
    let authority_end = rest
        .find(|c| matches!(c, '/' | '?' | '#'))
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after_at = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host_port = if after_at.starts_with('[') {
        // IPv6 literal: keep bracketed host up to ']'.
        after_at.find(']').map(|e| &after_at[..=e]).unwrap_or(after_at)
    } else {
        after_at.split(':').next().unwrap_or(after_at)
    };
    let mut host = host_port.to_ascii_lowercase();
    if let Some(h) = host.strip_prefix("www.") {
        host = h.to_string();
    }
    let path_part = &rest[authority_end..];
    let path_only = path_part
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let segments: Vec<String> = path_only
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    let trailing_slash = rest.ends_with('/');
    (host, segments, trailing_slash)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

fn strip_dot_git(seg: &str) -> &str {
    seg.strip_suffix(".git").unwrap_or(seg)
}

fn parse_repo_item(kind_host: &str, segs: &[String]) -> Option<LinkKind> {
    let lower_segs: Vec<String> = segs.iter().map(|s| s.to_ascii_lowercase()).collect();
    // Strip GitLab `-` separator before issues/merge_requests if present.
    for i in 0..lower_segs.len().saturating_sub(1) {
        let tag = lower_segs[i].as_str();
        let is_pr = match (kind_host, tag) {
            ("github", "pull") => true,
            ("gitlab", "merge_requests") => true,
            ("bitbucket", "pull-requests") => true,
            _ => false,
        };
        let is_issue = matches!(
            (kind_host, tag),
            ("github", "issues") | ("gitlab", "issues") | ("bitbucket", "issues")
        );
        if !(is_pr || is_issue) {
            continue;
        }
        let num_str = lower_segs[i + 1].trim_end_matches(|c: char| !c.is_ascii_digit());
        let Ok(number) = num_str.parse::<u64>() else { continue };
        // Repo path: segments before tag, skipping optional GitLab `-` marker.
        let mut repo_end = i;
        if kind_host == "gitlab" && repo_end > 0 && lower_segs[repo_end - 1] == "-" {
            repo_end -= 1;
        }
        if repo_end < 2 {
            continue;
        }
        // For GitLab groups/subgroups, owner/repo uses last two segments of repo path.
        let (owner_idx, repo_idx) = if kind_host == "gitlab" {
            (repo_end - 2, repo_end - 1)
        } else {
            (0, 1)
        };
        let owner = segs[owner_idx].clone();
        let repo = strip_dot_git(&segs[repo_idx]).to_string();
        if owner.is_empty() || repo.is_empty() {
            continue;
        }
        return Some(LinkKind::RepoItem {
            owner,
            repo,
            number,
            is_pr,
        });
    }
    None
}

/// Parse a URL (and optional explicit Markdown label) into a `ParsedLink`.
pub(crate) fn parse_link(url: &str, explicit_label: Option<&str>) -> Option<ParsedLink> {
    let (clean_url, _) = split_clean_url_and_tail(url);
    if clean_url.is_empty() || !is_supported_link_url(clean_url) {
        return None;
    }
    let lower = clean_url.to_ascii_lowercase();

    if lower.starts_with("mailto:") {
        let addr = clean_url["mailto:".len()..].trim();
        if addr.is_empty() {
            return None;
        }
        let label = pick_label(explicit_label, clean_url, addr);
        return Some(ParsedLink {
            url: clean_url.to_string(),
            label,
            kind: LinkKind::Other,
        });
    }

    if lower.starts_with("file://") {
        let local_path = file_url_to_local_path(clean_url);
        let is_dir_hint = local_path.ends_with('\\') || local_path.ends_with('/');
        let default_label = local_file_label(&local_path, is_dir_hint);
        let label = pick_label(explicit_label, clean_url, &default_label);
        return Some(ParsedLink {
            url: clean_url.to_string(),
            label,
            kind: LinkKind::LocalFile { is_dir_hint },
        });
    }

    // http:// or https://
    let (host, segs, _) = host_without_www(clean_url);
    if host.is_empty() {
        return None;
    }
    let provider = match host.as_str() {
        "github.com" => Some("github"),
        "gitlab.com" => Some("gitlab"),
        "bitbucket.org" => Some("bitbucket"),
        _ => None,
    };

    if let Some(prov) = provider {
        if let Some(item_kind) = parse_repo_item(prov, &segs) {
            let default_label = repo_item_label(&item_kind, &host);
            let label = pick_label(explicit_label, clean_url, &default_label);
            return Some(ParsedLink {
                url: clean_url.to_string(),
                label,
                kind: item_kind,
            });
        }

        // Repo homepage: clean path of exactly owner/repo (or GitLab group/subgroup/repo
        // without reserved root markers like `-`, `explore`, `dashboard`, etc.).
        let reserved = [
            "explore", "dashboard", "search", "topics", "collections", "trending", "features",
            "settings", "marketplace", "pricing", "about", "login", "logout", "join", "-",
        ];
        let is_repo_path = if prov == "github" || prov == "bitbucket" {
            segs.len() == 2
                && !reserved.contains(&segs[0].to_ascii_lowercase().as_str())
                && !segs[1].starts_with('.')
        } else {
            // GitLab allows nested groups: >=2 segments, no `-` separator or reserved root.
            segs.len() >= 2
                && !segs.iter().any(|s| s == "-")
                && !reserved.contains(&segs[0].to_ascii_lowercase().as_str())
                && !segs.iter().any(|s| matches!(s.as_str(), "issues" | "merge_requests"))
        };
        if is_repo_path {
            let owner = segs[segs.len() - 2].clone();
            let repo = strip_dot_git(&segs[segs.len() - 1]).to_string();
            if !owner.is_empty() && !repo.is_empty() {
                let repo_path_label = format!("{}/{}", segs[..segs.len() - 1].join("/"), strip_dot_git(&segs[segs.len() - 1]));
                let default_label = format!("{}/{}", host, repo_path_label);
                let label = pick_label(explicit_label, clean_url, &default_label);
                return Some(ParsedLink {
                    url: clean_url.to_string(),
                    label,
                    kind: LinkKind::Repo { owner, repo },
                });
            }
        }
    }

    // Generic web URL: strip scheme for display, drop query/fragment noise, keep host+path.
    let compact = compact_web_label(clean_url, &host, &segs);
    let label = pick_label(explicit_label, clean_url, &compact);
    Some(ParsedLink {
        url: clean_url.to_string(),
        label,
        kind: LinkKind::Web,
    })
}

fn pick_label(explicit: Option<&str>, raw_url: &str, default_label: &str) -> String {
    if let Some(raw_lbl) = explicit {
        let trimmed = raw_lbl.trim().trim_matches(|c: char| matches!(c, '*' | '`' | '"'));
        if !trimmed.is_empty() {
            // If label is just the URL itself (autolink), prefer compact default label.
            let lbl_clean = clean_bare_url(trimmed);
            let is_url_label = trimmed == raw_url
                || trimmed.eq_ignore_ascii_case(raw_url)
                || (!lbl_clean.is_empty() && lbl_clean == trimmed && trimmed.contains("://"))
                || trimmed.starts_with("http://")
                || trimmed.starts_with("https://");
            if !is_url_label {
                return truncate_chars(trimmed, MAX_LINK_LABEL_CHARS);
            }
        }
    }
    truncate_chars(default_label, MAX_LINK_LABEL_CHARS)
}

fn repo_item_label(kind: &LinkKind, host: &str) -> String {
    match kind {
        LinkKind::RepoItem {
            owner,
            repo,
            number,
            is_pr,
        } => {
            let _ = host;
            if *is_pr {
                format!("{}/{} PR #{}", owner, repo, number)
            } else {
                format!("{}/{} #{}", owner, repo, number)
            }
        }
        _ => String::new(),
    }
}

fn compact_web_label(url: &str, host: &str, segs: &[String]) -> String {
    let path_joined = segs.join("/");
    let mut out = if path_joined.is_empty() {
        host.to_string()
    } else {
        format!("{}/{}", host, path_joined)
    };
    // Strip a single trailing slash from root labels, keep readable path otherwise.
    if out.len() > MAX_LINK_LABEL_CHARS {
        // Prefer keeping tail context for very long paths.
        out = truncate_middle_chars(&out, MAX_LINK_LABEL_CHARS);
    } else {
        out = truncate_chars(&out, MAX_LINK_LABEL_CHARS);
    }
    let _ = url;
    out
}

fn local_file_label(local_path: &str, is_dir: bool) -> String {
    let norm = local_path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return if is_dir { "folder".to_string() } else { local_path.to_string() };
    }
    if is_dir || parts.len() == 1 {
        return parts[parts.len() - 1].to_string();
    }
    // Show `parent/file` for context.
    format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3).max(1);
    let head: String = s.chars().take(keep).collect();
    format!("{}...", head)
}

fn truncate_middle_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let half = max_chars.saturating_sub(3) / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(count.saturating_sub(half)).collect();
    format!("{}...{}", head, tail)
}

fn is_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

pub(crate) fn file_url_to_local_path(url: &str) -> String {
    let rest = strip_prefix_ci(url, "file://").unwrap_or(url);
    // Strip `?query` and `#fragment` suffixes before percent-decoding so
    // `file:///path/doc.html#install` or `file:///C:/repo/main.rs?rev=1#L42`
    // resolves to the actual local file path (literal `%23`/`%3F` remain intact).
    let rest = match rest.find(|c| c == '?' || c == '#') {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    // Handle `file://localhost/...` while preserving the leading `/` for POSIX paths.
    if let Some(after_local) = strip_prefix_ci(rest, "localhost/") {
        let decoded = percent_decode_str(&format!("/{}", after_local));
        if is_windows_drive_prefix(&decoded[1..]) {
            return decoded[1..].replace('/', "\\");
        }
        return decoded;
    }
    // 4-slash UNC form (`file:////server/share/...`).
    if let Some(after_unc) = rest.strip_prefix("//") {
        if !after_unc.is_empty() && !after_unc.starts_with('/') {
            let decoded = percent_decode_str(after_unc);
            return format!(r"\\{}", decoded.replace('/', "\\"));
        }
    }
    // Standard local path (`file:///C:/...` or POSIX `file:///Users/...`).
    if rest.starts_with('/') {
        let decoded = percent_decode_str(rest);
        if decoded.starts_with('/') && is_windows_drive_prefix(&decoded[1..]) {
            return decoded[1..].replace('/', "\\");
        }
        return decoded;
    }
    // Non-empty authority: bare Windows drive (`file://C:/...`) or UNC (`file://server/share/...`).
    let decoded = percent_decode_str(rest);
    if is_windows_drive_prefix(&decoded) {
        return decoded.replace('/', "\\");
    }
    if !decoded.is_empty() && !decoded.eq_ignore_ascii_case("localhost") {
        return format!(r"\\{}", decoded.replace('/', "\\"));
    }
    if decoded.eq_ignore_ascii_case("localhost") {
        return "/".to_string();
    }
    decoded
}

fn percent_decode_str(s: &str) -> String {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'%') {
        return s.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 512-entry thread-local LRU cache for ParsedLink (avoids per-frame re-parsing)
// ---------------------------------------------------------------------------

thread_local! {
    static LINK_PARSE_CACHE: RefCell<(HashMap<String, ParsedLink>, VecDeque<String>)> =
        RefCell::new((HashMap::new(), VecDeque::new()));
}

fn link_cache_key(url: &str, explicit_label: Option<&str>) -> String {
    match explicit_label {
        Some(l) if !l.is_empty() => format!("{}\u{1f}{}", url, l),
        _ => url.to_string(),
    }
}

pub(crate) fn parsed_link_cached(url: &str, explicit_label: Option<&str>) -> Option<ParsedLink> {
    let key = link_cache_key(url, explicit_label);
    if let Some(hit) = LINK_PARSE_CACHE.with(|c| c.borrow().0.get(&key).cloned()) {
        return Some(hit);
    }
    let parsed = parse_link(url, explicit_label)?;
    LINK_PARSE_CACHE.with(|c| {
        let mut b = c.borrow_mut();
        if b.0.len() >= LINK_CACHE_MAX_ENTRIES {
            if let Some(old_key) = b.1.pop_front() {
                b.0.remove(&old_key);
            }
            if b.0.len() >= LINK_CACHE_MAX_ENTRIES {
                b.0.clear();
                b.1.clear();
            }
        }
        b.1.push_back(key.clone());
        b.0.insert(key, parsed.clone());
    });
    Some(parsed)
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn parsed_link_cache_len_for_test() -> usize {
    LINK_PARSE_CACHE.with(|c| c.borrow().0.len())
}

// ---------------------------------------------------------------------------
// AST repair for GFM autolink literal swallowing `**` and CJK prose
// ---------------------------------------------------------------------------

/// markdown-rs's GFM autolink literal treats `*` and CJK text (`（私有）`) as URL
/// characters until an ASCII trailing punctuation run. Thus
/// `**https://github.com/a/b**（私有）` parses as `Text("**")` + `Link(url="...b**（私有）")`.
/// After GFM parse we split swallowed URLs at emphasis/fullwidth boundaries,
/// put the prose tail back as a sibling `Text` node, and re-wrap the Link in
/// `Strong`/`Emphasis` when matching leading `**`/`*` delimiters are present.
pub(crate) fn repair_link_nodes(nodes: &mut Vec<Node>) {
    // Recurse into child containers first.
    for n in nodes.iter_mut() {
        if let Some(children) = n.children_mut() {
            repair_link_nodes(children);
        }
    }

    let mut i = 0usize;
    while i < nodes.len() {
        let repair_info = match &nodes[i] {
            Node::Link(l) if is_supported_link_url(&l.url) => {
                let needs_repair = l.url.bytes().any(|b| b == b'*' || b >= 0x80);
                if needs_repair {
                    let (clean, tail) = split_clean_url_and_tail(&l.url);
                    if !clean.is_empty() && clean.len() < l.url.len() {
                        Some((clean.to_string(), tail.to_string(), l.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };

        let Some((clean_url, mut tail, mut link)) = repair_info else {
            i += 1;
            continue;
        };

        // Replace label text so swallowed stars / prose do not linger in label.
        let label_is_raw_or_mangled = link
            .children
            .iter()
            .filter_map(|c| match c {
                Node::Text(t) => Some(t.value.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        if label_is_raw_or_mangled.contains('*')
            || label_is_raw_or_mangled.contains(tail.as_str())
            || label_is_raw_or_mangled == clean_url
        {
            link.url = clean_url.clone();
            link.children = vec![Node::Text(mdast::Text {
                value: clean_url.clone(),
                position: link.children.first().and_then(|n| n.position()).cloned(),
            })];
        } else {
            link.url = clean_url.clone();
        }

        // Strip matching emphasis delimiter from preceding text and leftover tail.
        let mut wrap_strong = false;
        let mut wrap_em = false;
        if i > 0 {
            if let Some(prev_text) = last_text_mut(&mut nodes[i - 1]) {
                let trimmed_end_len = prev_text.value.trim_end_matches(' ').len();
                let trimmed_end = &prev_text.value[..trimmed_end_len];
                if trimmed_end.ends_with("**") && tail.starts_with("**") {
                    prev_text.value.truncate(trimmed_end_len - 2);
                    tail = tail[2..].to_string();
                    wrap_strong = true;
                } else if trimmed_end.ends_with('*') && !trimmed_end.ends_with("***") && tail.starts_with('*') {
                    prev_text.value.truncate(trimmed_end_len - 1);
                    tail = tail[1..].to_string();
                    wrap_em = true;
                }
            }
        }

        let link_node = Node::Link(link);
        let wrapped = if wrap_strong {
            Node::Strong(mdast::Strong {
                children: vec![link_node],
                position: None,
            })
        } else if wrap_em {
            Node::Emphasis(mdast::Emphasis {
                children: vec![link_node],
                position: None,
            })
        } else {
            link_node
        };

        let mut replacement = vec![wrapped];
        if !tail.is_empty() {
            replacement.push(Node::Text(mdast::Text {
                value: tail,
                position: None,
            }));
        }
        let added = replacement.len();
        nodes.splice(i..=i, replacement);
        i += added;
    }
}

fn last_text_mut(n: &mut Node) -> Option<&mut mdast::Text> {
    match n {
        Node::Text(t) => Some(t),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Background-thread open actions (no shell string concatenation, no App RefCell)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkOpenAction {
    /// Open URL via OS default handler (browser / mail client).
    OpenUrl(String),
    /// Open local file or directory itself.
    OpenLocalPath(PathBuf),
    /// Reveal local file in Explorer / Finder (`/select` or `open -R`).
    RevealLocalPath(PathBuf),
}

pub(crate) fn plan_link_open(link: &ParsedLink, reveal_location: bool) -> LinkOpenAction {
    match &link.kind {
        LinkKind::LocalFile { .. } => {
            let p = PathBuf::from(file_url_to_local_path(&link.url));
            if reveal_location {
                LinkOpenAction::RevealLocalPath(p)
            } else {
                LinkOpenAction::OpenLocalPath(p)
            }
        }
        _ => LinkOpenAction::OpenUrl(link.url.clone()),
    }
}

thread_local! {
    static LAST_LINK_OPEN: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
}

/// Returns `true` if this open attempt should proceed (and records `now`).
pub(crate) fn record_open_throttle_at(
    map: &mut HashMap<String, Instant>,
    key: &str,
    now: Instant,
) -> bool {
    if let Some(prev) = map.get(key) {
        if now.duration_since(*prev) < OPEN_THROTTLE {
            return false;
        }
    }
    if map.len() > 256 {
        map.clear();
    }
    map.insert(key.to_string(), now);
    true
}

fn claim_throttled_open(key: &str) -> bool {
    LAST_LINK_OPEN.with(|m| record_open_throttle_at(&mut m.borrow_mut(), key, Instant::now()))
}

pub(crate) fn open_parsed_link(link: &ParsedLink, reveal_location: bool) -> bool {
    let action = plan_link_open(link, reveal_location);
    open_action_with_runner(&action, |act| open_action_throttled(act))
}

fn open_action_with_runner(
    action: &LinkOpenAction,
    runner: impl FnOnce(&LinkOpenAction) -> bool,
) -> bool {
    #[cfg(test)]
    {
        if TEST_OPEN_HOOK.with(|h| h.borrow().is_some()) {
            TEST_OPEN_HOOK.with(|h| {
                if let Some(f) = *h.borrow() {
                    f(action);
                }
            });
            return true;
        }
    }
    runner(action)
}

/// Test-only pure seam used by unit tests for dry-run open verification.
#[cfg(all(test, feature = "test-support"))]
pub(crate) fn dry_run_open_action(action: &LinkOpenAction, capture: &mut Vec<LinkOpenAction>) -> bool {
    capture.push(action.clone());
    true
}


#[cfg(test)]
thread_local! {
    static TEST_OPEN_HOOK: RefCell<Option<fn(&LinkOpenAction)>> = const { RefCell::new(None) };
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn set_test_open_hook(hook: Option<fn(&LinkOpenAction)>) {
    TEST_OPEN_HOOK.with(|h| *h.borrow_mut() = hook);
}

fn open_action_throttled(action: &LinkOpenAction) -> bool {
    let throttle_key = match action {
        LinkOpenAction::OpenUrl(u) => format!("url:{}", u),
        LinkOpenAction::OpenLocalPath(p) => format!("open:{}", p.display()),
        LinkOpenAction::RevealLocalPath(p) => format!("reveal:{}", p.display()),
    };
    if !claim_throttled_open(&throttle_key) {
        return false;
    }
    let act = action.clone();
    // Never run ShellExecuteW / Explorer on the GPUI UI thread: shell calls pump a
    // modal message loop that can re-enter GPUI's WndProc while App is borrowed.
    let _ = std::thread::Builder::new()
        .name("pa-link-open".to_string())
        .spawn(move || execute_link_open(&act));
    true
}

fn execute_link_open(action: &LinkOpenAction) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match action {
        LinkOpenAction::OpenUrl(url) => {
            if !is_supported_link_url(url) {
                return;
            }
            let _ = crate::platform::open_url(url);
        }
        LinkOpenAction::OpenLocalPath(p) => {
            let _ = crate::platform::open_file(p);
        }
        LinkOpenAction::RevealLocalPath(p) => {
            let is_dir = p.is_dir()
                || p.to_string_lossy().ends_with('\\')
                || p.to_string_lossy().ends_with('/');
            let _ = crate::platform::reveal_in_file_manager(p, is_dir);
        }
    }));
}

// ---------------------------------------------------------------------------
// Context menu state and UI
// ---------------------------------------------------------------------------

struct LinkMenuState {
    pill_id: String,
    url: String,
    label: String,
    is_local: bool,
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
}

thread_local! {
    static LINK_MENU: RefCell<Option<LinkMenuState>> = const { RefCell::new(None) };
    static LINK_ESC_SUB_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

fn close_link_menu_and_refresh(cx: &mut gpui_kit::App) {
    LINK_MENU.with(|m| *m.borrow_mut() = None);
    cx.refresh_windows();
}

pub fn link_pill_context_menu_is_open() -> bool {
    LINK_MENU.with(|m| m.borrow().is_some())
}

pub fn close_link_pill_context_menu(cx: &mut gpui_kit::App) {
    let was_open = link_pill_context_menu_is_open();
    LINK_MENU.with(|m| *m.borrow_mut() = None);
    if was_open {
        cx.refresh_windows();
    }
}

fn ensure_link_esc_subscription(cx: &mut gpui_kit::App) {
    let installed = LINK_ESC_SUB_INSTALLED.with(|c| {
        if c.get() {
            false
        } else {
            c.set(true);
            true
        }
    });
    if installed {
        cx.observe_keystrokes(|ev, _window, cx| {
            if ev.keystroke.key.as_str() == "escape" && link_pill_context_menu_is_open() {
                close_link_menu_and_refresh(cx);
            }
        })
        .detach();
    }
}

fn link_menu_row(
    id: String,
    label: &str,
    p: &ThemePalette,
    action: impl Fn(&mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let sel_name = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || sel_name)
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
            close_link_menu_and_refresh(cx);
            action(cx);
            cx.stop_propagation();
        })
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_primary))
                .child(label.to_string()),
        )
}

pub fn render_link_pill_context_menu(p: &ThemePalette) -> Option<AnyElement> {
    let menu = LINK_MENU.with(|m| {
        let b = m.borrow();
        b.as_ref().map(|s| LinkMenuState {
            pill_id: s.pill_id.clone(),
            url: s.url.clone(),
            label: s.label.clone(),
            is_local: s.is_local,
            x: s.x,
            y: s.y,
            win_w: s.win_w,
            win_h: s.win_h,
        })
    })?;

    let width = 220.0f32;
    let height = 3.0 * 30.0 + 14.0;
    let x = menu.x.min(menu.win_w - width - 8.0).max(4.0);
    let y = menu.y.min(menu.win_h - height - 8.0).max(4.0);

    let open_action_link = parse_link(&menu.url, Some(&menu.label));
    let url_for_copy = menu.url.clone();
    let label_for_copy = menu.label.clone();
    let open_label = if menu.is_local {
        "Open File Location"
    } else if menu.url.to_ascii_lowercase().starts_with("mailto:") {
        "Open Mail Client"
    } else {
        "Open in Browser"
    };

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
        .child(link_menu_row(
            format!("{}-open", menu.pill_id),
            open_label,
            p,
            move |_cx| {
                if let Some(pl) = open_action_link.clone() {
                    open_parsed_link(&pl, true);
                }
            },
        ))
        .child(link_menu_row(
            format!("{}-copy-url", menu.pill_id),
            "Copy URL",
            p,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(url_for_copy.clone()));
            },
        ))
        .child(link_menu_row(
            format!("{}-copy-text", menu.pill_id),
            "Copy Link Text",
            p,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(label_for_copy.clone()));
            },
        ));

    let backdrop = div()
        .id(SharedString::from(format!("lp-backdrop-{}", menu.pill_id)))
        .w(px(menu.win_w))
        .h(px(menu.win_h))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            close_link_menu_and_refresh(cx);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            close_link_menu_and_refresh(cx);
            cx.stop_propagation();
        });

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

    Some(deferred(root).with_priority(82).into_any_element())
}

// ---------------------------------------------------------------------------
// Capsule UI component
// ---------------------------------------------------------------------------

fn icon_for_link(kind: &LinkKind) -> (&'static str, &'static str) {
    match kind {
        LinkKind::Web => ("link", "Web link"),
        LinkKind::Repo { .. } => ("git-fork", "Repository"),
        LinkKind::RepoItem { is_pr: true, .. } => ("git-fork", "Pull request"),
        LinkKind::RepoItem { is_pr: false, .. } => ("branch", "Issue"),
        LinkKind::LocalFile { is_dir_hint: true } => ("folder", "Local folder"),
        LinkKind::LocalFile { is_dir_hint: false } => ("file", "Local file"),
        LinkKind::Other => ("link", "Link"),
    }
}

pub fn render_link_pill(
    elem_id: impl Into<SharedString>,
    link: &ParsedLink,
    body_size: f32,
    p: &ThemePalette,
) -> AnyElement {
    let elem_id: SharedString = elem_id.into();
    let pill_id_str = elem_id.to_string();
    let selector_str = format!("link-pill-{}", pill_id_str);
    let tip_text = format!(
        "{} ({}) - Right-click for options",
        link.url,
        icon_for_link(&link.kind).1
    );
    let icon_name = icon_for_link(&link.kind).0;
    let font_sz = (body_size - 2.0).clamp(11.0, 12.5);
    let display_label = link.label.clone();
    let link_for_open = link.clone();
    let menu_url = link.url.clone();
    let menu_label = link.label.clone();
    let is_local = matches!(link.kind, LinkKind::LocalFile { .. });
    let pill_id_for_menu = pill_id_str.clone();

    let bg = p.c(&p.bg_elevated);
    let bg_hover = p.c(&p.bg_hover);
    let border = p.c(&p.border_subtle);
    let accent = p.c(&p.accent);
    let accent_hover = p.c(&p.border_focus);

    div()
        .id(elem_id)
        .debug_selector(move || selector_str)
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .max_w(px(PILL_MAX_WIDTH_PX))
        .gap(px(4.))
        .px_2()
        .py(px(1.))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover).border_color(accent_hover))
        .tooltip(move |window, cx| Tooltip::new(tip_text.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, move |_ev: &gpui_kit::MouseDownEvent, _w, cx| {
            if link_pill_context_menu_is_open() {
                close_link_pill_context_menu(cx);
            }
            open_parsed_link(&link_for_open, false);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, w: &mut gpui_kit::Window, cx| {
            // Inner-to-outer bubble order: stop outer paragraph's block context menu.
            let x = f32::from(ev.position.x);
            let y = f32::from(ev.position.y);
            let vp = w.viewport_size();
            let win_w = f32::from(vp.width).max(320.0);
            let win_h = f32::from(vp.height).max(200.0);
            crate::components::path_pills::close_path_pill_context_menu(cx);
            LINK_MENU.with(|m| {
                *m.borrow_mut() = Some(LinkMenuState {
                    pill_id: pill_id_for_menu.clone(),
                    url: menu_url.clone(),
                    label: menu_label.clone(),
                    is_local,
                    x,
                    y,
                    win_w,
                    win_h,
                });
            });
            ensure_link_esc_subscription(cx);
            cx.refresh_windows();
            cx.stop_propagation();
        })
        .child(icon(icon_name, 12., accent))
        .child(
            div()
                .max_w(px(330.))
                .truncate()
                .text_size(px(font_sz))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.c(&p.accent))
                .child(display_label),
        )
        .into_any_element()
}

#[cfg(all(test, feature = "test-support"))]
#[path = "link_pills_tests.rs"]
mod link_pills_tests;

#[cfg(test)]
mod file_url_unit_tests {
    use super::file_url_to_local_path;

    #[test]
    fn file_url_to_local_path_strips_query_and_fragment() {
        assert_eq!(
            file_url_to_local_path("file:///Users/alice/guide.html#install"),
            "/Users/alice/guide.html"
        );
        assert_eq!(
            file_url_to_local_path("file:///C:/repo/main.rs#L42"),
            r"C:\repo\main.rs"
        );
        assert_eq!(
            file_url_to_local_path("file:///C:/repo/my%20doc.md?view=raw#section-2"),
            r"C:\repo\my doc.md"
        );
        assert_eq!(
            file_url_to_local_path("file://localhost/tmp/file%20name.txt?a=1&b=2"),
            "/tmp/file name.txt"
        );
        assert_eq!(
            file_url_to_local_path("file:////server/share/report.pdf#page=3"),
            r"\\server\share\report.pdf"
        );
        // Percent-encoded `#` (`%23`) and `?` (`%3F`) in filenames must survive.
        assert_eq!(
            file_url_to_local_path("file:///tmp/c%23_notes%3F.md#top"),
            "/tmp/c#_notes?.md"
        );
    }
}
