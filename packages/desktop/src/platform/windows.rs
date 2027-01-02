//! Windows OS actions and UI helpers (`#[cfg(target_os = "windows")]`).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn apply_no_window(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn shell_execute_open(target: &str) -> Result<(), String> {
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> *mut core::ffi::c_void;
    }

    let verb = to_wide_z("open");
    let file_w = to_wide_z(target);
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        ) as usize
    };
    if rc > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed for '{}' (code {})", target, rc))
    }
}

pub fn open_url(url: &str) -> Result<(), String> {
    shell_execute_open(url)
}

fn prepare_open_file_target(path: &Path) -> Result<String, String> {
    let win_path = normalize_windows_explorer_path(path);
    if win_path.is_empty() {
        return Err("empty file path".to_string());
    }
    Ok(win_path)
}

pub fn open_file(path: &Path) -> Result<(), String> {
    let win_path = prepare_open_file_target(path)?;
    shell_execute_open(&win_path)
}

fn normalize_windows_explorer_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed_ws = raw.trim();
    if trimmed_ws.is_empty() {
        return String::new();
    }
    let normalized = trimmed_ws.replace('/', "\\");
    let stripped = if normalized
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        format!(r"\\{}", &normalized[8..])
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        normalized
    };
    if stripped.len() > 3 {
        stripped.trim_end_matches('\\').to_string()
    } else {
        stripped
    }
}

fn format_explorer_select_raw_arg(win_path: &str) -> String {
    let sanitized = win_path.replace('"', "");
    format!("/select,\"{}\"", sanitized)
}

fn sh_open_folder_and_select(win_path: &str) -> bool {
    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }
    #[link(name = "shell32")]
    extern "system" {
        fn ILCreateFromPathW(path: *const u16) -> *mut core::ffi::c_void;
        fn ILFree(pidl: *mut core::ffi::c_void);
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *mut core::ffi::c_void,
            cidl: u32,
            apidl: *const *mut core::ffi::c_void,
            dw_flags: u32,
        ) -> i32;
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

    struct ComInitGuard {
        should_uninit: bool,
    }
    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    // Callers run on fresh background threads where COM is not yet initialized;
    // SHOpenFolderAndSelectItems requires STA COM initialization to succeed.
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        )
    };
    let _com_guard = if hr == S_OK || hr == S_FALSE {
        ComInitGuard { should_uninit: true }
    } else if hr == RPC_E_CHANGED_MODE {
        ComInitGuard { should_uninit: false }
    } else {
        return false;
    };

    let item_w = to_wide_z(win_path);
    unsafe {
        let pidl_item = ILCreateFromPathW(item_w.as_ptr());
        if pidl_item.is_null() {
            return false;
        }
        // Per MSDN, passing cidl == 0 and apidl == NULL opens the parent folder
        // and selects the single fully-qualified item described by pidl_item.
        let ok = SHOpenFolderAndSelectItems(pidl_item, 0, std::ptr::null(), 0) == S_OK;
        ILFree(pidl_item);
        ok
    }
}

/// Reveal a file or directory in Windows File Explorer.
///
/// Note: Call from a background thread when invoked from a GPUI click handler so
/// `SHOpenFolderAndSelectItems` cannot re-enter GPUI's modal message loop.
pub fn reveal_in_file_manager(path: &Path, is_dir: bool) -> Result<(), String> {
    let win_path = normalize_windows_explorer_path(path);
    if win_path.is_empty() {
        return Err("empty path".to_string());
    }
    if is_dir {
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(&win_path);
        apply_no_window(&mut cmd);
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch explorer.exe: {}", e))
    } else {
        if sh_open_folder_and_select(&win_path) {
            return Ok(());
        }
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(format_explorer_select_raw_arg(&win_path));
        apply_no_window(&mut cmd);
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to reveal path in explorer.exe: {}", e))
    }
}

