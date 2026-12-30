//! Cross-platform OS abstraction layer (`paths`, OS actions, locale, shortcuts, child process lifecycle).

pub mod paths;
pub use paths::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(unix, not(target_os = "macos")))]
mod linux;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};

// ---------------------------------------------------------------------------
// Platform-Independent Validation, Formatting & Parsing Helpers
// ---------------------------------------------------------------------------

/// Validate an external URL before handing it to OS launchers (`http://`, `https://`, `mailto:` only).
pub fn validate_external_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("empty URL".to_string());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("URL contains control characters".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:") {
        Ok(trimmed)
    } else {
        Err(format!("unsupported URL scheme: {}", trimmed))
    }
}

/// Human-readable OS + architecture string (e.g. `"Windows x86_64"`, `"macOS aarch64"`, `"Linux x86_64"`).
pub fn os_arch_display() -> String {
    os_arch_display_for(current_os(), std::env::consts::ARCH)
}

pub fn os_arch_display_for(os: TargetOs, arch: &str) -> String {
    let os_label = match os {
        TargetOs::Windows => "Windows",
        TargetOs::MacOs => "macOS",
        TargetOs::Linux => "Linux",
    };
    format!("{} {}", os_label, arch)
}

/// Format a Ctrl-style shortcut hint (e.g. `"Ctrl+Shift+P"`, `"Ctrl+,"`, `"Alt+Click"`)
/// for the current OS (`"Cmd+..."` / `"Option+..."` on macOS; unchanged on Windows/Linux).
pub fn fmt_shortcut(ctrl_style: &str) -> String {
    fmt_shortcut_for(ctrl_style, current_os())
}

pub fn fmt_shortcut_for(ctrl_style: &str, os: TargetOs) -> String {
    match os {
        TargetOs::Windows | TargetOs::Linux => ctrl_style.to_string(),
        TargetOs::MacOs => {
            if !ctrl_style.contains('+') {
                return ctrl_style.to_string();
            }
            ctrl_style
                .split('+')
                .map(|tok| {
                    let trimmed = tok.trim();
                    if trimmed.eq_ignore_ascii_case("ctrl") {
                        "Cmd"
                    } else if trimmed.eq_ignore_ascii_case("alt") {
                        "Option"
                    } else {
                        tok
                    }
                })
                .collect::<Vec<_>>()
                .join("+")
        }
    }
}

/// Platform-native file manager display name (`"File Explorer"`, `"Finder"`, `"File Manager"`).
pub fn file_manager_name() -> &'static str {
    file_manager_name_for(current_os())
}

pub fn file_manager_name_for(os: TargetOs) -> &'static str {
    match os {
        TargetOs::Windows => "File Explorer",
        TargetOs::MacOs => "Finder",
        TargetOs::Linux => "File Manager",
    }
}

#[cfg(any(unix, test))]
#[allow(dead_code)]
pub(crate) fn posix_env_locale() -> Option<String> {
    posix_env_locale_with(|k| std::env::var(k).ok())
}

