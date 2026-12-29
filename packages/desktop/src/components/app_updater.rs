//! Seamless auto-updater and Settings "About" section for Prime Agent Desktop.
//!
//! Researched from local installs of learnharness and Rex:
//! - learnharness (`electron-updater` 6.8.9 + NSIS): background check, `autoDownload`
//!   in user cache, `autoInstallOnAppQuit`, kills child processes before
//!   `quitAndInstall()`, and exposes an explicit "Restart" action for staged updates.
//! - Rex (`updater.odin`): checks an appcast in background, downloads into
//!   user-writable storage, verifies SHA-256, and swaps locked running binaries
//!   after process exit with delayed cleanup of `.old` files via a detached
//!   command (`ping 127.0.0.1` delay + `del`).
//!
//! Prime Agent Desktop ships a portable zip installed per-user in
//! `%LOCALAPPDATA%\Programs\Prime Agent Desktop` (no UAC needed). While the GUI is
//! running its exe cannot be overwritten, so applying an update works like this:
//!   1. Background `curl.exe` downloads `latest.json` (or falls back to GitHub's
//!      `/releases/latest` API) and compares versions.
//!   2. Background `curl.exe` downloads `prime-agent-desktop-<version>-win-x64.zip`
//!      to `%TEMP%\pa-desktop-update`, verifies SHA-256 when provided, and extracts
//!      with Windows built-in `tar.exe` (PowerShell `Expand-Archive` fallback).
//!   3. Only when the user clicks `Restart & Update` (never interrupting work on
//!      download completion), we write `apply-update-<version>.cmd` and launch it
//!      detached and hidden via `wscript.exe` (`Run(..., 0, False)`).
//!   4. The script waits up to ~30s for the GUI PID to exit, mirrors staged files
//!      into the install folder via `robocopy /E` (exit codes 0..=7 are success and
//!      unrelated user files in the install folder are preserved), restarts via
//!      `Prime Agent Desktop.vbs` (or `prime-agent-desktop.exe`), and self-deletes.
//!
//! No new Cargo dependencies are introduced. All subprocesses are created with
//! `CREATE_NO_WINDOW` (0x08000000).

#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::{div, prelude::*, px, AnyElement, App, Context, FontWeight, Hsla, SharedString};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

pub const GITHUB_OWNER: &str = "nkanf-dev";
pub const GITHUB_REPO: &str = "prime-agent-desktop";
pub const REPO_URL: &str = "https://github.com/nkanf-dev/prime-agent-desktop";
pub const RELEASES_URL: &str = "https://github.com/nkanf-dev/prime-agent-desktop/releases";
pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/nkanf-dev/prime-agent-desktop/releases/latest/download/latest.json";
pub const GITHUB_LATEST_API_URL: &str =
    "https://api.github.com/repos/nkanf-dev/prime-agent-desktop/releases/latest";
pub const AUTO_CHECK_DELAY_SECS: u64 = 8;
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Lifecycle status consumed by the Settings About UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    Available { version: String, notes: String },
    Downloading { version: String },
    DownloadedReady { version: String },
    Installing { version: String },
    Error(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatestReleaseInfo {
    pub version: String,
    pub tag: String,
    pub url: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub notes: String,
}

#[derive(Clone, Debug)]
struct UpdaterPrefs {
    last_auto_check_unix: u64,
    auto_check_enabled: bool,
    auto_download_enabled: bool,
}

impl Default for UpdaterPrefs {
    fn default() -> Self {
        Self {
            last_auto_check_unix: 0,
            auto_check_enabled: true,
            auto_download_enabled: true,
        }
    }
}

struct UpdaterShared {
    status: UpdateStatus,
    current_release: Option<LatestReleaseInfo>,
    prepared_dir: Option<PathBuf>,
    auto_timer_started: bool,
}

static SHARED: OnceLock<Mutex<UpdaterShared>> = OnceLock::new();
static CHECK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static DOWNLOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static PUMP_INSTALLED: AtomicBool = AtomicBool::new(false);
fn shared() -> &'static Mutex<UpdaterShared> {
    SHARED.get_or_init(|| {
        Mutex::new(UpdaterShared {
            status: UpdateStatus::Idle,
            current_release: None,
            prepared_dir: None,
            auto_timer_started: false,
        })
    })
}

/// Read the current update status (cheap clone, safe during render).
pub fn current_update_status() -> UpdateStatus {
    shared()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .status
        .clone()
}

fn set_status(status: UpdateStatus) {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    // Do not overwrite an update that is already staged and ready to install.
    if matches!(g.status, UpdateStatus::DownloadedReady { .. })
        && !matches!(
            status,
            UpdateStatus::Installing { .. } | UpdateStatus::DownloadedReady { .. } | UpdateStatus::Downloading { .. } | UpdateStatus::UpToDate
        )
    {
        return;
    }
    g.status = status;
}

// ---------------------------------------------------------------------------
// Pure version parsing & comparison
// ---------------------------------------------------------------------------

/// Parsed desktop version `(major, minor, patch, desktop_seq)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DesktopVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub desktop_seq: u64,
}

impl DesktopVersion {
    pub fn as_tuple(self) -> (u64, u64, u64, u64) {
        (self.major, self.minor, self.patch, self.desktop_seq)
    }
}

/// Parse `0.9.8-desktop-2` into `Some((0, 9, 8, 2))`.
/// Plain semver like `0.9.9` parses as `(0, 9, 9, 0)`. Optional leading `v` and
/// trailing `+metadata` are tolerated. Returns `None` on malformed input.
pub fn parse_desktop_version(s: &str) -> Option<(u64, u64, u64, u64)> {
    let t = s.trim();
    let t = t.strip_prefix('v').unwrap_or(t);
    let t = t.split('+').next().unwrap_or(t);
    let (base, seq) = match t.split_once("-desktop-") {
        Some((b, rest)) => {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() || digits.len() != rest.len() {
                return None;
            }
            (b, digits.parse::<u64>().ok()?)
        }
        None => (t, 0u64),
    };
    let parts: Vec<&str> = base.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let major = parts[0].parse::<u64>().ok()?;
    let minor = parts[1].parse::<u64>().ok()?;
    let patch = parts[2].parse::<u64>().ok()?;
    Some((major, minor, patch, seq))
}

/// Returns true when `candidate` is strictly newer than `current`.
/// Compares `(major, minor, patch)` first, then `desktop_seq`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_desktop_version(current), parse_desktop_version(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Build-time version string: prefers `PA_DESKTOP_VERSION` (set by packager), then
/// `env!("CARGO_PKG_VERSION")` (`0.9.8-desktop-1` for the official desktop crate).
pub fn compile_time_version_string() -> &'static str {
    option_env!("PA_DESKTOP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub fn read_bundle_manifest_version(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("bundle-manifest.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let ver = v.get("version")?.as_str()?.trim().to_string();
    if ver.is_empty() {
        None
    } else {
        Some(ver)
    }
}

/// Version of the currently running installation.
/// Reads `<exe_dir>/bundle-manifest.json` `version` first (most accurate for a
/// portable install bundle), then falls back to compile-time version info.
pub fn current_version_string() -> &'static str {
    static VER: OnceLock<String> = OnceLock::new();
    VER.get_or_init(|| {
        let compile_ver = compile_time_version_string().to_string();
        if let Some(dir) = current_exe_dir() {
            if let Some(mv) = read_bundle_manifest_version(&dir) {
                // In the prototype crate Cargo.toml is `0.9.9` which is not a desktop
                // release tag, so an installed bundle manifest is authoritative.
                if !compile_ver.contains("-desktop-") || mv != compile_ver {
                    return mv;
                }
            }
        }
        compile_ver
    })
}

pub fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Directory to overwrite during update; refuses dev `target` build folders.
pub fn install_dir_for_update() -> Result<PathBuf, String> {
    let dir = current_exe_dir().ok_or_else(|| "Cannot locate current executable directory".to_string())?;
    let lower = dir.to_string_lossy().to_ascii_lowercase();
    if lower.contains(r"\target\debug") || lower.contains(r"\target\release") {
        return Err("This is a development build directory. Install a packaged release to use in-app auto-update.".to_string());
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------
// JSON parsing (latest.json and GitHub Releases API)
// ---------------------------------------------------------------------------

fn normalize_sha256(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("sha256:").unwrap_or(s);
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn validate_https_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= "https://".len() {
        return Err(format!("Refusing non-HTTPS update URL `{trimmed}`"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Refusing update URL containing whitespace or control characters".to_string());
    }
    Ok(())
}

/// Parse a fixed-name `latest.json` manifest.
pub fn parse_latest_json(text: &str) -> Result<LatestReleaseInfo, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("Invalid latest.json: {e}"))?;
    let raw_ver = v
        .get("version")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("tag").and_then(|x| x.as_str()))
        .ok_or_else(|| "latest.json is missing `version`".to_string())?;
    let trimmed_ver = raw_ver.trim();
    if parse_desktop_version(trimmed_ver).is_none() {
        return Err(format!("latest.json has unparseable version `{trimmed_ver}`"));
    }
    let version = trimmed_ver.strip_prefix('v').unwrap_or(trimmed_ver).to_string();
    let tag = v
        .get("tag")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| version.clone());
    let url = v
        .get("url")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "latest.json is missing `url`".to_string())?;
    validate_https_url(&url)?;
    let sha256 = match v
        .get("sha256")
        .and_then(|x| x.as_str())
        .map(normalize_sha256)
        .filter(|s| !s.is_empty())
    {
        Some(h) if is_valid_sha256_hex(&h) => Some(h),
        Some(bad) => return Err(format!("latest.json has invalid sha256 `{bad}`")),
        None => None,
    };
    Ok(LatestReleaseInfo {
        version,
        tag,
        url,
        sha256,
        published_at: v.get("published_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
        notes: v.get("notes").and_then(|x| x.as_str()).unwrap_or("").to_string(),
    })
}

