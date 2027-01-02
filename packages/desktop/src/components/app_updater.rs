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
//! Prime Agent Desktop ships portable per-user bundles across Windows (`.zip`),
//! macOS (`.tar.gz` containing `Prime Agent Desktop.app`), and Linux (`.tar.gz`).
//! Applying an update works in four non-blocking phases:
//!   1. Background `curl` downloads `latest.json` (multi-platform `"platforms"` map,
//!      with backward-compatible top-level `url`/`sha256` fallback on Windows x64)
//!      or falls back to GitHub's `/releases/latest` API / redirect tag.
//!   2. Background `curl` downloads the target platform archive into the temp staging
//!      folder, verifies SHA-256 with a pure-Rust FIPS 180-4 streaming hasher, validates
//!      archive entries against path traversal, and extracts it.
//!   3. Only when the user clicks `Restart & Update` (never interrupting work on
//!      download completion), we write an OS-native detached swap script (`.cmd` on
//!      Windows, `/bin/sh` on macOS/Linux) and exit the GUI.
//!   4. The detached script waits for the GUI PID to exit, replaces the installation
//!      (Windows `robocopy /E`, macOS atomic `.app` swap with `ditto` fallback, Linux
//!      `cp -a`), relaunches the updated app, cleans up staging, and self-deletes.
//!
//! No new Cargo dependencies are introduced.

#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Archive container format for release artifacts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    TarGz,
}

/// Canonical release target supported by the multi-platform auto-updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateTarget {
    WindowsX64,
    MacosArm64,
    MacosX64,
    LinuxX64,
    LinuxArm64,
}

impl UpdateTarget {
    pub fn current() -> Option<Self> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub fn from_os_arch(os: &str, arch: &str) -> Option<Self> {
        match (os, arch) {
            ("windows", "x86_64") => Some(Self::WindowsX64),
            ("macos", "aarch64") => Some(Self::MacosArm64),
            ("macos", "x86_64") => Some(Self::MacosX64),
            ("linux", "x86_64") => Some(Self::LinuxX64),
            ("linux", "aarch64") => Some(Self::LinuxArm64),
            _ => None,
        }
    }

    pub fn manifest_key(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x86_64",
            Self::MacosArm64 => "macos-aarch64",
            Self::MacosX64 => "macos-x86_64",
            Self::LinuxX64 => "linux-x86_64",
            Self::LinuxArm64 => "linux-aarch64",
        }
    }

    pub fn manifest_aliases(&self) -> &'static [&'static str] {
        match self {
            Self::WindowsX64 => &["win-x64", "windows-x64"],
            Self::MacosArm64 => &["macos-arm64", "darwin-arm64", "darwin-aarch64"],
            Self::MacosX64 => &["macos-x64", "darwin-x64", "darwin-x86_64"],
            Self::LinuxX64 => &["linux-x64"],
            Self::LinuxArm64 => &["linux-arm64"],
        }
    }

    pub fn asset_suffix(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "-win-x64.zip",
            Self::MacosArm64 => "-macos-arm64.tar.gz",
            Self::MacosX64 => "-macos-x64.tar.gz",
            Self::LinuxX64 => "-linux-x64.tar.gz",
            Self::LinuxArm64 => "-linux-arm64.tar.gz",
        }
    }

    pub fn archive_kind(&self) -> ArchiveKind {
        match self {
            Self::WindowsX64 => ArchiveKind::Zip,
            Self::MacosArm64 | Self::MacosX64 | Self::LinuxX64 | Self::LinuxArm64 => ArchiveKind::TarGz,
        }
    }

    pub fn executable_name(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "prime-agent-desktop.exe",
            Self::MacosArm64 | Self::MacosX64 | Self::LinuxX64 | Self::LinuxArm64 => "prime-agent-desktop",
        }
    }

    fn asset_arch_token(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "-win-x64",
            Self::MacosArm64 => "-macos-arm64",
            Self::MacosX64 => "-macos-x64",
            Self::LinuxX64 => "-linux-x64",
            Self::LinuxArm64 => "-linux-arm64",
        }
    }

    fn archive_extension(&self) -> &'static str {
        match self.archive_kind() {
            ArchiveKind::Zip => ".zip",
            ArchiveKind::TarGz => ".tar.gz",
        }
    }
}

fn current_update_target() -> Result<UpdateTarget, String> {
    UpdateTarget::current().ok_or_else(|| {
        format!(
            "In-app auto-updates are not supported for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

fn archive_kind_for_url(url: &str, target: UpdateTarget) -> ArchiveKind {
    let clean = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if clean.ends_with(".tar.gz") || clean.ends_with(".tgz") {
        ArchiveKind::TarGz
    } else if clean.ends_with(".zip") {
        ArchiveKind::Zip
    } else {
        target.archive_kind()
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlightKind {
    Check,
    Download,
}

/// RAII guard so background updater worker panics never wedge in-flight flags
/// or leave `UpdateStatus` permanently stuck in `Checking` / `Downloading`.
struct AtomicFlagResetGuard {
    flag: Option<&'static AtomicBool>,
    kind: InFlightKind,
    armed: bool,
}

impl AtomicFlagResetGuard {
    fn new(flag: Option<&'static AtomicBool>, kind: InFlightKind) -> Self {
        Self {
            flag,
            kind,
            armed: true,
        }
    }

    /// Mark the guarded operation as completed normally and clear its atomic flag.
    /// Call while holding `shared()` lock when synchronizing final status with flag release.
    fn complete(&mut self) {
        self.armed = false;
        if let Some(flag) = self.flag {
            flag.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = self.flag {
            flag.store(false, Ordering::SeqCst);
        }
        match self.kind {
            InFlightKind::Check => {
                if matches!(g.status, UpdateStatus::Checking) && !CHECK_IN_FLIGHT.load(Ordering::SeqCst) {
                    g.status = UpdateStatus::Error(
                        "Update check stopped unexpectedly. Please try again.".to_string(),
                    );
                }
            }
            InFlightKind::Download => {
                if matches!(g.status, UpdateStatus::Downloading { .. })
                    && !DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst)
                {
                    g.status = UpdateStatus::Error(
                        "Update download stopped unexpectedly. Please try again.".to_string(),
                    );
                }
            }
        }
    }
}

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
    // Never let any background state transition clobber an active install.
    // Explicit install failures use `set_install_error`.
    if matches!(g.status, UpdateStatus::Installing { .. }) {
        return;
    }
    // Never let a background check (`Checking`, `Available`, `UpToDate`, `Error`, `Idle`)
    // clobber an active download. Explicit download/install failures use `set_install_error`.
    if (matches!(g.status, UpdateStatus::Downloading { .. }) || DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst))
        && !matches!(
            status,
            UpdateStatus::Downloading { .. }
                | UpdateStatus::DownloadedReady { .. }
                | UpdateStatus::Installing { .. }
        )
    {
        return;
    }
    // Do not overwrite an update that is already staged and ready to install with background check states.
    if matches!(g.status, UpdateStatus::DownloadedReady { .. })
        && !matches!(
            status,
            UpdateStatus::Installing { .. }
                | UpdateStatus::DownloadedReady { .. }
                | UpdateStatus::Downloading { .. }
                | UpdateStatus::UpToDate
        )
    {
        return;
    }
    g.status = status;
}

/// Surface a download/install failure unconditionally (even from `DownloadedReady` or `Installing`)
/// so user-triggered update clicks never silently swallow errors and appear unresponsive.
fn set_install_error(msg: String) {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    g.status = UpdateStatus::Error(msg);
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

/// Candidate directories containing `bundle-manifest.json` for a given executable directory
/// (portable exe dir, macOS `.app/Contents/Resources`, Linux AppDir `../share/prime-agent-desktop`).
pub fn bundle_manifest_candidate_dirs(exe_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![exe_dir.to_path_buf()];
    if let Some(parent) = exe_dir.parent() {
        dirs.push(parent.join("Resources"));
        dirs.push(parent.join("Resources").join("runtime-root"));
        dirs.push(parent.join("share").join("prime-agent-desktop"));
    }
    dirs
}

/// Version of the currently running installation.
/// Reads `bundle-manifest.json` next to the executable (or in macOS `.app/Contents/Resources`
/// / Linux AppDir `../share/prime-agent-desktop`), then falls back to compile-time version info.
pub fn current_version_string() -> &'static str {
    static VER: OnceLock<String> = OnceLock::new();
    VER.get_or_init(|| {
        let compile_ver = compile_time_version_string().to_string();
        if let Some(dir) = current_exe_dir() {
            for candidate_dir in bundle_manifest_candidate_dirs(&dir) {
                if let Some(mv) = read_bundle_manifest_version(&candidate_dir) {
                    // In the prototype crate Cargo.toml is `0.9.9` which is not a desktop
                    // release tag, so an installed bundle manifest is authoritative.
                    if !compile_ver.contains("-desktop-") || mv != compile_ver {
                        return mv;
                    }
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

/// True when `dir` is inside a Cargo `target/debug` or `target/release` directory
/// (handles both Windows backslash and Unix forward-slash separators).
pub fn is_dev_build_dir(dir: &Path) -> bool {
    let normalized = dir.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    normalized.contains("/target/debug") || normalized.contains("/target/release")
}

fn is_macos_app_dir_path(dir: &Path) -> bool {
    dir.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("app"))
        .unwrap_or(false)
}

fn resolve_linux_appdir_root(exe_path: &Path) -> Option<PathBuf> {
    let bin_dir = exe_path.parent()?;
    if bin_dir.file_name().and_then(|n| n.to_str()) != Some("bin") {
        return None;
    }
    let usr_dir = bin_dir.parent()?;
    if usr_dir.file_name().and_then(|n| n.to_str()) != Some("usr") {
        return None;
    }
    let appdir = usr_dir.parent()?;
    if appdir.join("AppRun").is_file() {
        Some(appdir.to_path_buf())
    } else {
        None
    }
}

fn is_current_exe_linux_appdir() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| resolve_linux_appdir_root(&exe))
        .is_some()
}

fn probe_dir_writable(dir: &Path) -> std::io::Result<()> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".pa-update-write-probe-{}-{}", std::process::id(), seq));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn linux_appimage_path_from_env(appimage_env: Option<&str>) -> Option<PathBuf> {
    let raw = appimage_env?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn check_install_dir_writable(install_dir: &Path) -> Result<(), String> {
    if is_macos_app_dir_path(install_dir) {
        // Replacing a macOS `.app` bundle requires write permission in its parent folder
        // (e.g. `/Applications`) AND write permission on the existing `.app` bundle itself
        // (Homebrew/root-owned bundles under a sticky-bit `/Applications` fail on `mv`).
        let parent_dir = install_dir.parent().unwrap_or(install_dir);
        if let Err(e) = probe_dir_writable(parent_dir) {
            return Err(format!(
                "Install location `{}` is not writable ({e}). Move Prime Agent Desktop.app to a user-writable folder (such as ~/Applications), run `brew upgrade --cask` if installed via Homebrew, or install the update manually.",
                install_dir.display()
            ));
        }
        if install_dir.exists() {
            let contents_dir = install_dir.join("Contents");
            let bundle_probe_dir = if contents_dir.is_dir() {
                contents_dir.as_path()
            } else {
                install_dir
            };
            if let Err(e) = probe_dir_writable(bundle_probe_dir) {
                return Err(format!(
                    "App bundle `{}` is not writable by the current user ({e}). If installed via Homebrew or another administrator account, run `brew upgrade --cask`, adjust bundle permissions, or move Prime Agent Desktop.app to ~/Applications.",
                    install_dir.display()
                ));
            }
        }
        return Ok(());
    }

    if let Err(e) = probe_dir_writable(install_dir) {
        return Err(format!(
            "Install location `{}` is not writable ({e}). Move Prime Agent Desktop to a user-writable folder or install the update manually.",
            install_dir.display()
        ));
    }
    Ok(())
}

fn resolve_install_dir_with_appimage(exe: &Path, appimage_env: Option<&str>) -> Result<PathBuf, String> {
    if let Some(exe_dir) = exe.parent() {
        if is_dev_build_dir(exe_dir) {
            return Err("This is a development build directory. Install a packaged release to use in-app auto-update.".to_string());
        }
    }
    // Inside a running Linux AppImage, `current_exe()` points inside the read-only FUSE mount
    // (`/tmp/.mount_...`), while Linux releases ship `.tar.gz` directory bundles rather than
    // `.AppImage` files. Fail fast with accurate AppImage guidance instead of probing `/tmp/.mount_...`
    // or attempting to `cp -a` a directory onto the single-file `$APPIMAGE`.
    if let Some(appimage_path) = linux_appimage_path_from_env(appimage_env) {
        return Err(format!(
            "Running from a Linux AppImage (`{}`). In-app auto-update only supports extracted Linux `.tar.gz` / AppDir installations; download the latest release manually from GitHub Releases.",
            appimage_path.display()
        ));
    }
    let root = resolve_linux_appdir_root(exe).unwrap_or_else(|| crate::platform::app_bundle_root(exe));
    if is_dev_build_dir(&root) {
        return Err("This is a development build directory. Install a packaged release to use in-app auto-update.".to_string());
    }
    check_install_dir_writable(&root)?;
    Ok(root)
}

/// Directory (or macOS `.app` / Linux AppDir root / Linux `$APPIMAGE` path) to overwrite
/// during update; refuses dev `target` build folders and non-writable locations.
pub fn install_dir_for_update() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|_| "Cannot locate current executable path".to_string())?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let appimage_env = std::env::var("APPIMAGE").ok();
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let appimage_env: Option<String> = None;
    resolve_install_dir_with_appimage(&exe, appimage_env.as_deref())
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

fn parse_optional_sha256_field(obj: &Value, context: &str) -> Result<Option<String>, String> {
    match obj
        .get("sha256")
        .and_then(|x| x.as_str())
        .map(normalize_sha256)
        .filter(|s| !s.is_empty())
    {
        Some(h) if is_valid_sha256_hex(&h) => Ok(Some(h)),
        Some(bad) => Err(format!("{context} has invalid sha256 `{bad}`")),
        None => Ok(None),
    }
}

/// Authoritative parse outcome for a release manifest channel.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ManifestParseOutcome {
    Found(LatestReleaseInfo),
    /// Manifest parsed cleanly and explicitly enumerates target platforms/artifacts,
    /// but intentionally omits the current `UpdateTarget` (do NOT fall through to URL guessing).
    TargetNotPublished(String),
    /// Transient/parse/format error; caller may fall back to the next channel.
    FallbackEligible(String),
}

impl ManifestParseOutcome {
    fn into_result(self) -> Result<LatestReleaseInfo, String> {
        match self {
            ManifestParseOutcome::Found(info) => Ok(info),
            ManifestParseOutcome::TargetNotPublished(err)
            | ManifestParseOutcome::FallbackEligible(err) => Err(err),
        }
    }
}

fn parse_latest_json_outcome_for_target(text: &str, target: UpdateTarget) -> ManifestParseOutcome {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return ManifestParseOutcome::FallbackEligible(format!("Invalid latest.json: {e}")),
    };
    let Some(raw_ver) = v
        .get("version")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("tag").and_then(|x| x.as_str()))
    else {
        return ManifestParseOutcome::FallbackEligible("latest.json is missing `version`".to_string());
    };
    let trimmed_ver = raw_ver.trim();
    if parse_desktop_version(trimmed_ver).is_none() {
        return ManifestParseOutcome::FallbackEligible(format!(
            "latest.json has unparseable version `{trimmed_ver}`"
        ));
    }
    let version = trimmed_ver.strip_prefix('v').unwrap_or(trimmed_ver).to_string();
    let tag = v
        .get("tag")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| version.clone());

    let platforms_map = v.get("platforms").and_then(|x| x.as_object());
    let platform_entry: Option<&Value> = platforms_map.and_then(|map| {
        std::iter::once(target.manifest_key())
            .chain(target.manifest_aliases().iter().copied())
            .find_map(|key| map.get(key))
    });

    let (url, sha256) = if let Some(entry) = platform_entry {
        let Some(url) = entry
            .get("url")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return ManifestParseOutcome::FallbackEligible(format!(
                "latest.json platform `{}` is missing `url`",
                target.manifest_key()
            ));
        };
        if let Err(e) = validate_https_url(&url) {
            return ManifestParseOutcome::FallbackEligible(e);
        }
        let sha256 = match parse_optional_sha256_field(entry, "latest.json") {
            Ok(h) => h,
            Err(e) => return ManifestParseOutcome::FallbackEligible(e),
        };
        (url, sha256)
    } else if target == UpdateTarget::WindowsX64 {
        let top_url = v
            .get("url")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(url) = top_url {
            if let Err(e) = validate_https_url(&url) {
                return ManifestParseOutcome::FallbackEligible(e);
            }
            let sha256 = match parse_optional_sha256_field(&v, "latest.json") {
                Ok(h) => h,
                Err(e) => return ManifestParseOutcome::FallbackEligible(e),
            };
            (url, sha256)
        } else if platforms_map.is_some() {
            return ManifestParseOutcome::TargetNotPublished(format!(
                "No release published for {} in latest.json",
                target.manifest_key()
            ));
        } else {
            return ManifestParseOutcome::FallbackEligible("latest.json is missing `url`".to_string());
        }
    } else if platforms_map.is_some() {
        return ManifestParseOutcome::TargetNotPublished(format!(
            "No release published for {} in latest.json",
            target.manifest_key()
        ));
    } else {
        return ManifestParseOutcome::FallbackEligible(format!(
            "No release artifact published for {} in latest.json",
            target.manifest_key()
        ));
    };

    ManifestParseOutcome::Found(LatestReleaseInfo {
        version,
        tag,
        url,
        sha256,
        published_at: v.get("published_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
        notes: v.get("notes").and_then(|x| x.as_str()).unwrap_or("").to_string(),
    })
}

/// Parse a fixed-name `latest.json` manifest for a specific `UpdateTarget`.
///
/// Lookup order:
/// 1. `v["platforms"][target.manifest_key()]` (then `target.manifest_aliases()`).
/// 2. If `platforms` is absent or missing `target`:
///    - On `WindowsX64`: fall back to legacy top-level `v["url"]` / `v["sha256"]`.
///    - On macOS/Linux: return an explicit error so Unix never downloads a Windows `.zip`.
pub fn parse_latest_json_for_target(text: &str, target: UpdateTarget) -> Result<LatestReleaseInfo, String> {
    parse_latest_json_outcome_for_target(text, target).into_result()
}

/// Parse a fixed-name `latest.json` manifest for the current runtime target.
pub fn parse_latest_json(text: &str) -> Result<LatestReleaseInfo, String> {
    parse_latest_json_for_target(text, current_update_target()?)
}

fn parse_github_release_latest_outcome_for_target_ex(
    text: &str,
    target: UpdateTarget,
    prefer_appdir: bool,
) -> ManifestParseOutcome {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return ManifestParseOutcome::FallbackEligible(format!("Invalid GitHub release JSON: {e}")),
    };
    let Some(raw_tag) = v.get("tag_name").and_then(|x| x.as_str()) else {
        return ManifestParseOutcome::FallbackEligible("GitHub release JSON is missing `tag_name`".to_string());
    };
    let tag = raw_tag.trim().to_string();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    if parse_desktop_version(&version).is_none() {
        return ManifestParseOutcome::FallbackEligible(format!(
            "Release tag `{tag}` is not a valid desktop version"
        ));
    }

    let suffix = target.asset_suffix();
    let token = target.asset_arch_token();
    let ext = target.archive_extension();
    let expected_name = format!("prime-agent-desktop-{version}{suffix}");
    let appdir_expected_name = format!("prime-agent-desktop-{version}{token}-AppDir{ext}");
    let is_linux = matches!(target, UpdateTarget::LinuxX64 | UpdateTarget::LinuxArm64);

    let mut chosen_url: Option<String> = None;
    let mut chosen_sha: Option<String> = None;
    let mut saw_other_archive_asset = false;

    if let Some(assets) = v.get("assets").and_then(|x| x.as_array()) {
        for asset in assets {
            let name = asset.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".zip") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                saw_other_archive_asset = true;
            }
        }

        // Priority passes:
        // 0: Linux AppDir exact match (only if running inside an AppDir)
        // 1: Exact expected filename for `target`
        // 2: Loose filename matching `prime-agent-desktop`, arch token, and archive extension
        //    (excluding `-AppDir` on Linux unless `prefer_appdir` is set)
        for pass in 0u8..=2 {
            if pass == 0 && !(is_linux && prefer_appdir) {
                continue;
            }
            for asset in assets {
                let name = asset.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let lower = name.to_ascii_lowercase();
                if !lower.ends_with(ext) {
                    continue;
                }
                let is_appdir_asset = lower.contains("appdir");
                let matched = match pass {
                    0 => name == appdir_expected_name,
                    1 => name == expected_name,
                    _ => {
                        let base_ok = lower.contains("prime-agent-desktop") && lower.contains(token);
                        if is_linux {
                            base_ok && (prefer_appdir == is_appdir_asset)
                        } else {
                            base_ok
                        }
                    }
                };
                if matched {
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

    let url = match chosen_url {
        Some(u) => u,
        None if saw_other_archive_asset => {
            return ManifestParseOutcome::TargetNotPublished(format!(
                "Release `{tag}` does not include an artifact for {}",
                target.manifest_key()
            ));
        }
        None => format!(
            "https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{tag}/prime-agent-desktop-{version}{suffix}"
        ),
    };
    if let Err(e) = validate_https_url(&url) {
        return ManifestParseOutcome::FallbackEligible(e);
    }
    let notes: String = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .chars()
        .take(1500)
        .collect();

    ManifestParseOutcome::Found(LatestReleaseInfo {
        version,
        tag,
        url,
        sha256: chosen_sha,
        published_at: v.get("published_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
        notes,
    })
}

fn parse_github_release_latest_for_target_ex(
    text: &str,
    target: UpdateTarget,
    prefer_appdir: bool,
) -> Result<LatestReleaseInfo, String> {
    parse_github_release_latest_outcome_for_target_ex(text, target, prefer_appdir).into_result()
}

/// Parse GitHub `/releases/latest` API JSON and pick the asset matching `target`.
pub fn parse_github_release_latest_for_target(text: &str, target: UpdateTarget) -> Result<LatestReleaseInfo, String> {
    parse_github_release_latest_for_target_ex(text, target, false)
}

/// Parse GitHub `/releases/latest` API JSON for the current runtime target.
pub fn parse_github_release_latest(text: &str) -> Result<LatestReleaseInfo, String> {
    parse_github_release_latest_for_target_ex(text, current_update_target()?, is_current_exe_linux_appdir())
}

/// Extract the tag from a resolved `https://github.com/<owner>/<repo>/releases/tag/<tag>` URL.
/// Used as a rate-limit-free fallback when api.github.com returns 403 rate limits.
pub fn tag_from_release_redirect_url(effective_url: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let idx = effective_url.find(marker)?;
    let rest = &effective_url[idx + marker.len()..];
    let tag = rest
        .split(['?', '#', '/'])
        .next()
        .unwrap_or("")
        .trim();
    if tag.is_empty() || parse_desktop_version(tag).is_none() {
        return None;
    }
    Some(tag.to_string())
}

/// Build release metadata from just a tag and explicit `UpdateTarget` when both `latest.json`
/// and the GitHub API are unavailable. Asset URLs on github.com are not subject to REST API rate limits.
pub fn release_info_for_tag_and_target(tag: &str, target: UpdateTarget) -> Result<LatestReleaseInfo, String> {
    let tag = tag.trim();
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    if parse_desktop_version(&version).is_none() {
        return Err(format!("Invalid release tag `{tag}`"));
    }
    let url = format!(
        "https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{tag}/prime-agent-desktop-{version}{}",
        target.asset_suffix()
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

/// Build release metadata from just a tag for the current runtime target.
pub fn release_info_for_tag(tag: &str) -> Result<LatestReleaseInfo, String> {
    release_info_for_tag_and_target(tag, current_update_target()?)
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

fn updater_prefs_path() -> PathBuf {
    crate::platform::ui_pref_write_path("updater-prefs.json")
}

fn updater_prefs_read_candidates() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut candidates = vec![updater_prefs_path()];
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let legacy = PathBuf::from(local)
            .join("Prime Agent Desktop")
            .join("updater-prefs.json");
        if !candidates.contains(&legacy) {
            candidates.push(legacy);
        }
    }
    candidates
}

fn load_prefs() -> UpdaterPrefs {
    for path in updater_prefs_read_candidates() {
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                return UpdaterPrefs {
                    last_auto_check_unix: v.get("last_auto_check_unix").and_then(|x| x.as_u64()).unwrap_or(0),
                    auto_check_enabled: v.get("auto_check_enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                    auto_download_enabled: v.get("auto_download_enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                };
            }
        }
    }
    UpdaterPrefs::default()
}

fn save_prefs(p: &UpdaterPrefs) {
    let path = updater_prefs_path();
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
// Process helpers (cross-platform curl) & Pure-Rust FIPS 180-4 SHA-256
// ---------------------------------------------------------------------------

#[cfg(windows)]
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
    #[cfg(windows)]
    {
        system_tool("curl.exe", "curl.exe")
    }
    #[cfg(not(windows))]
    {
        let usr_bin = Path::new("/usr/bin/curl");
        if usr_bin.is_file() {
            usr_bin.to_path_buf()
        } else {
            PathBuf::from("curl")
        }
    }
}

#[cfg(windows)]
fn powershell_path() -> PathBuf {
    system_tool(r"WindowsPowerShell\v1.0\powershell.exe", "powershell.exe")
}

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
    crate::platform::apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("Could not run curl: {e}"))?;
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
    let mut part_os = dest.as_os_str().to_os_string();
    part_os.push(".downloading");
    let part = PathBuf::from(part_os);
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
    crate::platform::apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("Could not launch curl download: {e}")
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
        format!("Could not save downloaded archive: {e}")
    })
}