#[cfg(any(unix, test))]
#[allow(dead_code)]
pub(crate) fn posix_env_locale_with<F: Fn(&str) -> Option<String>>(env_get: F) -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(val) = env_get(var) {
            let trimmed = val.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("C")
                || trimmed.eq_ignore_ascii_case("POSIX")
                || trimmed.eq_ignore_ascii_case("C.UTF-8")
                || trimmed.eq_ignore_ascii_case("C.UTF8")
            {
                continue;
            }
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Parse the first preferred language tag from `defaults read -g AppleLanguages` output.
#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
pub(crate) fn parse_apple_languages(output: &str) -> Option<String> {
    for line in output.lines() {
        let mut s = line.trim();
        if s.is_empty() || s == "(" || s == ")" {
            continue;
        }
        s = s.trim_end_matches(',').trim();
        if let Some(inner) = s.strip_prefix("\"").and_then(|v| v.strip_suffix("\"")) {
            s = inner.trim();
        }
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

/// Escape a string safely for inclusion inside AppleScript double-quoted string literals.
#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
pub(crate) fn escape_applescript_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Convert a POSIX filesystem path to a percent-encoded `file://` URI for D-Bus FileManager1.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
#[allow(dead_code)]
pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for b in raw.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(unix)]
pub(crate) fn terminate_unix_child_gracefully(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    let pid = child.id() as i32;
    if pid > 0 {
        unsafe {
            let _ = kill(pid, SIGTERM);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// OS Action Dispatchers
// ---------------------------------------------------------------------------

/// Prevent spawning a visible console window for background helper processes (Windows `CREATE_NO_WINDOW`; no-op on Unix).
pub fn apply_no_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    windows::apply_no_window(cmd);
    #[cfg(target_os = "macos")]
    macos::apply_no_window(cmd);
    #[cfg(all(unix, not(target_os = "macos")))]
    linux::apply_no_window(cmd);
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    let _ = cmd;
}

/// Open an external `http://`, `https://`, or `mailto:` URL with the OS default handler.
pub fn open_url(url: &str) -> Result<(), String> {
    let valid = validate_external_url(url)?;
    #[cfg(target_os = "windows")]
    {
        windows::open_url(valid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_url(valid)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::open_url(valid)
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        let _ = valid;
        Err("open_url unsupported on this target".to_string())
    }
}

/// Open a local file or directory with the OS default application.
pub fn open_file(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows::open_file(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos::open_file(path)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::open_file(path)
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        let _ = path;
        Err("open_file unsupported on this target".to_string())
    }
}

/// Reveal a file (selected in its parent directory) or open a directory in the OS file manager.
pub fn reveal_in_file_manager(path: &Path, is_dir: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows::reveal_in_file_manager(path, is_dir)
    }
    #[cfg(target_os = "macos")]
    {
        macos::reveal_in_file_manager(path, is_dir)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::reveal_in_file_manager(path, is_dir)
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        let _ = (path, is_dir);
        Err("reveal_in_file_manager unsupported on this target".to_string())
    }
}

/// Detect the raw OS UI locale tag (e.g. `"zh-CN"`, `"en-US"`, `"zh-Hans-CN"`, `"en_US.UTF-8"`).
pub fn system_locale() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        windows::system_locale()
    }
    #[cfg(target_os = "macos")]
    {
        macos::system_locale()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::system_locale()
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        None
    }
}

/// Terminate a child process cleanly (Unix: `SIGTERM` + 2s grace -> `SIGKILL`; Windows: `kill()` + `wait()`).
pub fn terminate_child_gracefully(child: &mut Child) {
    #[cfg(target_os = "windows")]
    windows::terminate_child_gracefully(child);
    #[cfg(target_os = "macos")]
    macos::terminate_child_gracefully(child);
    #[cfg(all(unix, not(target_os = "macos")))]
    linux::terminate_child_gracefully(child);
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Fallback folder picker when native GPUI portal/dialog is unavailable (Linux `zenity`/`kdialog`, macOS `osascript`, `None` on Windows).
pub fn pick_folder_fallback() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        windows::pick_folder_fallback()
    }
    #[cfg(target_os = "macos")]
    {
        macos::pick_folder_fallback()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::pick_folder_fallback()
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        None
    }
}

/// Show a platform-native fatal crash recovery dialog with restart/log-directory options.
pub fn show_fatal_error_recovery(title: &str, detail: &str, log_dir: &Path) {
    #[cfg(target_os = "windows")]
    windows::show_fatal_error_recovery(title, detail, log_dir);
    #[cfg(target_os = "macos")]
    macos::show_fatal_error_recovery(title, detail, log_dir);
    #[cfg(all(unix, not(target_os = "macos")))]
    linux::show_fatal_error_recovery(title, detail, log_dir);
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    eprintln!("[Prime Agent Desktop] {}: {}\nLogs: {}", title, detail, log_dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_shortcut_preserves_win_linux_and_converts_macos() {
        assert_eq!(fmt_shortcut_for("Ctrl+Shift+P", TargetOs::Windows), "Ctrl+Shift+P");
        assert_eq!(fmt_shortcut_for("Ctrl+Shift+P", TargetOs::Linux), "Ctrl+Shift+P");
        assert_eq!(fmt_shortcut_for("Ctrl+Shift+P", TargetOs::MacOs), "Cmd+Shift+P");
        assert_eq!(fmt_shortcut_for("Ctrl+,", TargetOs::MacOs), "Cmd+,");
        assert_eq!(fmt_shortcut_for("Ctrl+Alt+Z", TargetOs::MacOs), "Cmd+Option+Z");
        assert_eq!(fmt_shortcut_for("Alt+Click", TargetOs::MacOs), "Option+Click");
        assert_eq!(fmt_shortcut_for("Escape", TargetOs::MacOs), "Escape");
    }

    #[test]
    fn file_manager_and_os_arch_display_all_platforms() {
        assert_eq!(file_manager_name_for(TargetOs::Windows), "File Explorer");
        assert_eq!(file_manager_name_for(TargetOs::MacOs), "Finder");
        assert_eq!(file_manager_name_for(TargetOs::Linux), "File Manager");

        assert_eq!(os_arch_display_for(TargetOs::Windows, "x86_64"), "Windows x86_64");
        assert_eq!(os_arch_display_for(TargetOs::MacOs, "aarch64"), "macOS aarch64");
        assert_eq!(os_arch_display_for(TargetOs::Linux, "x86_64"), "Linux x86_64");
    }

    #[test]
    fn validate_external_url_allows_safe_schemes_only() {
        assert_eq!(validate_external_url("https://example.com/a?b=1"), Ok("https://example.com/a?b=1"));
        assert_eq!(validate_external_url("  http://localhost:3000 "), Ok("http://localhost:3000"));
        assert_eq!(validate_external_url("mailto:dev@example.com"), Ok("mailto:dev@example.com"));
        assert!(validate_external_url("file:///etc/passwd").is_err());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("https://evil.com\n--flag").is_err());
        assert!(validate_external_url("").is_err());
    }

    #[test]
    fn apple_languages_and_dbus_uri_and_posix_locale_helpers() {
        let plist = "(\n    \"zh-Hans-CN\",\n    \"en-US\"\n)\n";
        assert_eq!(parse_apple_languages(plist).as_deref(), Some("zh-Hans-CN"));
        let unquoted = "(\n    en,\n    ja\n)\n";
        assert_eq!(parse_apple_languages(unquoted).as_deref(), Some("en"));

        assert_eq!(
            escape_applescript_string("a\"b\\c\nd"),
            "a\\\"b\\\\c\\nd"
        );

        assert_eq!(
            path_to_file_uri(Path::new("/home/user/my docs/a#1.txt")),
            "file:///home/user/my%20docs/a%231.txt"
        );

        let loc = posix_env_locale_with(|k| match k {
            "LC_ALL" => Some("C.UTF-8".into()),
            "LANG" => Some("zh_CN.UTF-8".into()),
            _ => None,
        });
        assert_eq!(loc.as_deref(), Some("zh_CN.UTF-8"));
    }
}