/// Parse GitHub `/releases/latest` API JSON and pick the Windows x64 zip asset.
pub fn parse_github_release_latest(text: &str) -> Result<LatestReleaseInfo, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("Invalid GitHub release JSON: {e}"))?;
    let raw_tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "GitHub release JSON is missing `tag_name`".to_string())?;
    let tag = raw_tag.trim().to_string();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    if parse_desktop_version(&version).is_none() {
        return Err(format!("Release tag `{tag}` is not a valid desktop version"));
    }

    let mut chosen_url: Option<String> = None;
    let mut chosen_sha: Option<String> = None;
    let expected_name = format!("prime-agent-desktop-{version}-win-x64.zip");

    if let Some(assets) = v.get("assets").and_then(|x| x.as_array()) {
        // Prefer the exact expected filename; otherwise any prime-agent-desktop *-win-x64.zip.
        for prefer_exact in [true, false] {
            for asset in assets {
                let name = asset.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let lower = name.to_ascii_lowercase();
                if !lower.ends_with(".zip") {
                    continue;
                }
                let exact = name == expected_name;
                let loose = lower.contains("prime-agent-desktop") && lower.contains("-win-x64");
                if (prefer_exact && exact) || (!prefer_exact && loose) {
                    chosen_url = asset
                        .get("browser_download_url")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string());
                    chosen_sha = asset
                        .get("digest")
                        .and_then(|x| x.as_str())
                        .map(normalize_sha256)
                        .filter(|s| s.len() == 64);
                    break;
                }
            }
            if chosen_url.is_some() {
                break;
            }
        }
    }

    let url = chosen_url.unwrap_or_else(|| {
        format!(
            "https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{tag}/prime-agent-desktop-{version}-win-x64.zip"
        )
    });
    validate_https_url(&url)?;
    let notes: String = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .chars()
        .take(1500)
        .collect();

    Ok(LatestReleaseInfo {
        version,
        tag,
        url,
        sha256: chosen_sha,
        published_at: v.get("published_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
        notes,
    })
}

/// Extract the tag from a resolved `https://github.com/<owner>/<repo>/releases/tag/<tag>` URL.
/// Used as a rate-limit-free fallback when api.github.com returns 403 rate limits.
pub fn tag_from_release_redirect_url(effective_url: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let idx = effective_url.find(marker)?;
    let rest = &effective_url[idx + marker.len()..];
    let tag = rest.split(['?', '#', '/']).next()?.trim();
    if tag.is_empty() {
        return None;
    }
    let ver = tag.strip_prefix('v').unwrap_or(tag);
    if parse_desktop_version(ver).is_none() {
        return None;
    }
    Some(tag.to_string())
}

/// Build release metadata from just a tag when both latest.json and the GitHub API
/// are unavailable. Asset URLs on github.com are not subject to the REST API rate limit.
pub fn release_info_for_tag(tag: &str) -> Result<LatestReleaseInfo, String> {
    let tag = tag.trim();
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    if parse_desktop_version(&version).is_none() {
        return Err(format!("Invalid release tag `{tag}`"));
    }
    let url = format!(
        "https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{tag}/prime-agent-desktop-{version}-win-x64.zip"
    );
    let notes = format!("Prime Agent Desktop {version} release (see GitHub release page for full notes).");
    Ok(LatestReleaseInfo {
        version,
        tag: tag.to_string(),
        url,
        sha256: None,
        published_at: None,
        notes,
    })
}

// ---------------------------------------------------------------------------
// Local preferences (daily auto-check throttle + toggles)
// ---------------------------------------------------------------------------

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn prefs_path() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(local).join("Prime Agent Desktop");
        let _ = fs::create_dir_all(&dir);
        dir.join("updater-prefs.json")
    } else {
        staging_root().join("updater-prefs.json")
    }
}

fn load_prefs() -> UpdaterPrefs {
    if let Ok(text) = fs::read_to_string(prefs_path()) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            return UpdaterPrefs {
                last_auto_check_unix: v.get("last_auto_check_unix").and_then(|x| x.as_u64()).unwrap_or(0),
                auto_check_enabled: v.get("auto_check_enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                auto_download_enabled: v.get("auto_download_enabled").and_then(|x| x.as_bool()).unwrap_or(true),
            };
        }
    }
    UpdaterPrefs::default()
}

fn save_prefs(p: &UpdaterPrefs) {
    let path = prefs_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let s = serde_json::json!({
        "last_auto_check_unix": p.last_auto_check_unix,
        "auto_check_enabled": p.auto_check_enabled,
        "auto_download_enabled": p.auto_download_enabled,
    })
    .to_string();
    if let Ok(mut f) = fs::File::create(path) {
        let _ = f.write_all(s.as_bytes());
    }
}

pub fn auto_download_updates_enabled() -> bool {
    load_prefs().auto_download_enabled
}

pub fn set_auto_download_updates_enabled(on: bool) {
    let mut p = load_prefs();
    p.auto_download_enabled = on;
    save_prefs(&p);
}

pub fn auto_check_updates_enabled() -> bool {
    load_prefs().auto_check_enabled
}

pub fn set_auto_check_updates_enabled(on: bool) {
    let mut p = load_prefs();
    p.auto_check_enabled = on;
    save_prefs(&p);
}

pub fn should_run_automatic_check(last_check_unix: u64, now_unix: u64, interval_secs: u64) -> bool {
    if last_check_unix == 0 {
        return true;
    }
    now_unix.saturating_sub(last_check_unix) >= interval_secs
}

// ---------------------------------------------------------------------------
// Process helpers (curl.exe, PowerShell Expand-Archive, certutil)
// ---------------------------------------------------------------------------

fn system_tool(rel_from_system32: &str, fallback: &str) -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let p = PathBuf::from(root).join("System32").join(rel_from_system32);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(fallback)
}

fn curl_path() -> PathBuf {
    system_tool("curl.exe", "curl.exe")
}

fn powershell_path() -> PathBuf {
    system_tool(r"WindowsPowerShell\v1.0\powershell.exe", "powershell.exe")
}

#[cfg(target_os = "windows")]
fn apply_no_window(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn apply_no_window(_cmd: &mut std::process::Command) {}

fn curl_fetch_text(url: &str, max_time_secs: u64) -> Result<String, String> {
    let mut cmd = std::process::Command::new(curl_path());
    cmd.args([
        "-sL",
        "--fail",
        "--max-time",
        &max_time_secs.to_string(),
        "-H",
        "User-Agent: prime-agent-desktop-updater",
        "-H",
        "Accept: application/json",
        "--",
        url,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("Could not run curl.exe: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP request failed (curl exit {})", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("Response was not valid UTF-8: {e}"))
}

fn curl_download_to(url: &str, dest: &Path, max_time_secs: u64) -> Result<(), String> {
    validate_https_url(url)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create download folder: {e}"))?;
    }
    let part = dest.with_extension("zip.downloading");
    let _ = fs::remove_file(&part);
    let mut cmd = std::process::Command::new(curl_path());
    cmd.args([
        "-L",
        "--fail",
        "--retry",
        "2",
        "--connect-timeout",
        "20",
        "--max-time",
        &max_time_secs.to_string(),
        "-H",
        "User-Agent: prime-agent-desktop-updater",
        "-o",
    ])
    .arg(&part)
    .arg("--")
    .arg(url)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped());
    apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("Could not launch curl.exe download: {e}")
    })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let _ = fs::remove_file(&part);
        return Err(format!(
            "Download failed (curl exit {}): {}",
            out.status.code().unwrap_or(-1),
            err.trim().chars().take(240).collect::<String>()
        ));
    }
    // Windows fs::rename fails if destination already exists from a prior failed run.
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("Could not save downloaded zip: {e}")
    })
}