const SHA256_H0: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
    0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

/// Pure-Rust FIPS 180-4 SHA-256 streaming hasher (zero external crates, zero subprocesses).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                Self::compress(&mut self.state, &self.buf);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            Self::compress(&mut self.state, &data[..64]);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            Self::compress(&mut self.state, &self.buf);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        Self::compress(&mut self.state, &self.buf);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(hex, "{:08x}", word);
        }
        hex
    }
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

fn compute_sha256(file: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = fs::File::open(file)
        .map_err(|e| format!("Could not open file for SHA-256 verification: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Could not read file for SHA-256 verification: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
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

#[cfg(windows)]
fn ps_quote(s: &str) -> String {
    s.replace('\'', "''")
}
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

#[cfg(windows)]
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
    crate::platform::apply_no_window(&mut tcmd);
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
    crate::platform::apply_no_window(&mut cmd);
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

#[cfg(not(windows))]
fn expand_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    validate_zip_archive_entries(zip)?;
    if dest.exists() {
        let _ = fs::remove_dir_all(dest);
    }
    fs::create_dir_all(dest).map_err(|e| format!("Could not create extraction folder: {e}"))?;

    #[cfg(target_os = "macos")]
    {
        let mut dcmd = std::process::Command::new("ditto");
        dcmd.args(["-x", "-k"]).arg(zip).arg(dest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if let Ok(out) = dcmd.output() {
            if out.status.success() {
                return Ok(());
            }
        }
    }

    let mut ucmd = std::process::Command::new("unzip");
    ucmd.args(["-oq"]).arg(zip).arg("-d").arg(dest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let out = ucmd.output().map_err(|e| {
        let _ = fs::remove_dir_all(dest);
        format!("Could not run unzip: {e}")
    })?;
    if !out.status.success() {
        let _ = fs::remove_dir_all(dest);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Could not unpack zip: {}", err.trim().chars().take(300).collect::<String>()));
    }
    Ok(())
}

fn tar_bin_path() -> PathBuf {
    #[cfg(unix)]
    {
        for p in ["/usr/bin/tar", "/bin/tar"] {
            if Path::new(p).is_file() {
                return PathBuf::from(p);
            }
        }
        PathBuf::from("tar")
    }
    #[cfg(not(unix))]
    {
        PathBuf::from("tar")
    }
}

fn validate_tar_entry_path(entry: &str) -> Result<(), String> {
    if entry.is_empty() {
        return Err("Archive contains an empty entry path".to_string());
    }
    if entry.contains('\0') || entry.contains('\r') || entry.contains('\n') {
        return Err("Archive contains an entry path with control characters".to_string());
    }
    if entry.starts_with('/') || entry.starts_with('\\') {
        return Err(format!("Refusing absolute tar archive entry `{entry}`"));
    }
    if entry.contains('\\') {
        return Err(format!("Refusing backslash in tar archive entry `{entry}`"));
    }
    let bytes = entry.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("Refusing drive-qualified tar archive entry `{entry}`"));
    }
    for part in entry.split('/') {
        if part == ".." {
            return Err(format!("Refusing path-traversal tar archive entry `{entry}`"));
        }
        if part.contains(':') {
            return Err(format!("Refusing tar archive entry with invalid colon `{entry}`"));
        }
    }
    Ok(())
}

fn validate_symlink_within_root(link_path: &str, target: &str) -> Result<(), String> {
    if target.is_empty() || target.contains('\0') || target.contains('\r') || target.contains('\n') {
        return Err(format!("Refusing invalid symlink target for `{link_path}`"));
    }
    if target.starts_with('/') || target.starts_with('\\') {
        return Err(format!("Refusing absolute symlink `{link_path}` -> `{target}`"));
    }
    let tbytes = target.as_bytes();
    if (tbytes.len() >= 2 && tbytes[0].is_ascii_alphabetic() && tbytes[1] == b':') || target.contains('\\') {
        return Err(format!("Refusing unsafe symlink target `{link_path}` -> `{target}`"));
    }
    let mut stack: Vec<&str> = Vec::new();
    for seg in link_path.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(format!("Refusing path-traversal symlink `{link_path}`")),
            s => stack.push(s),
        }
    }
    // Remove the symlink filename itself to obtain its parent directory inside the extraction root.
    if stack.pop().is_none() {
        return Err(format!("Refusing root-level symlink `{link_path}`"));
    }
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Err(format!(
                        "Refusing escaping symlink `{link_path}` -> `{target}`"
                    ));
                }
            }
            s => stack.push(s),
        }
    }
    Ok(())
}

