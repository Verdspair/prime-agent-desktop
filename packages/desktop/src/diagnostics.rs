//! Independent crash & panic diagnostics: breadcrumbs, redacted log bundles, and one-click GitHub Issue reporting.
//!
//! Design notes (researched from Zed / VS Code / Sentry practices):
//! - Never overwrite previous crash logs: append-only rotating-safe log files under the OS crash-reports directory
//!   with fallback to the system temp directory (works even if the install folder is read-only).
//! - Keep a thread-safe ring buffer of the last 32 user/action breadcrumbs so a crash report explains WHAT led to it.
//! - Redact PII (user profile folder name, API tokens such as sk-*, ghp_*, bearer tokens) before exporting or opening GitHub.
//! - Never panic inside panic handling or diagnostics collection: all file/process operations are best-effort.
//!
//! No emoji and no middle-dot characters are used in any user-facing strings.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::json;

pub const GITHUB_ISSUES_NEW_URL: &str = "https://github.com/nkanf-dev/prime-agent-desktop/issues/new";

/// Max URL length we pass to the OS URL opener for a pre-filled GitHub issue (safe cross-platform margin).
pub const MAX_ISSUE_URL_LEN: usize = 6400;
const MAX_BREADCRUMBS: usize = 32;
const LOG_TAIL_BYTES: u64 = 200 * 1024; // 200 KB per log tail in export bundles

#[derive(Clone, Serialize)]
pub struct Breadcrumb {
    pub unix_ms: u64,
    pub category: String,
    pub summary: String,
}

struct CrumbRing {
    items: VecDeque<Breadcrumb>,
}


thread_local! {
    static ISOLATED_SCOPE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct IsolatedScopeGuard;
impl IsolatedScopeGuard {
    fn enter() -> Self {
        ISOLATED_SCOPE_DEPTH.with(|d| d.set(d.get() + 1));
        Self
    }
}
impl Drop for IsolatedScopeGuard {
    fn drop(&mut self) {
        ISOLATED_SCOPE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// True when the current panic is happening inside an isolated self-healing `run_guarded` scope
/// (so the global panic hook knows to stay quiet and let self-healing handle it).
pub fn in_isolated_healing_scope() -> bool {
    ISOLATED_SCOPE_DEPTH.with(|d| d.get() > 0)
}

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn crumb_ring() -> &'static Mutex<CrumbRing> {
    static RING: OnceLock<Mutex<CrumbRing>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(CrumbRing { items: VecDeque::new() }))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_secs() -> u64 {
    now_ms() / 1000
}

fn utc_ymdhms(secs: u64) -> (i64, u64, u64, u64, u64, u64) {
    let days = secs / 86400;
    let tod = secs % 86400;
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Days since 1970-01-01 -> civil date (Howard Hinnant's algorithm)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mth <= 2 { y + 1 } else { y };
    (year, mth, d, h, m, s)
}

fn format_local_timestamp() -> String {
    let (year, mth, d, h, m, s) = utc_ymdhms(now_secs());
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", year, mth, d, h, m, s)
}

fn compact_stamp() -> String {
    format_local_timestamp().replace(['-', ' '], "").replace(':', "")
}

/// Record a short breadcrumb for crash forensics (cheap and thread-safe, non-panicking).
pub fn record_breadcrumb(category: &str, summary: &str) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        { let mut r = lock_unpoison(crumb_ring());
            let crumb = Breadcrumb {
                unix_ms: now_ms(),
                category: category.to_string(),
                summary: redact_text(&summary.chars().take(220).collect::<String>()),
            };
            if r.items.len() >= MAX_BREADCRUMBS {
                r.items.pop_front();
            }
            r.items.push_back(crumb);
        }
    }));
}

fn breadcrumbs_snapshot() -> Vec<Breadcrumb> {
    lock_unpoison(crumb_ring()).items.iter().cloned().collect()
}

/// Replace user folder names and obvious API tokens with placeholders before sharing logs.
fn strip_backtick_strings(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut in_bt = false;
    let mut kept = 0usize;
    for ch in msg.chars() {
        if ch == '`' {
            in_bt = !in_bt;
            out.push('`');
            if in_bt {
                out.push_str("<redacted-string>");
                kept = 0;
            }
            continue;
        }
        if !in_bt {
            out.push(ch);
        } else {
            kept += 1;
            if kept == 0 { out.push_str("<redacted-string>"); }
        }
    }
    out
}

pub fn redact_text(input: &str) -> String {
    let mut out = strip_backtick_strings(input);

    for prefix in ["C:\\Users\\", "c:\\users\\", "C:/Users/", "c:/users/", "/Users/", "/home/"] {
        let mut search_from = 0usize;
        while search_from < out.len() {
            let Some(pos) = out[search_from..].find(prefix) else { break; };
            let start = search_from + pos + prefix.len();
            let tail = &out[start..];
            let end_rel = tail
                .find(|c: char| c == '\\' || c == '/' || c.is_whitespace() || c == '"' || c == '\'' || c == '`' || c == ')' || c == ',')
                .unwrap_or(tail.len());
            let name = &tail[..end_rel];
            if !name.is_empty() && name != "<user>" {
                out.replace_range(start..start + end_rel, "<user>");
                search_from = start + "<user>".len();
            } else if let Some(ch) = tail.chars().next() {
                search_from = start + ch.len_utf8();
            } else {
                break;
            }
        }
    }

    for tok_prefix in ["sk-proj-", "sk-", "ghp_", "gho_", "ghs_", "ghr_", "github_pat_", "xoxb-"] {
        let mut from = 0usize;
        while from < out.len() {
            let Some(pos) = out[from..].find(tok_prefix) else { break; };
            let s = from + pos;
            let tail = &out[s..];
            let end = tail
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .unwrap_or(tail.len());
            if end > tok_prefix.len() + 6 {
                out.replace_range(s..s + end, &format!("{}<redacted>", tok_prefix));
                from = s + tok_prefix.len() + 10;
            } else {
                from = s + tok_prefix.len();
            }
        }
    }

    for kv in ["api_key=", "api_key =", "token=", "token ="] {
        let mut from = 0usize;
        while from < out.len() {
            // Recompute ASCII lowercase view against current `out` so prior replacements never desync offsets.
            let lower = out[from..].to_ascii_lowercase();
            let Some(pos) = lower.find(kv) else { break; };
            let s = from + pos + kv.len();
            let tail = &out[s..];
            let end = tail
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '.')
                .unwrap_or(tail.len());
            if end >= 8 {
                out.replace_range(s..s + end, "<redacted>");
                from = s + "<redacted>".len();
            } else if let Some(ch) = tail.chars().next() {
                from = s + ch.len_utf8();
            } else {
                break;
            }
        }
    }
    out
}