fn compute_sha256(file: &Path) -> Result<String, String> {
    let certutil = system_tool("certutil.exe", "certutil.exe");
    let mut c1 = std::process::Command::new(&certutil);
    c1.arg("-hashfile").arg(file).arg("SHA256")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    apply_no_window(&mut c1);
    if let Ok(out) = c1.output() {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let hex: String = line.chars().filter(|c| c.is_ascii_hexdigit()).collect();
                if hex.len() == 64 {
                    return Ok(hex.to_ascii_lowercase());
                }
            }
        }
    }

    let script = format!(
        "(Get-FileHash -Algorithm SHA256 -LiteralPath '{}').Hash.ToLowerInvariant()",
        ps_quote(&file.to_string_lossy())
    );
    let mut c2 = std::process::Command::new(powershell_path());
    c2.args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    apply_no_window(&mut c2);
    let out = c2.output().map_err(|e| format!("Could not run SHA-256 check: {e}"))?;
    let digest = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
    if digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(digest)
    } else {
        Err("Could not compute SHA-256 hash of the downloaded file".to_string())
    }
}

fn verify_sha256(file: &Path, expected: Option<&str>) -> Result<(), String> {
    let Some(exp) = expected.map(normalize_sha256).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if !is_valid_sha256_hex(&exp) {
        let _ = fs::remove_file(file);
        return Err(format!("Invalid expected SHA-256 digest `{exp}`"));
    }
    let actual = match compute_sha256(file) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(file);
            return Err(e);
        }
    };
    if actual != exp {
        let _ = fs::remove_file(file);
        return Err(format!(
            "SHA-256 mismatch: expected {exp}, got {actual}. Discarded the corrupted download."
        ));
    }
    Ok(())
}

fn ps_quote(s: &str) -> String {
    s.replace('\'', "''")
}

/// Extract the downloaded zip into `dest` without showing any console window.
/// Primary: Windows built-in `C:\\Windows\\System32\\tar.exe` (bsdtar; reliable,
/// supports long paths). Fallback: PowerShell `Expand-Archive`.
/// Reject archive entry paths that could escape the extraction root (Zip-Slip).
fn validate_zip_entry_path(entry: &str) -> Result<(), String> {
    if entry.is_empty() {
        return Err("Archive contains an empty entry path".to_string());
    }
    if entry.contains('\0') || entry.contains('\r') || entry.contains('\n') {
        return Err("Archive contains an entry path with control characters".to_string());
    }
    if entry.starts_with('/') || entry.starts_with('\\') {
        return Err(format!("Refusing absolute archive entry `{entry}`"));
    }
    let bytes = entry.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("Refusing drive-qualified archive entry `{entry}`"));
    }
    for part in entry.split(['/', '\\']) {
        if part == ".." {
            return Err(format!("Refusing path-traversal archive entry `{entry}`"));
        }
        if part.contains(':') {
            return Err(format!("Refusing archive entry with invalid colon `{entry}`"));
        }
    }
    Ok(())
}

/// Inspect the ZIP Central Directory before extraction to reject Zip-Slip paths
/// and Unix symbolic links without loading the archive payload into memory.
fn validate_zip_archive_entries(zip: &Path) -> Result<usize, String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = fs::File::open(zip).map_err(|e| format!("Could not open downloaded zip: {e}"))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("Could not stat downloaded zip: {e}"))?
        .len();
    if file_len < 22 {
        return Err("Downloaded file is too small to be a valid ZIP archive".to_string());
    }
    let tail_len = file_len.min(65_535 + 22) as usize;
    f.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|e| format!("Could not read ZIP directory: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail)
        .map_err(|e| format!("Could not read ZIP footer: {e}"))?;

    let mut eocd_pos = None;
    for pos in (0..=tail_len - 22).rev() {
        if &tail[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]) as usize;
            if pos + 22 + comment_len == tail_len {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let pos = eocd_pos.ok_or_else(|| "Downloaded file is not a valid ZIP archive (missing EOCD)".to_string())?;
    let total_entries = u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]) as usize;
    let cd_size = u32::from_le_bytes([tail[pos + 12], tail[pos + 13], tail[pos + 14], tail[pos + 15]]) as u64;
    let cd_offset = u32::from_le_bytes([tail[pos + 16], tail[pos + 17], tail[pos + 18], tail[pos + 19]]) as u64;

    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err("Refusing unsupported ZIP64 archive".to_string());
    }
    const MAX_CD_BYTES: u64 = 32 * 1024 * 1024;
    if cd_size > MAX_CD_BYTES || cd_offset.saturating_add(cd_size) > file_len {
        return Err("Invalid ZIP central directory bounds".to_string());
    }

    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("Could not seek to ZIP central directory: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd)
        .map_err(|e| format!("Could not read ZIP central directory: {e}"))?;

    let mut cursor = 0usize;
    let mut count = 0usize;
    while cursor + 46 <= cd.len() {
        if &cd[cursor..cursor + 4] != b"PK\x01\x02" {
            return Err("Corrupt ZIP central directory header".to_string());
        }
        let version_made_by = u16::from_le_bytes([cd[cursor + 4], cd[cursor + 5]]);
        let fname_len = u16::from_le_bytes([cd[cursor + 28], cd[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[cursor + 30], cd[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[cursor + 32], cd[cursor + 33]]) as usize;
        let ext_attrs = u32::from_le_bytes([
            cd[cursor + 38],
            cd[cursor + 39],
            cd[cursor + 40],
            cd[cursor + 41],
        ]);
        let name_start = cursor + 46;
        let next_cursor = name_start
            .saturating_add(fname_len)
            .saturating_add(extra_len)
            .saturating_add(comment_len);
        if next_cursor > cd.len() {
            return Err("Truncated ZIP central directory entry".to_string());
        }
        let name = String::from_utf8_lossy(&cd[name_start..name_start + fname_len]);
        validate_zip_entry_path(&name)?;
        // Reject Unix symbolic link entries (mode S_IFLNK = 0o120000).
        if (version_made_by >> 8) == 3 && ((ext_attrs >> 16) & 0o170000) == 0o120000 {
            return Err(format!("Refusing symbolic link archive entry `{name}`"));
        }
        cursor = next_cursor;
        count += 1;
    }
    if count == 0 {
        return Err("Downloaded ZIP archive is empty".to_string());
    }
    Ok(count)
}

fn expand_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    validate_zip_archive_entries(zip)?;
    if dest.exists() {
        let _ = fs::remove_dir_all(dest);
    }
    fs::create_dir_all(dest).map_err(|e| format!("Could not create extraction folder: {e}"))?;

    let tar = system_tool("tar.exe", "tar.exe");
    let mut tcmd = std::process::Command::new(&tar);
    tcmd.arg("-xf").arg(zip).arg("-C").arg(dest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    apply_no_window(&mut tcmd);
    if let Ok(out) = tcmd.output() {
        if out.status.success() {
            return Ok(());
        }
    }

    // Fallback to PowerShell Expand-Archive if tar.exe failed or is absent.
    let script = format!(
        "$ErrorActionPreference='Stop'; Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
        ps_quote(&zip.to_string_lossy()),
        ps_quote(&dest.to_string_lossy())
    );
    let mut cmd = std::process::Command::new(powershell_path());
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_dir_all(dest);
        format!("Could not run Expand-Archive: {e}")
    })?;
    if !out.status.success() {
        let _ = fs::remove_dir_all(dest);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Could not unpack zip: {}", err.trim().chars().take(300).collect::<String>()));
    }
    Ok(())
}

/// Locate `prime-agent-desktop.exe` inside an extracted archive. Handles both
/// root-level zip contents (`Compress-Archive OutputDir\*`) and a single top-level
/// folder (`prime-agent-desktop-<version>-win-x64/...`).
pub fn locate_extracted_bundle_root(extract_dir: &Path) -> Result<PathBuf, String> {
    if extract_dir.join("prime-agent-desktop.exe").is_file() {
        return Ok(extract_dir.to_path_buf());
    }
    if let Ok(rd) = fs::read_dir(extract_dir) {
        let mut subdirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.join("prime-agent-desktop.exe").is_file())
            .collect();
        subdirs.sort();
        if let Some(first) = subdirs.into_iter().next() {
            return Ok(first);
        }
    }
    Err("The downloaded archive does not contain prime-agent-desktop.exe".to_string())
}

fn staging_root() -> PathBuf {
    std::env::temp_dir().join("pa-desktop-update")
}

fn sanitize_version_for_path(v: &str) -> String {
    v.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------------
// Apply-update batch script generation (pure, unit-testable)
// ---------------------------------------------------------------------------

fn normalize_cmd_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    // Remove embedded double quotes and newlines so paths cannot break out of quoted commands.
    s.replace(['"', '\r', '\n'], "").trim_end_matches('\\').to_string()
}