fn is_gnu_iso_date(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

fn parse_tar_listing_line(line: &str) -> Result<(char, &str), String> {
    let bytes = line.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() && spans.len() < 9 {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        spans.push((start, i));
    }
    if spans.is_empty() {
        return Err("Empty tar listing line".to_string());
    }
    let mode = &line[spans[0].0..spans[0].1];
    if mode.len() < 10 {
        return Err(format!("Malformed tar listing mode `{mode}`"));
    }
    let mode_ch = mode.as_bytes()[0] as char;
    if mode_ch == 'h' {
        return Err(format!("Refusing hardlink tar archive entry: `{line}`"));
    }
    if !matches!(mode_ch, '-' | 'd' | 'l') {
        return Err(format!(
            "Refusing unsupported tar entry type `{mode_ch}` (device/fifo/special): `{line}`"
        ));
    }

    // GNU tar (`-rwxr-xr-x user/group size YYYY-MM-DD HH:MM <path>`)
    if spans.len() >= 6 {
        let tok3 = &line[spans[3].0..spans[3].1];
        let tok4 = &line[spans[4].0..spans[4].1];
        if is_gnu_iso_date(tok3) && tok4.contains(':') {
            let path = line[spans[4].1..].trim_start_matches(' ');
            if !path.is_empty() {
                return Ok((mode_ch, path));
            }
        }
    }

    // BSD tar (`-rwxr-xr-x nlink user group size Mon DD HH:MM|YYYY <path>`)
    if spans.len() >= 9 {
        let tok1 = &line[spans[1].0..spans[1].1];
        let tok4 = &line[spans[4].0..spans[4].1];
        let tok7 = &line[spans[7].0..spans[7].1];
        let nlink_ok = tok1.bytes().all(|c| c.is_ascii_digit());
        let size_ok = tok4.bytes().all(|c| c.is_ascii_digit());
        let time_or_year_ok = tok7.contains(':') || (tok7.len() == 4 && tok7.bytes().all(|c| c.is_ascii_digit()));
        if nlink_ok && size_ok && time_or_year_ok {
            let path = line[spans[7].1..].trim_start_matches(' ');
            if !path.is_empty() {
                return Ok((mode_ch, path));
            }
        }
    }

    Err(format!("Unrecognized tar listing line: `{line}`"))
}

/// Decode BSD/GNU `tar -tvzf` octal byte escapes (`\OOO`, bytes `>= 0x80`) for non-ASCII UTF-8
/// filenames while refusing literal backslashes (`\\` or bare `\`), ASCII/control octal escapes
/// (`\000..=\177`), and invalid UTF-8 sequences.
fn unescape_tar_listing_path(raw: &str) -> Result<String, String> {
    if !raw.contains('\\') {
        return Ok(raw.to_string());
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            return Err(format!("Refusing backslash in tar archive entry `{raw}`"));
        }
        // Tar escapes a literal backslash in an entry name as `\\`; decode back to `\`
        // so `validate_tar_entry_path` / `validate_symlink_within_root` rejects it.
        if bytes[i + 1] == b'\\' {
            out.push(b'\\');
            i += 2;
            continue;
        }
        // 3-digit octal byte escape (`\OOO`), emitted by BSD/GNU tar when C locale is active.
        if i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val = ((bytes[i + 1] - b'0') as u16) * 64
                + ((bytes[i + 2] - b'0') as u16) * 8
                + ((bytes[i + 3] - b'0') as u16);
            if val > 0xFF {
                return Err(format!("Refusing invalid octal escape in tar archive entry `{raw}`"));
            }
            let b = val as u8;
            // Only accept non-ASCII UTF-8 bytes (>= 0x80). Reject ASCII/control octal escapes
            // (`\056`='.', `\057`='/', `\134`='\', `\012`='\n', etc.) to block obfuscation.
            if b < 0x80 {
                return Err(format!(
                    "Refusing ASCII/control escape `\\{}{}{}` in tar archive entry `{raw}`",
                    bytes[i + 1] as char,
                    bytes[i + 2] as char,
                    bytes[i + 3] as char
                ));
            }
            out.push(b);
            i += 4;
            continue;
        }
        return Err(format!("Refusing backslash in tar archive entry `{raw}`"));
    }
    String::from_utf8(out)
        .map_err(|_| format!("Refusing non-UTF-8 byte sequence in tar archive entry `{raw}`"))
}

/// Validate `tar -tvzf` listing lines against path traversal, absolute paths,
/// hardlinks, device/FIFO nodes, and escaping symlinks.
pub fn validate_tar_listing_lines(listing: &str) -> Result<usize, String> {
    let mut count = 0usize;
    for raw_line in listing.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let (mode_ch, path_field) = parse_tar_listing_line(line)?;
        if mode_ch == 'l' {
            let (raw_link_path, raw_target) = path_field.split_once(" -> ").ok_or_else(|| {
                format!("Malformed symlink entry in tar listing: `{line}`")
            })?;
            let link_path = unescape_tar_listing_path(raw_link_path)?;
            let target = unescape_tar_listing_path(raw_target)?;
            validate_tar_entry_path(&link_path)?;
            validate_symlink_within_root(&link_path, &target)?;
        } else {
            let decoded_path = unescape_tar_listing_path(path_field)?;
            validate_tar_entry_path(&decoded_path)?;
        }
        count += 1;
    }
    if count == 0 {
        return Err("Downloaded tar.gz archive is empty".to_string());
    }
    Ok(count)
}

fn validate_targz_archive_entries(archive: &Path) -> Result<usize, String> {
    let mut cmd = std::process::Command::new(tar_bin_path());
    // Use `C.UTF-8` so dates stay POSIX/English while UTF-8 filenames are not mangled into
    // octal escapes; `unescape_tar_listing_path` also handles fallback C-locale octal escapes.
    cmd.env("LC_ALL", "C.UTF-8")
        .arg("-tvzf")
        .arg(archive)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::platform::apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("Could not inspect tar.gz archive: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Could not list tar.gz archive: {}",
            err.trim().chars().take(240).collect::<String>()
        ));
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    validate_tar_listing_lines(&listing)
}

fn expand_targz(archive: &Path, dest: &Path) -> Result<(), String> {
    validate_targz_archive_entries(archive)?;
    if dest.exists() {
        let _ = fs::remove_dir_all(dest);
    }
    fs::create_dir_all(dest).map_err(|e| format!("Could not create extraction folder: {e}"))?;

    let mut cmd = std::process::Command::new(tar_bin_path());
    cmd.env("LC_ALL", "C.UTF-8")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    crate::platform::apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_dir_all(dest);
        format!("Could not extract tar.gz archive: {e}")
    })?;
    if !out.status.success() {
        let _ = fs::remove_dir_all(dest);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Could not unpack tar.gz: {}",
            err.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(())
}

fn expand_archive(archive: &Path, dest: &Path, kind: ArchiveKind) -> Result<(), String> {
    match kind {
        ArchiveKind::Zip => expand_zip(archive, dest),
        ArchiveKind::TarGz => expand_targz(archive, dest),
    }
}

fn is_macos_app_bundle(dir: &Path) -> bool {
    is_macos_app_dir_path(dir)
        && dir
            .join("Contents")
            .join("MacOS")
            .join("prime-agent-desktop")
            .is_file()
}

fn is_linux_appdir(dir: &Path) -> bool {
    dir.join("AppRun").is_file()
        && dir
            .join("usr")
            .join("bin")
            .join("prime-agent-desktop")
            .is_file()
}

fn is_valid_staged_bundle(dir: &Path, target: UpdateTarget) -> bool {
    match target {
        UpdateTarget::WindowsX64 => dir.join("prime-agent-desktop.exe").is_file(),
        UpdateTarget::MacosArm64 | UpdateTarget::MacosX64 => {
            is_macos_app_bundle(dir) || dir.join("prime-agent-desktop").is_file()
        }
        UpdateTarget::LinuxX64 | UpdateTarget::LinuxArm64 => {
            is_linux_appdir(dir) || dir.join("prime-agent-desktop").is_file()
        }
    }
}

fn find_macos_app_in_dir(dir: &Path) -> Option<PathBuf> {
    let preferred = dir.join("Prime Agent Desktop.app");
    if is_macos_app_bundle(&preferred) {
        return Some(preferred);
    }
    let mut apps: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && is_macos_app_bundle(p))
        .collect();
    apps.sort();
    apps.into_iter().next()
}

/// Locate the extracted bundle root for a specific `UpdateTarget`:
/// - Windows: directory containing `prime-agent-desktop.exe`.
/// - macOS: `Prime Agent Desktop.app` (containing `Contents/MacOS/prime-agent-desktop`), else flat `prime-agent-desktop`.
/// - Linux: AppDir (`AppRun` + `usr/bin/prime-agent-desktop`), else flat `prime-agent-desktop`.
pub fn locate_extracted_bundle_root_for(extract_dir: &Path, target: UpdateTarget) -> Result<PathBuf, String> {
    match target {
        UpdateTarget::WindowsX64 => {
            let exe = target.executable_name();
            if extract_dir.join(exe).is_file() {
                return Ok(extract_dir.to_path_buf());
            }
            if let Ok(rd) = fs::read_dir(extract_dir) {
                let mut subdirs: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir() && p.join(exe).is_file())
                    .collect();
                subdirs.sort();
                if let Some(first) = subdirs.into_iter().next() {
                    return Ok(first);
                }
            }
            Err(format!("The downloaded archive does not contain {exe}"))
        }
        UpdateTarget::MacosArm64 | UpdateTarget::MacosX64 => {
            if is_macos_app_bundle(extract_dir) {
                return Ok(extract_dir.to_path_buf());
            }
            if let Some(app) = find_macos_app_in_dir(extract_dir) {
                return Ok(app);
            }
            if let Ok(rd) = fs::read_dir(extract_dir) {
                let mut subdirs: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                subdirs.sort();
                for sub in &subdirs {
                    if let Some(app) = find_macos_app_in_dir(sub) {
                        return Ok(app);
                    }
                }
                if extract_dir.join("prime-agent-desktop").is_file() {
                    return Ok(extract_dir.to_path_buf());
                }
                for sub in subdirs {
                    if sub.join("prime-agent-desktop").is_file() {
                        return Ok(sub);
                    }
                }
            } else if extract_dir.join("prime-agent-desktop").is_file() {
                return Ok(extract_dir.to_path_buf());
            }
            Err("The downloaded archive does not contain Prime Agent Desktop.app or prime-agent-desktop".to_string())
        }
        UpdateTarget::LinuxX64 | UpdateTarget::LinuxArm64 => {
            if is_linux_appdir(extract_dir) {
                return Ok(extract_dir.to_path_buf());
            }
            if let Ok(rd) = fs::read_dir(extract_dir) {
                let mut subdirs: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                subdirs.sort();
                for sub in &subdirs {
                    if is_linux_appdir(sub) {
                        return Ok(sub.clone());
                    }
                }
                if extract_dir.join("prime-agent-desktop").is_file() {
                    return Ok(extract_dir.to_path_buf());
                }
                for sub in subdirs {
                    if sub.join("prime-agent-desktop").is_file() {
                        return Ok(sub);
                    }
                }
            } else if extract_dir.join("prime-agent-desktop").is_file() {
                return Ok(extract_dir.to_path_buf());
            }
            Err("The downloaded archive does not contain prime-agent-desktop".to_string())
        }
    }
}

/// Locate the extracted bundle root for the current runtime target.
pub fn locate_extracted_bundle_root(extract_dir: &Path) -> Result<PathBuf, String> {
    locate_extracted_bundle_root_for(extract_dir, current_update_target()?)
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
// Apply-update swap script generation & detached launch (Windows / macOS / Linux)
// ---------------------------------------------------------------------------

#[cfg(any(windows, test))]
fn normalize_cmd_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    // Strip verbatim UNC prefix (`\\?\UNC\...`) BEFORE plain verbatim prefix (`\\?\...`)
    // so UNC shares become `\\server\share` instead of invalid `UNC\server\share`.
    let stripped = if s
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        format!(r"\\{}", &s[8..])
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    };
    // Remove embedded double quotes, NULs, and newlines so paths cannot break out of quoted commands.
    let cleaned = stripped.replace(['"', '\0', '\r', '\n'], "");
    if cleaned.len() > 3 {
        cleaned.trim_end_matches('\\').to_string()
    } else {
        cleaned
    }
}

/// Escape literal `%` characters as `%%` for safe interpolation into Windows `.cmd` batch lines.
#[cfg(any(windows, test))]
fn escape_cmd_batch_value(s: &str) -> String {
    s.replace('%', "%%")
}

/// Encode text as UTF-16LE with BOM (`0xFF 0xFE`), the native Unicode encoding recognized by
/// Windows Script Host (`wscript.exe`) for `.vbs` files regardless of system ANSI code page.
#[cfg(any(windows, test))]
fn encode_utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Build the UTF-16LE-with-BOM `.launch.vbs` helper that spawns the `.cmd` script hidden.
#[cfg(any(windows, test))]
fn build_windows_launcher_vbs_bytes(script_path: &Path) -> Vec<u8> {
    let script_str = normalize_cmd_path(script_path);
    let vbs_body = format!(
        "CreateObject(\"WScript.Shell\").Run \"cmd.exe /d /c \"\"\" & \"{}\" & \"\"\"\", 0, False\r\n",
        script_str
    );
    encode_utf16le_with_bom(&vbs_body)
}