pub fn system_locale() -> Option<String> {
    extern "system" {
        fn GetUserDefaultLocaleName(locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        let slice = &buf[..(len as usize).saturating_sub(1).min(buf.len())];
        let s = String::from_utf16_lossy(slice);
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn terminate_child_gracefully(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    // If stdin was piped, close it first and allow a brief graceful exit window.
    if child.stdin.take().is_some() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(_) => break,
            }
        }
    }
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id();
    if pid > 0 {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        apply_no_window(&mut cmd);
        let _ = cmd.status();
    }
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

pub fn pick_folder_fallback() -> Option<PathBuf> {
    None
}

pub fn show_fatal_error_recovery(title: &str, detail: &str, _log_dir: &Path) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
    }
    let summary: String = detail.lines().take(8).collect::<Vec<_>>().join("\n");
    let full = format!(
        "Prime Agent Desktop hit an error:\n\n{}\n\nClick OK to attempt automatic recovery (restart), or Cancel to close.",
        summary
    );
    let text_w = to_wide_z(&full);
    let title_w = to_wide_z(title);
    // MB_OKCANCEL | MB_ICONERROR = 0x1 | 0x10 = 0x11; IDOK = 1
    let clicked = unsafe { MessageBoxW(std::ptr::null_mut(), text_w.as_ptr(), title_w.as_ptr(), 0x11) };
    if clicked == 1 {
        if let Ok(exe) = std::env::current_exe() {
            let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let vbs = dir.join("Prime Agent Desktop.vbs");
            if vbs.exists() {
                let mut cmd = Command::new("wscript.exe");
                cmd.arg(&vbs);
                apply_no_window(&mut cmd);
                let _ = cmd.spawn();
            } else {
                let mut cmd = Command::new(&exe);
                apply_no_window(&mut cmd);
                let _ = cmd.spawn();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_windows_explorer_path_handles_slashes_and_verbatim_prefixes() {
        assert_eq!(
            normalize_windows_explorer_path(Path::new("C:/Users/alice/My File.txt")),
            r"C:\Users\alice\My File.txt"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new("C:/Users/alice/dir/")),
            r"C:\Users\alice\dir"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new("C:/")),
            r"C:\"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\C:\Users\alice\doc.md")),
            r"C:\Users\alice\doc.md"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\UNC\server\share\dir\")),
            r"\\server\share\dir"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\unc\server\share\doc.md")),
            r"\\server\share\doc.md"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new("//?/UNC/server/share/doc.md")),
            r"\\server\share\doc.md"
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\中文")),
            "中文"
        );
        assert_eq!(normalize_windows_explorer_path(Path::new("   ")), "");
    }

    #[test]
    fn prepare_open_file_target_strips_verbatim_prefixes_and_rejects_empty() {
        assert_eq!(
            prepare_open_file_target(Path::new(r"\\?\C:\Users\alice\report.pdf")).unwrap(),
            r"C:\Users\alice\report.pdf"
        );
        assert_eq!(
            prepare_open_file_target(Path::new(r"\\?\UNC\fileserver\share\notes.md")).unwrap(),
            r"\\fileserver\share\notes.md"
        );
        assert_eq!(
            prepare_open_file_target(Path::new("C:/Users/alice/中文.txt")).unwrap(),
            r"C:\Users\alice\中文.txt"
        );
        assert!(prepare_open_file_target(Path::new("   ")).is_err());
        assert!(prepare_open_file_target(Path::new(r"\\?\")).is_err());
        assert!(open_file(Path::new("   ")).is_err());
    }

    #[test]
    fn format_explorer_select_raw_arg_quotes_only_path() {
        assert_eq!(
            format_explorer_select_raw_arg(r"C:\My Folder\sub dir\file.rs"),
            r#"/select,"C:\My Folder\sub dir\file.rs""#
        );
        assert_eq!(
            format_explorer_select_raw_arg(r#"C:\bad"quote\file.rs"#),
            r#"/select,"C:\badquote\file.rs""#
        );
    }

    #[test]
    fn terminate_child_gracefully_handles_exited_child_cleanly() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        apply_no_window(&mut cmd);
        let mut child = cmd.spawn().expect("spawn trivial cmd");
        let _ = child.wait();
        // Calling terminate_child_gracefully on an already-exited child must be a fast no-op.
        terminate_child_gracefully(&mut child);
    }
}
