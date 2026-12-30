//! macOS OS actions and UI helpers (`#[cfg(target_os = "macos")]`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command};

pub fn apply_no_window(_cmd: &mut Command) {}

pub fn open_url(url: &str) -> Result<(), String> {
    Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch open for URL: {}", e))
}

pub fn open_file(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty file path".to_string());
    }
    Command::new("open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch open for file: {}", e))
}

pub fn reveal_in_file_manager(path: &Path, is_dir: bool) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty path".to_string());
    }
    let mut cmd = Command::new("open");
    if !is_dir {
        cmd.arg("-R");
    }
    cmd.arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to reveal path in Finder: {}", e))
}

pub fn system_locale() -> Option<String> {
    if let Some(loc) = super::posix_env_locale() {
        return Some(loc);
    }
    if let Ok(out) = Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
    {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(lang) = super::parse_apple_languages(&stdout) {
                return Some(lang);
            }
        }
    }
    if let Ok(out) = Command::new("defaults")
        .args(["read", "-g", "AppleLocale"])
        .output()
    {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let trimmed = stdout.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn terminate_child_gracefully(child: &mut Child) {
    super::terminate_unix_child_gracefully(child);
}

pub fn pick_folder_fallback() -> Option<PathBuf> {
    let out = Command::new("osascript")
        .args(["-e", "POSIX path of (choose folder)"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if chosen.is_empty() {
        None
    } else {
        Some(PathBuf::from(chosen))
    }
}

pub fn show_fatal_error_recovery(title: &str, detail: &str, log_dir: &Path) {
    let summary: String = detail.lines().take(8).collect::<Vec<_>>().join("\n");
    let full = format!(
        "Prime Agent Desktop hit an error:\n\n{}\n\nLogs: {}",
        summary,
        log_dir.display()
    );
    let script = format!(
        "display dialog \"{}\" with title \"{}\" buttons {{\"Close\", \"Open Logs\", \"Restart\"}} default button \"Restart\" with icon stop",
        super::escape_applescript_string(&full),
        super::escape_applescript_string(title),
    );
    match Command::new("osascript").args(["-e", &script]).output() {
        Ok(out) if out.status.success() => {
            let resp = String::from_utf8_lossy(&out.stdout);
            if resp.contains("Restart") {
                if let Ok(exe) = std::env::current_exe() {
                    let bundle = super::paths::app_bundle_root(&exe);
                    let is_app = bundle
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("app"))
                        .unwrap_or(false);
                    if is_app {
                        let _ = Command::new("open").args(["-n", "-a"]).arg(&bundle).spawn();
                    } else {
                        let _ = Command::new(&exe).spawn();
                    }
                }
            } else if resp.contains("Open Logs") {
                let _ = open_file(log_dir);
            }
        }
        _ => {
            eprintln!("[Prime Agent Desktop] {}\n{}\nLogs: {}", title, summary, log_dir.display());
        }
    }
}