/// Generate the external Windows batch script that performs the swap after GUI exit.
///
/// Uses `chcp 65001 >nul` so UTF-8 paths work under any OEM code page, `tasklist /FI "PID eq ..."`
/// + `find " <pid> "` to detect process exit (works with localized Windows `INFO:` messages too),
/// `robocopy /E` (exit 0..=7 success) and `(goto) 2>nul & del /f /q "%~f0"` self-deletion (avoids
/// cmd.exe "The batch file cannot be found" exit-code-1 quirk).
/// Locate the enclosing `extracted-<version>` staging directory for a staged bundle root,
/// bounded to 3 ancestor hops so cleanup never removes anything outside updater staging.
fn staging_extracted_ancestor(staged_dir: &Path) -> Option<PathBuf> {
    for ancestor in staged_dir.ancestors().take(3) {
        if let Some(name) = ancestor.file_name().and_then(|n| n.to_str()) {
            if name.starts_with("extracted-") {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn build_windows_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    let src = escape_cmd_batch_value(&normalize_cmd_path(staged_dir));
    let dst_raw = normalize_cmd_path(install_dir);
    let dst_trimmed = dst_raw.trim_end_matches('\\');
    let dst = escape_cmd_batch_value(&dst_raw);
    let stage_dir = staging_extracted_ancestor(staged_dir)
        .map(|p| escape_cmd_batch_value(&normalize_cmd_path(&p)))
        .unwrap_or_default();
    let vbs = escape_cmd_batch_value(&format!(r"{dst_trimmed}\Prime Agent Desktop.vbs"));
    let exe = escape_cmd_batch_value(&format!(r"{dst_trimmed}\prime-agent-desktop.exe"));

    let tmpl = r#"@echo off
setlocal
chcp 65001 >nul
title Prime Agent Desktop Update
set "GUI_PID=__PID__"
set "SRC=__SRC__"
set "DST=__DST__"
set "STAGE_DIR=__STAGE_DIR__"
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
if exist "%SRC%\runtime" robocopy "%SRC%\runtime" "%DST%\runtime" /MIR /R:10 /W:1 /NFL /NDL /NJH /NJS >nul
cd /d "__DST__"
if exist "__VBS__" (
  start "" wscript.exe "__VBS__"
) else (
  start "" "__EXE__"
)
if exist "\\?\%SRC%" rmdir /s /q "\\?\%SRC%" 2>nul
if exist "%SRC%" rmdir /s /q "%SRC%" 2>nul
if not "%STAGE_DIR%"=="" if exist "\\?\%STAGE_DIR%" rmdir /s /q "\\?\%STAGE_DIR%" 2>nul
if not "%STAGE_DIR%"=="" if exist "%STAGE_DIR%" rmdir /s /q "%STAGE_DIR%" 2>nul
if exist "%~dpn0.launch.vbs" del /f /q "%~dpn0.launch.vbs"
(goto) 2>nul & del /f /q "%~f0"
exit /b 0

:failed
cd /d "__DST__"
if exist "__VBS__" (
  start "" wscript.exe "__VBS__"
) else (
  start "" "__EXE__"
)
if exist "%~dpn0.launch.vbs" del /f /q "%~dpn0.launch.vbs"
(goto) 2>nul & del /f /q "%~f0"
exit /b 1
"#;
    let script_lf = tmpl
        .replace("__PID__", &gui_pid.to_string())
        .replace("__SRC__", &src)
        .replace("__DST__", &dst)
        .replace("__STAGE_DIR__", &stage_dir)
        .replace("__VBS__", &vbs)
        .replace("__EXE__", &exe);
    script_lf.replace('\n', "\r\n")
}

#[cfg(windows)]
pub fn build_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    build_windows_apply_update_script(gui_pid, staged_dir, install_dir)
}

/// Spawn the Windows batch script detached with no console window using a tiny temporary
/// UTF-16LE-with-BOM WScript helper (`Run("cmd /d /c ""...cmd""", 0, False)`).
#[cfg(windows)]
fn launch_script_detached_hidden(script_path: &Path) -> Result<(), String> {
    let vbs_launcher = script_path.with_extension("launch.vbs");
    let vbs_bytes = build_windows_launcher_vbs_bytes(script_path);
    fs::write(&vbs_launcher, &vbs_bytes)
        .map_err(|e| format!("Could not write launcher helper: {e}"))?;
    let mut cmd = std::process::Command::new("wscript.exe");
    cmd.arg(&vbs_launcher);
    crate::platform::apply_no_window(&mut cmd);
    cmd.spawn()
        .map_err(|e| format!("Could not launch detached updater helper: {e}"))?;
    // The batch script also cleans its launcher .vbs on next staging runs.
    Ok(())
}

/// Escape an arbitrary path safely for POSIX `/bin/sh` single-quoted strings.
#[cfg(any(unix, test))]
fn sh_single_quote(s: &str) -> String {
    let cleaned = s.replace(['\0', '\r', '\n'], "");
    let mut out = String::with_capacity(cleaned.len() + 4);
    out.push('\'');
    for ch in cleaned.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Generate the detached macOS `/bin/sh` script that strips quarantine xattrs, applies an
/// ad-hoc `codesign` signature when unsigned (preventing Apple Silicon AMFI SIGKILL),
/// swaps `Prime Agent Desktop.app` atomically (with cross-device `ditto` fallback & rollback),
/// logs all errors to `~/Library/Logs/prime-agent-desktop/updater.log`, alerts & exits non-zero
/// on failure, relaunches via `open -n`, cleans staging, and self-deletes.
#[cfg(any(target_os = "macos", test))]
pub fn build_macos_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    let src_q = sh_single_quote(&staged_dir.to_string_lossy().trim_end_matches('/'));
    let dst_q = sh_single_quote(&install_dir.to_string_lossy().trim_end_matches('/'));
    let stage_dir_q = staging_extracted_ancestor(staged_dir)
        .map(|p| sh_single_quote(&p.to_string_lossy().trim_end_matches('/')))
        .unwrap_or_else(|| "''".to_string());
    let tmpl = r#"#!/bin/sh
set -u
GUI_PID=__PID__
SRC=__SRC__
DST=__DST__
STAGE_DIR=__STAGE_DIR__
BACKUP="${DST}.old"
STAGE_NEW="${DST}.new"
LOG_DIR="${HOME:-/tmp}/Library/Logs/prime-agent-desktop"
if ! mkdir -p "$LOG_DIR" 2>/dev/null; then
  LOG_DIR="${TMPDIR:-/tmp}"
fi
LOG_FILE="${LOG_DIR%/}/updater.log"
TRIES=0
MAX_TRIES=60

log() {
  printf '[%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null || echo updater)" "$1" >>"$LOG_FILE" 2>/dev/null || true
}

log "Starting macOS update apply: pid=$GUI_PID src=$SRC dst=$DST"

while kill -0 "$GUI_PID" 2>/dev/null; do
  TRIES=$((TRIES + 1))
  if [ "$TRIES" -ge "$MAX_TRIES" ]; then
    log "Timed out waiting for GUI PID $GUI_PID; proceeding with swap"
    break
  fi
  sleep 0.5
done

relaunch_app() {
  case "$DST" in
    *.app)
      open -n "$DST" >>"$LOG_FILE" 2>&1 || open -n -a "$DST" >>"$LOG_FILE" 2>&1 || true
      ;;
    *)
      if [ -x "$DST/prime-agent-desktop" ]; then
        nohup "$DST/prime-agent-desktop" >/dev/null 2>&1 &
      fi
      ;;
  esac
}

# Pre-prepare staged bundle: strip quarantine and apply ad-hoc signature when unsigned
# so Apple Silicon AMFI never SIGKILLs the swapped app bundle.
chmod +x "$SRC/Contents/MacOS/prime-agent-desktop" "$SRC/prime-agent-desktop" 2>/dev/null || true
xattr -dr com.apple.quarantine "$SRC" >>"$LOG_FILE" 2>&1 || true
if command -v codesign >/dev/null 2>&1; then
  if ! codesign --verify --deep --strict "$SRC" >/dev/null 2>&1; then
    codesign --force --deep --sign - "$SRC" >>"$LOG_FILE" 2>&1 || true
  fi
fi

rm -rf "$BACKUP" "$STAGE_NEW" >>"$LOG_FILE" 2>&1 || true

SWAP_OK=0
case "$DST" in
  *.app)
    SRC_DEV=$(stat -f '%d' "$SRC" 2>>"$LOG_FILE" || echo 1)
    DST_PARENT=$(dirname "$DST")
    DST_DEV=$(stat -f '%d' "$DST_PARENT" 2>>"$LOG_FILE" || echo 2)

    if [ "$SRC_DEV" = "$DST_DEV" ]; then
      if mv "$DST" "$BACKUP" >>"$LOG_FILE" 2>&1; then
        if mv "$SRC" "$DST" >>"$LOG_FILE" 2>&1; then
          SWAP_OK=1
        else
          log "Atomic mv SRC->DST failed; rolling back from $BACKUP"
          rm -rf "$DST" >>"$LOG_FILE" 2>&1 || true
          mv "$BACKUP" "$DST" >>"$LOG_FILE" 2>&1 || true
        fi
      else
        log "Failed to move existing bundle $DST to $BACKUP"
      fi
    fi

    if [ "$SWAP_OK" -eq 0 ]; then
      if ditto "$SRC" "$STAGE_NEW" >>"$LOG_FILE" 2>&1; then
        if mv "$DST" "$BACKUP" >>"$LOG_FILE" 2>&1; then
          if mv "$STAGE_NEW" "$DST" >>"$LOG_FILE" 2>&1; then
            SWAP_OK=1
          else
            log "Cross-device mv STAGE_NEW->DST failed; rolling back from $BACKUP"
            rm -rf "$DST" >>"$LOG_FILE" 2>&1 || true
            mv "$BACKUP" "$DST" >>"$LOG_FILE" 2>&1 || true
          fi
        else
          log "Failed to move existing bundle $DST to $BACKUP during ditto swap"
        fi
      else
        log "ditto $SRC -> $STAGE_NEW failed"
      fi
      rm -rf "$STAGE_NEW" >>"$LOG_FILE" 2>&1 || true
    fi
    ;;
  *)
    if ditto "$SRC" "$DST" >>"$LOG_FILE" 2>&1 || cp -a "$SRC/." "$DST/" >>"$LOG_FILE" 2>&1; then
      SWAP_OK=1
    else
      log "Flat bundle copy $SRC -> $DST failed"
    fi
    ;;
esac

if [ "$SWAP_OK" -eq 1 ]; then
  chmod +x "$DST/Contents/MacOS/prime-agent-desktop" "$DST/prime-agent-desktop" 2>/dev/null || true
  xattr -dr com.apple.quarantine "$DST" >>"$LOG_FILE" 2>&1 || true
  if command -v codesign >/dev/null 2>&1; then
    if ! codesign --verify --deep --strict "$DST" >/dev/null 2>&1; then
      codesign --force --deep --sign - "$DST" >>"$LOG_FILE" 2>&1 || true
    fi
  fi
  if [ ! -e "$DST" ]; then
    SWAP_OK=0
    log "Swap verification failed: $DST missing after swap; attempting rollback"
    if [ -e "$BACKUP" ]; then
      mv "$BACKUP" "$DST" >>"$LOG_FILE" 2>&1 || true
    fi
  fi
fi

if [ "$SWAP_OK" -eq 1 ]; then
  log "Update swap succeeded; cleaning up staging and relaunching"
  rm -rf "$BACKUP" "$SRC" >>"$LOG_FILE" 2>&1 || true
  if [ -n "$STAGE_DIR" ] && [ "$STAGE_DIR" != "$DST" ]; then
    rm -rf "$STAGE_DIR" >>"$LOG_FILE" 2>&1 || true
  fi
  relaunch_app
  rm -f "$0" 2>/dev/null || true
  exit 0
fi

log "ERROR: Update swap failed; restored previous version if available. See $LOG_FILE"
if command -v osascript >/dev/null 2>&1; then
  osascript -e 'display alert "Prime Agent Desktop Update Failed" message "Could not replace the application bundle. Check updater.log for details, or move the app to ~/Applications and retry." as critical giving up after 15' >/dev/null 2>&1 || true
fi
relaunch_app
rm -f "$0" 2>/dev/null || true
exit 1
"#;
    tmpl.replace("__PID__", &gui_pid.to_string())
        .replace("__SRC__", &src_q)
        .replace("__DST__", &dst_q)
        .replace("__STAGE_DIR__", &stage_dir_q)
}

#[cfg(target_os = "macos")]
pub fn build_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    build_macos_apply_update_script(gui_pid, staged_dir, install_dir)
}

/// Generate the detached Linux `/bin/sh` script that waits for GUI exit, moves the running
/// binary aside to avoid `ETXTBSY`, copies staged files preserving executable bits via `cp -a`,
/// relaunches detached via `nohup`, cleans staging, and self-deletes.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub fn build_linux_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    let src_q = sh_single_quote(&staged_dir.to_string_lossy().trim_end_matches('/'));
    let dst_q = sh_single_quote(&install_dir.to_string_lossy().trim_end_matches('/'));
    let tmpl = r#"#!/bin/sh
set -u
GUI_PID=__PID__
SRC=__SRC__
DST=__DST__
TRIES=0
MAX_TRIES=60

while kill -0 "$GUI_PID" 2>/dev/null; do
  TRIES=$((TRIES + 1))
  if [ "$TRIES" -ge "$MAX_TRIES" ]; then
    break
  fi
  sleep 0.5
done

if [ -f "$SRC/AppRun" ] || [ -f "$DST/AppRun" ]; then
  LAUNCH_BIN="$DST/AppRun"
  RUNNING_BIN="$DST/usr/bin/prime-agent-desktop"
else
  LAUNCH_BIN="$DST/prime-agent-desktop"
  RUNNING_BIN="$DST/prime-agent-desktop"
fi

if [ -f "$RUNNING_BIN" ]; then
  mv -f "$RUNNING_BIN" "${RUNNING_BIN}.old" 2>/dev/null || true
fi

if cp -a "$SRC/." "$DST/" 2>/dev/null; then
  rm -f "${RUNNING_BIN}.old" 2>/dev/null || true
  chmod +x "$LAUNCH_BIN" "$RUNNING_BIN" 2>/dev/null || true
  rm -rf "$SRC" 2>/dev/null || true
else
  if [ ! -f "$RUNNING_BIN" ] && [ -f "${RUNNING_BIN}.old" ]; then
    mv -f "${RUNNING_BIN}.old" "$RUNNING_BIN" 2>/dev/null || true
  fi
fi

nohup "$LAUNCH_BIN" >/dev/null 2>&1 &
rm -f "$0" 2>/dev/null || true
exit 0
"#;
    tmpl.replace("__PID__", &gui_pid.to_string())
        .replace("__SRC__", &src_q)
        .replace("__DST__", &dst_q)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn build_apply_update_script(gui_pid: u32, staged_dir: &Path, install_dir: &Path) -> String {
    build_linux_apply_update_script(gui_pid, staged_dir, install_dir)
}

#[cfg(unix)]
fn launch_script_detached_hidden(script_path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(script_path, fs::Permissions::from_mode(0o700));
    let quoted = sh_single_quote(&script_path.to_string_lossy());
    let launch_cmd = format!("nohup /bin/sh {quoted} >/dev/null 2>&1 &");
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", &launch_cmd])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not launch detached updater script: {e}"))
}

#[cfg(all(not(windows), not(unix)))]
pub fn build_apply_update_script(_gui_pid: u32, _staged_dir: &Path, _install_dir: &Path) -> String {
    String::new()
}

#[cfg(all(not(windows), not(unix)))]
fn launch_script_detached_hidden(_script_path: &Path) -> Result<(), String> {
    Err("In-app auto-update apply script is unsupported on this target".to_string())
}

/// Launch the staged update and exit the GUI so files are replaced cleanly.
/// Only called from the explicit `Restart & Update` button.
/// Atomically claim the `Installing` state if not already installing, returning
/// `(prepared_dir, version)`. Returns `None` if an install is already in progress so
/// rapid double-clicks (e.g. banner + Settings) never launch concurrent swap scripts.
fn try_begin_install() -> Option<(Option<PathBuf>, String)> {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    if matches!(g.status, UpdateStatus::Installing { .. }) {
        return None;
    }
    let version = g.status_version_for_install();
    let prepared = g.prepared_dir.clone();
    g.status = UpdateStatus::Installing {
        version: version.clone(),
    };
    Some((prepared, version))
}