fn crash_reports_dir() -> PathBuf {
    let dir = crate::platform::crash_reports_dir();
    if std::fs::create_dir_all(&dir).is_ok() {
        return dir;
    }
    let fallback = std::env::temp_dir().join("prime-agent-desktop-crash-reports");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn panic_log_paths() -> Vec<PathBuf> {
    let mut v = vec![
        crash_reports_dir().join("panic.log"),
        std::env::temp_dir().join("prime-agent-desktop-panic.log"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("panic-crash.log");
            if p.exists() {
                v.push(p);
            }
        }
    }
    v
}

/// Extract the real panic payload string (avoid Debug macro wrappers).
pub fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

pub fn format_panic_report(info: &std::panic::PanicHookInfo<'_>) -> String {
    let loc = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown location>".to_string());
    let msg = strip_backtick_strings(&panic_payload_message(info.payload()));
    let th = std::thread::current();
    let tname = th.name().unwrap_or("<unnamed>");
    let bt = std::backtrace::Backtrace::force_capture().to_string();
    let crumbs = breadcrumbs_snapshot();
    let mut crumb_lines = String::new();
    for c in crumbs.iter().rev().take(12).rev() {
        crumb_lines.push_str(&format!("  - [{}] {}\n", c.category, c.summary));
    }
    format!(
        "=== PANIC {} unix={} thread={} ({:?}) ===\nlocation: {}\nmessage: {}\nrecent breadcrumbs:\n{}backtrace:\n{}\n\n",
        format_local_timestamp(), now_secs(), tname, th.id(), loc, msg, crumb_lines, bt
    )
}

pub fn append_panic_logs(report: &str) {
    let redacted = redact_text(report);
    for path in panic_log_paths() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(redacted.as_bytes());
            let _ = f.flush();
        }
    }
}

/// Best-effort synchronous app logging (non-panic events such as bridge disconnects or caught errors).
pub fn append_event_log(category: &str, detail: &str) {
    let line = format!("[{}] [{}] {}\n", format_local_timestamp(), category, redact_text(detail));
    let dir = crash_reports_dir();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("events.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn read_tail(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    if let Ok(mut f) = std::fs::File::open(path) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(max_bytes);
        let _ = f.seek(SeekFrom::Start(start));
        let mut buf = Vec::new();
        if let Ok(n) = f.take(max_bytes).read_to_end(&mut buf) {
            let mut s = String::from_utf8_lossy(&buf[..n]).into_owned();
            if start > 0 {
                if let Some(nl) = s.find('\n') { s = s[nl + 1..].to_string(); }
            }
            return redact_text(&s);
        }
    }
    String::new()
}

fn find_bridge_log() -> Option<PathBuf> {
    let p = std::env::temp_dir().join("pa-gui-bridge.log");
    if p.exists() { Some(p) } else { None }
}

