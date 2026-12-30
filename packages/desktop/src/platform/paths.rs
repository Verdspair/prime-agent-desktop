//! Canonical cross-platform path, directory, binary, and IPC endpoint resolution.
//!
//! Aligns 1:1 with `packages/gui-host` (Section 4.2 of the cross-platform contract)
//! and `packages/coding-agent/src/modes/daemon/daemon-socket.ts` while preserving
//! 100% backward compatibility on Windows.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
}

pub fn current_os() -> TargetOs {
    #[cfg(target_os = "windows")]
    {
        TargetOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        TargetOs::MacOs
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        TargetOs::Linux
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_non_empty_with<F: Fn(&str) -> Option<String>>(env_get: &F, key: &str) -> Option<String> {
    env_get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn is_posix_abs(p: &str) -> bool {
    p.starts_with('/')
}

fn join_os(base: &Path, parts: &[&str], os: TargetOs) -> PathBuf {
    match os {
        TargetOs::Windows => {
            let mut s = base.to_string_lossy().replace('/', "\\");
            for part in parts {
                let cleaned = part.replace('/', "\\");
                let trimmed = cleaned.trim_start_matches('\\');
                if trimmed.is_empty() {
                    continue;
                }
                if !s.is_empty() && !s.ends_with('\\') {
                    s.push('\\');
                }
                s.push_str(trimmed);
            }
            PathBuf::from(s)
        }
        TargetOs::MacOs | TargetOs::Linux => {
            let mut s = base.to_string_lossy().replace('\\', "/");
            for part in parts {
                let cleaned = part.replace('\\', "/");
                let trimmed = cleaned.trim_start_matches('/');
                if trimmed.is_empty() {
                    continue;
                }
                if !s.is_empty() && !s.ends_with('/') {
                    s.push('/');
                }
                s.push_str(trimmed);
            }
            PathBuf::from(s)
        }
    }
}

fn join_posix_str(dir: &Path, leaf: &str) -> String {
    let base = dir.to_string_lossy().replace('\\', "/");
    let trimmed = base.trim_end_matches('/');
    if trimmed.is_empty() {
        format!("/{}", leaf.trim_start_matches('/'))
    } else {
        format!("{}/{}", trimmed, leaf.trim_start_matches('/'))
    }
}

fn push_unique_path(vec: &mut Vec<PathBuf>, p: PathBuf) {
    if !vec.iter().any(|existing| existing == &p) {
        vec.push(p);
    }
}

// ---------------------------------------------------------------------------
// Home & Persistent Directories
// ---------------------------------------------------------------------------

pub fn home_dir() -> Option<PathBuf> {
    home_dir_for(current_os(), &env_non_empty)
}

pub(crate) fn home_dir_for<F: Fn(&str) -> Option<String>>(os: TargetOs, env_get: &F) -> Option<PathBuf> {
    match os {
        TargetOs::Windows => {
            if let Some(up) = env_non_empty_with(env_get, "USERPROFILE") {
                return Some(PathBuf::from(up));
            }
            if let Some(h) = env_non_empty_with(env_get, "HOME") {
                return Some(PathBuf::from(h));
            }
            if let (Some(drive), Some(path)) = (
                env_non_empty_with(env_get, "HOMEDRIVE"),
                env_non_empty_with(env_get, "HOMEPATH"),
            ) {
                return Some(PathBuf::from(format!("{}{}", drive, path)));
            }
            None
        }
        TargetOs::MacOs | TargetOs::Linux => env_non_empty_with(env_get, "HOME")
            .or_else(|| env_non_empty_with(env_get, "USERPROFILE"))
            .map(PathBuf::from),
    }
}

/// Canonical persistent data home (`PA_DESKTOP_HOME`).
///
/// - `PA_DESKTOP_HOME` env overrides all platforms.
/// - Windows: `%USERPROFILE%\.local\share\prime-agent-desktop`
/// - Linux: `${XDG_DATA_HOME:-$HOME/.local/share}/prime-agent-desktop`
/// - macOS: `~/Library/Application Support/prime-agent-desktop` (falls back to
///   `~/.local/share/prime-agent-desktop` if that legacy directory exists and
///   `Application Support/prime-agent-desktop` does not).
pub fn desktop_data_dir() -> PathBuf {
    desktop_data_dir_for(current_os(), &env_non_empty, &|p| p.exists(), &std::env::temp_dir())
}

pub(crate) fn desktop_data_dir_for<F, E>(
    os: TargetOs,
    env_get: &F,
    exists: &E,
    temp_dir: &Path,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    if let Some(custom) = env_non_empty_with(env_get, "PA_DESKTOP_HOME") {
        return PathBuf::from(custom);
    }
    match os {
        TargetOs::Windows => {
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(&home, &[".local", "share", "prime-agent-desktop"], os);
            }
            if let Some(local) = env_non_empty_with(env_get, "LOCALAPPDATA") {
                return join_os(Path::new(&local), &["prime-agent-desktop"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop"], os)
        }
        TargetOs::Linux => {
            if let Some(xdg) = env_non_empty_with(env_get, "XDG_DATA_HOME") {
                if is_posix_abs(&xdg) {
                    return join_os(Path::new(&xdg), &["prime-agent-desktop"], os);
                }
            }
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(&home, &[".local", "share", "prime-agent-desktop"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop"], os)
        }
        TargetOs::MacOs => {
            if let Some(home) = home_dir_for(os, env_get) {
                let app_support = join_os(
                    &home,
                    &["Library", "Application Support", "prime-agent-desktop"],
                    os,
                );
                let legacy = join_os(&home, &[".local", "share", "prime-agent-desktop"], os);
                if exists(&legacy) && !exists(&app_support) {
                    return legacy;
                }
                return app_support;
            }
            join_os(temp_dir, &["prime-agent-desktop"], os)
        }
    }
}

/// Canonical writable directory for desktop UI preference JSON files
/// (`gui_prefs.json`, `sidebar_prefs.json`, `layout_profiles.json`,
/// `recent_workspaces.json`, `theme_pref.json`, `updater-prefs.json`).
///
/// - `PA_DESKTOP_HOME` env overrides all platforms for clean test isolation.
/// - Windows: `%LOCALAPPDATA%\prime-agent-desktop` (fallback `desktop_data_dir()`).
/// - macOS: `desktop_data_dir()` (`~/Library/Application Support/prime-agent-desktop`).
/// - Linux: `${XDG_CONFIG_HOME:-$HOME/.config}/prime-agent-desktop`.
pub fn desktop_config_dir() -> PathBuf {
    desktop_config_dir_for(current_os(), &env_non_empty, &|p| p.exists(), &std::env::temp_dir())
}

pub(crate) fn desktop_config_dir_for<F, E>(
    os: TargetOs,
    env_get: &F,
    exists: &E,
    temp_dir: &Path,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    if let Some(custom) = env_non_empty_with(env_get, "PA_DESKTOP_HOME") {
        return PathBuf::from(custom);
    }
    match os {
        TargetOs::Windows => {
            if let Some(local) = env_non_empty_with(env_get, "LOCALAPPDATA") {
                return join_os(Path::new(&local), &["prime-agent-desktop"], os);
            }
            desktop_data_dir_for(os, env_get, exists, temp_dir)
        }
        TargetOs::MacOs => desktop_data_dir_for(os, env_get, exists, temp_dir),
        TargetOs::Linux => {
            if let Some(xdg) = env_non_empty_with(env_get, "XDG_CONFIG_HOME") {
                if is_posix_abs(&xdg) {
                    return join_os(Path::new(&xdg), &["prime-agent-desktop"], os);
                }
            }
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(&home, &[".config", "prime-agent-desktop"], os);
            }
            desktop_data_dir_for(os, env_get, exists, temp_dir)
        }
    }
}

/// Canonical cache directory for updater staging and transient caches.
pub fn desktop_cache_dir() -> PathBuf {
    desktop_cache_dir_for(current_os(), &env_non_empty, &std::env::temp_dir())
}

pub(crate) fn desktop_cache_dir_for<F: Fn(&str) -> Option<String>>(
    os: TargetOs,
    env_get: &F,
    temp_dir: &Path,
) -> PathBuf {
    match os {
        TargetOs::Windows => {
            if let Some(local) = env_non_empty_with(env_get, "LOCALAPPDATA") {
                return join_os(Path::new(&local), &["prime-agent-desktop", "cache"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop-cache"], os)
        }
        TargetOs::MacOs => {
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(&home, &["Library", "Caches", "prime-agent-desktop"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop-cache"], os)
        }
        TargetOs::Linux => {
            if let Some(xdg) = env_non_empty_with(env_get, "XDG_CACHE_HOME") {
                if is_posix_abs(&xdg) {
                    return join_os(Path::new(&xdg), &["prime-agent-desktop"], os);
                }
            }
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(&home, &[".cache", "prime-agent-desktop"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop-cache"], os)
        }
    }
}

/// Writable path for a desktop UI preference JSON file (never CWD-relative `assets/`).
pub fn ui_pref_write_path(filename: &str) -> PathBuf {
    desktop_config_dir().join(filename)
}

/// Ordered read candidates for a desktop UI preference JSON file:
/// writable config dir -> data dir -> legacy CWD `assets/` -> bundled assets dir.
pub fn ui_pref_read_paths(filename: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    push_unique_path(&mut out, desktop_config_dir().join(filename));
    push_unique_path(&mut out, desktop_data_dir().join(filename));
    push_unique_path(&mut out, PathBuf::from("assets").join(filename));
    if let Some(assets) = resolve_assets_dir() {
        push_unique_path(&mut out, assets.join(filename));
    }
    out
}

/// Isolated desktop agent home (`PA_DESKTOP_AGENT_DIR` -> `<desktop_data_dir>/agent-home`).
pub fn desktop_agent_dir() -> PathBuf {
    if let Some(custom) = env_non_empty("PA_DESKTOP_AGENT_DIR") {
        return PathBuf::from(custom);
    }
    desktop_data_dir().join("agent-home")
}

/// Isolated desktop sessions dir (`PA_DESKTOP_SESSION_DIR` -> `<desktop_agent_dir>/sessions`).
pub fn desktop_session_dir() -> PathBuf {
    if let Some(custom) = env_non_empty("PA_DESKTOP_SESSION_DIR") {
        return PathBuf::from(custom);
    }
    desktop_agent_dir().join("sessions")
}

/// Isolated desktop Python kernel venv (`PRIME_AGENT_KERNEL_VENV` if desktop-scoped -> `<desktop_data_dir>/kernel-venv`).
pub fn desktop_kernel_venv_dir() -> PathBuf {
    if let Some(custom) = env_non_empty("PRIME_AGENT_KERNEL_VENV") {
        if custom.to_ascii_lowercase().contains("prime-agent-desktop") {
            return PathBuf::from(custom);
        }
    }
    desktop_data_dir().join("kernel-venv")
}

/// Canonical `gui-desktop-prefs.json` path (`PA_DESKTOP_PREFS_PATH` -> `<desktop_data_dir>/gui-desktop-prefs.json`).
pub fn desktop_prefs_file() -> PathBuf {
    desktop_prefs_file_for(current_os(), &env_non_empty, &|p| p.exists(), &std::env::temp_dir())
}

pub(crate) fn desktop_prefs_file_for<F, E>(
    os: TargetOs,
    env_get: &F,
    exists: &E,
    temp_dir: &Path,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    if let Some(custom) = env_non_empty_with(env_get, "PA_DESKTOP_PREFS_PATH") {
        return PathBuf::from(custom);
    }
    let data = desktop_data_dir_for(os, env_get, exists, temp_dir);
    join_os(&data, &["gui-desktop-prefs.json"], os)
}

/// Ordered candidate paths for `gui-desktop-prefs.json` preserving backward compatibility
/// with existing Windows installs (`%USERPROFILE%\.local\share\prime-agent-desktop` and
/// `%LOCALAPPDATA%\prime-agent-desktop`) and legacy macOS/Linux paths.
///
/// When `PA_DESKTOP_PREFS_PATH` is explicitly set, returns ONLY that path so tests and
/// explicit overrides stay authoritative (matching TS `resolveDesktopPrefsPath()`).
pub fn desktop_prefs_candidates() -> Vec<PathBuf> {
    desktop_prefs_candidates_for(current_os(), &env_non_empty, &|p| p.exists(), &std::env::temp_dir())
}

pub(crate) fn desktop_prefs_candidates_for<F, E>(
    os: TargetOs,
    env_get: &F,
    exists: &E,
    temp_dir: &Path,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    if let Some(custom) = env_non_empty_with(env_get, "PA_DESKTOP_PREFS_PATH") {
        return vec![PathBuf::from(custom)];
    }
    let mut out = Vec::new();
    push_unique_path(&mut out, desktop_prefs_file_for(os, env_get, exists, temp_dir));
    match os {
        TargetOs::Windows => {
            if let Some(local) = env_non_empty_with(env_get, "LOCALAPPDATA") {
                push_unique_path(
                    &mut out,
                    join_os(Path::new(&local), &["prime-agent-desktop", "gui-desktop-prefs.json"], os),
                );
            }
        }
        TargetOs::MacOs => {
            if let Some(home) = home_dir_for(os, env_get) {
                push_unique_path(
                    &mut out,
                    join_os(&home, &[".local", "share", "prime-agent-desktop", "gui-desktop-prefs.json"], os),
                );
            }
        }
        TargetOs::Linux => {
            let cfg = desktop_config_dir_for(os, env_get, exists, temp_dir);
            push_unique_path(&mut out, join_os(&cfg, &["gui-desktop-prefs.json"], os));
        }
    }
    out
}

/// Crash reports & panic logs directory.
///
/// - Windows: `%LOCALAPPDATA%\Prime Agent Desktop\crash-reports`
/// - macOS: `~/Library/Logs/Prime Agent Desktop/crash-reports`
/// - Linux: `${XDG_STATE_HOME:-$HOME/.local/state}/prime-agent-desktop/crash-reports`
pub fn crash_reports_dir() -> PathBuf {
    crash_reports_dir_for(current_os(), &env_non_empty, &std::env::temp_dir())
}

pub(crate) fn crash_reports_dir_for<F: Fn(&str) -> Option<String>>(
    os: TargetOs,
    env_get: &F,
    temp_dir: &Path,
) -> PathBuf {
    match os {
        TargetOs::Windows => {
            if let Some(local) = env_non_empty_with(env_get, "LOCALAPPDATA") {
                return join_os(Path::new(&local), &["Prime Agent Desktop", "crash-reports"], os);
            }
            join_os(temp_dir, &["prime-agent-desktop-crash-reports"], os)
        }
        TargetOs::MacOs => {
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(
                    &home,
                    &["Library", "Logs", "Prime Agent Desktop", "crash-reports"],
                    os,
                );
            }
            join_os(temp_dir, &["prime-agent-desktop-crash-reports"], os)
        }
        TargetOs::Linux => {
            if let Some(state) = env_non_empty_with(env_get, "XDG_STATE_HOME") {
                if is_posix_abs(&state) {
                    return join_os(Path::new(&state), &["prime-agent-desktop", "crash-reports"], os);
                }
            }
            if let Some(home) = home_dir_for(os, env_get) {
                return join_os(
                    &home,
                    &[".local", "state", "prime-agent-desktop", "crash-reports"],
                    os,
                );
            }
            join_os(temp_dir, &["prime-agent-desktop-crash-reports"], os)
        }
    }
}

/// User's Desktop directory (for exporting diagnostic bundles).
pub fn desktop_dir() -> Option<PathBuf> {
    let os = current_os();
    let user_dirs_txt = if os == TargetOs::Linux {
        let cfg_root = env_non_empty("XDG_CONFIG_HOME")
            .filter(|v| is_posix_abs(v))
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")));
        cfg_root.and_then(|c| std::fs::read_to_string(c.join("user-dirs.dirs")).ok())
    } else {
        None
    };
    desktop_dir_for(os, &env_non_empty, user_dirs_txt.as_deref())
}

pub(crate) fn desktop_dir_for<F: Fn(&str) -> Option<String>>(
    os: TargetOs,
    env_get: &F,
    xdg_user_dirs_content: Option<&str>,
) -> Option<PathBuf> {
    match os {
        TargetOs::Windows => home_dir_for(os, env_get).map(|h| join_os(&h, &["Desktop"], os)),
        TargetOs::MacOs => home_dir_for(os, env_get).map(|h| join_os(&h, &["Desktop"], os)),
        TargetOs::Linux => {
            if let Some(explicit) = env_non_empty_with(env_get, "XDG_DESKTOP_DIR") {
                return Some(PathBuf::from(explicit));
            }
            let home = home_dir_for(os, env_get);
            if let Some(content) = xdg_user_dirs_content {
                if let Some(parsed) = parse_xdg_user_dir_entry(content, "XDG_DESKTOP_DIR", home.as_deref()) {
                    return Some(parsed);
                }
            }
            home.map(|h| join_os(&h, &["Desktop"], os))
        }
    }
}

fn parse_xdg_user_dir_entry(content: &str, key: &str, home: Option<&Path>) -> Option<PathBuf> {
    let prefix = format!("{}=", key);
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(&prefix) else {
            continue;
        };
        let mut val = rest.trim();
        if let Some(inner) = val.strip_prefix("\"").and_then(|s| s.strip_suffix("\"")) {
            val = inner;
        } else if let Some(inner) = val.strip_prefix("'").and_then(|s| s.strip_suffix("'")) {
            val = inner;
        }
        if val.is_empty() {
            continue;
        }
        if let Some(after_home) = val.strip_prefix("$HOME/") {
            if let Some(h) = home {
                return Some(join_os(h, &[after_home], TargetOs::Linux));
            }
        } else if val == "$HOME" {
            if let Some(h) = home {
                return Some(h.to_path_buf());
            }
        } else if is_posix_abs(val) {
            return Some(PathBuf::from(val));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Runtime Directory & IPC Endpoints (Section 4.2 Contract)
// ---------------------------------------------------------------------------

/// Canonical short runtime socket directory (`PA_DESKTOP_RUNTIME_DIR`).
///
/// - `PA_DESKTOP_RUNTIME_DIR` env override.
/// - Linux: `${XDG_RUNTIME_DIR}/prime-agent-desktop` (if set & absolute), else `/tmp/prime-agent-desktop-<uid>`.
/// - macOS: `/tmp/prime-agent-desktop-<uid>` (immune to 3-day `$TMPDIR` `dirhelper` eviction and < 103 B `sun_path`).
/// - Windows: `<temp_dir>\prime-agent-desktop`.
pub fn desktop_runtime_dir() -> PathBuf {
    desktop_runtime_dir_for(current_os(), &env_non_empty, current_uid(), &std::env::temp_dir())
}

pub(crate) fn desktop_runtime_dir_for<F: Fn(&str) -> Option<String>>(
    os: TargetOs,
    env_get: &F,
    uid: u32,
    temp_dir: &Path,
) -> PathBuf {
    if let Some(custom) = env_non_empty_with(env_get, "PA_DESKTOP_RUNTIME_DIR") {
        return PathBuf::from(custom);
    }
    match os {
        TargetOs::Windows => join_os(temp_dir, &["prime-agent-desktop"], os),
        TargetOs::Linux => {
            if let Some(xdg) = env_non_empty_with(env_get, "XDG_RUNTIME_DIR") {
                if is_posix_abs(&xdg) {
                    return join_os(Path::new(&xdg), &["prime-agent-desktop"], os);
                }
            }
            PathBuf::from(format!("/tmp/prime-agent-desktop-{}", uid))
        }
        TargetOs::MacOs => PathBuf::from(format!("/tmp/prime-agent-desktop-{}", uid)),
    }
}

/// Normalize a raw IPC endpoint name (supporting bare names like `"foo"`).
///
/// - Windows: bare `foo` -> `\\.\pipe\foo`
/// - Unix: bare `foo` -> `<runtime_dir>/foo.sock` (or `<runtime_dir>/foo` if already ending in `.sock`).
pub fn normalize_ipc_endpoint(raw: &str) -> String {
    normalize_ipc_endpoint_for(raw, current_os(), &desktop_runtime_dir())
}

pub(crate) fn normalize_ipc_endpoint_for(raw: &str, os: TargetOs, runtime_dir: &Path) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match os {
        TargetOs::Windows => {
            if trimmed.to_ascii_lowercase().starts_with("\\\\.\\pipe\\")
                || trimmed.contains('\\')
                || trimmed.contains('/')
            {
                trimmed.to_string()
            } else {
                format!(r"\\.\pipe\{}", trimmed)
            }
        }
        TargetOs::MacOs | TargetOs::Linux => {
            if trimmed.contains('/') {
                trimmed.to_string()
            } else if trimmed.ends_with(".sock") {
                join_posix_str(runtime_dir, trimmed)
            } else {
                join_posix_str(runtime_dir, &format!("{}.sock", trimmed))
            }
        }
    }
}

/// Canonical `gui-host` bridge endpoint (`PA_BRIDGE_SOCKET`/`PA_BRIDGE_PIPE` -> `PA_GUI_PIPE` -> `PA_GUI_PIPE_FILE` -> default).
pub fn default_bridge_endpoint() -> String {
    let os = current_os();
    let rt = desktop_runtime_dir();
    default_bridge_endpoint_for(
        os,
        &env_non_empty,
        &|p| std::fs::read_to_string(p).ok(),
        &rt,
    )
}

pub(crate) fn default_bridge_endpoint_for<F, R>(
    os: TargetOs,
    env_get: &F,
    read_file: &R,
    runtime_dir: &Path,
) -> String
where
    F: Fn(&str) -> Option<String>,
    R: Fn(&Path) -> Option<String>,
{
    let platform_alias = match os {
        TargetOs::Windows => "PA_BRIDGE_PIPE",
        TargetOs::MacOs | TargetOs::Linux => "PA_BRIDGE_SOCKET",
    };
    if let Some(v) = env_non_empty_with(env_get, platform_alias) {
        return normalize_ipc_endpoint_for(&v, os, runtime_dir);
    }
    if let Some(v) = env_non_empty_with(env_get, "PA_GUI_PIPE") {
        return normalize_ipc_endpoint_for(&v, os, runtime_dir);
    }
    if let Some(pipe_file) = env_non_empty_with(env_get, "PA_GUI_PIPE_FILE") {
        if let Some(content) = read_file(Path::new(&pipe_file)) {
            let line = content.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return normalize_ipc_endpoint_for(line, os, runtime_dir);
            }
        }
    }
    match os {
        TargetOs::Windows => r"\\.\pipe\prime-agent-gui-desktop".to_string(),
        TargetOs::MacOs | TargetOs::Linux => join_posix_str(runtime_dir, "gui.sock"),
    }
}

/// Optional discovery file (`PA_GUI_PIPE_FILE`) written atomically by `gui-host` on startup.
pub fn default_bridge_pipe_file() -> PathBuf {
    if let Some(custom) = env_non_empty("PA_GUI_PIPE_FILE") {
        return PathBuf::from(custom);
    }
    desktop_runtime_dir().join("gui.pipe")
}

/// Canonical isolated desktop daemon socket (`PA_DAEMON_SOCKET` -> default).
/// Always contains `"prime-agent-desktop"` on all platforms to preserve desktop daemon isolation.
pub fn default_desktop_daemon_socket() -> String {
    default_desktop_daemon_socket_for(current_os(), &env_non_empty, &desktop_runtime_dir())
}

pub(crate) fn default_desktop_daemon_socket_for<F: Fn(&str) -> Option<String>>(
    os: TargetOs,
    env_get: &F,
    runtime_dir: &Path,
) -> String {
    if let Some(v) = env_non_empty_with(env_get, "PA_DAEMON_SOCKET") {
        return normalize_ipc_endpoint_for(&v, os, runtime_dir);
    }
    match os {
        TargetOs::Windows => r"\\.\pipe\prime-agent-desktop-daemon".to_string(),
        TargetOs::MacOs | TargetOs::Linux => join_posix_str(runtime_dir, "daemon.sock"),
    }
}

/// Default host CLI daemon socket, matching `packages/coding-agent/src/modes/daemon/daemon-socket.ts` verbatim.
///
/// - Windows: `\\.\pipe\prime-agent-daemon`
/// - macOS / Linux: `<tmpdir>/prime-agent-<uid>/daemon.sock`
pub fn default_host_daemon_socket() -> String {
    default_host_daemon_socket_for(current_os(), current_uid(), &std::env::temp_dir())
}

pub(crate) fn default_host_daemon_socket_for(os: TargetOs, uid: u32, temp_dir: &Path) -> String {
    match os {
        TargetOs::Windows => r"\\.\pipe\prime-agent-daemon".to_string(),
        TargetOs::MacOs | TargetOs::Linux => {
            let dir = join_os(temp_dir, &[&format!("prime-agent-{}", uid)], os);
            join_posix_str(&dir, "daemon.sock")
        }
    }
}

// ---------------------------------------------------------------------------
// App Bundle, Assets, Runtime, Node & Kernel Discovery
// ---------------------------------------------------------------------------

/// Given an executable path, return the `.app` bundle directory on macOS
/// (`<Foo>.app/Contents/MacOS/<bin>` -> `<Foo>.app`), or the executable's
/// parent directory otherwise.
pub fn app_bundle_root(exe_path: &Path) -> PathBuf {
    if let Some(macos_dir) = exe_path.parent() {
        let is_macos_dir = macos_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case("MacOS"))
            .unwrap_or(false);
        if is_macos_dir {
            if let Some(contents_dir) = macos_dir.parent() {
                let is_contents = contents_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.eq_ignore_ascii_case("Contents"))
                    .unwrap_or(false);
                if is_contents {
                    if let Some(app_dir) = contents_dir.parent() {
                        let is_app = app_dir
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("app"))
                            .unwrap_or(false);
                        if is_app {
                            return app_dir.to_path_buf();
                        }
                    }
                }
            }
        }
        return macos_dir.to_path_buf();
    }
    exe_path.to_path_buf()
}

fn candidate_bundle_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            push_unique_path(&mut roots, exe_dir.to_path_buf());
            if let Some(parent) = exe_dir.parent() {
                // macOS `.app/Contents/Resources` and `Resources/runtime-root`
                push_unique_path(&mut roots, parent.join("Resources").join("runtime-root"));
                push_unique_path(&mut roots, parent.join("Resources"));
                // Linux AppDir / FHS `<prefix>/share/prime-agent-desktop`
                push_unique_path(&mut roots, parent.join("share").join("prime-agent-desktop"));
            }
        }
    }
    roots
}

/// Resolve the runtime `assets/` directory (preferring a candidate containing bundled fonts).
///
/// Search order:
/// 1. `PA_ASSETS_DIR`
/// 2. `<exe_dir>/assets`
/// 3. `<exe_dir>/../Resources/assets` (macOS `.app`)
/// 4. `<exe_dir>/../share/prime-agent-desktop/assets` (Linux AppDir / system install)
/// 5. CWD `assets`
/// 6. `CARGO_MANIFEST_DIR/assets` (debug/test builds only)
pub fn resolve_assets_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(custom) = env_non_empty("PA_ASSETS_DIR") {
        push_unique_path(&mut candidates, PathBuf::from(custom));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            push_unique_path(&mut candidates, exe_dir.join("assets"));
            if let Some(parent) = exe_dir.parent() {
                push_unique_path(&mut candidates, parent.join("Resources").join("assets"));
                push_unique_path(
                    &mut candidates,
                    parent.join("share").join("prime-agent-desktop").join("assets"),
                );
            }
        }
    }
    push_unique_path(&mut candidates, PathBuf::from("assets"));
    #[cfg(any(debug_assertions, test))]
    {
        push_unique_path(&mut candidates, Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"));
    }

    // Pass 1: prefer an assets directory that actually contains bundled Maple Mono fonts.
    for dir in &candidates {
        if dir.join("fonts").join("MapleMono-NF-CN-Regular.ttf").is_file() {
            return Some(dir.clone());
        }
    }
    // Pass 2: accept any existing assets directory.
    candidates.into_iter().find(|d| d.is_dir())
}

/// Resolve the packaged runtime root directory containing `prime-agent-gui-host.mjs` or `runtime/`.
pub fn resolve_runtime_dir() -> Option<PathBuf> {
    let roots = candidate_bundle_roots();
    for root in &roots {
        if root.join("prime-agent-gui-host.mjs").is_file() || root.join("runtime").is_dir() {
            return Some(root.clone());
        }
    }
    roots.into_iter().find(|d| d.is_dir())
}

/// Resolve `prime-agent-gui-host.mjs` (packaged) or `packages/gui-host/dist/gui-host.mjs` (dev checkout).
pub fn resolve_gui_host_script() -> Option<PathBuf> {
    if let Some(custom) = env_non_empty("PA_GUI_HOST_SCRIPT") {
        let pb = PathBuf::from(custom);
        if pb.is_file() {
            return Some(pb);
        }
    }
    for root in candidate_bundle_roots() {
        let packaged = root.join("prime-agent-gui-host.mjs");
        if packaged.is_file() {
            return Some(packaged);
        }
    }
    // Dev checkout fallback relative to CARGO_MANIFEST_DIR (debug/test only)
    #[cfg(any(debug_assertions, test))]
    {
        if let Some(packages_dir) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
            for rel in ["gui-host/dist/gui-host.mjs", "gui-host/dist-test/gui-host.mjs"] {
                let p = packages_dir.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    // Walk up from exe_dir (handles `target/{debug,release}` inside a dev monorepo checkout)
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(6) {
            for rel in [
                "gui-host/dist/gui-host.mjs",
                "gui-host/dist-test/gui-host.mjs",
                "packages/gui-host/dist/gui-host.mjs",
                "packages/gui-host/dist-test/gui-host.mjs",
            ] {
                let p = ancestor.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Resolve the coding-agent CLI entrypoint (`runtime/dist/{bundle/,}cli.js` or dev checkout `coding-agent/dist/cli.js`).
pub fn resolve_cli_entry() -> Option<PathBuf> {
    if let Some(custom) = env_non_empty("PA_CLI_ENTRY") {
        let pb = PathBuf::from(custom);
        if pb.is_file() {
            return Some(pb);
        }
    }
    for root in candidate_bundle_roots() {
        for rel in ["runtime/dist/bundle/cli.js", "runtime/dist/cli.js"] {
            let p = root.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    #[cfg(any(debug_assertions, test))]
    {
        if let Some(packages_dir) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
            let p = packages_dir.join("coding-agent/dist/cli.js");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(6) {
            for rel in ["coding-agent/dist/cli.js", "packages/coding-agent/dist/cli.js"] {
                let p = ancestor.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[cfg(any(unix, test))]
fn parse_semver_dir_name(name: &str) -> (u64, u64, u64) {
    let stripped = name.strip_prefix('v').unwrap_or(name);
    let mut parts = stripped.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

#[cfg(unix)]
fn find_latest_nvm_node(home: &Path) -> Option<PathBuf> {
    let versions_dir = home.join(".nvm").join("versions").join("node");
    let rd = std::fs::read_dir(versions_dir).ok()?;
    let mut candidates: Vec<((u64, u64, u64), PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        let node_bin = entry.path().join("bin").join("node");
        if node_bin.is_file() {
            candidates.push((parse_semver_dir_name(name_str), node_bin));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, p)| p)
}

/// Resolve the `node` executable across bundled apps, PATH, and macOS/Linux Finder fallback paths.
pub fn resolve_node_bin() -> PathBuf {
    if let Some(custom) = env_non_empty("PA_NODE_BIN") {
        return PathBuf::from(custom);
    }
    let bin_name = if cfg!(windows) { "node.exe" } else { "node" };

    // 1. Bundled node binary next to exe or inside macOS/Linux app bundle.
    for root in candidate_bundle_roots() {
        let bundled = root.join(bin_name);
        if bundled.is_file() {
            return bundled;
        }
    }

    // 2. Search PATH explicitly.
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    // 3. macOS / Linux well-known absolute locations (critical under Finder / LaunchServices minimal PATH).
    #[cfg(unix)]
    {
        for abs in ["/opt/homebrew/bin/node", "/usr/local/bin/node"] {
            let p = PathBuf::from(abs);
            if p.is_file() {
                return p;
            }
        }
        if let Some(home) = home_dir() {
            for rel in [
                ".volta/bin/node",
                ".local/share/mise/shims/node",
                ".fnm/current/bin/node",
                ".asdf/shims/node",
            ] {
                let p = home.join(rel);
                if p.is_file() {
                    return p;
                }
            }
            if let Some(nvm) = find_latest_nvm_node(&home) {
                return nvm;
            }
        }
    }

    PathBuf::from("node")
}

/// Locate the Python interpreter inside a kernel virtual environment.
///
/// - Windows: `<venv>/Scripts/python.exe`
/// - Unix: `<venv>/bin/python3` (falls back to `<venv>/bin/python` if `python3` does not exist).
pub fn kernel_venv_python(venv_dir: &Path) -> PathBuf {
    kernel_venv_python_for(venv_dir, current_os(), &|p| p.exists())
}

pub(crate) fn kernel_venv_python_for<E: Fn(&Path) -> bool>(
    venv_dir: &Path,
    os: TargetOs,
    exists: &E,
) -> PathBuf {
    match os {
        TargetOs::Windows => join_os(venv_dir, &["Scripts", "python.exe"], os),
        TargetOs::MacOs | TargetOs::Linux => {
            let py3 = join_os(venv_dir, &["bin", "python3"], os);
            if exists(&py3) {
                return py3;
            }
            let py = join_os(venv_dir, &["bin", "python"], os);
            if exists(&py) {
                return py;
            }
            py3
        }
    }
}

/// Safe initial workspace `cwd` for `daemon.connect`.
///
/// Avoids `"/"` and `.app/Contents/MacOS` on macOS/Linux (e.g. Finder/Dock/desktop-entry launch)
/// by falling back to `home_dir()`, and never hardcodes a developer-specific directory.
pub fn initial_workspace_cwd() -> String {
    initial_workspace_cwd_for(current_os(), std::env::current_dir().ok(), home_dir())
}

pub(crate) fn initial_workspace_cwd_for(
    os: TargetOs,
    cwd: Option<PathBuf>,
    home: Option<PathBuf>,
) -> String {
    if let Some(dir) = cwd {
        let s = dir.to_string_lossy().to_string();
        let unusable = match os {
            TargetOs::Windows => s.trim().is_empty(),
            TargetOs::MacOs | TargetOs::Linux => {
                let norm = s.replace('\\', "/");
                norm.trim().is_empty()
                    || norm == "/"
                    || norm.contains(".app/Contents/MacOS")
            }
        };
        if !unusable {
            return s;
        }
    }
    if let Some(h) = home {
        let s = h.to_string_lossy().to_string();
        if !s.trim().is_empty() {
            return s;
        }
    }
    ".".to_string()
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn desktop_data_dir_windows_macos_linux_and_override() {
        let tmp = Path::new("/tmp");
        let win_env = env_map(&[("USERPROFILE", r"C:\Users\alice"), ("LOCALAPPDATA", r"C:\Users\alice\AppData\Local")]);
        assert_eq!(
            desktop_data_dir_for(TargetOs::Windows, &win_env, &|_| false, tmp),
            PathBuf::from(r"C:\Users\alice\.local\share\prime-agent-desktop")
        );

        let lin_default = env_map(&[("HOME", "/home/alice")]);
        assert_eq!(
            desktop_data_dir_for(TargetOs::Linux, &lin_default, &|_| false, tmp),
            PathBuf::from("/home/alice/.local/share/prime-agent-desktop")
        );

        let lin_xdg = env_map(&[("HOME", "/home/alice"), ("XDG_DATA_HOME", "/srv/data")]);
        assert_eq!(
            desktop_data_dir_for(TargetOs::Linux, &lin_xdg, &|_| false, tmp),
            PathBuf::from("/srv/data/prime-agent-desktop")
        );

        let mac_env = env_map(&[("HOME", "/Users/alice")]);
        assert_eq!(
            desktop_data_dir_for(TargetOs::MacOs, &mac_env, &|_| false, tmp),
            PathBuf::from("/Users/alice/Library/Application Support/prime-agent-desktop")
        );
        // Legacy fallback when ~/.local/share/prime-agent-desktop exists and Application Support does not
        assert_eq!(
            desktop_data_dir_for(
                TargetOs::MacOs,
                &mac_env,
                &|p| p == Path::new("/Users/alice/.local/share/prime-agent-desktop"),
                tmp
            ),
            PathBuf::from("/Users/alice/.local/share/prime-agent-desktop")
        );
        // When both exist, prefer native Application Support
        assert_eq!(
            desktop_data_dir_for(TargetOs::MacOs, &mac_env, &|_| true, tmp),
            PathBuf::from("/Users/alice/Library/Application Support/prime-agent-desktop")
        );

        // PA_DESKTOP_HOME overrides all platforms
        let override_env = env_map(&[("HOME", "/Users/alice"), ("PA_DESKTOP_HOME", "/custom/pa-home")]);
        for os in [TargetOs::Windows, TargetOs::MacOs, TargetOs::Linux] {
            assert_eq!(
                desktop_data_dir_for(os, &override_env, &|_| false, tmp),
                PathBuf::from("/custom/pa-home")
            );
        }
    }

    #[test]
    fn desktop_config_dir_and_prefs_candidates_all_platforms() {
        let tmp = Path::new("/tmp");
        let win_env = env_map(&[
            ("USERPROFILE", r"C:\Users\bob"),
            ("LOCALAPPDATA", r"C:\Users\bob\AppData\Local"),
        ]);
        assert_eq!(
            desktop_config_dir_for(TargetOs::Windows, &win_env, &|_| false, tmp),
            PathBuf::from(r"C:\Users\bob\AppData\Local\prime-agent-desktop")
        );
        let win_cands = desktop_prefs_candidates_for(TargetOs::Windows, &win_env, &|_| false, tmp);
        assert_eq!(
            win_cands,
            vec![
                PathBuf::from(r"C:\Users\bob\.local\share\prime-agent-desktop\gui-desktop-prefs.json"),
                PathBuf::from(r"C:\Users\bob\AppData\Local\prime-agent-desktop\gui-desktop-prefs.json"),
            ]
        );

        let lin_env = env_map(&[("HOME", "/home/bob"), ("XDG_CONFIG_HOME", "/etc/xdg-bob")]);
        assert_eq!(
            desktop_config_dir_for(TargetOs::Linux, &lin_env, &|_| false, tmp),
            PathBuf::from("/etc/xdg-bob/prime-agent-desktop")
        );

        let mac_env = env_map(&[("HOME", "/Users/bob")]);
        let mac_cands = desktop_prefs_candidates_for(TargetOs::MacOs, &mac_env, &|_| false, tmp);
        assert_eq!(
            mac_cands,
            vec![
                PathBuf::from("/Users/bob/Library/Application Support/prime-agent-desktop/gui-desktop-prefs.json"),
                PathBuf::from("/Users/bob/.local/share/prime-agent-desktop/gui-desktop-prefs.json"),
            ]
        );

        // Explicit PA_DESKTOP_PREFS_PATH is authoritative
        let explicit = env_map(&[("PA_DESKTOP_PREFS_PATH", "/tmp/test-prefs.json")]);
        assert_eq!(
            desktop_prefs_candidates_for(TargetOs::Windows, &explicit, &|_| false, tmp),
            vec![PathBuf::from("/tmp/test-prefs.json")]
        );
    }

    #[test]
    fn runtime_dir_and_ipc_endpoints_match_section_4_2_contract() {
        let win_tmp = Path::new(r"C:\Temp");
        let empty = env_map(&[]);
        assert_eq!(
            desktop_runtime_dir_for(TargetOs::Windows, &empty, 0, win_tmp),
            PathBuf::from(r"C:\Temp\prime-agent-desktop")
        );
        assert_eq!(
            desktop_runtime_dir_for(TargetOs::MacOs, &empty, 501, Path::new("/var/folders/xx/T")),
            PathBuf::from("/tmp/prime-agent-desktop-501")
        );
        assert_eq!(
            desktop_runtime_dir_for(TargetOs::Linux, &empty, 1000, Path::new("/tmp")),
            PathBuf::from("/tmp/prime-agent-desktop-1000")
        );
        let xdg_rt = env_map(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(
            desktop_runtime_dir_for(TargetOs::Linux, &xdg_rt, 1000, Path::new("/tmp")),
            PathBuf::from("/run/user/1000/prime-agent-desktop")
        );

        // Bridge endpoint precedence: platform alias -> PA_GUI_PIPE -> PA_GUI_PIPE_FILE -> default
        let mac_rt = Path::new("/tmp/prime-agent-desktop-501");
        assert_eq!(
            default_bridge_endpoint_for(TargetOs::MacOs, &empty, &|_| None, mac_rt),
            "/tmp/prime-agent-desktop-501/gui.sock"
        );
        assert_eq!(
            default_bridge_endpoint_for(TargetOs::Windows, &empty, &|_| None, win_tmp),
            r"\\.\pipe\prime-agent-gui-desktop"
        );

        let unix_alias = env_map(&[("PA_BRIDGE_SOCKET", "custom-gui"), ("PA_GUI_PIPE", "/ignored.sock")]);
        assert_eq!(
            default_bridge_endpoint_for(TargetOs::MacOs, &unix_alias, &|_| None, mac_rt),
            "/tmp/prime-agent-desktop-501/custom-gui.sock"
        );

        let win_alias = env_map(&[("PA_BRIDGE_PIPE", "my-pipe"), ("PA_GUI_PIPE", "other")]);
        assert_eq!(
            default_bridge_endpoint_for(TargetOs::Windows, &win_alias, &|_| None, win_tmp),
            r"\\.\pipe\my-pipe"
        );

        let pipe_file_env = env_map(&[("PA_GUI_PIPE_FILE", "/tmp/gui.pipe")]);
        assert_eq!(
            default_bridge_endpoint_for(
                TargetOs::Linux,
                &pipe_file_env,
                &|_| Some("/run/user/1000/prime-agent-desktop/live.sock\n".into()),
                Path::new("/run/user/1000/prime-agent-desktop")
            ),
            "/run/user/1000/prime-agent-desktop/live.sock"
        );

        // Desktop daemon socket always contains "prime-agent-desktop"
        let mac_daemon = default_desktop_daemon_socket_for(TargetOs::MacOs, &empty, mac_rt);
        assert_eq!(mac_daemon, "/tmp/prime-agent-desktop-501/daemon.sock");
        assert!(mac_daemon.contains("prime-agent-desktop"));
        assert!(mac_daemon.len() < 103, "macOS sun_path length invariant");

        assert_eq!(
            default_desktop_daemon_socket_for(TargetOs::Windows, &empty, win_tmp),
            r"\\.\pipe\prime-agent-desktop-daemon"
        );

        // Host daemon socket matches coding-agent/daemon-socket.ts
        assert_eq!(
            default_host_daemon_socket_for(TargetOs::Windows, 0, win_tmp),
            r"\\.\pipe\prime-agent-daemon"
        );
        assert_eq!(
            default_host_daemon_socket_for(TargetOs::Linux, 1000, Path::new("/tmp")),
            "/tmp/prime-agent-1000/daemon.sock"
        );
        assert_eq!(
            default_host_daemon_socket_for(TargetOs::MacOs, 501, Path::new("/var/folders/ab/T/")),
            "/var/folders/ab/T/prime-agent-501/daemon.sock"
        );
    }

    #[test]
    fn crash_reports_and_desktop_dirs_all_platforms() {
        let tmp = Path::new("/tmp");
        let win_env = env_map(&[
            ("USERPROFILE", r"C:\Users\dev"),
            ("LOCALAPPDATA", r"C:\Users\dev\AppData\Local"),
        ]);
        assert_eq!(
            crash_reports_dir_for(TargetOs::Windows, &win_env, tmp),
            PathBuf::from(r"C:\Users\dev\AppData\Local\Prime Agent Desktop\crash-reports")
        );
        assert_eq!(
            desktop_dir_for(TargetOs::Windows, &win_env, None),
            Some(PathBuf::from(r"C:\Users\dev\Desktop"))
        );

        let mac_env = env_map(&[("HOME", "/Users/dev")]);
        assert_eq!(
            crash_reports_dir_for(TargetOs::MacOs, &mac_env, tmp),
            PathBuf::from("/Users/dev/Library/Logs/Prime Agent Desktop/crash-reports")
        );
        assert_eq!(
            desktop_dir_for(TargetOs::MacOs, &mac_env, None),
            Some(PathBuf::from("/Users/dev/Desktop"))
        );

        let lin_env = env_map(&[("HOME", "/home/dev")]);
        assert_eq!(
            crash_reports_dir_for(TargetOs::Linux, &lin_env, tmp),
            PathBuf::from("/home/dev/.local/state/prime-agent-desktop/crash-reports")
        );
        let user_dirs = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Escritorio\"\n";
        assert_eq!(
            desktop_dir_for(TargetOs::Linux, &lin_env, Some(user_dirs)),
            Some(PathBuf::from("/home/dev/Escritorio"))
        );
    }

    #[test]
    fn kernel_venv_python_and_initial_cwd_and_app_bundle_root() {
        assert_eq!(
            kernel_venv_python_for(Path::new(r"C:\venv"), TargetOs::Windows, &|_| false),
            PathBuf::from(r"C:\venv\Scripts\python.exe")
        );
        assert_eq!(
            kernel_venv_python_for(
                Path::new("/home/u/venv"),
                TargetOs::Linux,
                &|p| p == Path::new("/home/u/venv/bin/python3")
            ),
            PathBuf::from("/home/u/venv/bin/python3")
        );
        assert_eq!(
            kernel_venv_python_for(
                Path::new("/Users/u/venv"),
                TargetOs::MacOs,
                &|p| p == Path::new("/Users/u/venv/bin/python")
            ),
            PathBuf::from("/Users/u/venv/bin/python")
        );

        assert_eq!(
            initial_workspace_cwd_for(TargetOs::MacOs, Some(PathBuf::from("/")), Some(PathBuf::from("/Users/u"))),
            "/Users/u"
        );
        assert_eq!(
            initial_workspace_cwd_for(
                TargetOs::MacOs,
                Some(PathBuf::from("/Applications/Prime Agent Desktop.app/Contents/MacOS")),
                Some(PathBuf::from("/Users/u"))
            ),
            "/Users/u"
        );
        assert_eq!(
            initial_workspace_cwd_for(
                TargetOs::Linux,
                Some(PathBuf::from("/home/u/project")),
                Some(PathBuf::from("/home/u"))
            ),
            "/home/u/project"
        );

        assert_eq!(
            app_bundle_root(Path::new("/Applications/Prime Agent Desktop.app/Contents/MacOS/prime-agent-desktop")),
            PathBuf::from("/Applications/Prime Agent Desktop.app")
        );
        #[cfg(windows)]
        assert_eq!(
            app_bundle_root(Path::new(r"C:\Apps\PrimeAgent\prime-agent-desktop.exe")),
            PathBuf::from(r"C:\Apps\PrimeAgent")
        );
        #[cfg(not(windows))]
        assert_eq!(
            app_bundle_root(Path::new("/opt/prime-agent/prime-agent-desktop")),
            PathBuf::from("/opt/prime-agent")
        );
        assert!(parse_semver_dir_name("v22.12.0") > parse_semver_dir_name("v22.9.0"));
        assert!(parse_semver_dir_name("v20.1.0") > parse_semver_dir_name("v9.11.2"));
    }
}