pub fn apply_prepared_update_and_restart(cx: &mut App) {
    let Some((prepared, version)) = try_begin_install() else {
        cx.refresh_windows();
        return;
    };
    let target = match current_update_target() {
        Ok(t) => t,
        Err(e) => {
            set_install_error(e);
            cx.refresh_windows();
            return;
        }
    };

    let Some(staged_dir) = prepared.filter(|d| is_valid_staged_bundle(d, target)) else {
        set_install_error("The staged update is no longer available on disk. Please download it again.".to_string());
        cx.refresh_windows();
        return;
    };

    let install_dir = match install_dir_for_update() {
        Ok(d) => d,
        Err(e) => {
            set_install_error(e);
            cx.refresh_windows();
            return;
        }
    };

    let script = build_apply_update_script(std::process::id(), &staged_dir, &install_dir);
    let script_ext = if cfg!(windows) { "cmd" } else { "sh" };
    let script_path = staging_root().join(format!(
        "apply-update-{}.{}",
        sanitize_version_for_path(&version),
        script_ext
    ));
    if let Err(e) = fs::write(&script_path, script.as_bytes()).map_err(|e| format!("Could not write update script: {e}")) {
        set_install_error(e);
        cx.refresh_windows();
        return;
    }

    // Stop all active bridge reconnect loops and terminate bridge-spawned gui-host children
    // without touching MAIN_APP (calling MAIN_APP.update here would double-lease PrimeAgentApp
    // if invoked from a view listener).
    crate::bridge_state::shutdown_bridge_children();

    if let Err(e) = launch_script_detached_hidden(&script_path) {
        let _ = fs::remove_file(&script_path);
        set_install_error(e);
        cx.refresh_windows();
        return;
    }

    // Ask GPUI to close its windows gracefully, with a hard exit watchdog so the
    // GUI PID releases the executable within ~1.2s.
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

fn resolve_release_metadata_for_target<F1, F2, F3>(
    target: UpdateTarget,
    prefer_appdir: bool,
    fetch_latest_json: F1,
    fetch_github_api: F2,
    fetch_redirect_url: F3,
) -> Result<LatestReleaseInfo, String>
where
    F1: FnOnce() -> Result<String, String>,
    F2: FnOnce() -> Result<String, String>,
    F3: FnOnce() -> Result<String, String>,
{
    // Channel 1: fixed-name latest.json attached to the GitHub release.
    if let Ok(body) = fetch_latest_json() {
        if !body.trim().is_empty() {
            match parse_latest_json_outcome_for_target(&body, target) {
                ManifestParseOutcome::Found(info) => return Ok(info),
                ManifestParseOutcome::TargetNotPublished(msg) => return Err(msg),
                ManifestParseOutcome::FallbackEligible(_) => {}
            }
        }
    }
    // Channel 2: GitHub Releases API fallback (works when latest.json is absent).
    if let Ok(body) = fetch_github_api() {
        if !body.trim().is_empty() {
            match parse_github_release_latest_outcome_for_target_ex(&body, target, prefer_appdir) {
                ManifestParseOutcome::Found(info) => return Ok(info),
                ManifestParseOutcome::TargetNotPublished(msg) => return Err(msg),
                ManifestParseOutcome::FallbackEligible(_) => {}
            }
        }
    }

    // Channel 3: rate-limit-free redirect resolution of /releases/latest.
    // Unauthenticated api.github.com allows only 60 req/hr per public IP (observed
    // returning HTTP 403 on shared networks). The HTML release redirect never
    // consumes REST API quota, and github.com asset URLs are also exempt.
    let effective = fetch_redirect_url()?;
    let tag = tag_from_release_redirect_url(&effective)
        .ok_or_else(|| "Could not determine the latest release tag".to_string())?;
    release_info_for_tag_and_target(&tag, target)
}

fn fetch_release_metadata() -> Result<LatestReleaseInfo, String> {
    let target = current_update_target()?;
    let prefer_appdir = is_current_exe_linux_appdir();
    resolve_release_metadata_for_target(
        target,
        prefer_appdir,
        || curl_fetch_text(LATEST_MANIFEST_URL, 20),
        || curl_fetch_text(GITHUB_LATEST_API_URL, 20),
        || curl_effective_url("https://github.com/nkanf-dev/prime-agent-desktop/releases/latest", 20),
    )
}

fn curl_effective_url(url: &str, max_time_secs: u64) -> Result<String, String> {
    let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = std::process::Command::new(curl_path());
    cmd.args([
        "-sL",
        "-o",
        null_sink,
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
    crate::platform::apply_no_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("Could not run curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("Redirect lookup failed (curl exit {})", out.status.code().unwrap_or(-1)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn apply_check_result(info: LatestReleaseInfo, auto_download: bool) -> Option<LatestReleaseInfo> {
    let cur = current_version_string().to_string();
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    // Read `DOWNLOAD_IN_FLIGHT` *inside* `shared()` lock to eliminate TOCTOU races with
    // `run_download_worker_claimed` clearing the flag while updating final status under this lock.
    let dl_in_flight = DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst);
    if is_newer_version(&cur, &info.version) {
        g.current_release = Some(info.clone());
        // Keep already-downloaded or actively downloading/installing build intact.
        let keep_existing_staged = dl_in_flight
            || match &g.status {
                UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. } => true,
                UpdateStatus::DownloadedReady { version: ready_ver } => !is_newer_version(ready_ver, &info.version),
                _ => false,
            };
        if dl_in_flight {
            if !matches!(
                g.status,
                UpdateStatus::Downloading { .. }
                    | UpdateStatus::DownloadedReady { .. }
                    | UpdateStatus::Installing { .. }
            ) {
                // Reconcile status back to Downloading so the banner never gets stuck showing a
                // dead "Download Now" button while a background download is actively running.
                g.status = UpdateStatus::Downloading {
                    version: info.version.clone(),
                };
            }
        } else if !keep_existing_staged {
            g.status = UpdateStatus::Available {
                version: info.version.clone(),
                notes: info.notes.clone(),
            };
        }
        let start_dl = auto_download && !keep_existing_staged && !dl_in_flight;
        if start_dl {
            return Some(info);
        }
    } else if dl_in_flight {
        if !matches!(
            g.status,
            UpdateStatus::Downloading { .. }
                | UpdateStatus::DownloadedReady { .. }
                | UpdateStatus::Installing { .. }
        ) {
            let ver = g
                .current_release
                .as_ref()
                .map(|r| r.version.clone())
                .unwrap_or_else(|| info.version.clone());
            g.status = UpdateStatus::Downloading { version: ver };
        }
    } else {
        // Only mark UpToDate if there is no active download/install or staged update still pending.
        if !matches!(
            g.status,
            UpdateStatus::DownloadedReady { .. } | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        ) {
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
    if CHECK_IN_FLIGHT.load(Ordering::SeqCst)
        || DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst)
        || matches!(current_update_status(), UpdateStatus::Installing { .. })
    {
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
            let mut check_guard = AtomicFlagResetGuard::new(Some(&CHECK_IN_FLIGHT), InFlightKind::Check);
            let res = fetch_release_metadata();
            let next_download = match res {
                Ok(info) => {
                    let auto_dl = auto_download_updates_enabled();
                    let to_dl = apply_check_result(info, auto_dl);
                    check_guard.complete();
                    to_dl
                }
                Err(e) => {
                    set_status(UpdateStatus::Error(e));
                    check_guard.complete();
                    None
                }
            };
            if let Some(to_download) = next_download {
                // Automatically start background download to stage the update.
                run_download_worker(to_download);
            }
        })
    {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
        if !matches!(
            g.status,
            UpdateStatus::Downloading { .. }
                | UpdateStatus::DownloadedReady { .. }
                | UpdateStatus::Installing { .. }
        ) {
            g.status = UpdateStatus::Error(format!("Could not start update check thread: {e}"));
        }
    }
}

fn run_download_worker(release: LatestReleaseInfo) {
    if DOWNLOAD_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        reconcile_in_flight_download_status(Some(&release.version));
        return;
    }
    run_download_worker_claimed(release);
}

fn run_download_worker_claimed(release: LatestReleaseInfo) {
    let mut dl_guard = AtomicFlagResetGuard::new(Some(&DOWNLOAD_IN_FLIGHT), InFlightKind::Download);
    set_status(UpdateStatus::Downloading {
        version: release.version.clone(),
    });

    let ver = release.version.clone();
    let res = (|| -> Result<PathBuf, String> {
        let target = current_update_target()?;
        // Verify install location (and macOS `.app` bundle + parent) is writable BEFORE
        // downloading ~150MB so non-writable / Homebrew / dev builds fail fast.
        let _ = install_dir_for_update()?;
        let kind = archive_kind_for_url(&release.url, target);
        let root = staging_root();
        fs::create_dir_all(&root).map_err(|e| format!("Cannot create update cache directory: {e}"))?;
        let safe_ver = sanitize_version_for_path(&ver);
        let ext = match kind {
            ArchiveKind::Zip => "zip",
            ArchiveKind::TarGz => "tar.gz",
        };
        let archive_path = root.join(format!("{safe_ver}.{ext}"));
        let extract_dir = root.join(format!("extracted-{safe_ver}"));
        curl_download_to(&release.url, &archive_path, 600)?;
        if let Err(e) = verify_sha256(&archive_path, release.sha256.as_deref()) {
            let _ = fs::remove_file(&archive_path);
            return Err(e);
        }
        if let Err(e) = expand_archive(&archive_path, &extract_dir, kind) {
            let _ = fs::remove_file(&archive_path);
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(e);
        }
        let bundle_root = match locate_extracted_bundle_root_for(&extract_dir, target) {
            Ok(root_dir) => root_dir,
            Err(e) => {
                let _ = fs::remove_file(&archive_path);
                let _ = fs::remove_dir_all(&extract_dir);
                return Err(e);
            }
        };
        // Remove the downloaded archive after successful extraction to conserve disk space.
        let _ = fs::remove_file(&archive_path);
        Ok(bundle_root)
    })();

    // Update final status BEFORE releasing `DOWNLOAD_IN_FLIGHT`, all while holding `shared()`,
    // so neither `reconcile_in_flight_download_status` nor `apply_check_result` nor a second
    // download worker can observe a stale flag/status pair.
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    match res {
        Ok(bundle_root) => {
            g.prepared_dir = Some(bundle_root);
            if !matches!(g.status, UpdateStatus::Installing { .. }) {
                g.status = UpdateStatus::DownloadedReady { version: ver };
            }
        }
        Err(e) => {
            if !matches!(g.status, UpdateStatus::Installing { .. }) {
                g.status = UpdateStatus::Error(e);
            }
        }
    }
    dl_guard.complete();
}

fn reconcile_in_flight_download_status(fallback_version: Option<&str>) {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    // Re-check `DOWNLOAD_IN_FLIGHT` inside `shared()` lock so we never overwrite a freshly
    // completed `Error` or `DownloadedReady` status back into `Downloading` after the worker exits.
    if !DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst) {
        return;
    }
    if matches!(
        g.status,
        UpdateStatus::Downloading { .. } | UpdateStatus::DownloadedReady { .. } | UpdateStatus::Installing { .. }
    ) {
        return;
    }
    let version = fallback_version
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .or_else(|| g.current_release.as_ref().map(|r| r.version.clone()))
        .or_else(|| match &g.status {
            UpdateStatus::Available { version, .. } => Some(version.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "latest".to_string());
    g.status = UpdateStatus::Downloading { version };
}

fn start_download_for_release(release: LatestReleaseInfo) {
    if DOWNLOAD_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        reconcile_in_flight_download_status(Some(&release.version));
        return;
    }
    // Transition status synchronously before spawning the worker so clicks on
    // "Download Now" / "Download update" update the UI immediately on the next frame.
    {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        if matches!(g.status, UpdateStatus::Installing { .. }) {
            DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
            return;
        }
        g.current_release = Some(release.clone());
        g.status = UpdateStatus::Downloading {
            version: release.version.clone(),
        };
    }
    if let Err(e) = std::thread::Builder::new()
        .name("pa-updater-download".into())
        .spawn(move || run_download_worker_claimed(release))
    {
        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
        DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
        g.status = UpdateStatus::Error(format!("Could not start update download thread: {e}"));
    }
}

/// Download and prepare an update for `version` in the background (non-blocking).
/// It transitions to `DownloadedReady` and waits for the user's `Restart & Update`
/// click so the GUI is never killed while the user is working.
pub fn download_and_install_update(version: String, cx: &mut gpui_kit::App) {
    if DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst) {
        reconcile_in_flight_download_status(Some(&version));
        cx.refresh_windows();
        return;
    }
    let (status, cached) = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        (
            g.status.clone(),
            g.current_release.clone().filter(|r| r.version == version || version.is_empty()),
        )
    };
    if matches!(status, UpdateStatus::Installing { .. }) {
        cx.refresh_windows();
        return;
    }
    if let Some(release) = cached {
        start_download_for_release(release);
        cx.refresh_windows();
        return;
    }

    // Metadata not cached yet (e.g. direct call); fetch in background first.
    set_status(UpdateStatus::Checking);
    cx.refresh_windows();
    if let Err(e) = std::thread::Builder::new()
        .name("pa-updater-fetch-then-dl".into())
        .spawn(move || {
            let mut fetch_guard = AtomicFlagResetGuard::new(None, InFlightKind::Check);
            match fetch_release_metadata() {
                Ok(info) => {
                    {
                        let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                        g.current_release = Some(info.clone());
                        fetch_guard.complete();
                    }
                    run_download_worker(info);
                }
                Err(e) => {
                    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                    if !matches!(
                        g.status,
                        UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
                    ) {
                        g.status = UpdateStatus::Error(e);
                    }
                    fetch_guard.complete();
                }
            }
        })
    {
        set_install_error(format!("Could not start update download thread: {e}"));
        cx.refresh_windows();
    }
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
    let (status, release) = {
        let g = shared().lock().unwrap_or_else(|e| e.into_inner());
        (g.status.clone(), g.current_release.clone())
    };
    if matches!(status, UpdateStatus::DownloadedReady { .. } | UpdateStatus::Installing { .. }) {
        cx.refresh_windows();
        return;
    }
    if DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst) {
        reconcile_in_flight_download_status(release.as_ref().map(|r| r.version.as_str()));
        cx.refresh_windows();
        return;
    }
    if let Some(rel) = release {
        start_download_for_release(rel);
        cx.refresh_windows();
    } else {
        download_and_install_update(String::new(), cx);
    }
}

