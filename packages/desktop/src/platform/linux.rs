//! Linux / non-macOS Unix OS actions and UI helpers (`#[cfg(all(unix, not(target_os = "macos")))]`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub fn apply_no_window(_cmd: &mut Command) {}

pub fn open_url(url: &str) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch xdg-open for URL: {}", e))
}

pub fn open_file(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty file path".to_string());
    }
    Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch xdg-open for file: {}", e))
}

pub fn reveal_in_file_manager(path: &Path, is_dir: bool) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty path".to_string());
    }
    if is_dir {
        return open_file(path);
    }
    let uri = super::path_to_file_uri(path);
    let dbus_args = build_dbus_show_items_args(&uri);
    let dbus_ok = Command::new("dbus-send")
        .args(&dbus_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if dbus_ok {
        return Ok(());
    }
    let parent = path.parent().unwrap_or(path);
    Command::new("xdg-open")
        .arg(parent)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch xdg-open for parent directory: {}", e))
}

pub fn system_locale() -> Option<String> {
    super::posix_env_locale()
}

pub fn terminate_child_gracefully(child: &mut Child) {
    super::terminate_unix_child_gracefully(child);
}

pub fn pick_folder_fallback() -> Option<PathBuf> {
    if let Ok(out) = Command::new("zenity")
        .args(["--file-selection", "--directory"])
        .output()
    {
        if out.status.success() {
            let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !chosen.is_empty() {
                return Some(PathBuf::from(chosen));
            }
        }
        return None;
    }
    if let Ok(out) = Command::new("kdialog")
        .args(["--getexistingdirectory", "."])
        .output()
    {
        if out.status.success() {
            let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !chosen.is_empty() {
                return Some(PathBuf::from(chosen));
            }
        }
    }
    None
}

fn build_dbus_show_items_args(uri: &str) -> Vec<String> {
    vec![
        "--session".to_string(),
        "--print-reply".to_string(),
        "--reply-timeout=2000".to_string(),
        "--dest=org.freedesktop.FileManager1".to_string(),
        "--type=method_call".to_string(),
        "/org/freedesktop/FileManager1".to_string(),
        "org.freedesktop.FileManager1.ShowItems".to_string(),
        format!("array:string:{}", uri),
        "string:".to_string(),
    ]
}

fn build_zenity_recovery_args<'a>(title: &'a str, full: &'a str) -> [&'a str; 10] {
    [
        "--question",
        "--no-markup",
        "--title",
        title,
        "--text",
        full,
        "--ok-label",
        "Restart",
        "--cancel-label",
        "Close",
    ]
}

pub fn show_fatal_error_recovery(title: &str, detail: &str, log_dir: &Path) {
    let summary: String = detail.lines().take(8).collect::<Vec<_>>().join("\n");
    let full = format!(
        "Prime Agent Desktop hit an error:\n\n{}\n\nLogs: {}\n\nRestart Prime Agent Desktop?",
        summary,
        log_dir.display()
    );
    eprintln!("[Prime Agent Desktop] {}\n{}\nLogs: {}", title, summary, log_dir.display());

    let zenity_args = build_zenity_recovery_args(title, &full);
    let should_restart = match Command::new("zenity")
        .args(zenity_args)
        .status()
    {
        Ok(st) => st.success(),
        Err(_) => Command::new("kdialog")
            .args(["--title", title, "--yesno", &full])
            .status()
            .map(|st| st.success())
            .unwrap_or(false),
    };
    if should_restart {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(&exe).spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbus_show_items_args_include_print_reply_and_timeout() {
        let args = build_dbus_show_items_args("file:///home/alice/my%20file.txt");
        assert!(args.contains(&"--session".to_string()));
        assert!(args.contains(&"--print-reply".to_string()));
        assert!(args.contains(&"--reply-timeout=2000".to_string()));
        assert!(args.contains(&"--dest=org.freedesktop.FileManager1".to_string()));
        assert!(args.contains(&"array:string:file:///home/alice/my%20file.txt".to_string()));
    }

    #[test]
    fn zenity_recovery_args_disable_pango_markup_for_rust_panic_text() {
        let panic_body = "panicked at Option<Vec<&str>>::unwrap() -> Result<T, &str> & failed";
        let args = build_zenity_recovery_args("Prime Agent Desktop - Error", panic_body);
        assert!(args.contains(&"--question"));
        assert!(args.contains(&"--no-markup"));
        let text_pos = args.iter().position(|&a| a == "--text").expect("--text flag present");
        assert_eq!(args[text_pos + 1], panic_body);
    }
}