/// Generate the external batch script that performs the swap after GUI exit.
///
/// Uses `tasklist /FI "PID eq ..."` + `find " <pid> "` to detect process exit
/// (works with localized Windows `INFO:` messages too), `robocopy /E` (exit 0..=7
/// success) and `(goto) 2>nul & del /f /q "%~f0"` self-deletion (avoids cmd.exe
/// "The batch file cannot be found" exit-code-1 quirk).
pub fn build_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    let src = normalize_cmd_path(staged_dir);
    let dst = normalize_cmd_path(install_dir);
    let vbs = format!(r"{dst}\Prime Agent Desktop.vbs");
    let exe = format!(r"{dst}\prime-agent-desktop.exe");

    let tmpl = r#"@echo off
setlocal
title Prime Agent Desktop Update
set "GUI_PID=__PID__"
set "SRC=__SRC__"
set "DST=__DST__"
set "MAX_TRIES=30"
set "TRIES=0"

:wait_loop
tasklist /FI "PID eq %GUI_PID%" /FO TABLE /NH 2>nul | find " %GUI_PID% " >nul
if errorlevel 1 goto do_copy
set /a TRIES=%TRIES%+1
if %TRIES% GEQ %MAX_TRIES% goto do_copy
ping 127.0.0.1 -n 2 >nul
goto wait_loop

:do_copy
robocopy "%SRC%" "%DST%" /E /R:10 /W:1 /NFL /NDL /NJH /NJS
if %errorlevel% LSS 8 goto restart_app
ping 127.0.0.1 -n 3 >nul
robocopy "%SRC%" "%DST%" /E /R:20 /W:1 /NFL /NDL /NJH /NJS
if %errorlevel% GEQ 8 goto failed

:restart_app
cd /d "__DST__"
if exist "__VBS__" (
  start "" wscript.exe "__VBS__"
) else (
  start "" "__EXE__"
)
if exist "%SRC%" rmdir /s /q "%SRC%"
(goto) 2>nul & del /f /q "%~f0"
exit /b 0

:failed
cd /d "__DST__"
if exist "__VBS__" (
  start "" wscript.exe "__VBS__"
) else (
  start "" "__EXE__"
)
(goto) 2>nul & del /f /q "%~f0"
exit /b 1
"#;
    let script_lf = tmpl
        .replace("__PID__", &gui_pid.to_string())
        .replace("__SRC__", &src)
        .replace("__DST__", &dst)
        .replace("__VBS__", &vbs)
        .replace("__EXE__", &exe);
    script_lf.replace('\n', "\r\n")
}

/// Spawn the batch script detached with no console window using a tiny temporary
/// WScript helper (`Run("cmd /d /c ""...cmd""", 0, False)`).
fn launch_script_detached_hidden(script_path: &Path) -> Result<(), String> {
    let vbs_launcher = script_path.with_extension("launch.vbs");
    let script_str = normalize_cmd_path(script_path);
    let vbs_body = format!(
        "CreateObject(\"WScript.Shell\").Run \"cmd.exe /d /c \"\"\" & \"{}\" & \"\"\"\", 0, False\r\n",
        script_str
    );
    fs::write(&vbs_launcher, vbs_body.as_bytes())
        .map_err(|e| format!("Could not write launcher helper: {e}"))?;
    let mut cmd = std::process::Command::new("wscript.exe");
    cmd.arg(&vbs_launcher);
    apply_no_window(&mut cmd);
    cmd.spawn()
        .map_err(|e| format!("Could not launch detached updater helper: {e}"))?;
    // The batch script also cleans its launcher .vbs on next staging runs.
    Ok(())
}

/// Launch the staged update and exit the GUI so files are replaced cleanly.
/// Only called from the explicit `Restart & Update` button.
pub fn apply_prepared_update_and_restart(cx: &mut App) {
    let (prepared, version) = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        (g.prepared_dir.clone(), g.status_version_for_install())
    };

    let Some(staged_dir) = prepared.filter(|d| d.join("prime-agent-desktop.exe").is_file()) else {
        set_status(UpdateStatus::Error("The staged update is no longer available on disk. Please download it again.".to_string()));
        return;
    };

    let install_dir = match install_dir_for_update() {
        Ok(d) => d,
        Err(e) => {
            set_status(UpdateStatus::Error(e));
            return;
        }
    };

    let script = build_apply_update_script(std::process::id(), &staged_dir, &install_dir);
    let script_path = staging_root().join(format!(
        "apply-update-{}.cmd",
        sanitize_version_for_path(&version)
    ));
    if let Err(e) = fs::write(&script_path, script.as_bytes()).map_err(|e| format!("Could not write update script: {e}")) {
        set_status(UpdateStatus::Error(e));
        return;
    }

    set_status(UpdateStatus::Installing { version: version.clone() });

    // Stop and kill the gui-host node child spawned by this GUI instance first
    // (learnharness kills child processes before quitAndInstall so files in the
    // install bundle are never locked by an old node process during robocopy).
    let main_weak = crate::MAIN_APP.with(|m| m.borrow().clone());
    if let Some(weak) = main_weak {
        let _ = weak.update(cx, |app, _| {
            if let Some(b) = app.bridge.as_ref() {
                b.kill_spawned_children_now();
            }
        });
    }

    if let Err(e) = launch_script_detached_hidden(&script_path) {
        let _ = fs::remove_file(&script_path);
        set_status(UpdateStatus::Error(e));
        return;
    }

    // Ask GPUI to close its windows gracefully, with a hard exit watchdog so the
    // GUI PID releases prime-agent-desktop.exe within ~1.2s.
    cx.quit();
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(1200));
        std::process::exit(0);
    });
}