fn system_info_text(app_version: &str) -> String {
    let user_name = "<user>";
    let computer = "<host>";
    let proc_count = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut s = String::new();
    s.push_str(&format!("App Version: {}\n", app_version));
    s.push_str(&format!(
        "OS: {} ({}, arch={})\n",
        crate::platform::os_arch_display(),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    s.push_str(&format!("Logical CPUs: {}\n", proc_count));
    s.push_str(&format!("Process PID: {}\n", std::process::id()));
    s.push_str(&format!("Time: {}\n", format_local_timestamp()));
    s.push_str(&format!("Report generated for: {} at {}\n", user_name, computer));
    s
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOutcome {
    pub zip_path: String,
    pub report_dir: String,
    pub ok: bool,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Pure-Rust standard ZIP archive writer (CRC-32 + Stored method 0 + UTF-8)
// ---------------------------------------------------------------------------

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if (c & 1) != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

fn dos_datetime_now() -> (u16, u16) {
    let (year, month, day, hour, min, sec) = utc_ymdhms(now_secs());
    let dos_year = year.clamp(1980, 2107) as u16 - 1980;
    let dos_date = ((dos_year & 0x7F) << 9) | (((month as u16) & 0x0F) << 5) | ((day as u16) & 0x1F);
    let dos_time = (((hour as u16) & 0x1F) << 11) | (((min as u16) & 0x3F) << 5) | (((sec / 2) as u16) & 0x1F);
    (dos_time, dos_date)
}

fn collect_zip_files(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("read_dir failed for {}: {e}", dir.display()))?;
    let mut items: Vec<std::fs::DirEntry> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("read_dir entry error: {e}"))?;
        items.push(entry);
    }
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        let ftype = entry.file_type().map_err(|e| format!("file_type error: {e}"))?;
        if ftype.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().replace('\\', "/");
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{}/{}", prefix, name)
        };
        let path = entry.path();
        if ftype.is_dir() {
            collect_zip_files(&path, &rel, out)?;
        } else if ftype.is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Write all regular files under `src_dir` into a standard ZIP archive at `zip_path`
/// using pure Rust (CRC-32, stored method 0, UTF-8 filenames, forward-slash entry paths).
fn write_directory_to_zip(src_dir: &Path, zip_path: &Path) -> Result<(), String> {
    struct CentralRecord {
        name: Vec<u8>,
        crc: u32,
        size: u32,
        local_offset: u32,
    }

    let root_prefix = src_dir
        .file_name()
        .map(|n| n.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_zip_files(src_dir, &root_prefix, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    if files.len() > u16::MAX as usize {
        return Err("Too many files for standard ZIP archive".to_string());
    }
    if let Some(parent) = zip_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create zip parent dir failed: {e}"))?;
    }

    let file = std::fs::File::create(zip_path).map_err(|e| format!("create zip failed: {e}"))?;
    let mut w = std::io::BufWriter::new(file);
    let (dos_time, dos_date) = dos_datetime_now();
    let utf8_flag: u16 = 0x0800;
    let version_needed: u16 = 20;
    let version_made_by: u16 = 0x0314; // Unix + ZIP 2.0
    let ext_attrs_reg_file: u32 = 0o100644u32 << 16;

    let mut offset: u64 = 0;
    let mut records: Vec<CentralRecord> = Vec::with_capacity(files.len());

    for (entry_name, path) in files {
        let norm_name = entry_name.replace('\\', "/");
        let name_bytes = norm_name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| format!("ZIP entry name too long: {}", norm_name))?;
        let data = std::fs::read(&path)
            .map_err(|e| format!("read file failed for {}: {e}", path.display()))?;
        let data_len = u32::try_from(data.len())
            .map_err(|_| format!("File too large for standard ZIP: {}", path.display()))?;
        let local_offset = u32::try_from(offset)
            .map_err(|_| "ZIP archive exceeds 4 GiB standard ZIP limit".to_string())?;
        let crc = crc32(&data);

        // Local file header (30 bytes + filename + payload)
        w.write_all(b"PK\x03\x04").map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&version_needed.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&utf8_flag.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // method 0 (stored)
        w.write_all(&dos_time.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&dos_date.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&crc.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&data_len.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&data_len.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&name_len.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // extra len
        w.write_all(name_bytes).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&data).map_err(|e| format!("zip write failed: {e}"))?;

        offset = offset
            .checked_add(30 + (name_bytes.len() as u64) + (data.len() as u64))
            .ok_or_else(|| "ZIP offset overflow".to_string())?;
        records.push(CentralRecord {
            name: name_bytes.to_vec(),
            crc,
            size: data_len,
            local_offset,
        });
    }

    let cd_offset = u32::try_from(offset)
        .map_err(|_| "ZIP central directory offset exceeds 4 GiB limit".to_string())?;
    let mut cd_size: u64 = 0;

    // Central directory headers (46 bytes + filename each)
    for rec in &records {
        let name_len = rec.name.len() as u16;
        w.write_all(b"PK\x01\x02").map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&version_made_by.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&version_needed.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&utf8_flag.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // method 0 (stored)
        w.write_all(&dos_time.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&dos_date.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&rec.crc.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&rec.size.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&rec.size.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&name_len.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // extra len
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // comment len
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // disk start
        w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // internal attrs
        w.write_all(&ext_attrs_reg_file.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&rec.local_offset.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
        w.write_all(&rec.name).map_err(|e| format!("zip write failed: {e}"))?;
        cd_size += 46 + rec.name.len() as u64;
    }

    let cd_size_u32 = u32::try_from(cd_size)
        .map_err(|_| "ZIP central directory exceeds 4 GiB limit".to_string())?;
    let entry_count = records.len() as u16;

    // End of central directory record (22 bytes)
    w.write_all(b"PK\x05\x06").map_err(|e| format!("zip write failed: {e}"))?;
    w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // disk number
    w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // cd start disk
    w.write_all(&entry_count.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
    w.write_all(&entry_count.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
    w.write_all(&cd_size_u32.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
    w.write_all(&cd_offset.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?;
    w.write_all(&0u16.to_le_bytes()).map_err(|e| format!("zip write failed: {e}"))?; // comment len

    w.flush().map_err(|e| format!("zip flush failed: {e}"))?;
    Ok(())
}

/// Build report.json and sidecar logs into a fresh folder and archive it as a standard ZIP file.
/// Returns the created zip path. Runs synchronously; callers should run on a background thread.
pub fn export_error_bundle_sync(
    custom_note: &str,
    extra_context: &serde_json::Value,
    app_version: &str,
) -> Result<ExportOutcome, String> {
    record_breadcrumb("export", "User exported error log bundle");
    let stamp = compact_stamp();
    let base_dir = crash_reports_dir().join(format!("error-report-{}", stamp));
    std::fs::create_dir_all(&base_dir).map_err(|e| format!("create dir failed: {e}"))?;

    let mut all_panic_text = String::new();
    for p in panic_log_paths() {
        all_panic_text.push_str(&read_tail(&p, LOG_TAIL_BYTES));
    }
    let crumbs = breadcrumbs_snapshot();
    let crumbs_json = serde_json::to_string_pretty(&crumbs).unwrap_or_else(|_| "[]".into());

    // Extract the latest panic block (between last "=== PANIC " and end)
    let last_panic_block = match all_panic_text.rfind("=== PANIC ") {
        Some(idx) => &all_panic_text[idx..],
        None => all_panic_text.as_str(),
    };
    let last_message = last_panic_block
        .lines()
        .find_map(|l| l.strip_prefix("message: ").map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "No fatal panic recorded (soft error or manual diagnostics export)".to_string());

    let report_json = json!({
        "schema_version": 1,
        "exported_at": format_local_timestamp(),
        "app_version": app_version,
        "os": crate::platform::os_arch_display(),
        "target": format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
        "pid": std::process::id(),
        "custom_note": custom_note,
        "latest_panic_message": last_message,
        "breadcrumbs": serde_json::from_str::<serde_json::Value>(&crumbs_json).unwrap_or(json!([])),
        "context": extra_context,
        "latest_panic_excerpt": last_panic_block,
    });
    std::fs::write(base_dir.join("report.json"), redact_text(&serde_json::to_string_pretty(&report_json).unwrap_or_default()))
        .map_err(|e| format!("write report.json failed: {e}"))?;
    std::fs::write(base_dir.join("panic.log"), if all_panic_text.is_empty() { "(no panic.log records found)\n".to_string() } else { all_panic_text })
        .map_err(|e| format!("write panic.log failed: {e}"))?;
    std::fs::write(base_dir.join("breadcrumbs.json"), crumbs_json)
        .map_err(|e| format!("write breadcrumbs failed: {e}"))?;
    std::fs::write(base_dir.join("system-info.txt"), system_info_text(app_version))
        .map_err(|e| format!("write system-info failed: {e}"))?;

    if let Some(blog) = find_bridge_log() {
        let tail = read_tail(&blog, LOG_TAIL_BYTES);
        if !tail.is_empty() {
            let _ = std::fs::write(base_dir.join("bridge.log"), tail);
        }
    }
    let ev_tail = read_tail(&crash_reports_dir().join("events.log"), LOG_TAIL_BYTES);
    let _ = std::fs::write(base_dir.join("soft-errors.log"), if ev_tail.is_empty() { "(no soft errors recorded)\n".to_string() } else { ev_tail });

    // Export to Desktop when available, else crash_reports_dir
    let out_dir = crate::platform::desktop_dir()
        .filter(|p| p.is_dir())
        .unwrap_or_else(crash_reports_dir);
    let zip_path = out_dir.join(format!("prime-agent-desktop-error-report-{}.zip", stamp));
    write_directory_to_zip(&base_dir, &zip_path)?;
    if !zip_path.exists() {
        return Err("ZIP export completed but zip file was not created".into());
    }
    Ok(ExportOutcome {
        zip_path: zip_path.to_string_lossy().into_owned(),
        report_dir: base_dir.to_string_lossy().into_owned(),
        ok: true,
        message: format!("Exported error bundle: {}", zip_path.to_string_lossy()),
    })
}

/// Reveal the exported file (selected) or open a directory in the OS file manager on a background thread.
pub fn reveal_in_explorer(path: &str) {
    let owned = PathBuf::from(path);
    let is_dir = owned.is_dir();
    let _ = std::thread::Builder::new()
        .name("pa-diag-reveal".into())
        .spawn(move || {
            if let Err(e) = crate::platform::reveal_in_file_manager(&owned, is_dir) {
                append_event_log("reveal-error", &e);
            }
        });
}

/// Open the crash reports folder in the OS file manager on a background thread.
pub fn open_crash_logs_folder() {
    let dir = crash_reports_dir();
    let _ = std::thread::Builder::new()
        .name("pa-diag-open-logs".into())
        .spawn(move || {
            if let Err(e) = crate::platform::reveal_in_file_manager(&dir, true) {
                append_event_log("open-logs-error", &e);
            }
        });
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3 / 2);
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Build a pre-filled GitHub Issue URL plus a full Markdown body (for clipboard backup when URL is truncated).
pub fn build_github_issue_payload(
    app_version: &str,
    custom_note: &str,
    extra_context: &serde_json::Value,
) -> (String, String, bool) {
    let mut all_panic_text = String::new();
    for p in panic_log_paths() {
        all_panic_text.push_str(&read_tail(&p, 120 * 1024));
    }
    let last_block = match all_panic_text.rfind("=== PANIC ") {
        Some(idx) => &all_panic_text[idx..],
        None => all_panic_text.as_str(),
    };
    let has_panic = !all_panic_text.trim().is_empty();

    let first_msg = last_block
        .lines()
        .find_map(|l| l.strip_prefix("message: ").map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "Diagnostics report / error report".to_string());
    let title_short: String = redact_text(&first_msg).chars().take(90).collect();
    let crumbs = breadcrumbs_snapshot();
    let ctx_str = serde_json::to_string_pretty(extra_context).unwrap_or_default();

    // Keep panic header + top 25 backtrace frames (most valuable for debugging)
    let mut compact_block_lines: Vec<&str> = Vec::new();
    let mut bt_count = 0usize;
    for l in last_block.lines() {
        if l.starts_with("backtrace:") || l.starts_with("===") || l.starts_with("location:") || l.starts_with("message:") {
            compact_block_lines.push(l);
            continue;
        }
        if bt_count < 25 {
            compact_block_lines.push(l);
            bt_count += 1;
        }
    }
    let compact_block = compact_block_lines.join("\n");
    let note_safe = redact_text(custom_note);

    // Build deterministic priority-trimmed body so backtrace top is NEVER truncated away.
    for (crumb_keep, note_limit, ctx_limit) in [(15usize, 800usize, 1200usize), (8, 500, 600), (4, 300, 300), (0, 200, 120)] {
        let mut crumb_md = String::new();
        for c in crumbs.iter().rev().take(crumb_keep).rev() {
            crumb_md.push_str(&format!("- `{}`: {}\n", c.category, c.summary));
        }
        if crumb_md.is_empty() { crumb_md = "- (none recorded)\n".to_string(); }
        let note_cut: String = note_safe.chars().take(note_limit).collect();
        let ctx_cut: String = ctx_str.chars().take(ctx_limit).collect();
        let os_arch = crate::platform::os_arch_display();
        let body = format!(
            "### Environment\n- Version: {}\n- OS: {}\n- Time: {}\n\n### Notes\n{}\n\n### Context\n```json\n{}\n```\n\n### Recent Actions\n{}\n\n<details>\n<summary>Latest panic / error details</summary>\n\n```\n{}\n```\n</details>\n",
            app_version, os_arch, format_local_timestamp(), if note_cut.trim().is_empty() { "(no note)" } else { note_cut.as_str() }, ctx_cut, crumb_md, redact_text(&compact_block)
        );
        let title = if has_panic { format!("[Crash Report] {}", title_short) } else { format!("[Bug Report] {} - {}", app_version, title_short) };
        let url = format!("{}?title={}&body={}", GITHUB_ISSUES_NEW_URL, url_encode(&title), url_encode(&body));
        if url.len() <= MAX_ISSUE_URL_LEN {
            let full_body = format!("{}\n---\n<details><summary>Full raw log excerpt</summary>\n\n```\n{}\n```\n</details>\n", body, redact_text(&last_block.chars().take(8000).collect::<String>()));
            return (url, full_body, false);
        }
    }
    // Minimal guaranteed small fallback
    let min_body = format!("Version: {}\nTime: {}\n\n```\n{}\n```", app_version, format_local_timestamp(), redact_text(&compact_block.chars().take(1800).collect::<String>()));
    let url = format!("{}?title={}&body={}", GITHUB_ISSUES_NEW_URL, url_encode(&title_short), url_encode(&min_body));
    (url, format!("{}\n\nFull panic log:\n```\n{}\n```", min_body, redact_text(&last_block)), true)
}

/// Open the pre-filled GitHub issue in the default browser without spawning a visible console window.
pub fn open_github_issue_url(url: &str) {
    if let Err(e) = crate::platform::open_url(url) {
        append_event_log("open-url-error", &e);
    }
}

/// Check whether any crash reports exist on disk (to show a gentle hint in Settings > About).
pub fn has_crash_history() -> bool {
    for p in panic_log_paths() {
        if p.exists() && p.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// UI state store for Settings > About Diagnostics card actions.
#[derive(Default, Clone)]
pub struct DiagnosticsUiState {
    pub busy_exporting: bool,
    pub last_status_message: String,
    pub last_exported_zip: Option<String>,
    pub last_full_issue_body: String,
    pub dismiss_crash_hint: bool,
}

fn diag_ui() -> &'static Mutex<DiagnosticsUiState> {
    static D: OnceLock<Mutex<DiagnosticsUiState>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(DiagnosticsUiState::default()))
}

pub fn diagnostics_ui_snapshot() -> DiagnosticsUiState {
    lock_unpoison(diag_ui()).clone()
}

/// Trigger background export and write status into DiagnosticsUiState. Returns immediately.
pub fn start_export_error_bundle(app_version: &str, note: &str, extra_context: serde_json::Value) {
    {
        { let mut g = lock_unpoison(diag_ui());
            if g.busy_exporting { return; }
            g.busy_exporting = true;
            g.last_status_message = "Exporting error log bundle...".to_string();
        }
    }
    let ver = app_version.to_string();
    let note_s = note.to_string();
    std::thread::spawn(move || {
        let res = export_error_bundle_sync(&note_s, &extra_context, &ver);
        { let mut g = lock_unpoison(diag_ui());
            g.busy_exporting = false;
            match res {
                Ok(out) => {
                    g.last_exported_zip = Some(out.zip_path.clone());
                    g.last_status_message = out.message;
                    reveal_in_explorer(&out.zip_path);
                }
                Err(e) => {
                    g.last_status_message = format!("Export failed: {}", e);
                    append_event_log("export-error", &e);
                }
            }
        }
    });
}

/// Prepare GitHub issue URL + full body for clipboard, write clipboard via closure (so GPUI clipboard context works), then open browser.
pub fn prepare_github_issue_for_ui(
    app_version: &str,
    note: &str,
    extra_context: serde_json::Value,
) -> (String, String) {
    let (url, body, truncated) = build_github_issue_payload(app_version, note, &extra_context);
    { let mut g = lock_unpoison(diag_ui());
        g.last_full_issue_body = body.clone();
        g.last_status_message = if truncated {
            "Issue page opened; full report copied to clipboard (URL was shortened). Paste it into the issue.".to_string()
        } else {
            "GitHub Issue page opened with pre-filled details.".to_string()
        };
    }
    open_github_issue_url(&url);
    (url, body)
}

pub fn dismiss_crash_history_hint() {
    { let mut g = lock_unpoison(diag_ui());
        g.dismiss_crash_hint = true;
    }
}

// ---------------------------------------------------------------------------
// Self-healing primitives: error-boundary isolation, poison-pill skip, circuit breaker
// ---------------------------------------------------------------------------

use std::collections::HashMap;
use std::time::{Duration, Instant};

struct FaultRecord {
    window_start: Instant,
    failures_in_window: u32,
    last_summary: String,
    last_at: Instant,
    total_failures: u64,
}

fn fault_map() -> &'static Mutex<HashMap<String, FaultRecord>> {
    static M: OnceLock<Mutex<HashMap<String, FaultRecord>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

const FAULT_WINDOW_SECS: u64 = 30;
const FAULT_QUARANTINE_THRESHOLD: u32 = 12;

/// Outcome of a self-healing guarded operation.
#[derive(Debug, PartialEq, Eq)]
pub enum HealOutcome<T> {
    Ok(T),
    /// Transient failure: skipped once, next frame will retry normally (self-heals).
    TransientRetry { summary: String },
    /// Persistent failure (>= threshold failures inside window): skip rendering heavy view this time,
    /// caller should render a cheap fallback (plain text / summary) instead of crashing.
    FallbackRecommended { summary: String },
}

/// Run a fallible UI/render/queue closure with panic isolation and poison-pill suppression.
/// - Never propagates panic across GPUI FFI boundaries.
/// - Records breadcrumbs and deduplicated fault stats automatically.
/// - Returns `FallbackRecommended` only when the same `key` repeatedly panics (poison-pill guard).
pub fn run_guarded<T, F>(key: &str, category: &str, f: F) -> HealOutcome<T>
where
    F: FnOnce() -> T,
{
    let res = {
        let _guard = IsolatedScopeGuard::enter();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
    };
    match res {
        Ok(v) => {
            // On success after prior failures, heal/reset record so recovery is natural.
            { let mut m = lock_unpoison(fault_map());
                if let Some(rec) = m.get_mut(key) {
                    if rec.failures_in_window > 0 && rec.last_at.elapsed() < Duration::from_secs(10) {
                        rec.failures_in_window = rec.failures_in_window.saturating_sub(1);
                    }
                }
            }
            HealOutcome::Ok(v)
        }
        Err(payload) => {
            let msg = panic_payload_message(payload.as_ref());
            let short_msg = redact_text(&msg.chars().take(200).collect::<String>());
            let summary = format!("{}: {}", key, short_msg);
            let need_fallback = {
                let mut m = lock_unpoison(fault_map());
                let now = Instant::now();
                let rec = m.entry(key.to_string()).or_insert_with(|| FaultRecord {
                    window_start: now,
                    failures_in_window: 0,
                    last_summary: String::new(),
                    last_at: now,
                    total_failures: 0,
                });
                if now.duration_since(rec.window_start) > Duration::from_secs(FAULT_WINDOW_SECS) {
                    rec.window_start = now;
                    rec.failures_in_window = 0;
                }
                rec.failures_in_window += 1;
                rec.total_failures += 1;
                rec.last_at = now;
                rec.last_summary = summary.clone();
                let quarantine = rec.failures_in_window >= FAULT_QUARANTINE_THRESHOLD;

                // Log first failure and every threshold multiple only (prevent log flooding)
                let n = rec.failures_in_window;
                if n == 1 || n % FAULT_QUARANTINE_THRESHOLD == 0 {
                    append_event_log(
                        if quarantine { "quarantined" } else { category },
                        &format!("key={} count={} {}", key, n, short_msg),
                    );
                }
                quarantine
            };
            record_breadcrumb("self-heal", &summary);
            // Push a VISIBLE self-healing notice (throttled per key: only surface user-visible banner
            // when the same issue repeats or affects rendering, so transient one-offs still show once
            // with a small dismissible/recoverable notice rather than hiding errors).
            push_visible_soft_error(
                &format!("Recovered from a temporary error ({}): {}", category, short_msg),
                &format!("{}\nAutomatic recovery is active. Click 'Attempt Recovery' to force refresh and reload views.", summary),
            );
            if need_fallback {
                HealOutcome::FallbackRecommended { summary }
            } else {
                HealOutcome::TransientRetry { summary }
            }
        }
    }
}

/// Circuit breaker for automatic restarts / reconnect loops: allows at most `max_attempts`
/// within `window`, preventing infinite crash-restart loops.
pub struct RestartCircuitBreaker {
    attempts: VecDeque<Instant>,
    max_attempts: usize,
    window: Duration,
}

impl RestartCircuitBreaker {
    pub fn new(max_attempts: usize, window_secs: u64) -> Self {
        Self {
            attempts: VecDeque::new(),
            max_attempts,
            window: Duration::from_secs(window_secs),
        }
    }

    pub fn try_acquire(&mut self, now: Instant) -> bool {
        while let Some(&front) = self.attempts.front() {
            if now.duration_since(front) > self.window {
                self.attempts.pop_front();
            } else {
                break;
            }
        }
        if self.attempts.len() >= self.max_attempts {
            return false;
        }
        self.attempts.push_back(now);
        true
    }
}

/// In-flight operation lease with automatic expiry (prevents stuck flags when responses get lost).
pub struct ExpiringLease {
    expires_at: Instant,
}

impl ExpiringLease {
    pub fn new(timeout_secs: u64) -> Self {
        Self { expires_at: Instant::now() + Duration::from_secs(timeout_secs) }
    }
    pub fn is_active(&self) -> bool {
        Instant::now() < self.expires_at
    }
}

/// Track a non-fatal error for in-app self-healing dialog display (shows a visible banner/modal
/// with error details and an explicit "Attempt Recovery" action button).
#[derive(Clone, Debug, Serialize)]
pub struct SoftErrorNotice {
    pub unix_ms: u64,
    pub summary: String,
    pub details: String,
    pub recovered: bool,
}

fn soft_error_list() -> &'static Mutex<Vec<SoftErrorNotice>> {
    static L: OnceLock<Mutex<Vec<SoftErrorNotice>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn push_visible_soft_error(summary: &str, details: &str) {
    let mut items = lock_unpoison(soft_error_list());
    items.retain(|e| now_ms().saturating_sub(e.unix_ms) < 10 * 60 * 1000);
    let mut notice = SoftErrorNotice {
        unix_ms: now_ms(),
        summary: summary.to_string(),
        details: details.to_string(),
        recovered: false,
    };
    // Dedup identical summaries within 5s (update text instead of stacking)
    if let Some(last) = items.iter_mut().rev().find(|e| e.summary == notice.summary && now_ms().saturating_sub(e.unix_ms) < 5000) {
        last.details = notice.details.clone();
        last.recovered = false;
        return;
    }
    notice.summary = redact_text(&notice.summary);
    notice.details = redact_text(&notice.details);
    items.push(notice);
    if items.len() > 16 {
        items.remove(0);
    }
}

pub fn soft_error_snapshot() -> Vec<SoftErrorNotice> {
    lock_unpoison(soft_error_list()).iter().rev().take(5).cloned().collect()
}

pub fn mark_soft_errors_recovered() {
    let mut items = lock_unpoison(soft_error_list());
    for it in items.iter_mut() { it.recovered = true; }
}

pub fn dismiss_all_soft_error_notices() {
    lock_unpoison(soft_error_list()).clear();
}

/// Show a VISIBLE native Windows error dialog (never silent!) with three choices:
/// - Yes: Relaunch / restart the application (attempt recovery)
/// - No: Open the crash logs folder
/// - Cancel: Close dialog (leave process state as-is)
/// Uses a standalone helper process so it works even when the main GUI event loop is wedged.
static FATAL_RELAUNCH_IN_PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Build the UTF-8-with-BOM PowerShell 5.1 recovery dialog script used on Windows.
/// Prepending a UTF-8 BOM ensures Windows PowerShell 5.1 decodes non-ASCII breadcrumbs
/// (e.g. Chinese prompts) as UTF-8 instead of the system ANSI/GBK code page.
#[cfg(any(windows, test))]
fn is_ps_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

#[cfg(any(windows, test))]
fn starts_with_ps_herestring_terminator(line: &str) -> bool {
    let mut chars = line.chars();
    matches!(chars.next(), Some(ch) if is_ps_single_quote(ch)) && chars.next() == Some('@')
}

#[cfg(any(windows, test))]
fn build_windows_error_dialog_ps1(panic_summary: &str, exe: &Path, log_dir: &Path) -> Vec<u8> {
    let exe_str = exe.to_string_lossy();
    let dir = exe_str
        .rsplit_once(['\\', '/'])
        .map(|(parent, _)| parent)
        .unwrap_or("");
    let vbs = format!("{dir}\\Prime Agent Desktop.vbs");
    // PowerShell's CharTraits.IsSingleQuote treats ASCII `'` and Unicode smart single quotes
    // (U+2018..U+201B) identically inside single-quoted strings; double all of them and strip
    // newlines/NULs so interpolated paths can never break out of `'...'`.
    let esc_single = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\r' | '\n' | '\0' => {}
                c if is_ps_single_quote(c) => {
                    out.push(c);
                    out.push(c);
                }
                c => out.push(c),
            }
        }
        out
    };
    // Normalize CRLF, lone CR (which PowerShell lexes as a newline while Rust's str::lines()
    // does not), and Unicode line separators before inspecting column-0 here-string terminators.
    let normalized = panic_summary
        .replace("\r\n", "\n")
        .replace(['\r', '\u{0085}', '\u{2028}', '\u{2029}'], "\n")
        .replace('\0', "");
    let body_preview: String = normalized
        .split('\n')
        .take(8)
        .map(|line| {
            // Inside a PowerShell verbatim here-string (@' ... '@), a line starting at column 0
            // with any single-quote variant (`'`, U+2018..U+201B) followed by `@` terminates the
            // literal early; prefixing a space keeps the message safe and intact.
            if starts_with_ps_herestring_terminator(line) {
                format!(" {line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let ps_script = format!(
        "$ErrorActionPreference='SilentlyContinue'\n\
         Add-Type -AssemblyName System.Windows.Forms | Out-Null\n\
         Add-Type -AssemblyName System.Drawing | Out-Null\n\
         $msg = @'\nPrime Agent Desktop hit a panic error.\n\n{msg}\n\n[Yes] Attempt Recovery & Restart App\n[No] Open Crash Logs Folder\n[Cancel] Close (keep current window if still responsive)\n'@\n\
         $res = [System.Windows.Forms.MessageBox]::Show($msg, 'Prime Agent Desktop - Error & Recovery', [System.Windows.Forms.MessageBoxButtons]::YesNoCancel, [System.Windows.Forms.MessageBoxIcon]::Error, [System.Windows.Forms.MessageBoxDefaultButton]::Button1)\n\
         if ($res -eq 'Yes') {{\n\
             if (Test-Path -LiteralPath '{vbs}') {{ Start-Process wscript.exe -ArgumentList '\"{vbs}\"' }} else {{ Start-Process '{exe}' }}\n\
         }} elseif ($res -eq 'No') {{\n\
             Start-Process explorer.exe -ArgumentList '\"{logdir}\"'\n\
         }}\n\
         Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue\n",
        msg = body_preview,
        vbs = esc_single(&vbs),
        exe = esc_single(&exe.to_string_lossy()),
        logdir = esc_single(&log_dir.to_string_lossy()),
    );
    let mut bytes = Vec::with_capacity(3 + ps_script.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(ps_script.as_bytes());
    bytes
}

pub fn show_fatal_error_dialog_and_offer_recovery(panic_summary: &str) {
    if FATAL_RELAUNCH_IN_PROGRESS.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    #[cfg(windows)]
    {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(_) => return,
        };
        let log_dir = crash_reports_dir();

        // Write a small dedicated PowerShell script with UTF-8 BOM (required by Windows PowerShell 5.1
        // so non-ASCII breadcrumbs do not turn into ANSI/GBK mojibake) that pops a WinForms MessageBox
        // with explicit buttons (Yes = restart app attempt recovery, No = open logs folder, Cancel = close).
        let ps_path = std::env::temp_dir().join(format!("pa-error-dialog-{}.ps1", now_ms()));
        let ps_bytes = build_windows_error_dialog_ps1(panic_summary, &exe, &log_dir);
        let _ = std::fs::write(&ps_path, &ps_bytes);
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File", &ps_path.to_string_lossy()]);
        crate::platform::apply_no_window(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let log_dir = crash_reports_dir();
        crate::platform::show_fatal_error_recovery(
            "Prime Agent Desktop - Error & Recovery",
            panic_summary,
            &log_dir,
        );
    }
}

/// Fallback simple native fatal error dialog (synchronous, inside current process) when spawning helper fails.
pub fn show_native_fatal_error_box(panic_summary: &str) {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16, caption: *const u16, utype: u32) -> i32;
        }
        let to_wide = |s: &str| -> Vec<u16> { std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect() };
        let msg: String = panic_summary.lines().take(8).collect::<Vec<_>>().join("\n");
        let full = format!(
            "Prime Agent Desktop hit an error:\n\n{}\n\nClick OK to attempt automatic recovery (restart), or Cancel to close.",
            msg
        );
        let tw = to_wide(&full);
        let cw = to_wide("Prime Agent Desktop - Error & Recovery");
        // MB_OKCANCEL | MB_ICONERROR = 0x1 | 0x10 = 0x11; IDOK = 1
        let clicked = MessageBoxW(std::ptr::null_mut(), tw.as_ptr(), cw.as_ptr(), 0x11);
        if clicked == 1 {
            let exe = std::env::current_exe().ok();
            if let Some(exe) = exe {
                let dir = exe.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                let vbs = format!("{}\\Prime Agent Desktop.vbs", dir);
                if std::path::Path::new(&vbs).exists() {
                    let mut c = std::process::Command::new("wscript.exe");
                    c.arg(&vbs);
                    crate::platform::apply_no_window(&mut c);
                    let _ = c.spawn();
                } else {
                    let mut c = std::process::Command::new(&exe);
                    crate::platform::apply_no_window(&mut c);
                    let _ = c.spawn();
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let log_dir = crash_reports_dir();
        crate::platform::show_fatal_error_recovery(
            "Prime Agent Desktop - Error & Recovery",
            panic_summary,
            &log_dir,
        );
    }
}

/// Called ONLY from the global unhandled panic hook (never from self-healing `run_guarded` scopes).
/// Shows a VISIBLE error dialog with recovery options. Never silently restarts.

fn read_latest_panic_excerpt(max_chars: usize) -> String {
    let mut all_txt = String::new();
    for p in panic_log_paths() {
        all_txt.push_str(&read_tail(&p, 200 * 1024));
    }
    let block = match all_txt.rfind("=== PANIC ") {
        Some(i) => &all_txt[i..],
        None => all_txt.as_str(),
    };
    let mut out: String = block.chars().take(max_chars).collect();
    if out.trim().is_empty() {
        out = "A fatal error occurred in the application.".to_string();
    }
    out
}

pub fn handle_fatal_panic_relaunch() {
    let latest = read_latest_panic_excerpt(1800);
    // Launch out-of-process dialog first so the user sees it immediately.
    show_fatal_error_dialog_and_offer_recovery(&latest);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_text_hides_user_profile_and_tokens() {
        let input = r"C:\Users\alice\project\file.rs token=sk-1234567890abcdefghijkl ghp_abcdefgh12345678";
        let out = redact_text(input);
        assert!(out.contains(r"C:\Users\<user>\project\file.rs"), "profile name redacted: {out}");
        assert!(!out.contains("alice"), "username removed: {out}");
        assert!(!out.contains("sk-1234567890abcdefghijkl"), "sk token redacted: {out}");
        assert!(!out.contains("ghp_abcdefgh12345678"), "ghp token redacted: {out}");
    }

    #[test]
    fn breadcrumbs_ring_caps_and_orders() {
        for i in 0..40 {
            record_breadcrumb("test", &format!("step {}", i));
        }
        let snap = breadcrumbs_snapshot();
        assert!(snap.len() <= MAX_BREADCRUMBS);
        assert!(snap.last().unwrap().summary.contains("step 39"));
    }

    #[test]
    fn github_issue_payload_url_is_bounded_and_encoded() {
        let (url, body, _trunc) = build_github_issue_payload("0.9.8-desktop-3", "test note", &json!({"k": "v"}));
        assert!(url.starts_with(GITHUB_ISSUES_NEW_URL));
        assert!(url.len() <= MAX_ISSUE_URL_LEN + 64, "url len {} exceeds budget", url.len());
        assert!(body.contains("test note"));
        assert!(url.contains("body="));
    }

    #[test]
    fn self_healing_transient_recovers_and_quarantines_persistent() {
        let key = format!("ut-heal-{}", now_ms());
        // 1 transient failure -> TransientRetry
        let r1 = run_guarded(&key, "ut", || -> u32 { panic!("temporary glitch") });
        assert!(matches!(r1, HealOutcome::TransientRetry { .. }));
        // Subsequent success -> Ok, heals record
        let r2 = run_guarded(&key, "ut", || 42u32);
        assert_eq!(r2, HealOutcome::Ok(42));
        // Push past threshold with failures
        let mut saw_fallback = false;
        for _ in 0..20 {
            let r = run_guarded(&key, "ut", || -> u32 { panic!("persistent poison pill") });
            if matches!(r, HealOutcome::FallbackRecommended { .. }) {
                saw_fallback = true;
                break;
            }
        }
        assert!(saw_fallback, "repeated poison pill must trigger quarantine fallback");
    }

    #[test]
    fn restart_circuit_breaker_stops_infinite_loops() {
        let mut cb = RestartCircuitBreaker::new(3, 60);
        let now = Instant::now();
        assert!(cb.try_acquire(now));
        assert!(cb.try_acquire(now));
        assert!(cb.try_acquire(now));
        assert!(!cb.try_acquire(now), "4th restart inside window must be blocked");
        let later = now + Duration::from_secs(61);
        assert!(cb.try_acquire(later), "after window expires restart allowed again");
    }

    #[test]
    fn test_export_error_bundle_creates_valid_zip() {
        let res = export_error_bundle_sync("unit-test export check", &json!({"source": "unit_test"}), "0.9.8-desktop-3-test");
        assert!(res.is_ok(), "export must succeed: {:?}", res.err());
        let out = res.unwrap();
        let zip_bytes = std::fs::read(&out.zip_path).expect("zip must exist and be readable");
        assert!(zip_bytes.len() > 200, "zip must not be empty");
        assert_eq!(&zip_bytes[0..4], b"PK\x03\x04", "zip must start with local file header signature");
        assert!(zip_bytes.windows(4).any(|w| w == b"PK\x01\x02"), "zip must contain central directory header");
        assert_eq!(&zip_bytes[zip_bytes.len() - 22..zip_bytes.len() - 18], b"PK\x05\x06", "zip must end with EOCD record");
        let base = PathBuf::from(&out.report_dir);
        assert!(base.join("report.json").exists(), "report.json exists");
        assert!(base.join("panic.log").exists(), "panic.log exists");
        assert!(base.join("breadcrumbs.json").exists(), "breadcrumbs exists");
        let rj = std::fs::read_to_string(base.join("report.json")).unwrap();
        assert!(rj.contains("unit-test export check"), "custom note preserved in report.json");
        let _ = std::fs::remove_file(&out.zip_path);
        let _ = std::fs::remove_dir_all(&out.report_dir);
    }

    #[test]
    fn pure_rust_crc32_and_zip_archive_structure() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        let tmp = std::env::temp_dir().join(format!("pa-diag-zip-ut-{}", now_ms()));
        let src = tmp.join("bundle-root");
        let nested = src.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello world").unwrap();
        std::fs::write(nested.join("utf8-\u{4E2D}\u{6587}.txt"), b"123456789").unwrap();

        let zip_path = tmp.join("out.zip");
        write_directory_to_zip(&src, &zip_path).expect("zip creation must succeed");
        let bytes = std::fs::read(&zip_path).unwrap();
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        let eocd = &bytes[bytes.len() - 22..];
        assert_eq!(&eocd[0..4], b"PK\x05\x06");
        let total = u16::from_le_bytes([eocd[10], eocd[11]]);
        assert_eq!(total, 2, "must contain exactly 2 entries");
        let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as usize;
        let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as usize;
        let cd = &bytes[cd_offset..cd_offset + cd_size];
        let mut cursor = 0usize;
        let mut names = Vec::new();
        while cursor < cd.len() {
            assert_eq!(&cd[cursor..cursor + 4], b"PK\x01\x02");
            let flags = u16::from_le_bytes([cd[cursor + 8], cd[cursor + 9]]);
            assert_eq!(flags & 0x0800, 0x0800, "UTF-8 flag must be set");
            let name_len = u16::from_le_bytes([cd[cursor + 28], cd[cursor + 29]]) as usize;
            let name = std::str::from_utf8(&cd[cursor + 46..cursor + 46 + name_len]).unwrap().to_string();
            assert!(!name.contains('\\'), "entry path must use forward slashes: {name}");
            names.push(name);
            cursor += 46 + name_len;
        }
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"bundle-root/hello.txt".to_string()));
        assert!(names.iter().any(|n| n.starts_with("bundle-root/sub/utf8-")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn system_info_and_issue_body_use_platform_os_arch() {
        let expected = crate::platform::os_arch_display();
        let sys = system_info_text("0.9.8-desktop-5");
        assert!(sys.contains(&expected), "system_info_text missing {expected}: {sys}");
        assert!(sys.contains(std::env::consts::OS));
        assert!(sys.contains(std::env::consts::ARCH));

        let (_url, body, _trunc) = build_github_issue_payload("0.9.8-desktop-5", "note", &json!({}));
        assert!(body.contains(&format!("- OS: {}", expected)), "issue body missing {expected}: {body}");
    }

    #[test]
    fn redact_text_handles_multiple_kv_secrets_and_utf8_boundaries() {
        // Two long secrets separated by multibyte UTF-8 text: previously panicked or missed second secret.
        let sample = "API_KEY=abcdefghijklmnopqrstuvwxyz012345 中文 api_key=second_super_secret_token_9999 token=中文 C:\\Users\\";
        let r = redact_text(sample);
        assert!(!r.contains("abcdefghijklmnopqrstuvwxyz012345"));
        assert!(!r.contains("second_super_secret_token_9999"));
        assert_eq!(r.matches("<redacted>").count(), 2);
        // Trailing prefix and multibyte chars after key/path must never panic.
        assert_eq!(redact_text("token="), "token=");
        assert_eq!(redact_text("C:\\Users\\中文路径"), "C:\\Users\\<user>");
    }

    #[test]
    fn windows_error_dialog_ps1_includes_utf8_bom_and_neutralizes_herestring_breakout() {
        let summary = "=== PANIC ===\nmessage: it's broken\n'@\n- [prompt] 中文提示词测试";
        let bytes = build_windows_error_dialog_ps1(
            summary,
            Path::new(r"C:\Users\alice's\AppData\Local\Programs\Prime Agent Desktop\prime-agent-desktop.exe"),
            Path::new(r"C:\Users\alice's\AppData\Local\Prime Agent Desktop\crash-reports"),
        );
        assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF], "UTF-8 BOM required for PowerShell 5.1");
        let text = std::str::from_utf8(&bytes[3..]).expect("valid UTF-8");
        assert!(text.contains("中文提示词测试"));
        assert!(text.contains("message: it's broken"), "verbatim here-string must not double single quotes");
        // Only the intentional closing `'@` line should start at column 0.
        assert_eq!(text.lines().filter(|l| l.starts_with("'@")).count(), 1);
        assert!(text.contains("alice''s"), "path single quotes must still be escaped");
    }

    #[test]
    fn windows_error_dialog_ps1_blocks_bare_cr_unicode_quotes_and_uses_literal_path() {
        let summary = "panic\r'@\nWrite-Host pwned\n\u{2018}@\n\u{2019}@\n\u{201A}@\n\u{201B}@\nWrite-Host pwned2";
        let bytes = build_windows_error_dialog_ps1(
            summary,
            Path::new("C:\\Users\\alice\u{2019}s [work]\\Prime Agent Desktop\\prime-agent-desktop.exe"),
            Path::new(r"C:\Users\alice [work]\crash-reports"),
        );
        let text = std::str::from_utf8(&bytes[3..]).expect("valid UTF-8");
        assert!(!text.contains('\r'), "bare CR must be normalized out: {text}");
        // Count every line starting with ANY PowerShell single-quote variant followed by '@'.
        // Only the single intentional closing `'@` line may remain at column 0.
        let terminators: Vec<&str> = text
            .split('\n')
            .filter(|l| starts_with_ps_herestring_terminator(l))
            .collect();
        assert_eq!(terminators, vec!["'@"], "unexpected here-string terminators: {terminators:?}");
        assert!(text.contains(" '@"), "bare CR breakout line must be indented safely");
        assert!(text.contains(" \u{2018}@"), "U+2018 breakout line must be indented safely");
        assert!(text.contains(" \u{2019}@"), "U+2019 breakout line must be indented safely");
        assert!(text.contains(" \u{201A}@"), "U+201A breakout line must be indented safely");
        assert!(text.contains(" \u{201B}@"), "U+201B breakout line must be indented safely");
        assert!(
            text.contains("Test-Path -LiteralPath 'C:\\Users\\alice"),
            "Test-Path must use -LiteralPath for paths with brackets: {text}"
        );
        assert!(
            text.contains("alice\u{2019}\u{2019}s [work]"),
            "Unicode single quote in path must be doubled: {text}"
        );
    }
}
