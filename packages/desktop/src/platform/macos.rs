//! macOS OS actions and UI helpers (`#[cfg(target_os = "macos")]`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::OnceLock;

static CACHED_APPLE_LANGUAGES: OnceLock<Option<String>> = OnceLock::new();
static CACHED_APPLE_LOCALE: OnceLock<Option<String>> = OnceLock::new();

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

fn is_generic_posix_locale(s: &str) -> bool {
    s.is_empty()
        || s.eq_ignore_ascii_case("C")
        || s.eq_ignore_ascii_case("POSIX")
        || s.eq_ignore_ascii_case("C.UTF-8")
        || s.eq_ignore_ascii_case("C.UTF8")
        || s.eq_ignore_ascii_case("UTF-8")
        || s.eq_ignore_ascii_case("UTF8")
}

fn resolve_macos_locale_with<F, G, H>(
    env_get: F,
    read_apple_languages: G,
    read_apple_locale: H,
) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
    G: Fn() -> Option<String>,
    H: Fn() -> Option<String>,
{
    // Respect explicit per-process locale overrides first (`PA_LOCALE`, `LC_ALL`, `LC_MESSAGES`),
    // ignoring generic POSIX sentinels (`C`, `POSIX`, `C.UTF-8`, `UTF-8`).
    for var in ["PA_LOCALE", "LC_ALL", "LC_MESSAGES"] {
        if let Some(val) = env_get(var) {
            let trimmed = val.trim();
            if !is_generic_posix_locale(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    // Prefer macOS System Settings UI language (`AppleLanguages` / `AppleLocale`) over shell
    // default `LANG` (Finder/Dock launches inherit empty/`C` `LANG`, and Terminal.app often
    // exports `LANG=en_US.UTF-8` or `UTF-8` even when macOS System Settings is set to e.g. `zh-Hans-CN`).
    if let Some(lang) = read_apple_languages() {
        let trimmed = lang.trim();
        if !is_generic_posix_locale(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    if let Some(loc) = read_apple_locale() {
        let trimmed = loc.trim();
        if !is_generic_posix_locale(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    if let Some(val) = env_get("LANG") {
        let trimmed = val.trim();
        if !is_generic_posix_locale(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn cached_apple_languages() -> Option<String> {
    CACHED_APPLE_LANGUAGES
        .get_or_init(|| {
            let out = Command::new("defaults")
                .args(["read", "-g", "AppleLanguages"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            super::parse_apple_languages(&stdout)
        })
        .clone()
}

fn cached_apple_locale() -> Option<String> {
    CACHED_APPLE_LOCALE
        .get_or_init(|| {
            let out = Command::new("defaults")
                .args(["read", "-g", "AppleLocale"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let trimmed = stdout.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .clone()
}

pub fn system_locale() -> Option<String> {
    resolve_macos_locale_with(
        |k| std::env::var(k).ok(),
        cached_apple_languages,
        cached_apple_locale,
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_locale_prefers_apple_languages_over_generic_or_default_lang() {
        // Finder launch (no env) -> AppleLanguages
        let finder = resolve_macos_locale_with(
            |_| None,
            || Some("zh-Hans-CN".to_string()),
            || Some("en_US".to_string()),
        );
        assert_eq!(finder.as_deref(), Some("zh-Hans-CN"));

        // Finder/Terminal with LANG=C or default LANG=en_US.UTF-8 -> AppleLanguages still wins
        let term_lang = resolve_macos_locale_with(
            |k| match k {
                "LC_ALL" => Some("C.UTF-8".to_string()),
                "LANG" => Some("en_US.UTF-8".to_string()),
                _ => None,
            },
            || Some("zh-Hans-CN".to_string()),
            || Some("zh_CN".to_string()),
        );
        assert_eq!(term_lang.as_deref(), Some("zh-Hans-CN"));

        // Explicit LC_ALL override from terminal -> respected
        let explicit_lc = resolve_macos_locale_with(
            |k| match k {
                "LC_ALL" => Some("ja_JP.UTF-8".to_string()),
                _ => None,
            },
            || Some("zh-Hans-CN".to_string()),
            || Some("en_US".to_string()),
        );
        assert_eq!(explicit_lc.as_deref(), Some("ja_JP.UTF-8"));

        // Explicit PA_LOCALE override -> highest priority
        let explicit_pa = resolve_macos_locale_with(
            |k| match k {
                "PA_LOCALE" => Some("fr-FR".to_string()),
                "LC_ALL" => Some("ja_JP.UTF-8".to_string()),
                _ => None,
            },
            || Some("zh-Hans-CN".to_string()),
            || Some("en_US".to_string()),
        );
        assert_eq!(explicit_pa.as_deref(), Some("fr-FR"));

        // Fallback chain: AppleLanguages missing -> AppleLocale -> LANG
        let apple_loc_fb = resolve_macos_locale_with(
            |k| if k == "LANG" { Some("de_DE.UTF-8".to_string()) } else { None },
            || None,
            || Some("zh_CN".to_string()),
        );
        assert_eq!(apple_loc_fb.as_deref(), Some("zh_CN"));

        let lang_fb = resolve_macos_locale_with(
            |k| if k == "LANG" { Some("de_DE.UTF-8".to_string()) } else { None },
            || None,
            || None,
        );
        assert_eq!(lang_fb.as_deref(), Some("de_DE.UTF-8"));
    }
}