impl UpdaterShared {
    fn status_version_for_install(&self) -> String {
        if let Some(r) = self.current_release.as_ref() {
            return r.version.clone();
        }
        match &self.status {
            UpdateStatus::DownloadedReady { version } | UpdateStatus::Installing { version } => version.clone(),
            _ => "latest".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Background check and download (non-blocking, curl + PowerShell)
// ---------------------------------------------------------------------------

fn fetch_release_metadata() -> Result<LatestReleaseInfo, String> {
    // Channel 1: fixed-name latest.json attached to the GitHub release.
    if let Ok(body) = curl_fetch_text(LATEST_MANIFEST_URL, 20) {
        if !body.trim().is_empty() {
            if let Ok(info) = parse_latest_json(&body) {
                return Ok(info);
            }
        }
    }
    // Channel 2: GitHub Releases API fallback (works when latest.json is absent).
    if let Ok(body) = curl_fetch_text(GITHUB_LATEST_API_URL, 20) {
        if let Ok(info) = parse_github_release_latest(&body) {
            return Ok(info);
        }
    }

    // Channel 3: rate-limit-free redirect resolution of /releases/latest.
    // Unauthenticated api.github.com allows only 60 req/hr per public IP (observed
    // returning HTTP 403 on shared networks). The HTML release redirect never
    // consumes REST API quota, and github.com asset URLs are also exempt.
    let effective = curl_effective_url("https://github.com/nkanf-dev/prime-agent-desktop/releases/latest", 20)?;
    let tag = tag_from_release_redirect_url(&effective)
        .ok_or_else(|| "Could not determine the latest release tag".to_string())?;
    release_info_for_tag(&tag)
}

fn curl_effective_url(url: &str, max_time_secs: u64) -> Result<String, String> {
    let mut cmd = std::process::Command::new(curl_path());
    cmd.args([
        "-sL",
        "-o",
        "NUL",
        "-w",
        "%{url_effective}",
        "--max-time",
        &max_time_secs.to_string(),
        "-H",
        "User-Agent: prime-agent-desktop-updater",
        "--",
        url,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("Could not run curl.exe: {e}"))?;
    if !out.status.success() {
        return Err(format!("Redirect lookup failed (curl exit {})", out.status.code().unwrap_or(-1)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn apply_check_result(info: LatestReleaseInfo, auto_download: bool) -> Option<LatestReleaseInfo> {
    let cur = current_version_string().to_string();
    if is_newer_version(&cur, &info.version) {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        g.current_release = Some(info.clone());
        // Keep already-downloaded staged build only if it is already >= the new candidate.
        let keep_existing_staged = match &g.status {
            UpdateStatus::Downloading { .. } => true,
            UpdateStatus::DownloadedReady { version: ready_ver } => !is_newer_version(ready_ver, &info.version),
            _ => false,
        };
        if !keep_existing_staged {
            g.status = UpdateStatus::Available {
                version: info.version.clone(),
                notes: info.notes.clone(),
            };
        }
        let start_dl = auto_download
            && !keep_existing_staged
            && !DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst);
        if start_dl {
            return Some(info);
        }
    } else {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        // Only mark UpToDate if there is no staged update still pending.
        if !matches!(g.status, UpdateStatus::DownloadedReady { .. }) {
            g.status = UpdateStatus::UpToDate;
            g.current_release = None;
            g.prepared_dir = None;
        }
    }
    None
}

/// Start a non-blocking update check. Pass `manual = true` from the button (bypasses
/// daily throttle). Background checks run once per 24h (persisted in prefs).
pub fn check_for_updates_now(manual: bool, _cx: &mut App) {
    if CHECK_IN_FLIGHT.load(Ordering::SeqCst) {
        return;
    }
    let prefs = load_prefs();
    if !manual {
        if !prefs.auto_check_enabled {
            return;
        }
        if !should_run_automatic_check(prefs.last_auto_check_unix, now_unix(), AUTO_CHECK_INTERVAL_SECS) {
            return;
        }
    }
    if CHECK_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }

    if !manual {
        let mut p = prefs;
        p.last_auto_check_unix = now_unix();
        save_prefs(&p);
    }

    set_status(UpdateStatus::Checking);

    if let Err(e) = std::thread::Builder::new()
        .name("pa-updater-check".into())
        .spawn(move || {
            let res = fetch_release_metadata();
            CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
            match res {
                Ok(info) => {
                    let auto_dl = auto_download_updates_enabled();
                    if let Some(to_download) = apply_check_result(info, auto_dl) {
                        // Automatically start background download to stage the update.
                        run_download_worker(to_download);
                    }
                }
                Err(e) => {
                    set_status(UpdateStatus::Error(e));
                }
            }
        })
    {
        CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
        set_status(UpdateStatus::Error(format!("Could not start update check thread: {e}")));
    }
}

fn run_download_worker(release: LatestReleaseInfo) {
    if DOWNLOAD_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    set_status(UpdateStatus::Downloading {
        version: release.version.clone(),
    });

    let ver = release.version.clone();
    let res = (|| -> Result<PathBuf, String> {
        let root = staging_root();
        fs::create_dir_all(&root).map_err(|e| format!("Cannot create update cache directory: {e}"))?;
        let safe_ver = sanitize_version_for_path(&ver);
        let zip_path = root.join(format!("{safe_ver}.zip"));
        let extract_dir = root.join(format!("extracted-{safe_ver}"));
        curl_download_to(&release.url, &zip_path, 600)?;
        if let Err(e) = verify_sha256(&zip_path, release.sha256.as_deref()) {
            let _ = fs::remove_file(&zip_path);
            return Err(e);
        }
        if let Err(e) = expand_zip(&zip_path, &extract_dir) {
            let _ = fs::remove_file(&zip_path);
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(e);
        }
        let bundle_root = match locate_extracted_bundle_root(&extract_dir) {
            Ok(root_dir) => root_dir,
            Err(e) => {
                let _ = fs::remove_file(&zip_path);
                let _ = fs::remove_dir_all(&extract_dir);
                return Err(e);
            }
        };
        // Keep the zip removed after successful extraction to conserve disk space.
        let _ = fs::remove_file(&zip_path);
        Ok(bundle_root)
    })();

    DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
    match res {
        Ok(bundle_root) => {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.prepared_dir = Some(bundle_root);
            g.status = UpdateStatus::DownloadedReady { version: ver };
        }
        Err(e) => {
            set_status(UpdateStatus::Error(e));
        }
    }
}

fn start_download_for_release(release: LatestReleaseInfo) {
    if DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("pa-updater-download".into())
        .spawn(move || run_download_worker(release));
}

/// Download and prepare an update for `version` in the background (non-blocking).
/// It transitions to `DownloadedReady` and waits for the user's `Restart & Update`
/// click so the GUI is never killed while the user is working.
pub fn download_and_install_update(version: String, _cx: &mut gpui_kit::App) {
    if DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst) {
        return;
    }
    let cached = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        g.current_release.clone().filter(|r| r.version == version || version.is_empty())
    };
    if let Some(release) = cached {
        start_download_for_release(release);
        return;
    }

    // Metadata not cached yet (e.g. direct call); fetch in background first.
    set_status(UpdateStatus::Checking);
    let _ = std::thread::Builder::new()
        .name("pa-updater-fetch-then-dl".into())
        .spawn(move || {
            match fetch_release_metadata() {
                Ok(info) => {
                    {
                        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                        g.current_release = Some(info.clone());
                    }
                    run_download_worker(info);
                }
                Err(e) => set_status(UpdateStatus::Error(e)),
            }
        });
}

/// Trigger the restart and external replacement of a `DownloadedReady` update.
pub fn restart_and_update_now(cx: &mut App) {
    apply_prepared_update_and_restart(cx);
}

/// Install the channel pump and start the delayed 8-second first automatic check.
/// Call from `PrimeAgentApp::render` or the app tick (`ui_orchestrator` / `app.rs`).
pub fn pump_app_updater(_app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if PUMP_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }

    // Channel drain task: wakes GPUI whenever background status changes and checks
    // deferred auto-downloads requested on background threads.
    let weak = cx.entity().downgrade();
    cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
        loop {
            async_cx
                .background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let alive = weak.update(async_cx, |_app, cx| {
                drain_pump_events(cx);
            });
            if alive.is_err() {
                break;
            }
        }
    })
    .detach();

    // 8-second delayed automatic check (once per process, throttled to once per day).
    {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        if g.auto_timer_started {
            return;
        }
        g.auto_timer_started = true;
    }
    let weak_timer = cx.entity().downgrade();
    cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
        async_cx
            .background_executor()
            .timer(Duration::from_secs(AUTO_CHECK_DELAY_SECS))
            .await;
        let _ = weak_timer.update(async_cx, |_app, cx| {
            check_for_updates_now(false, cx);
        });
    })
    .detach();
}


fn drain_pump_events(cx: &mut Context<PrimeAgentApp>) {
    // Background worker threads write status directly into SHARED. Compare against
    // the last snapshot so live status changes repaint Settings immediately.
    static LAST_SNAPSHOT: OnceLock<Mutex<UpdateStatus>> = OnceLock::new();
    let snap_mutex = LAST_SNAPSHOT.get_or_init(|| Mutex::new(UpdateStatus::Idle));
    let cur = current_update_status();
    let mut snap = snap_mutex.lock().unwrap_or_else(|e| e.into_inner());
    if *snap != cur {
        *snap = cur;
        cx.notify();
    }
    static LAST_DIAG_MSG: std::sync::OnceLock<std::sync::Mutex<String>> = std::sync::OnceLock::new();
    let dmutex = LAST_DIAG_MSG.get_or_init(|| std::sync::Mutex::new(String::new()));
    let dmsg = crate::diagnostics::diagnostics_ui_snapshot().last_status_message;
    if let Ok(mut ds) = dmutex.lock() {
        if *ds != dmsg {
            *ds = dmsg;
            cx.notify();
        }
    }
}


// ---------------------------------------------------------------------------
// Seamless in-app update banner (learnharness-style, non-modal)
// ---------------------------------------------------------------------------

thread_local! {
    static DISMISSED_BANNER_VERSION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Snapshot for the top-of-window banner. Returns Some only when there is an
/// actionable or in-progress update state that has not been dismissed by the user.
pub fn banner_snapshot() -> Option<(UpdateStatus, Option<LatestReleaseInfo>)> {
    let (status, release) = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        (g.status.clone(), g.current_release.clone())
    };
    let ver_opt = match &status {
        UpdateStatus::Available { version, .. }
        | UpdateStatus::Downloading { version }
        | UpdateStatus::DownloadedReady { version }
        | UpdateStatus::Installing { version } => Some(version.as_str()),
        _ => None,
    };
    let Some(ver) = ver_opt else { return None };
    let dismissed = DISMISSED_BANNER_VERSION.with(|d| d.borrow().as_deref() == Some(ver));
    if dismissed && !matches!(status, UpdateStatus::Installing { .. }) {
        return None;
    }
    Some((status, release))
}

pub fn dismiss_banner_for_version(version: &str) {
    DISMISSED_BANNER_VERSION.with(|d| {
        *d.borrow_mut() = Some(version.to_string());
    });
}

/// Start or re-trigger background download of an available release (non-blocking).
pub fn download_available_update_now(cx: &mut App) {
    let release = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        g.current_release.clone()
    };
    if let Some(rel) = release {
        let already_ready = matches!(current_update_status(), UpdateStatus::DownloadedReady { .. });
        if !already_ready {
            start_download_for_release(rel);
        }
    }
    cx.refresh_windows();
}