/// Render a slim, non-modal banner below the title bar (learnharness style).
pub fn render_update_banner(p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> Option<AnyElement> {
    let (status, _rel) = banner_snapshot()?;
    let weak_app = cx.entity().downgrade();
    let (msg, btn_label, btn_kind): (String, Option<String>, u8) = match &status {
        UpdateStatus::Available { version, .. } => (
            if auto_download_updates_enabled() {
                format!("Version {version} is available. It downloads in the background, or update now.")
            } else {
                format!("Version {version} is available to download.")
            },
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
        .flex_shrink_0()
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
        let weak_btn = weak_app.clone();
        let btn = if is_ready {
            btn.on_click(move |_, _, cx| {
                let weak_btn = weak_btn.clone();
                cx.defer(move |app_cx| {
                    restart_and_update_now(app_cx);
                    let _ = weak_btn.update(app_cx, |_, acx| acx.notify());
                });
            })
        } else {
            btn.on_click(move |_, _, cx| {
                let weak_btn = weak_btn.clone();
                cx.defer(move |app_cx| {
                    download_available_update_now(app_cx);
                    let _ = weak_btn.update(app_cx, |_, acx| acx.notify());
                });
            })
        };
        actions = actions.child(btn);
    }

    let weak_dismiss = weak_app.clone();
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
            let weak_dismiss = weak_dismiss.clone();
            cx.defer(move |app_cx| {
                let _ = weak_dismiss.update(app_cx, |_, acx| acx.notify());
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
    let _ = crate::platform::open_url(url);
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

    let id_dbg = id.to_string();
    let mut d = div()
        .id(SharedString::from(id.to_string()))
        .debug_selector(move || id_dbg.clone())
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
    let exe_dir = std::env::current_exe()
        .ok()
        .map(|exe| crate::platform::app_bundle_root(&exe).display().to_string())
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
                                .child(format!("Rust + GPUI native rendering (no Electron)  |  Platform: {}", crate::platform::os_arch_display())),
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
                .child(format!("Daemon socket: {}", crate::platform::default_desktop_daemon_socket())),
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
            cx.notify();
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
                        cx.notify();
                    })),
            );
        }
        UpdateStatus::DownloadedReady { version } => {
            let v = version.clone();
            let weak_restart = cx.entity().downgrade();
            buttons_row = buttons_row.child(
                action_button(
                    "pa-about-restart-update",
                    &format!("Restart & Update to {v}"),
                    "arrow-up-right",
                    true,
                    true,
                    p,
                )
                .on_click(move |_, _, cx| {
                    let weak_restart = weak_restart.clone();
                    cx.defer(move |app_cx| {
                        restart_and_update_now(app_cx);
                        let _ = weak_restart.update(app_cx, |_, acx| acx.notify());
                    });
                }),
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
        let info = parse_latest_json_for_target(raw, UpdateTarget::WindowsX64).expect("valid legacy latest.json for Windows");
        assert_eq!(info.version, "0.9.8-desktop-2");
        assert_eq!(info.tag, "0.9.8-desktop-2");
        assert!(info.url.ends_with("prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"));
        assert_eq!(info.sha256.as_deref(), Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"));
        assert!(info.notes.contains("Faster startup"));

        // Legacy Windows-only manifest must NEVER feed a Windows zip to macOS or Linux.
        for unix_target in [
            UpdateTarget::MacosArm64,
            UpdateTarget::MacosX64,
            UpdateTarget::LinuxX64,
            UpdateTarget::LinuxArm64,
        ] {
            let err = parse_latest_json_for_target(raw, unix_target)
                .expect_err("legacy Windows-only manifest must reject non-Windows targets");
            assert!(
                err.contains(unix_target.manifest_key()),
                "error should mention target key {}: {err}",
                unix_target.manifest_key()
            );
        }

        let minimal = r#"{"tag":"0.9.8-desktop-3","url":"https://example.com/a.zip"}"#;
        let info2 = parse_latest_json_for_target(minimal, UpdateTarget::WindowsX64).expect("minimal with tag fallback");
        assert_eq!(info2.version, "0.9.8-desktop-3");
        assert!(info2.sha256.is_none());

        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2"}"#, UpdateTarget::WindowsX64).is_err());
        assert!(parse_latest_json_for_target("not json", UpdateTarget::WindowsX64).is_err());
    }

    #[test]
    fn latest_manifest_multi_platform_and_aliases() {
        let win_sha = "1111111111111111111111111111111111111111111111111111111111111111";
        let mac_arm_sha = "2222222222222222222222222222222222222222222222222222222222222222";
        let mac_x64_sha = "3333333333333333333333333333333333333333333333333333333333333333";
        let lin_x64_sha = "4444444444444444444444444444444444444444444444444444444444444444";
        let lin_arm_sha = "5555555555555555555555555555555555555555555555555555555555555555";
        let multi = format!(
            r#"{{
                "version": "0.9.8-desktop-5",
                "tag": "v0.9.8-desktop-5",
                "url": "https://example.com/fallback-win.zip",
                "sha256": "{win_sha}",
                "platforms": {{
                    "windows-x86_64": {{ "url": "https://example.com/win-x64.zip", "sha256": "{win_sha}", "format": "zip" }},
                    "macos-aarch64": {{ "url": "https://example.com/macos-arm64.tar.gz", "sha256": "{mac_arm_sha}", "format": "tar.gz" }},
                    "macos-x86_64": {{ "url": "https://example.com/macos-x64.tar.gz", "sha256": "{mac_x64_sha}", "format": "tar.gz" }},
                    "linux-x86_64": {{ "url": "https://example.com/linux-x64.tar.gz", "sha256": "{lin_x64_sha}", "format": "tar.gz" }},
                    "linux-aarch64": {{ "url": "https://example.com/linux-arm64.tar.gz", "sha256": "{lin_arm_sha}", "format": "tar.gz" }}
                }}
            }}"#
        );

        let w = parse_latest_json_for_target(&multi, UpdateTarget::WindowsX64).unwrap();
        assert_eq!(w.url, "https://example.com/win-x64.zip");
        assert_eq!(w.sha256.as_deref(), Some(win_sha));

        let ma = parse_latest_json_for_target(&multi, UpdateTarget::MacosArm64).unwrap();
        assert_eq!(ma.url, "https://example.com/macos-arm64.tar.gz");
        assert_eq!(ma.sha256.as_deref(), Some(mac_arm_sha));

        let mx = parse_latest_json_for_target(&multi, UpdateTarget::MacosX64).unwrap();
        assert_eq!(mx.url, "https://example.com/macos-x64.tar.gz");
        assert_eq!(mx.sha256.as_deref(), Some(mac_x64_sha));

        let lx = parse_latest_json_for_target(&multi, UpdateTarget::LinuxX64).unwrap();
        assert_eq!(lx.url, "https://example.com/linux-x64.tar.gz");
        assert_eq!(lx.sha256.as_deref(), Some(lin_x64_sha));

        let la = parse_latest_json_for_target(&multi, UpdateTarget::LinuxArm64).unwrap();
        assert_eq!(la.url, "https://example.com/linux-arm64.tar.gz");
        assert_eq!(la.sha256.as_deref(), Some(lin_arm_sha));

        // Alias matching (`win-x64`, `darwin-arm64`, `macos-x64`, `linux-x64`, `linux-arm64`)
        let aliased = format!(
            r#"{{
                "version": "0.9.8-desktop-6",
                "platforms": {{
                    "win-x64": {{ "url": "https://example.com/a-win.zip", "sha256": "{win_sha}" }},
                    "darwin-arm64": {{ "url": "https://example.com/a-mac-arm.tar.gz", "sha256": "{mac_arm_sha}" }},
                    "macos-x64": {{ "url": "https://example.com/a-mac-x64.tar.gz" }},
                    "linux-x64": {{ "url": "https://example.com/a-lin-x64.tar.gz" }},
                    "linux-arm64": {{ "url": "https://example.com/a-lin-arm64.tar.gz" }}
                }}
            }}"#
        );
        assert_eq!(parse_latest_json_for_target(&aliased, UpdateTarget::WindowsX64).unwrap().url, "https://example.com/a-win.zip");
        assert_eq!(parse_latest_json_for_target(&aliased, UpdateTarget::MacosArm64).unwrap().url, "https://example.com/a-mac-arm.tar.gz");
        assert_eq!(parse_latest_json_for_target(&aliased, UpdateTarget::MacosX64).unwrap().url, "https://example.com/a-mac-x64.tar.gz");
        assert_eq!(parse_latest_json_for_target(&aliased, UpdateTarget::LinuxX64).unwrap().url, "https://example.com/a-lin-x64.tar.gz");
        assert_eq!(parse_latest_json_for_target(&aliased, UpdateTarget::LinuxArm64).unwrap().url, "https://example.com/a-lin-arm64.tar.gz");

        // Also ensure parse_latest_json works for current host when target is present.
        if UpdateTarget::current().is_some() {
            assert!(parse_latest_json(&multi).is_ok());
        }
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
                    }},
                    {{
                        "name": "prime-agent-desktop-0.9.8-desktop-2-macos-arm64.tar.gz",
                        "browser_download_url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-macos-arm64.tar.gz"
                    }},
                    {{
                        "name": "prime-agent-desktop-0.9.8-desktop-2-linux-x64-AppDir.tar.gz",
                        "browser_download_url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-linux-x64-AppDir.tar.gz"
                    }},
                    {{
                        "name": "prime-agent-desktop-0.9.8-desktop-2-linux-x64.tar.gz",
                        "browser_download_url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-linux-x64.tar.gz"
                    }}
                ]
            }}"###
        );
        let win = parse_github_release_latest_for_target(&raw, UpdateTarget::WindowsX64).expect("win asset");
        assert_eq!(win.version, "0.9.8-desktop-2");
        assert_eq!(win.tag, "0.9.8-desktop-2");
        assert_eq!(
            win.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"
        );
        assert_eq!(win.sha256.as_deref(), Some(sha64.as_str()));
        assert!(win.notes.contains("Faster rendering"));

        let mac = parse_github_release_latest_for_target(&raw, UpdateTarget::MacosArm64).expect("mac asset");
        assert!(mac.url.ends_with("prime-agent-desktop-0.9.8-desktop-2-macos-arm64.tar.gz"));

        let lin = parse_github_release_latest_for_target(&raw, UpdateTarget::LinuxX64).expect("linux non-appdir asset");
        assert!(lin.url.ends_with("prime-agent-desktop-0.9.8-desktop-2-linux-x64.tar.gz"));

        let lin_appdir = parse_github_release_latest_for_target_ex(&raw, UpdateTarget::LinuxX64, true).expect("linux appdir asset");
        assert!(lin_appdir.url.ends_with("prime-agent-desktop-0.9.8-desktop-2-linux-x64-AppDir.tar.gz"));

        // Release that has assets for other platforms but not LinuxArm64 must error instead of guessing.
        assert!(parse_github_release_latest_for_target(&raw, UpdateTarget::LinuxArm64).is_err());

        // Missing asset list falls back to canonical download URL for tag and target.
        let no_assets = r#"{"tag_name":"v0.9.8-desktop-5","assets":[]}"#;
        let info3 = parse_github_release_latest_for_target(no_assets, UpdateTarget::WindowsX64).expect("fallback url");
        assert_eq!(info3.version, "0.9.8-desktop-5");
        assert_eq!(
            info3.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/v0.9.8-desktop-5/prime-agent-desktop-0.9.8-desktop-5-win-x64.zip"
        );
        let mac_fb = parse_github_release_latest_for_target(no_assets, UpdateTarget::MacosArm64).expect("mac fallback");
        assert!(mac_fb.url.ends_with("prime-agent-desktop-0.9.8-desktop-5-macos-arm64.tar.gz"));
    }

    #[cfg(windows)]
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
        assert!(s.contains(r#"if exist "%SRC%\runtime" robocopy "%SRC%\runtime" "%DST%\runtime" /MIR"#));
        assert!(s.contains(r#"set "STAGE_DIR=C:\Users\test\AppData\Local\Temp\pa-desktop-update\extracted-0.9.8-desktop-2""#));
        assert!(s.contains(r#"if exist "%~dpn0.launch.vbs" del /f /q "%~dpn0.launch.vbs""#));
        assert!(s.contains(r#"(goto) 2>nul & del /f /q "%~f0""#));
        let stripped = s.replace("\r\n", "");
        assert!(!stripped.contains('\n') && !stripped.contains('\r'), "must use CRLF only");
    }

    #[test]
    fn macos_and_linux_apply_update_script_content() {
        let mac_src = Path::new("/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/Prime Agent Desktop.app");
        let mac_dst = Path::new("/Users/alice's mac/Applications/Prime Agent Desktop.app");
        let mac_s = build_macos_apply_update_script(12345, mac_src, mac_dst);
        assert!(mac_s.starts_with("#!/bin/sh\n"));
        assert!(mac_s.contains("GUI_PID=12345"));
        assert!(mac_s.contains("kill -0 \"$GUI_PID\""));
        assert!(mac_s.contains("SRC='/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/Prime Agent Desktop.app'"));
        assert!(mac_s.contains("DST='/Users/alice'\\''s mac/Applications/Prime Agent Desktop.app'"));
        assert!(mac_s.contains("mv \"$DST\" \"$BACKUP\""));
        assert!(mac_s.contains("ditto \"$SRC\" \"$STAGE_NEW\""));
        assert!(mac_s.contains("xattr -dr com.apple.quarantine \"$DST\""));
        assert!(mac_s.contains("open -n \"$DST\""));
        assert!(mac_s.contains("rm -f \"$0\""));

        let lin_src = Path::new("/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/prime-agent-desktop-linux-x64");
        let lin_dst = Path::new("/home/alice/My Apps/prime-agent-desktop");
        let lin_s = build_linux_apply_update_script(54321, lin_src, lin_dst);
        assert!(lin_s.starts_with("#!/bin/sh\n"));
        assert!(lin_s.contains("GUI_PID=54321"));
        assert!(lin_s.contains("kill -0 \"$GUI_PID\""));
        assert!(lin_s.contains("SRC='/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/prime-agent-desktop-linux-x64'"));
        assert!(lin_s.contains("DST='/home/alice/My Apps/prime-agent-desktop'"));
        assert!(lin_s.contains("cp -a \"$SRC/.\" \"$DST/\""));
        assert!(lin_s.contains("nohup \"$LAUNCH_BIN\" >/dev/null 2>&1 &"));
        assert!(lin_s.contains("rm -f \"$0\""));
    }

    #[test]
    fn extract_root_supports_all_platform_layouts() {
        let base = std::env::temp_dir().join(format!("pa-updater-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // Windows Layout A: root-level files.
        let win_flat = base.join("win-flat");
        fs::create_dir_all(&win_flat).unwrap();
        fs::write(win_flat.join("prime-agent-desktop.exe"), b"exe").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&win_flat, UpdateTarget::WindowsX64).unwrap(), win_flat);

        // Windows Layout B: nested top-level folder (pack-portable.mjs).
        let win_nested = base.join("win-nested");
        let win_inner = win_nested.join("prime-agent-desktop-0.9.8-desktop-2-win-x64");
        fs::create_dir_all(&win_inner).unwrap();
        fs::write(win_inner.join("prime-agent-desktop.exe"), b"exe").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&win_nested, UpdateTarget::WindowsX64).unwrap(), win_inner);

        // macOS Layout A: `.app` directly under extract dir.
        let mac_root = base.join("mac-app");
        let mac_app = mac_root.join("Prime Agent Desktop.app");
        fs::create_dir_all(mac_app.join("Contents").join("MacOS")).unwrap();
        fs::write(mac_app.join("Contents").join("MacOS").join("prime-agent-desktop"), b"macho").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&mac_root, UpdateTarget::MacosArm64).unwrap(), mac_app);

        // macOS Layout B: nested inside release folder.
        let mac_nested = base.join("mac-nested");
        let mac_nested_app = mac_nested.join("prime-agent-desktop-0.9.8-macos-arm64").join("Prime Agent Desktop.app");
        fs::create_dir_all(mac_nested_app.join("Contents").join("MacOS")).unwrap();
        fs::write(mac_nested_app.join("Contents").join("MacOS").join("prime-agent-desktop"), b"macho").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&mac_nested, UpdateTarget::MacosArm64).unwrap(), mac_nested_app);

        // macOS Layout C: flat binary.
        let mac_flat = base.join("mac-flat");
        fs::create_dir_all(&mac_flat).unwrap();
        fs::write(mac_flat.join("prime-agent-desktop"), b"macho").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&mac_flat, UpdateTarget::MacosArm64).unwrap(), mac_flat);

        // Linux Layout A: AppDir.
        let lin_appdir_parent = base.join("lin-appdir-parent");
        let lin_appdir = lin_appdir_parent.join("PrimeAgentDesktop.AppDir");
        fs::create_dir_all(lin_appdir.join("usr").join("bin")).unwrap();
        fs::write(lin_appdir.join("AppRun"), b"#!/bin/sh").unwrap();
        fs::write(lin_appdir.join("usr").join("bin").join("prime-agent-desktop"), b"elf").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&lin_appdir_parent, UpdateTarget::LinuxX64).unwrap(), lin_appdir);

        // Linux Layout B: flat dir & nested dir.
        let lin_nested = base.join("lin-nested");
        let lin_inner = lin_nested.join("prime-agent-desktop-0.9.8-linux-x64");
        fs::create_dir_all(&lin_inner).unwrap();
        fs::write(lin_inner.join("prime-agent-desktop"), b"elf").unwrap();
        assert_eq!(locate_extracted_bundle_root_for(&lin_nested, UpdateTarget::LinuxX64).unwrap(), lin_inner);

        // Invalid layout rejects for all targets.
        let bad = base.join("bad");
        fs::create_dir_all(&bad).unwrap();
        for target in [UpdateTarget::WindowsX64, UpdateTarget::MacosArm64, UpdateTarget::LinuxX64] {
            assert!(locate_extracted_bundle_root_for(&bad, target).is_err());
        }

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

        let win = release_info_for_tag_and_target("0.9.8-desktop-2", UpdateTarget::WindowsX64).unwrap();
        assert_eq!(win.version, "0.9.8-desktop-2");
        assert_eq!(
            win.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-win-x64.zip"
        );

        let mac = release_info_for_tag_and_target("0.9.8-desktop-2", UpdateTarget::MacosArm64).unwrap();
        assert_eq!(
            mac.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-macos-arm64.tar.gz"
        );

        let lin = release_info_for_tag_and_target("0.9.8-desktop-2", UpdateTarget::LinuxX64).unwrap();
        assert_eq!(
            lin.url,
            "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-2/prime-agent-desktop-0.9.8-desktop-2-linux-x64.tar.gz"
        );
    }

    #[test]
    fn pure_rust_sha256_nist_vectors_and_streaming_file() {
        // Official NIST FIPS 180-4 SHA-256 test vectors
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_bytes(b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
        // 1,000,000 repetitions of 'a' (also exercises >64 KiB streaming buffer in compute_sha256)
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_bytes(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        let tmp = std::env::temp_dir().join(format!("pa-sha256-test-{}.bin", std::process::id()));
        fs::write(&tmp, &million_a).unwrap();
        assert_eq!(
            compute_sha256(&tmp).unwrap(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn is_dev_build_dir_cross_platform() {
        assert!(is_dev_build_dir(Path::new(r"C:\dev\prime-agent\packages\desktop\target\debug")));
        assert!(is_dev_build_dir(Path::new(r"C:\dev\prime-agent\packages\desktop\target\release")));
        assert!(is_dev_build_dir(Path::new("/Users/dev/prime-agent/packages/desktop/target/debug")));
        assert!(is_dev_build_dir(Path::new("/home/dev/prime-agent/packages/desktop/target/release")));
        assert!(!is_dev_build_dir(Path::new(r"C:\Users\me\AppData\Local\Programs\Prime Agent Desktop")));
        assert!(!is_dev_build_dir(Path::new("/Applications/Prime Agent Desktop.app")));
        assert!(!is_dev_build_dir(Path::new("/home/me/.local/opt/prime-agent-desktop")));
    }

    #[test]
    fn validate_tar_listing_lines_security_and_formats() {
        // Clean GNU tar listing (macOS .app with spaces + internal relative symlink)
        let gnu_ok = "\
drwxr-xr-x runner/docker         0 2026-12-30 12:00 Prime Agent Desktop.app/
drwxr-xr-x runner/docker         0 2026-12-30 12:00 Prime Agent Desktop.app/Contents/MacOS/
-rwxr-xr-x runner/docker  12345678 2026-12-30 12:00 Prime Agent Desktop.app/Contents/MacOS/prime-agent-desktop
lrwxr-xr-x runner/docker         0 2026-12-30 12:00 Prime Agent Desktop.app/Contents/Frameworks/Foo.framework/Versions/Current -> A
lrwxr-xr-x runner/docker         0 2026-12-30 12:00 Prime Agent Desktop.app/Contents/MacOS/libfoo.dylib -> ../Frameworks/libfoo.dylib
";
        assert_eq!(validate_tar_listing_lines(gnu_ok).unwrap(), 5);

        // Clean BSD tar listing (macOS bsdtar with spaces + Linux leading `./`)
        let bsd_ok = "\
drwxr-xr-x  0 staff  staff      0 Dec 30 12:00 ./
drwxr-xr-x  0 staff  staff      0 Dec 30 12:00 ./Prime Agent Desktop.app/
-rwxr-xr-x  0 staff  staff  98765 Dec 30  2026 ./Prime Agent Desktop.app/Contents/MacOS/prime-agent-desktop
";
        assert_eq!(validate_tar_listing_lines(bsd_ok).unwrap(), 3);

        // Reject path traversal
        assert!(validate_tar_listing_lines("-rw-r--r-- 0/0 10 2026-12-30 12:00 ../escape.txt\n").is_err());
        assert!(validate_tar_listing_lines("-rw-r--r-- 0/0 10 2026-12-30 12:00 app/../../evil\n").is_err());
        // Reject absolute path
        assert!(validate_tar_listing_lines("-rw-r--r-- 0/0 10 2026-12-30 12:00 /etc/passwd\n").is_err());
        // Reject absolute symlink
        assert!(validate_tar_listing_lines("lrwxrwxrwx 0/0 0 2026-12-30 12:00 app/link -> /etc/passwd\n").is_err());
        // Reject relative escaping symlink
        assert!(validate_tar_listing_lines("lrwxrwxrwx 0/0 0 2026-12-30 12:00 app/link -> ../../etc/passwd\n").is_err());
        // Reject hardlink
        assert!(validate_tar_listing_lines("hrw-r--r-- 0/0 0 2026-12-30 12:00 a/b link to /etc/passwd\n").is_err());
        // Reject char/block/fifo special devices
        assert!(validate_tar_listing_lines("crw-r--r-- 0/0 1,3 2026-12-30 12:00 dev/null\n").is_err());
        assert!(validate_tar_listing_lines("prw-r--r-- 0/0 0 2026-12-30 12:00 pipe\n").is_err());
        // Reject empty archive
        assert!(validate_tar_listing_lines("").is_err());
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
        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2","url":"http://evil.com/a.zip"}"#, UpdateTarget::WindowsX64).is_err());
        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2","url":"-o/tmp/pwn"}"#, UpdateTarget::WindowsX64).is_err());
        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2","url":"https://example.com/a.zip","sha256":"not-hex"}"#, UpdateTarget::WindowsX64).is_err());
        assert!(parse_latest_json_for_target(r#"{"version":"vv0.9.8-desktop-2","url":"https://example.com/a.zip"}"#, UpdateTarget::WindowsX64).is_err());
        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2","platforms":{"macos-aarch64":{"url":"http://evil.com/a.tar.gz"}}}"#, UpdateTarget::MacosArm64).is_err());
        assert!(parse_latest_json_for_target(r#"{"version":"0.9.8-desktop-2","platforms":{"linux-x86_64":{"url":"https://example.com/a.tar.gz","sha256":"zzzz"}}}"#, UpdateTarget::LinuxX64).is_err());
    }

    #[test]
    fn macos_apply_update_script_hardening_codesign_logging_and_cleanup() {
        let mac_src = Path::new("/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/Prime Agent Desktop.app");
        let mac_dst = Path::new("/Applications/Prime Agent Desktop.app");
        let s = build_macos_apply_update_script(4242, mac_src, mac_dst);

        assert!(s.contains("xattr -dr com.apple.quarantine \"$SRC\""));
        assert!(s.contains("codesign --force --deep --sign - \"$SRC\""));
        assert!(s.contains("xattr -dr com.apple.quarantine \"$DST\""));
        assert!(s.contains("codesign --force --deep --sign - \"$DST\""));
        assert!(s.contains("updater.log"));
        assert!(s.contains(">>\"$LOG_FILE\" 2>&1"));
        assert!(!s.contains("mv \"$DST\" \"$BACKUP\" 2>/dev/null"));
        assert!(!s.contains("ditto \"$SRC\" \"$STAGE_NEW\" 2>/dev/null"));
        assert!(s.contains("STAGE_DIR='/tmp/pa-desktop-update/extracted-0.9.8-desktop-5'"));
        assert!(s.contains("rm -rf \"$STAGE_DIR\""));
        assert!(s.contains("osascript -e"));
        assert!(s.contains("exit 1"));
    }

    #[test]
    fn latest_json_intentional_platform_omission_stops_fallback_before_channel3() {
        let manifest = r#"{
            "version": "0.9.8-desktop-6",
            "tag": "0.9.8-desktop-6",
            "platforms": {
                "windows-x86_64": { "url": "https://example.com/win-x64.zip" },
                "macos-aarch64": { "url": "https://example.com/macos-arm64.tar.gz" }
            }
        }"#;

        let mut ch2_called = false;
        let mut ch3_called = false;
        let err = resolve_release_metadata_for_target(
            UpdateTarget::MacosX64,
            false,
            || Ok(manifest.to_string()),
            || {
                ch2_called = true;
                Err("ch2 should not run".to_string())
            },
            || {
                ch3_called = true;
                Ok("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/0.9.8-desktop-6".to_string())
            },
        )
        .expect_err("omitted target in multi-platform latest.json must fail without fabricating 404 URL");
        assert!(err.contains("macos-x86_64"), "unexpected error: {err}");
        assert!(!ch2_called, "Channel 2 must NOT run when Channel 1 authoritatively omitted target");
        assert!(!ch3_called, "Channel 3 must NOT fabricate a URL when Channel 1 authoritatively omitted target");

        // Also verify WindowsX64 omitted from a multi-platform manifest without legacy top-level url.
        let mac_only = r#"{
            "version": "0.9.8-desktop-6",
            "platforms": {
                "macos-aarch64": { "url": "https://example.com/macos-arm64.tar.gz" }
            }
        }"#;
        let mut ch3_win_called = false;
        let win_err = resolve_release_metadata_for_target(
            UpdateTarget::WindowsX64,
            false,
            || Ok(mac_only.to_string()),
            || Err("should not run".to_string()),
            || {
                ch3_win_called = true;
                Ok("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/0.9.8-desktop-6".to_string())
            },
        )
        .expect_err("Windows omitted from multi-platform manifest without top-level url must fail cleanly");
        assert!(win_err.contains("windows-x86_64"), "unexpected error: {win_err}");
        assert!(!ch3_win_called);

        // When Channel 1 fails with a network/parse error, Channel 3 still works cleanly.
        let fallback_ok = resolve_release_metadata_for_target(
            UpdateTarget::MacosArm64,
            false,
            || Err("network timeout".to_string()),
            || Err("HTTP 403 rate limit".to_string()),
            || Ok("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/0.9.8-desktop-6".to_string()),
        )
        .expect("transient Channel 1/2 errors must still fall through to Channel 3");
        assert_eq!(fallback_ok.version, "0.9.8-desktop-6");
        assert!(fallback_ok.url.ends_with("macos-arm64.tar.gz"));

        // Channel 2 authoritative omission (other archive assets present) also stops before Channel 3.
        let gh_win_only = r#"{
            "tag_name": "0.9.8-desktop-6",
            "assets": [
                {"name": "prime-agent-desktop-0.9.8-desktop-6-win-x64.zip", "browser_download_url": "https://example.com/win.zip"}
            ]
        }"#;
        let mut ch3_after_ch2 = false;
        let gh_err = resolve_release_metadata_for_target(
            UpdateTarget::MacosX64,
            false,
            || Err("404".to_string()),
            || Ok(gh_win_only.to_string()),
            || {
                ch3_after_ch2 = true;
                Ok("https://github.com/nkanf-dev/prime-agent-desktop/releases/tag/0.9.8-desktop-6".to_string())
            },
        )
        .expect_err("Channel 2 with other-platform assets must not fall through to Channel 3");
        assert!(gh_err.contains("macos-x86_64"), "unexpected error: {gh_err}");
        assert!(!ch3_after_ch2);
    }

    #[test]
    fn check_install_dir_writable_validates_writable_dir_and_macos_app_bundle() {
        let base = std::env::temp_dir().join(format!("pa-updater-writable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let app = base.join("Prime Agent Desktop.app");
        fs::create_dir_all(app.join("Contents")).unwrap();

        assert!(check_install_dir_writable(&base).is_ok());
        assert!(check_install_dir_writable(&app).is_ok());

        // Non-existent parent for a `.app` fails with helpful guidance.
        let missing_app = base.join("no-such-parent").join("Prime Agent Desktop.app");
        let err = check_install_dir_writable(&missing_app).expect_err("missing parent must fail");
        assert!(err.contains("brew upgrade --cask") || err.contains("~/Applications"), "err: {err}");

        assert_eq!(
            staging_extracted_ancestor(Path::new("/tmp/pa-desktop-update/extracted-0.9.8-desktop-5/Prime Agent Desktop.app")),
            Some(PathBuf::from("/tmp/pa-desktop-update/extracted-0.9.8-desktop-5"))
        );
        assert_eq!(
            staging_extracted_ancestor(Path::new("/custom/stage/Prime Agent Desktop.app")),
            None
        );

        let _ = fs::remove_dir_all(&base);
    }

    static TEST_UPDATER_STATE_LOCK: Mutex<()> = Mutex::new(());

    struct TestUpdaterStateReset;
    impl Drop for TestUpdaterStateReset {
        fn drop(&mut self) {
            CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
            DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Idle;
            g.current_release = None;
            g.prepared_dir = None;
        }
    }

    #[cfg(windows)]
    #[test]
    fn apply_update_script_includes_extended_path_staging_cleanup() {
        let staged = Path::new(r"C:\Users\test\AppData\Local\Temp\pa-desktop-update\extracted-0.9.8-desktop-6\prime-agent-desktop-0.9.8-desktop-6-win-x64");
        let install = Path::new(r"C:\Users\test\AppData\Local\Programs\Prime Agent Desktop");
        let s = build_apply_update_script(12345, staged, install);
        assert!(s.contains(r#"if exist "\\?\%SRC%" rmdir /s /q "\\?\%SRC%""#));
        assert!(s.contains(r#"if not "%STAGE_DIR%"=="" if exist "\\?\%STAGE_DIR%" rmdir /s /q "\\?\%STAGE_DIR%""#));
    }

    #[test]
    fn in_flight_download_is_never_clobbered_to_stuck_available() {
        let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = TestUpdaterStateReset;

        let rel = LatestReleaseInfo {
            version: "99.9.9-desktop-9".to_string(),
            tag: "99.9.9-desktop-9".to_string(),
            url: "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/99.9.9-desktop-9/prime-agent-desktop-99.9.9-desktop-9-win-x64.zip".to_string(),
            sha256: None,
            published_at: None,
            notes: "test".to_string(),
        };

        DOWNLOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.current_release = Some(rel.clone());
            g.status = UpdateStatus::Downloading { version: rel.version.clone() };
        }

        // Background check transitions must never clobber an active download.
        set_status(UpdateStatus::Checking);
        assert_eq!(
            current_update_status(),
            UpdateStatus::Downloading { version: rel.version.clone() }
        );

        // Even if status somehow drifted to Available while DOWNLOAD_IN_FLIGHT is true,
        // apply_check_result and start_download_for_release both reconcile it back to Downloading.
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Available {
                version: rel.version.clone(),
                notes: String::new(),
            };
        }
        assert!(apply_check_result(rel.clone(), true).is_none());
        assert_eq!(
            current_update_status(),
            UpdateStatus::Downloading { version: rel.version.clone() }
        );

        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Available {
                version: rel.version.clone(),
                notes: String::new(),
            };
        }
        start_download_for_release(rel.clone());
        assert_eq!(
            current_update_status(),
            UpdateStatus::Downloading { version: rel.version.clone() }
        );
    }

    #[test]
    fn set_install_error_surfaces_failure_from_downloaded_ready() {
        let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = TestUpdaterStateReset;

        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::DownloadedReady {
                version: "99.9.9-desktop-9".to_string(),
            };
        }
        // Background check errors stay suppressed while a staged update is ready.
        set_status(UpdateStatus::Error("transient check error".to_string()));
        assert!(matches!(current_update_status(), UpdateStatus::DownloadedReady { .. }));

        // User-triggered install errors must surface unconditionally.
        set_install_error("staged dir missing".to_string());
        assert_eq!(
            current_update_status(),
            UpdateStatus::Error("staged dir missing".to_string())
        );
    }

    #[test]
    fn updater_bug1_and_bug2_state_machine_races_and_panic_recovery() {
        let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = TestUpdaterStateReset;

        let rel = LatestReleaseInfo {
            version: "99.9.9-desktop-9".to_string(),
            tag: "99.9.9-desktop-9".to_string(),
            url: "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/99.9.9-desktop-9/prime-agent-desktop-99.9.9-desktop-9-win-x64.zip".to_string(),
            sha256: None,
            published_at: None,
            notes: "test".to_string(),
        };

        // BUG-1(a): apply_check_result must never clobber DownloadedReady back into Downloading,
        // even if DOWNLOAD_IN_FLIGHT happens to be observed true concurrently.
        DOWNLOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::DownloadedReady {
                version: rel.version.clone(),
            };
        }
        assert!(apply_check_result(rel.clone(), true).is_none());
        assert_eq!(
            current_update_status(),
            UpdateStatus::DownloadedReady {
                version: rel.version.clone()
            }
        );

        // BUG-1(b): reconcile_in_flight_download_status re-checks DOWNLOAD_IN_FLIGHT under lock,
        // so once the download thread has exited with Error, reconciliation cannot wedge status back to Downloading.
        DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Error("network error".to_string());
        }
        reconcile_in_flight_download_status(Some(&rel.version));
        assert_eq!(
            current_update_status(),
            UpdateStatus::Error("network error".to_string())
        );

        // BUG-2: Background check Error / UpToDate must never clobber Downloading or Installing.
        DOWNLOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Downloading {
                version: rel.version.clone(),
            };
        }
        set_status(UpdateStatus::Error("transient check timeout".to_string()));
        set_status(UpdateStatus::UpToDate);
        assert_eq!(
            current_update_status(),
            UpdateStatus::Downloading {
                version: rel.version.clone()
            }
        );

        DOWNLOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Installing {
                version: rel.version.clone(),
            };
        }
        set_status(UpdateStatus::Error("check failed during install".to_string()));
        set_status(UpdateStatus::Downloading {
            version: rel.version.clone(),
        });
        assert_eq!(
            current_update_status(),
            UpdateStatus::Installing {
                version: rel.version.clone()
            }
        );

        // BUG-1(c): Panicking download/check workers holding AtomicFlagResetGuard reset both
        // the atomic flag and stuck in-flight status so the UI never wedges permanently.
        DOWNLOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Downloading {
                version: rel.version.clone(),
            };
        }
        let dl_panic = std::thread::spawn(|| {
            let _g = AtomicFlagResetGuard::new(Some(&DOWNLOAD_IN_FLIGHT), InFlightKind::Download);
            panic!("simulated download panic");
        })
        .join();
        assert!(dl_panic.is_err());
        assert!(!DOWNLOAD_IN_FLIGHT.load(Ordering::SeqCst));
        assert!(matches!(current_update_status(), UpdateStatus::Error(_)));

        CHECK_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Checking;
        }
        let chk_panic = std::thread::spawn(|| {
            let _g = AtomicFlagResetGuard::new(Some(&CHECK_IN_FLIGHT), InFlightKind::Check);
            panic!("simulated check panic");
        })
        .join();
        assert!(chk_panic.is_err());
        assert!(!CHECK_IN_FLIGHT.load(Ordering::SeqCst));
        assert!(matches!(current_update_status(), UpdateStatus::Error(_)));

        // Also cover pa-updater-fetch-then-dl guard (flag = None).
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.status = UpdateStatus::Checking;
        }
        let fetch_panic = std::thread::spawn(|| {
            let _g = AtomicFlagResetGuard::new(None, InFlightKind::Check);
            panic!("simulated fetch-then-dl panic");
        })
        .join();
        assert!(fetch_panic.is_err());
        assert!(matches!(current_update_status(), UpdateStatus::Error(_)));
    }

    #[test]
    fn try_begin_install_blocks_reentrant_calls() {
        let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = TestUpdaterStateReset;

        let staged = PathBuf::from("/tmp/staged-bundle");
        {
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            g.prepared_dir = Some(staged.clone());
            g.status = UpdateStatus::DownloadedReady {
                version: "99.9.9-desktop-9".to_string(),
            };
        }

        let first = try_begin_install().expect("first install claim must succeed");
        assert_eq!(first.0, Some(staged));
        assert_eq!(first.1, "99.9.9-desktop-9");
        assert_eq!(
            current_update_status(),
            UpdateStatus::Installing {
                version: "99.9.9-desktop-9".to_string()
            }
        );

        // Concurrent/duplicate Restart & Update clicks must be ignored while Installing.
        assert!(try_begin_install().is_none());
        assert_eq!(
            current_update_status(),
            UpdateStatus::Installing {
                version: "99.9.9-desktop-9".to_string()
            }
        );
    }

    #[test]
    fn windows_updater_handles_unicode_unc_and_percent_paths() {
        // Verbatim UNC prefix must be stripped before plain verbatim prefix.
        assert_eq!(
            normalize_cmd_path(Path::new(r"\\?\UNC\fileserver\share\Prime Agent\")),
            r"\\fileserver\share\Prime Agent"
        );
        assert_eq!(
            normalize_cmd_path(Path::new(r"\\?\unc\fileserver\share\dir")),
            r"\\fileserver\share\dir"
        );
        assert_eq!(
            normalize_cmd_path(Path::new(r"\\?\C:\Users\张三\100%App\")),
            r"C:\Users\张三\100%App"
        );
        assert_eq!(
            normalize_cmd_path(Path::new("C:/Users/张三/\"bad\"\r\nApp")),
            r"C:\Users\张三\badApp"
        );

        let staged = Path::new(r"\\?\C:\Users\张三\AppData\Local\Temp\pa-desktop-update\extracted-0.9.8-desktop-8\prime-agent-desktop-win-x64");
        let install = Path::new(r"\\?\UNC\fileserver\100%Apps\张三\Prime Agent Desktop");
        let script = build_windows_apply_update_script(4242, staged, install);
        assert!(
            script.starts_with("@echo off\r\nsetlocal\r\nchcp 65001 >nul\r\n"),
            "Windows update .cmd must switch to UTF-8 codepage 65001: {script}"
        );
        assert!(
            script.contains(r#"set "DST=\\fileserver\100%%Apps\张三\Prime Agent Desktop""#),
            "UNC prefix and literal % must be normalized/escaped safely: {script}"
        );
        assert!(
            script.contains(r#"set "SRC=C:\Users\张三\AppData\Local\Temp\pa-desktop-update\extracted-0.9.8-desktop-8\prime-agent-desktop-win-x64""#),
            "Non-ASCII SRC path must be preserved verbatim: {script}"
        );
        assert!(
            script.contains(r#"if exist "\\fileserver\100%%Apps\张三\Prime Agent Desktop\Prime Agent Desktop.vbs""#),
            "VBS path must preserve UNC, Unicode, and %% escaping: {script}"
        );
        let stripped = script.replace("\r\n", "");
        assert!(!stripped.contains('\n') && !stripped.contains('\r'), "must use CRLF only");

        // .launch.vbs must be UTF-16LE with BOM so wscript.exe never suffers ANSI mojibake.
        let cmd_path = Path::new(r"\\?\C:\Users\张三\AppData\Local\Temp\pa-desktop-update\apply-update-0.9.8.cmd");
        let vbs_bytes = build_windows_launcher_vbs_bytes(cmd_path);
        assert!(vbs_bytes.starts_with(&[0xFF, 0xFE]), "must start with UTF-16LE BOM");
        assert_eq!((vbs_bytes.len() - 2) % 2, 0);
        let utf16_units: Vec<u16> = vbs_bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let decoded = String::from_utf16(&utf16_units).expect("valid UTF-16LE");
        assert!(
            decoded.contains(r#"C:\Users\张三\AppData\Local\Temp\pa-desktop-update\apply-update-0.9.8.cmd"#),
            "decoded VBS launcher must preserve Unicode path without verbatim prefix: {decoded}"
        );
    }

    #[test]
    fn linux_appimage_env_is_detected_and_fails_fast_with_clear_guidance() {
        let fake_mount_exe = Path::new("/tmp/.mount_PrimeA1234/usr/bin/prime-agent-desktop");
        let err = resolve_install_dir_with_appimage(
            fake_mount_exe,
            Some("/home/alice/Applications/PrimeAgentDesktop.AppImage"),
        )
        .expect_err("AppImage runtime must fail fast with AppImage guidance");
        assert!(
            err.contains("AppImage") && err.contains("PrimeAgentDesktop.AppImage"),
            "unexpected AppImage error: {err}"
        );

        // Blank/absent APPIMAGE must continue resolving normal writable directories.
        let tmp = std::env::temp_dir().join(format!("pa-appimage-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let exe = tmp.join("prime-agent-desktop");
        fs::write(&exe, b"bin").unwrap();
        let resolved = resolve_install_dir_with_appimage(&exe, Some("   ")).unwrap();
        assert_eq!(resolved, tmp);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tar_listing_accepts_non_ascii_utf8_and_c_locale_octal_escapes_while_blocking_traversal() {
        // Direct UTF-8 listing (from LC_ALL=C.UTF-8)
        let utf8_listing = "-rw-r--r--  0 0      0           5 Jan  1  1970 App/Resources/中文-笔记.txt\n";
        assert_eq!(validate_tar_listing_lines(utf8_listing).unwrap(), 1);

        // BSD/GNU tar C-locale octal-escaped UTF-8 (`中文` = \344\270\255\346\226\207)
        let octal_listing = "-rw-r--r--  0 0      0           5 Jan  1  1970 App/Resources/\\344\\270\\255\\346\\226\\207.txt\n";
        assert_eq!(validate_tar_listing_lines(octal_listing).unwrap(), 1);

        // Symlink with octal-escaped UTF-8 target within archive root
        let octal_symlink = "lrwxr-xr-x  0 0      0           0 Jan  1  1970 App/Resources/link -> \\344\\270\\255\\346\\226\\207.txt\n";
        assert_eq!(validate_tar_listing_lines(octal_symlink).unwrap(), 1);

        // Must STILL reject literal backslashes (`\\` or bare `\`), ASCII octal obfuscation (`\056` = `.`), and invalid UTF-8 (`\377`)
        let literal_backslash = "-rw-r--r--  0 0      0           5 Jan  1  1970 App\\\\evil.txt\n";
        assert!(validate_tar_listing_lines(literal_backslash).is_err());

        let ascii_octal_traversal = "-rw-r--r--  0 0      0           5 Jan  1  1970 \\056\\056/evil.txt\n";
        assert!(validate_tar_listing_lines(ascii_octal_traversal).is_err());

        let invalid_utf8_octal = "-rw-r--r--  0 0      0           5 Jan  1  1970 App/\\377.txt\n";
        assert!(validate_tar_listing_lines(invalid_utf8_octal).is_err());

        // End-to-end check on Unix using the system `tar` binary with a real non-ASCII entry.
        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir().join(format!("pa-tar-utf8-test-{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let src_dir = tmp.join("App").join("Resources");
            fs::create_dir_all(&src_dir).unwrap();
            fs::write(src_dir.join("中文-笔记.txt"), b"hello").unwrap();
            let tgz = tmp.join("non-ascii.tar.gz");
            let status = std::process::Command::new(tar_bin_path())
                .arg("-czf")
                .arg(&tgz)
                .arg("-C")
                .arg(&tmp)
                .arg("App")
                .status()
                .expect("spawn tar");
            assert!(status.success(), "tar create failed");
            let count = validate_targz_archive_entries(&tgz).expect("non-ASCII tar.gz must validate cleanly");
            assert!(count >= 3, "expected at least 3 entries, got {count}");
            let _ = fs::remove_dir_all(&tmp);
        }
    }

    #[cfg(feature = "test-support")]
    mod gpui_updater_tests {
        use super::*;
        use gpui_kit::{px, size, Modifiers, MouseButton, TestAppContext};

        fn setup_gpui(cx: &mut TestAppContext) {
            cx.update(|cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(cx);
                crate::register_test_assets(cx);
                gpui_kit::init(cx);
                crate::bind_global_keys(cx);
                let _ = crate::i18n::set_locale("en");
            });
        }

        #[gpui_kit::test]
        fn restart_and_update_inside_app_lease_and_about_button_click_never_double_leases(cx: &mut TestAppContext) {
            let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _reset = TestUpdaterStateReset;
            setup_gpui(cx);

            let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
            wcx.simulate_resize(size(px(1200.), px(800.)));

            {
                let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                g.prepared_dir = Some(std::env::temp_dir().join("pa-nonexistent-staged-dir-999999"));
                g.status = UpdateStatus::DownloadedReady {
                    version: "99.9.9-desktop-9".to_string(),
                };
            }

            // 1. Direct call inside an active `PrimeAgentApp` update lease (the exact condition
            //    that previously panicked at gpui entity_map.rs:192).
            app_ent.update(wcx, |_app, cx| {
                restart_and_update_now(cx);
            });
            match current_update_status() {
                UpdateStatus::Error(msg) => assert!(
                    msg.contains("no longer available") || msg.contains("target"),
                    "unexpected error message: {msg}"
                ),
                other => panic!("expected install error to surface cleanly, got {other:?}"),
            }

            // 2. Real GPUI click on the rendered Settings > About "Restart & Update" button.
            {
                let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                g.prepared_dir = Some(std::env::temp_dir().join("pa-nonexistent-staged-dir-999999"));
                g.status = UpdateStatus::DownloadedReady {
                    version: "99.9.9-desktop-9".to_string(),
                };
            }
            app_ent.update(wcx, |app, cx| {
                app.settings_open = true;
                app.settings.open_tab = 7;
                cx.notify();
            });
            wcx.refresh().unwrap();
            let btn_bounds = wcx
                .debug_bounds("pa-about-restart-update")
                .expect("Settings > About Restart & Update button must render");
            let pt = btn_bounds.center();
            wcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
            wcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
            wcx.refresh().unwrap();

            match current_update_status() {
                UpdateStatus::Error(msg) => assert!(
                    msg.contains("no longer available") || msg.contains("target"),
                    "unexpected error after clicking About button: {msg}"
                ),
                other => panic!("expected install error after clicking About Restart & Update, got {other:?}"),
            }
        }

        #[gpui_kit::test]
        fn banner_download_now_click_reconciles_in_flight_download_and_updates_ui(cx: &mut TestAppContext) {
            let _guard = TEST_UPDATER_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _reset = TestUpdaterStateReset;
            setup_gpui(cx);

            let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
            wcx.simulate_resize(size(px(1200.), px(800.)));

            let rel = LatestReleaseInfo {
                version: "99.9.9-desktop-9".to_string(),
                tag: "99.9.9-desktop-9".to_string(),
                url: "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/99.9.9-desktop-9/prime-agent-desktop-99.9.9-desktop-9-win-x64.zip".to_string(),
                sha256: None,
                published_at: None,
                notes: "test".to_string(),
            };

            // Simulate the exact stuck state: Available banner rendered while DOWNLOAD_IN_FLIGHT=true.
            DOWNLOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
            {
                let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                g.current_release = Some(rel.clone());
                g.status = UpdateStatus::Available {
                    version: rel.version.clone(),
                    notes: String::new(),
                };
            }
            app_ent.update(wcx, |_app, cx| cx.notify());
            wcx.refresh().unwrap();

            // Real GPUI click on the rendered top banner "Download Now" button!
            let dl_bounds = wcx
                .debug_bounds("update-banner-download")
                .expect("top update banner Download Now button must render");
            let pt = dl_bounds.center();
            wcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
            wcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
            wcx.refresh().unwrap();

            assert_eq!(
                current_update_status(),
                UpdateStatus::Downloading { version: rel.version.clone() }
            );
            assert!(
                wcx.debug_bounds("update-banner-download").is_none(),
                "Download Now button must disappear once status reconciles to Downloading"
            );

            // Also verify check_for_updates_now does not clobber Downloading back to Checking.
            wcx.update(|_w, app_cx| {
                check_for_updates_now(true, app_cx);
            });
            assert_eq!(
                current_update_status(),
                UpdateStatus::Downloading { version: rel.version.clone() }
            );
            assert!(!CHECK_IN_FLIGHT.load(Ordering::SeqCst));
        }
    }
}