/// Render a slim, non-modal banner below the title bar (learnharness style).
pub fn render_update_banner(p: &ThemePalette, _cx: &mut Context<PrimeAgentApp>) -> Option<AnyElement> {
    let (status, _rel) = banner_snapshot()?;
    let (msg, btn_label, btn_kind): (String, Option<String>, u8) = match &status {
        UpdateStatus::Available { version, .. } => (
            format!("Version {version} is available. It downloads in the background, or update now."),
            Some("Download Now".to_string()),
            1,
        ),
        UpdateStatus::Downloading { version } => (
            format!("Downloading update {version} in the background. You can keep working..."),
            None,
            2,
        ),
        UpdateStatus::DownloadedReady { version } => (
            format!("Version {version} is ready. Restart to update now, or it will apply the next time you quit."),
            Some("Restart & Update".to_string()),
            3,
        ),
        UpdateStatus::Installing { version } => (
            format!("Installing update {version}. Prime Agent Desktop will restart automatically..."),
            None,
            4,
        ),
        _ => return None,
    };

    let mut row = div()
        .w_full()
        .min_w_0()
        .px_4()
        .py_1p5()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .bg(p.c(&p.bg_elevated))
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(icon("refresh", 14., p.c(&p.accent)))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.c(&p.text_primary))
                        .child(msg),
                ),
        );

    let mut actions = div().flex().flex_row().items_center().gap_2().flex_shrink_0();
    if let Some(lbl) = btn_label {
        let is_ready = btn_kind == 3;
        let btn = action_button(
            if is_ready { "update-banner-restart" } else { "update-banner-download" },
            &lbl,
            if is_ready { "refresh" } else { "download" },
            true,
            true,
            &p,
        );
        let btn = if is_ready {
            btn.on_click(|_, _, cx| {
                cx.defer(|app_cx| {
                    restart_and_update_now(app_cx);
                });
            })
        } else {
            btn.on_click(|_, _, cx| {
                cx.defer(|app_cx| {
                    download_available_update_now(app_cx);
                });
            })
        };
        actions = actions.child(btn);
    }

    let close_btn = div()
        .id("update-banner-dismiss")
        .px_2()
        .py_1()
        .rounded(px(4.))
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(p.c(&p.text_muted))
        .hover(move |s| s.bg(p.c(&p.bg_hover)).text_color(p.c(&p.text_primary)))
        .child("Later")
        .on_click(move |_, _, cx| {
            if let Some((st, _)) = banner_snapshot() {
                let v = match st {
                    UpdateStatus::Available { version, .. }
                    | UpdateStatus::Downloading { version }
                    | UpdateStatus::DownloadedReady { version } => Some(version),
                    _ => None,
                };
                if let Some(v) = v {
                    dismiss_banner_for_version(&v);
                }
            }
            cx.defer(|app_cx| {
                app_cx.refresh_windows();
            });
        });

    row = row.child(actions.child(close_btn));
    Some(row.into_any_element())
}

// ---------------------------------------------------------------------------
// Settings "About" section UI
// ---------------------------------------------------------------------------

fn open_external_url(url: &str) {
    let mut cmd = std::process::Command::new("cmd");
    cmd.args(["/c", "start", "", url]);
    apply_no_window(&mut cmd);
    let _ = cmd.spawn();
}

fn alpha_color(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

fn about_card(p: &ThemePalette) -> gpui_kit::Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .mt_4()
        .rounded(px(8.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
}

fn action_button(
    id: &str,
    label: &str,
    icon_name: &str,
    primary: bool,
    enabled: bool,
    p: &ThemePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let bg = if primary && enabled { p.c(&p.accent) } else { p.c(&p.bg_elevated) };
    let hover_bg = if primary { p.c(&p.accent) } else { p.c(&p.bg_hover) };
    let border = if primary && enabled { p.c(&p.accent) } else { p.c(&p.border_strong) };
    let fg = if !enabled {
        p.c(&p.text_muted)
    } else if primary {
        p.c(&p.bg_base)
    } else {
        p.c(&p.text_primary)
    };

    let mut d = div()
        .id(SharedString::from(id.to_string()))
        .flex_shrink_0()
        .px_3()
        .py_1p5()
        .rounded(px(6.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(icon(icon_name, 13., fg))
        .child(div().text_size(px(12.)).text_color(fg).child(label.to_string()));
    if enabled {
        d = d.cursor_pointer().hover(move |s| s.bg(hover_bg));
    }
    d
}

fn status_line(p: &ThemePalette, status: &UpdateStatus) -> (String, Hsla, &'static str) {
    match status {
        UpdateStatus::Idle => ("Ready to check for updates".to_string(), p.c(&p.text_secondary), "activity"),
        UpdateStatus::Checking => ("Checking for updates...".to_string(), p.c(&p.running), "refresh"),
        UpdateStatus::UpToDate => (
            format!("You are up to date (Version {}).", current_version_string()),
            p.c(&p.success),
            "check",
        ),
        UpdateStatus::Available { version, .. } => (
            format!("Version {version} is available to download."),
            p.c(&p.accent),
            "download",
        ),
        UpdateStatus::Downloading { version } => (
            format!("Downloading version {version} in the background..."),
            p.c(&p.running),
            "download",
        ),
        UpdateStatus::DownloadedReady { version } => (
            format!("Version {version} is ready. Restart to finish updating."),
            p.c(&p.success),
            "check",
        ),
        UpdateStatus::Installing { version } => (
            format!("Installing version {version} and restarting..."),
            p.c(&p.running),
            "refresh",
        ),
        UpdateStatus::Error(msg) => (msg.clone(), p.c(&p.error), "x"),
    }
}

/// Render the About section (identity card, update controls, links) for Settings.
/// Intended to be appended at the bottom of the General settings tab or inside a
/// dedicated About tab via `.child(render_about_section(p, cx))`.
pub fn render_about_section(p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let status = current_update_status();
    let cur_ver = current_version_string().to_string();
    let exe_dir = current_exe_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "Unknown".to_string());

    // Card 1: App identity and version badge.
    let identity_card = about_card(p)
        .mt_3()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w(px(44.))
                        .h(px(44.))
                        .flex_shrink_0()
                        .rounded(px(10.))
                        .bg(p.c(&p.accent_soft))
                        .border_1()
                        .border_color(p.c(&p.border_subtle))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("prime-butterfly", 26., p.c(&p.accent))),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(15.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.c(&p.text_primary))
                                        .child("Prime Agent Desktop"),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(p.c(&p.accent_soft))
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.c(&p.accent))
                                        .child(format!("Version {cur_ver}")),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.c(&p.text_muted))
                                .child("Rust + GPUI native rendering (no Electron)  |  Architecture: x86_64-pc-windows-msvc"),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_secondary))
                .child(format!("Install location: {exe_dir}"))
                .child("Daemon socket: \\\\.\\pipe\\prime-agent-desktop-daemon".to_string()),
        );

    // Card 2: Software Update.
    let (st_text, st_color, st_icon) = status_line(p, &status);
    let busy = matches!(
        status,
        UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
    );

    let check_btn = action_button(
        "pa-about-check-updates",
        if matches!(status, UpdateStatus::Checking) { "Checking..." } else { "Check for updates" },
        "refresh",
        false,
        !busy,
        p,
    )
    .on_click(cx.listener(move |_this, _, _, cx| {
        if !busy {
            check_for_updates_now(true, cx);
        }
    }));

    let mut buttons_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(check_btn);

    match &status {
        UpdateStatus::Available { version, .. } => {
            let v = version.clone();
            buttons_row = buttons_row.child(
                action_button("pa-about-download-update", &format!("Download update {v}"), "download", true, true, p)
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        download_and_install_update(v.clone(), cx);
                    })),
            );
        }
        UpdateStatus::DownloadedReady { version } => {
            let v = version.clone();
            buttons_row = buttons_row.child(
                action_button(
                    "pa-about-restart-update",
                    &format!("Restart & Update to {v}"),
                    "arrow-up-right",
                    true,
                    true,
                    p,
                )
                .on_click(cx.listener(move |_this, _, _, cx| {
                    restart_and_update_now(cx);
                })),
            );
        }
        _ => {}
    }

    // Auto-download preference toggle.
    let auto_dl = auto_download_updates_enabled();
    let auto_dl_toggle = div()
        .id("pa-about-auto-download-toggle")
        .cursor_pointer()
        .px_2p5()
        .py_1()
        .rounded(px(6.))
        .bg(if auto_dl { p.c(&p.accent_soft) } else { p.c(&p.bg_elevated) })
        .border_1()
        .border_color(if auto_dl { p.c(&p.accent) } else { p.c(&p.border_strong) })
        .text_size(px(11.))
        .text_color(if auto_dl { p.c(&p.accent) } else { p.c(&p.text_secondary) })
        .child(if auto_dl { "Auto-download: On" } else { "Auto-download: Off" })
        .on_click(cx.listener(move |_this, _, _, cx| {
            let next = !auto_download_updates_enabled();
            set_auto_download_updates_enabled(next);
            cx.notify();
        }));

    let mut update_card = about_card(p)
        .mt_0()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon("download", 15., p.c(&p.text_primary)))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.c(&p.text_primary))
                                .child("Software Update"),
                        ),
                )
                .child(auto_dl_toggle),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap_2()
                .child(icon(st_icon, 14., st_color))
                .child(div().text_size(px(12.)).text_color(st_color).child(st_text)),
        )
        .child(buttons_row);

    if let UpdateStatus::Available { notes, .. } = &status {
        let preview: String = notes
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        if !preview.is_empty() {
            update_card = update_card.child(
                div()
                    .w_full()
                    .p_2p5()
                    .rounded(px(6.))
                    .bg(p.c(&p.bg_base))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .text_size(px(11.5))
                    .text_color(p.c(&p.text_secondary))
                    .child(preview),
            );
        }
    }

    update_card = update_card.child(
        div()
            .text_size(px(11.))
            .text_color(p.c(&p.text_muted))
            .child("Updates install per user without admin rights. Your sessions, history, and settings are kept across updates."),
    );

    // Card 3: Links.
    let repo_link = div()
        .id("pa-about-repo-link")
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_1()
        .rounded(px(4.))
        .text_size(px(11.5))
        .text_color(p.c(&p.accent))
        .hover(move |s| s.bg(p.c(&p.bg_hover)))
        .child(icon("link", 12., p.c(&p.accent)))
        .child("GitHub repository")
        .on_click(|_, _, _| {
            open_external_url(REPO_URL);
        });

    let changelog_link = div()
        .id("pa-about-changelog-link")
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_1()
        .rounded(px(4.))
        .text_size(px(11.5))
        .text_color(p.c(&p.accent))
        .hover(move |s| s.bg(p.c(&p.bg_hover)))
        .child(icon("arrow-up-right", 12., p.c(&p.accent)))
        .child("Release notes")
        .on_click(|_, _, _| {
            open_external_url(RELEASES_URL);
        });

    let links_card = about_card(p)
        .mt_0()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(repo_link)
                .child(changelog_link),
        );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(identity_card)
        .child(update_card)
        .child(render_diagnostics_card(p, &cur_ver, cx))
        .child(links_card)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Diagnostics / Error Log Export & Self-healing Status card (Settings > About)
// ---------------------------------------------------------------------------

thread_local! {
    static DIAG_NOTE_BUF: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

pub fn set_diagnostics_note(note: &str) {
    DIAG_NOTE_BUF.with(|b| *b.borrow_mut() = note.to_string());
}

pub fn diagnostics_note() -> String {
    DIAG_NOTE_BUF.with(|b| b.borrow().clone())
}

fn render_diagnostics_card(p: &ThemePalette, cur_ver: &str, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    let ui_state = crate::diagnostics::diagnostics_ui_snapshot();
    let has_crash = crate::diagnostics::has_crash_history();

    let export_btn = action_button(
        "pa-about-export-logs",
        if ui_state.busy_exporting { "Exporting..." } else { "Export Error Logs (.zip)" },
        "download",
        true,
        !ui_state.busy_exporting,
        p,
    );
    let export_btn = if ui_state.busy_exporting {
        export_btn
    } else {
        let ver = cur_ver.to_string();
        export_btn.on_click(cx.listener(move |_this, _, _, cx| {
            let note = diagnostics_note();
            let ctx = serde_json::json!({
                "preset_idx": _this.preset_idx,
                "focus_agent_idx": _this.focus_agent_idx,
                "bridge_connected": _this.is_bridge_connected(),
                "session_count": _this.sessions.len(),
            });
            crate::diagnostics::record_breadcrumb("ui-action", "Click Export Error Logs");
            crate::diagnostics::start_export_error_bundle(&ver, &note, ctx);
            cx.notify();
        }))
    };

    let issue_ver = cur_ver.to_string();
    let issue_btn = action_button("pa-about-report-issue", "Report Issue on GitHub", "activity", false, true, p)
        .on_click(cx.listener(move |_this, _, _, cx| {
            crate::diagnostics::record_breadcrumb("ui-action", "Click Report Issue on GitHub");
            let note = diagnostics_note();
            let ctx = serde_json::json!({
                "preset_idx": _this.preset_idx,
                "bridge_connected": _this.is_bridge_connected(),
                "session_count": _this.sessions.len(),
            });
            let (_url, full_body) = crate::diagnostics::prepare_github_issue_for_ui(&issue_ver, &note, ctx);
            // Always also copy full report to clipboard so user can paste if URL body was truncated.
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(full_body));
            cx.notify();
        }));

    let open_dir_btn = action_button("pa-about-open-logs-dir", "Open Logs Folder", "layers", false, true, p)
        .on_click(cx.listener(move |_this, _, _, cx| {
            crate::diagnostics::open_crash_logs_folder();
            cx.notify();
        }));

    let mut card = about_card(p).mt_0()
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.c(&p.text_primary))
                        .child("Diagnostics & Crash Reports"),
                ),
        )
        .child(
            div()
                .mt_1()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_muted))
                .child("Transient errors are isolated and self-heal automatically. Use these tools to export logs or report persistent issues."),
        )
        .child(
            div()
                .mt_2p5()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(export_btn)
                .child(issue_btn)
                .child(open_dir_btn),
        );

    if !ui_state.last_status_message.is_empty() {
        card = card.child(
            div()
                .mt_2()
                .text_size(px(11.))
                .text_color(p.c(&p.text_secondary))
                .child(ui_state.last_status_message),
        );
    }

    if has_crash && !ui_state.dismiss_crash_hint {
        let dismiss_btn = div()
            .id("pa-about-dismiss-crash-hint")
            .cursor_pointer()
            .px_2()
            .py_1()
            .rounded(px(4.))
            .text_size(px(10.5))
            .text_color(p.c(&p.text_muted))
            .hover(move |s| s.bg(p.c(&p.bg_hover)))
            .child("Dismiss")
            .on_click(cx.listener(|_this, _, _, cx| {
                crate::diagnostics::dismiss_crash_history_hint();
                cx.notify();
            }));
        card = card.child(
            div()
                .mt_2()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px_3()
                .py_2()
                .rounded(px(5.))
                .bg(alpha_color(p.c(&p.warning), 0.10))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_primary))
                        .child("A crash or panic log exists from an earlier run. Export it to help diagnose, or dismiss this note."),
                )
                .child(dismiss_btn),
        );
    }

    card
}

// ---------------------------------------------------------------------------
// Unit tests (pure functions only)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_desktop_and_plain() {
        assert_eq!(parse_desktop_version("0.9.8-desktop-2"), Some((0, 9, 8, 2)));
        assert_eq!(parse_desktop_version("0.9.8-desktop-1"), Some((0, 9, 8, 1)));
        assert_eq!(parse_desktop_version("v0.9.8-desktop-10"), Some((0, 9, 8, 10)));
        assert_eq!(parse_desktop_version("0.9.9"), Some((0, 9, 9, 0)));
        assert_eq!(parse_desktop_version("1.2.3"), Some((1, 2, 3, 0)));
        assert_eq!(parse_desktop_version("0.9.8-desktop-2+win"), Some((0, 9, 8, 2)));
        assert_eq!(parse_desktop_version(""), None);
        assert_eq!(parse_desktop_version("abc"), None);
        assert_eq!(parse_desktop_version("0.9"), None);
        assert_eq!(parse_desktop_version("0.9.8-desktop-"), None);
    }

    #[test]
    fn version_comparison_rules() {
        assert!(is_newer_version("0.9.8-desktop-1", "0.9.8-desktop-2"));
        assert!(!is_newer_version("0.9.8-desktop-2", "0.9.8-desktop-1"));
        assert!(is_newer_version("0.9.8-desktop-9", "0.9.8-desktop-10"));
        assert!(!is_newer_version("0.9.8-desktop-10", "0.9.8-desktop-9"));
        assert!(is_newer_version("0.9.8-desktop-1", "0.9.9"));
        assert!(is_newer_version("0.9.8-desktop-99", "0.9.9"));
        assert!(is_newer_version("0.9.8", "0.9.8-desktop-1"));
        assert!(!is_newer_version("0.9.8-desktop-1", "0.9.8"));
        assert!(!is_newer_version("0.9.8-desktop-1", "0.9.8-desktop-1"));
        assert!(!is_newer_version("bad", "0.9.8-desktop-1"));
    }

    #[test]
    fn latest_manifest_json_parsing() {
        let raw = r#"{
            "version": "0.9.8-desktop-2",
            "tag": "0.9.8-desktop-2",
            "url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip",
            "sha256": "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
            "published_at": "2026-12-27T12:00:00Z",
            "notes": "- Faster startup\n- Bug fixes"
        }"#;
        let info = parse_latest_json(raw).expect("valid latest.json");
        assert_eq!(info.version, "0.9.8-desktop-2");
        assert_eq!(info.tag, "0.9.8-desktop-2");
        assert!(info.url.ends_with("prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"));
        assert_eq!(info.sha256.as_deref(), Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"));
        assert!(info.notes.contains("Faster startup"));

        let minimal = r#"{"tag":"0.9.8-desktop-3","url":"https://example.com/a.zip"}"#;
        let info2 = parse_latest_json(minimal).expect("minimal with tag fallback");
        assert_eq!(info2.version, "0.9.8-desktop-3");
        assert!(info2.sha256.is_none());

        assert!(parse_latest_json(r#"{"version":"0.9.8-desktop-2"}"#).is_err());
        assert!(parse_latest_json("not json").is_err());
    }

    #[test]
    fn github_release_latest_json_asset_selection() {
        let sha = "c3950018849439de41251bb8a325d2a2b8d1234567890abcdef1234567890abcd";
        let sha64 = format!("{:0<64}", &sha[..40]);
        let raw = format!(
            r###"{{
                "tag_name": "0.9.8-desktop-2",
                "name": "Prime Agent Desktop 0.9.8-desktop-2",
                "published_at": "2026-12-27T12:00:00Z",
                "body": "## Highlights\nFaster rendering",
                "assets": [
                    {{"name": "latest.json", "browser_download_url": "https://example.com/latest.json"}},
                    {{"name": "prime-agent-desktop-0.9.8-desktop-2-mac-arm64.zip", "browser_download_url": "https://example.com/mac.zip"}},
                    {{
                        "name": "prime-agent-desktop-0.9.8-desktop-2-win-x64.zip",
                        "browser_download_url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip",
                        "digest": "sha256:{sha64}"
                    }}
                ]
            }}"###
        );
        let info = parse_github_release_latest(&raw).expect("valid GitHub release JSON");
        assert_eq!(info.version, "0.9.8-desktop-2");
        assert_eq!(info.tag, "0.9.8-desktop-2");
        assert_eq!(
            info.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"
        );
        assert_eq!(info.sha256.as_deref(), Some(sha64.as_str()));
        assert!(info.notes.contains("Faster rendering"));

        // Missing asset falls back to canonical download URL for tag.
        let no_assets = r#"{"tag_name":"v0.9.8-desktop-5","assets":[]}"#;
        let info3 = parse_github_release_latest(no_assets).expect("fallback url");
        assert_eq!(info3.version, "0.9.8-desktop-5");
        assert_eq!(
            info3.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/v0.9.8-desktop-5/prime-agent-desktop-0.9.8-desktop-5-win-x64.zip"
        );
    }

    #[test]
    fn apply_update_script_content() {
        let staged = Path::new(r"C:\Users\test\AppData\Local\Temp\pa-desktop-update\extracted-0.9.8-desktop-2\prime-agent-desktop-0.9.8-desktop-2-win-x64");
        let install = Path::new(r"C:\Users\test\AppData\Local\Programs\Prime Agent Desktop");
        let s = build_apply_update_script(43210, staged, install);

        assert!(s.contains(r#"tasklist /FI "PID eq %GUI_PID%""#));
        assert!(s.contains(r#"set "GUI_PID=43210""#));
        assert!(s.contains(" %GUI_PID% "));
        assert!(s.contains(&format!(r#"set "SRC={}""#, normalize_cmd_path(staged))));
        assert!(s.contains(&format!(r#"set "DST={}""#, normalize_cmd_path(install))));
        assert!(s.contains(r#"robocopy "%SRC%" "%DST%" /E /R:10 /W:1"#));
        assert!(s.contains("if %errorlevel% LSS 8 goto restart_app"));
        assert!(s.contains("if %errorlevel% GEQ 8 goto failed"));
        assert!(s.contains(r#"if exist "C:\Users\test\AppData\Local\Programs\Prime Agent Desktop\Prime Agent Desktop.vbs""#));
        assert!(s.contains(r#"start "" wscript.exe"#));
        assert!(s.contains(r#"start "" "C:\Users\test\AppData\Local\Programs\Prime Agent Desktop\prime-agent-desktop.exe""#));
        assert!(s.contains(r#"(goto) 2>nul & del /f /q "%~f0""#));
        let stripped = s.replace("\r\n", "");
        assert!(!stripped.contains('\n') && !stripped.contains('\r'), "must use CRLF only");
    }

    #[test]
    fn extract_root_supports_both_zip_layouts() {
        let base = std::env::temp_dir().join(format!("pa-updater-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // Layout A: root-level files.
        let flat = base.join("flat");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join("prime-agent-desktop.exe"), b"exe").unwrap();
        assert_eq!(locate_extracted_bundle_root(&flat).unwrap(), flat);

        // Layout B: nested top-level folder (pack-portable.mjs).
        let nested_root = base.join("nested");
        let inner = nested_root.join("prime-agent-desktop-0.9.8-desktop-2-win-x64");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("prime-agent-desktop.exe"), b"exe").unwrap();
        assert_eq!(locate_extracted_bundle_root(&nested_root).unwrap(), inner);

        // Layout C: invalid.
        let bad = base.join("bad");
        fs::create_dir_all(&bad).unwrap();
        assert!(locate_extracted_bundle_root(&bad).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn redirect_url_tag_parsing() {
        assert_eq!(
            tag_from_release_redirect_url("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/0.9.8-desktop-1"),
            Some("0.9.8-desktop-1".to_string())
        );
        assert_eq!(
            tag_from_release_redirect_url("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/v0.9.8-desktop-3?foo=1"),
            Some("v0.9.8-desktop-3".to_string())
        );
        assert_eq!(tag_from_release_redirect_url("https://github.com/nkanf-dev/prime-agent-desktop"), None);
        assert_eq!(tag_from_release_redirect_url("https://github.com/x/y/releases/tag/latest"), None);

        let info = release_info_for_tag("0.9.8-desktop-2").unwrap();
        assert_eq!(info.version, "0.9.8-desktop-2");
        assert_eq!(
            info.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"
        );
    }

    #[test]
    fn automatic_check_throttle() {
        assert!(should_run_automatic_check(0, 10_000, 86_400));
        assert!(!should_run_automatic_check(10_000, 20_000, 86_400));
        assert!(should_run_automatic_check(10_000, 96_401, 86_400));
    }

    #[test]
    fn test_dismissed_banner_version_filter() {
        dismiss_banner_for_version("9.9.9-test");
        let d = DISMISSED_BANNER_VERSION.with(|d| d.borrow().clone());
        assert_eq!(d.as_deref(), Some("9.9.9-test"));
        dismiss_banner_for_version("0.0.0-clear");
    }


    fn build_test_zip(entries: &[(&str, &[u8], u16, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, version_made_by, ext_attrs) in entries {
            let offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes());  // flags
            out.extend_from_slice(&0u16.to_le_bytes());  // stored
            out.extend_from_slice(&0u16.to_le_bytes());  // mod time
            out.extend_from_slice(&0u16.to_le_bytes());  // mod date
            out.extend_from_slice(&0u32.to_le_bytes());  // crc32 (unused by directory check)
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&version_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&ext_attrs.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_entry_path_validation_blocks_traversal() {
        assert!(validate_zip_entry_path("prime-agent-desktop.exe").is_ok());
        assert!(validate_zip_entry_path("bundle/sub/file.dll").is_ok());
        assert!(validate_zip_entry_path("../evil.dll").is_err());
        assert!(validate_zip_entry_path("bundle/../../evil.exe").is_err());
        assert!(validate_zip_entry_path("bundle\\..\\evil.exe").is_err());
        assert!(validate_zip_entry_path("/etc/passwd").is_err());
        assert!(validate_zip_entry_path("\\Windows\\evil.dll").is_err());
        assert!(validate_zip_entry_path("C:\\evil.exe").is_err());
        assert!(validate_zip_entry_path("").is_err());
        assert!(validate_zip_entry_path("bad\0name").is_err());
    }

    #[test]
    fn zip_archive_validation_accepts_safe_and_rejects_zip_slip_and_symlinks() {
        let tmp = std::env::temp_dir().join(format!("pa-updater-zip-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let safe_zip = tmp.join("safe.zip");
        fs::write(&safe_zip, build_test_zip(&[
            ("prime-agent-desktop.exe", b"MZ", 0x0014, 0),
            ("assets/icon.png", b"PNG", 0x0014, 0),
        ])).unwrap();
        assert_eq!(validate_zip_archive_entries(&safe_zip).unwrap(), 2);

        let slip_zip = tmp.join("slip.zip");
        fs::write(&slip_zip, build_test_zip(&[
            ("../pwn.dll", b"bad", 0x0014, 0),
        ])).unwrap();
        assert!(validate_zip_archive_entries(&slip_zip).is_err());

        let symlink_zip = tmp.join("symlink.zip");
        let unix_symlink_attr: u32 = 0o120777u32 << 16;
        fs::write(&symlink_zip, build_test_zip(&[
            ("link", b"/etc/passwd", 0x0314, unix_symlink_attr),
        ])).unwrap();
        assert!(validate_zip_archive_entries(&symlink_zip).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn latest_json_rejects_non_https_urls_and_bad_sha256() {
        assert!(parse_latest_json(r#"{"version":"0.9.8-desktop-2","url":"http://evil.com/a.zip"}"#).is_err());
        assert!(parse_latest_json(r#"{"version":"0.9.8-desktop-2","url":"-o/tmp/pwn"}"#).is_err());
        assert!(parse_latest_json(r#"{"version":"0.9.8-desktop-2","url":"https://example.com/a.zip","sha256":"not-hex"}"#).is_err());
        assert!(parse_latest_json(r#"{"version":"vv0.9.8-desktop-2","url":"https://example.com/a.zip"}"#).is_err());
    }
}
